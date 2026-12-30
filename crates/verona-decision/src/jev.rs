//! Batched text questions for Jev through OpenRouter's Decisions API (#162).
//!
//! See the [wire contract](https://openrouter.ai/docs/guides/features/decisions-schema)
//! and the [Jev guide](https://openrouter.ai/docs/guides/community/jev).

use std::{collections::BTreeMap, time::Duration};

use async_trait::async_trait;
use serde::{Deserialize, Deserializer, de::IgnoredAny};
use tokio::time::{Instant, timeout_at};
use verona_config::load::{Config, ConfigError};
use verona_credentials::resolve::{CredentialError, CredentialResolver, EnvSource};
use verona_provider::{
    adapter::Credentials,
    http::{BodyError, HttpClient, HttpConfig, HttpError},
    ratelimit::{QuotaScope, TokenBudget},
};
use verona_types::{
    Millis, Usd,
    error::ErrorChain,
    secret::{ExposeSecret, Secret},
};

use crate::{
    answer::DecisionAnswer,
    backend::{DecisionBackend, DecisionError, DecisionResponse, DecisionUsage},
    local::host_section,
    question::{DecisionQuestion, DecisionState, QuestionKind},
    system_one::{self, unique},
};

#[cfg(test)]
mod tests;

/// Jev model sent on every request.
pub const MODEL: &str = "typesafe/jev-1.14";
const ENDPOINT: &str = "https://openrouter.ai/api/alpha/decisions";
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Host settings under `[decision.jev]`. Each batch is sent at most once.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JevConfig {
    /// Deadline for one whole batch in milliseconds (1–60,000).
    pub timeout_ms: Millis<1, 60_000>,
}

impl Default for JevConfig {
    fn default() -> Self {
        Self {
            timeout_ms: const { Millis::new(15_000).expect("15 seconds is in range") },
        }
    }
}

impl JevConfig {
    /// The `[decision.jev]` settings, when a host layer supplies them. This
    /// resolves no credential, so an offline check can call it too.
    ///
    /// # Errors
    ///
    /// Reports an unknown key or a value of the wrong type.
    pub fn from_config(config: &Config) -> Result<Option<Self>, ConfigError> {
        let section = host_section::<IgnoredAny, Self>(config)?;
        Ok(section.and_then(|section| section.jev))
    }
}

/// Failure constructing a Jev backend from host settings.
#[derive(Debug, thiserror::Error)]
pub enum JevError {
    /// Invalid settings.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The host supplied a blank OpenRouter key.
    #[error("the OpenRouter credential is blank")]
    BlankCredential,
    /// The OpenRouter key could not be resolved. The cause can name the path
    /// of a key file or a helper, which a client must not get.
    #[error("OpenRouter credential unavailable")]
    Credential(#[source] CredentialError),
    /// The shared HTTP transport could not be built.
    #[error("could not build the Jev HTTP client")]
    Http(#[source] HttpError),
}

/// A Jev client pinned to the OpenRouter Decisions endpoint.
///
/// An unsuccessful request or an incomplete answer escalates the entire batch.
/// Each successful batch reports the charge once and includes elapsed time.
#[derive(Debug)]
pub struct JevBackend {
    http: HttpClient,
    endpoint: String,
    key: Secret,
    timeout: Duration,
}

impl JevBackend {
    /// Build a client from a resolved OpenRouter key. Construction sends nothing.
    ///
    /// # Errors
    ///
    /// Rejects a blank key or a transport setup failure.
    pub fn new(config: JevConfig, key: Secret) -> Result<Self, JevError> {
        if key.is_blank() {
            return Err(JevError::BlankCredential);
        }
        let http = HttpClient::single_request(HttpConfig {
            max_error_body_bytes: 0,
            ..HttpConfig::default()
        })
        .map_err(JevError::Http)?;
        Ok(Self {
            http,
            endpoint: ENDPOINT.into(),
            key,
            timeout: config.timeout_ms.duration(),
        })
    }

    /// Replay against a local cassette on the IPv4 loopback interface (#298).
    /// Always uses a dummy credential and bypasses environment proxies.
    ///
    /// # Errors
    /// Returns an error if the replay transport cannot be constructed.
    #[cfg(feature = "replay")]
    pub fn for_replay(port: u16) -> Result<Self, JevError> {
        let mut client = Self::new(JevConfig::default(), Secret::new("replay-only"))?;
        (client.http, client.endpoint) =
            system_one::replay(ENDPOINT, port).map_err(JevError::Http)?;
        Ok(client)
    }

    /// Resolve OpenRouter credentials only when the host enables Jev.
    /// Construct outside async work because credential helpers can block.
    ///
    /// # Errors
    ///
    /// Returns a settings, credential or client configuration error.
    pub fn from_config<E: EnvSource>(
        config: &Config,
        credentials: &CredentialResolver<E>,
    ) -> Result<Option<Self>, JevError> {
        let Some(settings) = JevConfig::from_config(config)? else {
            return Ok(None);
        };
        let key = credentials
            .resolve(&"openrouter".into())
            .map_err(JevError::Credential)?
            .key;
        Self::new(settings, key).map(Some)
    }

    async fn send(&self, body: Vec<u8>) -> Result<Vec<u8>, DecisionError> {
        let budget = TokenBudget::for_body(&body, None);
        let key = self.key.expose_secret();
        let request = self
            .http
            .post(&self.endpoint)
            .bearer_auth(key)
            .header("content-type", "application/json")
            .body(body)
            .build()
            .map_err(|error| DecisionError::Unavailable {
                // A key that cannot be a header ends up here. The cause says
                // so and never quotes it.
                message: format!(
                    "could not build Jev request: {}",
                    ErrorChain::new(&error.without_url())
                ),
            })?;
        let started = Instant::now();
        let transport = |error: HttpError| match error {
            HttpError::FirstByteTimeout { after } | HttpError::IdleTimeout { after, .. } => {
                DecisionError::Timeout { after }
            }
            HttpError::Connect(e) | HttpError::Transport { source: e, .. } if e.is_timeout() => {
                DecisionError::Timeout {
                    after: started.elapsed(),
                }
            }
            err => DecisionError::Unavailable {
                message: err.status().map_or_else(
                    || "Jev transport failed".into(),
                    |s| format!("OpenRouter returned HTTP {}", s.as_u16()),
                ),
            },
        };
        let response = self
            .http
            .execute_model(
                request,
                QuotaScope::new("openrouter"),
                Credentials::ApiKey(self.key.clone()),
                budget,
            )
            .await
            .map_err(transport)?;
        let bytes =
            response
                .bytes_limited(MAX_RESPONSE_BYTES)
                .await
                .map_err(|error| match error {
                    BodyError::TooLarge { .. } => invalid(),
                    BodyError::Read(error) => transport(error),
                })?;
        Ok(bytes.into())
    }
}

#[async_trait]
impl DecisionBackend for JevBackend {
    fn name(&self) -> &'static str {
        "openrouter/typesafe/jev-1.14"
    }

    async fn answer(
        &self,
        state: &DecisionState,
        questions: &[DecisionQuestion],
    ) -> Result<DecisionResponse, DecisionError> {
        if questions.is_empty() {
            return Ok(DecisionResponse::free(vec![]));
        }
        let started = Instant::now();
        let deadline = started + self.timeout;
        let timeout = || DecisionError::Timeout {
            after: self.timeout,
        };
        if questions
            .iter()
            .any(|q| matches!(q.kind(), QuestionKind::Choice { options } if options.len() > 255))
        {
            return Err(DecisionError::Unsupported {
                message: "Jev accepts up to 255 choices per question".into(),
            });
        }
        let body = system_one::request(MODEL, state, questions).ok_or_else(|| {
            DecisionError::Unsupported {
                message: format!("Jev request exceeds {}", system_one::MAX_REQUEST_BYTES),
            }
        })?;
        if Instant::now() >= deadline {
            return Err(timeout());
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "a timeout's error says only that it passed, which Timeout says with its length"
        )]
        let bytes = timeout_at(deadline, self.send(body))
            .await
            .map_err(|_| timeout())??;
        let mut response = decode(&bytes, questions).ok_or_else(invalid)?;
        response.usage.latency = started.elapsed();
        if response.usage.latency >= self.timeout {
            return Err(timeout());
        }
        Ok(response)
    }
}

fn invalid() -> DecisionError {
    DecisionError::InvalidResponse {
        message: "incomplete or invalid Jev batch".into(),
    }
}

#[derive(Deserialize)]
struct Response {
    model: String,
    #[serde(deserialize_with = "unique")]
    answers: BTreeMap<String, Answer>,
    usage: Usage,
}

/// OpenRouter's usage report. The cost stays an `f64` on the wire and
/// becomes a [`Usd`] in [`decode`].
#[derive(Deserialize)]
struct Usage {
    cost: f64,
}

// Confidence may be absent on OpenRouter. Reject a present non-number,
// including null, instead of silently inferring a different confidence.
fn confidence<'de, D: Deserializer<'de>>(de: D) -> Result<Option<f64>, D::Error> {
    f64::deserialize(de).map(Some)
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Answer {
    Noul {
        noul: f64,
        #[serde(default, deserialize_with = "confidence")]
        confidence: Option<f64>,
    },
    Choice {
        choice: String,
        #[serde(deserialize_with = "unique")]
        probabilities: BTreeMap<String, f64>,
        #[serde(default, deserialize_with = "confidence")]
        confidence: Option<f64>,
    },
}

impl Answer {
    fn normalize(&self, question: &DecisionQuestion) -> Option<DecisionAnswer> {
        let (answer, confidence) = match self {
            Self::Noul { noul, confidence } if matches!(question.kind(), QuestionKind::YesNo) => {
                (DecisionAnswer::yes_no(*noul).ok()?, confidence)
            }
            Self::Choice {
                choice,
                probabilities,
                confidence,
            } => (
                system_one::choice(question, choice, probabilities)?,
                confidence,
            ),
            Self::Noul { .. } => return None,
        };
        match confidence {
            Some(c) => answer.with_confidence(*c).ok(),
            None => Some(answer),
        }
    }
}

fn decode(bytes: &[u8], questions: &[DecisionQuestion]) -> Option<DecisionResponse> {
    let response: Response = serde_json::from_slice(bytes).ok()?;
    // OpenRouter can return the dated identifier for the requested release.
    if !matches!(
        response.model.as_str(),
        MODEL | "typesafe/jev-1.14-20261014"
    ) || response.answers.len() != questions.len()
    {
        return None;
    }
    let cost = Usd::new(response.usage.cost)?;
    let answers = questions
        .iter()
        .enumerate()
        .map(|(i, question)| response.answers.get(&format!("q{i}"))?.normalize(question))
        .collect::<Option<Vec<_>>>()?;
    Some(DecisionResponse {
        answers,
        usage: DecisionUsage {
            cost_usd: Some(cost),
            latency: Duration::ZERO,
        },
    })
}
