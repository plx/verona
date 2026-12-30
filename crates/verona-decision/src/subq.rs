//! Native text decisions with a pinned `SubQ` Snap model (#547).
//!
//! [`DecisionBackend::answer`] is the portable interface. [`SubqBackend::evaluate`]
//! also retains per-attempt diagnostics and the provider's original scores for
//! offline evaluation. Neither method makes a permission decision.

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize, de::IgnoredAny};
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::sync::CancellationToken;
use verona_config::load::{Config, ConfigError};
use verona_credentials::resolve::{CredentialError, CredentialResolver, EnvSource};
use verona_provider::{
    adapter::Credentials,
    http::{BodyError, HttpClient, HttpConfig, HttpError},
    ratelimit::{QuotaScope, TokenBudget},
    retry::{RetryPolicy, Retryable},
};
use verona_types::secret::{ExposeSecret, Secret};
use verona_types::{BilledTokens, Millis, ProviderRequestId, Usd, UsdPerMTok};

use crate::{
    backend::{DecisionBackend, DecisionError, DecisionResponse, DecisionUsage},
    local::host_section,
    question::{DecisionQuestion, DecisionState},
};

#[cfg(test)]
mod tests;
mod wire;

/// Versioned model sent on every request. No floating alias.
pub const MODEL: &str = "subq-snap-1.3";
const ENDPOINT: &str = "https://api.subq.ai/v1/systemone";
const RESPONSE_LIMIT: usize = 4 * 1024 * 1024;

/// The range of [`SubqConfig::timeout_ms`]: 1 to 60,000 ms. `verona
/// decision-eval --timeout-ms` reads the same type.
pub type SubqTimeout = Millis<1, 60_000>;

/// Host-owned settings under `[decision.subq]`. The origin and model are fixed.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SubqConfig {
    /// Whole-call deadline including admission, all attempts and backoff (1–60,000 ms).
    pub timeout_ms: SubqTimeout,
    /// Total attempts including the first (1–3). The default never retries.
    pub max_attempts: u32,
}

impl Default for SubqConfig {
    fn default() -> Self {
        Self {
            timeout_ms: const { SubqTimeout::new(15_000).expect("15 seconds is in range") },
            max_attempts: 1,
        }
    }
}

impl SubqConfig {
    /// The `[decision.subq]` settings, when a host layer supplies them. This
    /// resolves no credential, so an offline check can call it too.
    ///
    /// # Errors
    /// Reports an unknown key or a value of the wrong type.
    pub fn from_config(config: &Config) -> Result<Option<Self>, ConfigError> {
        let section = host_section::<Self, IgnoredAny>(config)?;
        Ok(section.and_then(|section| section.subq))
    }
}

/// Why the host could not construct a Snap backend.
#[derive(Debug, thiserror::Error)]
pub enum SubqError {
    /// Malformed host settings.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// An attempt limit outside 1–3.
    #[error("expected 1–3 SubQ attempts")]
    Limits,
    /// The host supplied a blank key.
    #[error("the SubQ credential is blank")]
    BlankCredential,
    /// The key could not be resolved. The cause can name the path of a key
    /// file or a helper, which a client must not get.
    #[error("SubQ credential unavailable")]
    Credential(#[source] CredentialError),
    /// The HTTP client could not be initialized.
    #[error("could not build the SubQ HTTP client")]
    Http(#[source] HttpError),
}

/// A terminal outcome or a failed attempt. Provider error text is never copied.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum SubqFailure {
    /// Beyond supported question, option or request size limits.
    #[error("unsupported Snap request")]
    Unsupported,
    /// Admission rejected before dispatch.
    #[error("local quota refused the request")]
    Admission,
    /// Missing or invalid credentials.
    #[error("authentication failed")]
    Unauthorized,
    /// The credential cannot access this model.
    #[error("model access forbidden")]
    Forbidden,
    /// Account credit is exhausted.
    #[error("insufficient credits")]
    InsufficientCredits,
    /// Provider rate limit.
    #[error("rate limited")]
    RateLimited,
    /// The service is unavailable or overloaded.
    #[error("provider overloaded")]
    Overloaded,
    /// Other unsuccessful status, recorded on the attempt.
    #[error("provider rejected request")]
    Http,
    /// Failed to connect, send or read.
    #[error("transport error")]
    Transport,
    /// The time budget ran out.
    #[error("deadline exceeded")]
    Timeout,
    /// Cancelled by the caller, including during backoff.
    #[error("cancelled")]
    Cancelled,
    /// Malformed, oversized, incomplete or inconsistent answer.
    #[error("invalid Snap response")]
    InvalidResponse,
    /// Wrong model for the pinned request.
    #[error("unexpected Snap model")]
    ModelMismatch,
}

/// One attempt, including a local refusal or an interrupted send.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubqAttempt {
    /// HTTP status if headers arrived.
    pub status: Option<u16>,
    /// Provider correlation ID when supplied.
    pub request_id: Option<ProviderRequestId>,
    /// Time spent on this attempt including local admission.
    pub elapsed: Duration,
    /// Failure before the next wait, if any.
    pub failure: Option<SubqFailure>,
    /// Server-requested delay, even when it exceeds the remaining deadline.
    pub retry_after: Option<Duration>,
    /// The delay scheduled before another attempt, if any.
    pub retry_in: Option<Duration>,
}

/// Evidence from one call. Keep this separate from independent labels.
/// The wire object contains only validated response fields, without headers,
/// error bodies, credentials or a copy of potentially private input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubqObservation {
    /// Requested model ID.
    pub requested_model: String,
    /// Echoed model ID when available.
    pub returned_model: Option<String>,
    /// Total latency, including any retry waits.
    pub elapsed: Duration,
    /// Attempts in issue order.
    pub attempts: Vec<SubqAttempt>,
    /// Reported text input and output counts.
    pub usage: Option<SubqUsage>,
    /// Validated provider answer fields before normalization, including
    /// provider confidence only where actually supplied.
    pub wire: Option<serde_json::Value>,
    /// All answers in original order, or a typed failure for the whole batch.
    pub result: Result<DecisionResponse, SubqFailure>,
}

/// Provider-reported counts for a single text request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubqUsage {
    /// Tokens evaluated, including the questions.
    pub input_tokens: u32,
    /// Output count reported by the endpoint (currently zero).
    pub output_tokens: u32,
}

impl SubqUsage {
    /// The December 2026 reference text price: $0.04 per million input
    /// tokens.
    pub const REFERENCE_RATE: UsdPerMTok = UsdPerMTok::new(0.04).expect("a valid rate");

    /// Estimate of the input tokens at [`REFERENCE_RATE`](Self::REFERENCE_RATE).
    /// This does not establish the actual charge or promotion.
    ///
    /// # Panics
    ///
    /// Never: a `u32` count at the reference rate is far below `f64::MAX`.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "a u32 count at $0.04 per million tokens costs at most about $172, far below f64::MAX"
    )]
    pub fn estimated_normal_usd(self) -> Usd {
        Self::REFERENCE_RATE
            .cost(BilledTokens::new(self.input_tokens.into()))
            .expect("a u32 count at the reference rate is finite")
    }
}

/// Text-only `SubQ` Decisions API client. Construction performs no inference.
#[derive(Debug)]
pub struct SubqBackend {
    http: HttpClient,
    endpoint: String,
    key: Secret,
    config: SubqConfig,
}

impl SubqBackend {
    /// Configure a pinned Snap client with a host-resolved key.
    ///
    /// # Errors
    /// Rejects an invalid attempt limit, a blank key or a client
    /// initialization failure.
    pub fn new(config: SubqConfig, key: Secret) -> Result<Self, SubqError> {
        if !(1..=3).contains(&config.max_attempts) {
            return Err(SubqError::Limits);
        }
        if key.is_blank() {
            return Err(SubqError::BlankCredential);
        }
        let http = HttpClient::single_request(HttpConfig {
            max_error_body_bytes: 0,
            ..HttpConfig::default()
        })
        .map_err(SubqError::Http)?;
        Ok(Self {
            http,
            endpoint: ENDPOINT.into(),
            key,
            config,
        })
    }

    /// Replay against a local cassette on the IPv4 loopback interface (#298).
    /// Always uses a dummy credential and bypasses environment proxies.
    ///
    /// # Errors
    /// Returns an error if the replay transport cannot be constructed.
    #[cfg(feature = "replay")]
    pub fn for_replay(port: u16) -> Result<Self, SubqError> {
        let mut client = Self::new(SubqConfig::default(), Secret::new("replay-only"))?;
        (client.http, client.endpoint) =
            crate::system_one::replay(ENDPOINT, port).map_err(SubqError::Http)?;
        Ok(client)
    }

    /// Resolve `subq` only when a host layer supplies `[decision.subq]`.
    /// The resolver can run helpers, so construct the backend outside async work.
    ///
    /// # Errors
    /// Reports bad settings, missing credentials or an unavailable transport.
    pub fn from_config<E: EnvSource>(
        config: &Config,
        credentials: &CredentialResolver<E>,
    ) -> Result<Option<Self>, SubqError> {
        let Some(settings) = SubqConfig::from_config(config)? else {
            return Ok(None);
        };
        let key = credentials
            .resolve(&"subq".into())
            .map_err(SubqError::Credential)?
            .key;
        Self::new(settings, key).map(Some)
    }

    /// Exact JSON sent for an accepted batch. This includes the rendered
    /// state with truncation markers. Treat the bytes as private input.
    ///
    /// # Errors
    /// Returns [`SubqFailure::Unsupported`] for an empty or out-of-bounds request.
    pub fn request_body(
        state: &DecisionState,
        questions: &[DecisionQuestion],
    ) -> Result<Vec<u8>, SubqFailure> {
        wire::request(state, questions)
    }

    /// Evaluate one shared state with cancellation and retain replay evidence.
    /// The caller can hash [`Self::request_body`] and retain the separate
    /// [`DecisionState`] to record caps and section-level truncations.
    pub async fn evaluate(
        &self,
        state: &DecisionState,
        questions: &[DecisionQuestion],
        cancel: &CancellationToken,
    ) -> SubqObservation {
        let start = Instant::now();
        let mut evidence = SubqObservation {
            requested_model: MODEL.to_owned(),
            returned_model: None,
            elapsed: Duration::ZERO,
            attempts: Vec::new(),
            usage: None,
            wire: None,
            result: Err(SubqFailure::Unsupported),
        };
        if cancel.is_cancelled() {
            evidence.result = Err(SubqFailure::Cancelled);
        } else if questions.is_empty() {
            evidence.result = Ok(DecisionResponse::free(vec![]));
        } else if let Ok(body) = Self::request_body(state, questions) {
            let deadline = start + self.config.timeout_ms.duration();
            evidence.result = self
                .run(&body, questions, cancel, deadline, &mut evidence)
                .await;
        }
        evidence.elapsed = start.elapsed();
        if let Ok(response) = &mut evidence.result {
            response.usage.latency = evidence.elapsed;
        }
        evidence
    }

    async fn run(
        &self,
        body: &[u8],
        questions: &[DecisionQuestion],
        cancel: &CancellationToken,
        deadline: Instant,
        evidence: &mut SubqObservation,
    ) -> Result<DecisionResponse, SubqFailure> {
        let policy = RetryPolicy {
            max_attempts: self.config.max_attempts,
            ..RetryPolicy::default()
        };
        let mut schedule = policy.schedule();
        loop {
            let start = Instant::now();
            if start >= deadline {
                return Err(SubqFailure::Timeout);
            }
            let mut attempt = SubqAttempt::default();
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(SubqFailure::Cancelled),
                () = sleep_until(deadline) => Err(SubqFailure::Timeout),
                result = self.send(body, &mut attempt) => match result {
                    Ok(bytes) => wire::decode(&bytes, questions, evidence, self.key.expose_secret())
                        .inspect_err(|_| {
                            schedule.give_up();
                        }),
                    Err(Failed::Invalid) => {
                        schedule.give_up();
                        Err(SubqFailure::InvalidResponse)
                    }
                    Err(Failed::Send(error)) => {
                        attempt.status = error.status().map(|s| s.as_u16()).or(attempt.status);
                        if let Some(id) = error.request_id() {
                            attempt.request_id = self.safe_id(id);
                        }
                        let failure = classify(&error);
                        attempt.retry_after = error.retry_after();
                        let decision = if matches!(failure, SubqFailure::RateLimited | SubqFailure::Overloaded |
                            SubqFailure::Http | SubqFailure::Transport | SubqFailure::Timeout)
                        {
                            schedule.after_failure(&error, false)
                        } else {
                            Err(schedule.give_up())
                        };
                        if let Ok((delay, _)) = decision
                            && delay < deadline.saturating_duration_since(Instant::now())
                        {
                            attempt.retry_in = Some(delay);
                        }
                        Err(failure)
                    }
                }
            };
            let result = if cancel.is_cancelled() {
                attempt.retry_in = None;
                Err(SubqFailure::Cancelled)
            } else if Instant::now() >= deadline {
                attempt.retry_in = None;
                Err(SubqFailure::Timeout)
            } else {
                result
            };
            attempt.elapsed = start.elapsed();
            attempt.failure = result.as_ref().err().copied();
            let wait = attempt.retry_in;
            evidence.attempts.push(attempt);
            let Some(wait) = wait else { return result };
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(SubqFailure::Cancelled),
                () = sleep_until(deadline) => return Err(SubqFailure::Timeout),
                () = sleep(wait) => {}
            }
        }
    }

    fn safe_id(&self, id: &ProviderRequestId) -> Option<ProviderRequestId> {
        let text = id.as_str();
        (text.len() <= 256 && !text.contains(self.key.expose_secret())).then(|| id.clone())
    }

    async fn send(&self, body: &[u8], attempt: &mut SubqAttempt) -> Result<Vec<u8>, Failed> {
        let key = self.key.expose_secret();
        let request = self
            .http
            .post(&self.endpoint)
            .bearer_auth(key)
            .header("content-type", "application/json")
            .body(body.to_vec())
            .build()
            .map_err(HttpError::Request)?;
        let budget = TokenBudget::for_body(body, Some(0));
        let response = self
            .http
            .execute_model(
                request,
                QuotaScope::new("subq"),
                Credentials::ApiKey(self.key.clone()),
                budget,
            )
            .await?;
        attempt.status = Some(response.status().as_u16());
        attempt.request_id = response.request_id().and_then(|id| self.safe_id(id));
        let bytes = response
            .bytes_limited(RESPONSE_LIMIT)
            .await
            .map_err(|error| match error {
                BodyError::TooLarge { .. } => Failed::Invalid,
                BodyError::Read(error) => Failed::Send(error),
            })?;
        Ok(bytes.into())
    }
}

enum Failed {
    Send(HttpError),
    Invalid,
}

impl From<HttpError> for Failed {
    fn from(error: HttpError) -> Self {
        Self::Send(error)
    }
}

fn classify(error: &HttpError) -> SubqFailure {
    match error {
        HttpError::Admission(_) => SubqFailure::Admission,
        HttpError::FirstByteTimeout { .. } | HttpError::IdleTimeout { .. } => SubqFailure::Timeout,
        HttpError::Connect(e) | HttpError::Transport { source: e, .. } if e.is_timeout() => {
            SubqFailure::Timeout
        }
        HttpError::Status(status) => match status.status.as_u16() {
            401 => SubqFailure::Unauthorized,
            402 => SubqFailure::InsufficientCredits,
            403 => SubqFailure::Forbidden,
            408 => SubqFailure::Timeout,
            429 => SubqFailure::RateLimited,
            503 | 529 => SubqFailure::Overloaded,
            _ => SubqFailure::Http,
        },
        _ => SubqFailure::Transport,
    }
}

#[async_trait]
impl DecisionBackend for SubqBackend {
    fn name(&self) -> &'static str {
        "subq/subq-snap-1.3"
    }

    async fn answer(
        &self,
        state: &DecisionState,
        questions: &[DecisionQuestion],
    ) -> Result<DecisionResponse, DecisionError> {
        self.evaluate(state, questions, &CancellationToken::new())
            .await
            .result
            .map_err(|error| {
                let message = error.to_string();
                match error {
                    SubqFailure::Unsupported => DecisionError::Unsupported { message },
                    SubqFailure::InvalidResponse | SubqFailure::ModelMismatch => {
                        DecisionError::InvalidResponse { message }
                    }
                    SubqFailure::Timeout => DecisionError::Timeout {
                        after: self.config.timeout_ms.duration(),
                    },
                    _ => DecisionError::Unavailable { message },
                }
            })
    }
}
