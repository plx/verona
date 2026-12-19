//! Score typed options with one-token log probabilities from a local or private
//! OpenAI-compatible chat completions server (#163).

use std::{collections::BTreeMap, fmt::Write};

use async_trait::async_trait;
use minijinja::{Environment, UndefinedBehavior};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::time::Instant;
use verona_config::{load::Config, schema::DECISION};
use verona_provider::{
    adapter::Credentials,
    http::{BodyError, HttpClient, HttpConfig, HttpError},
    ratelimit::TokenBudget,
};

use crate::{
    answer::DecisionAnswer,
    backend::{DecisionBackend, DecisionError, DecisionResponse, DecisionUsage},
    question::{DecisionQuestion, DecisionState, QuestionKind},
};

const MARKERS: &[u8] = b"ABCDEFGHIJKLMNOPQRST";
const DEFAULT_SYSTEM: &str = "Choose from the listed options using the supplied state. Respond with the single letter assigned to your choice.";
const DEFAULT_TEMPLATE: &str = "STATE:\n{{ state }}\n\nQUESTION: {{ question }}\nOPTIONS:\n{{ options }}\nReturn one option letter.";
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DecisionSection<L, S = serde::de::IgnoredAny, J = serde::de::IgnoredAny> {
    // The engine resolves the registry independently of provider construction.
    #[serde(rename = "points")]
    _points: Option<serde::de::IgnoredAny>,
    // #269 is resolved by the host at the scheduler boundary.
    #[serde(rename = "shadow")]
    _shadow: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    pub(super) rules: Vec<crate::rules::Rule>,
    local: Option<L>,
    pub(super) subq: Option<S>,
    pub(super) jev: Option<J>,
}

/// Host settings for one served model or model family.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalConfig {
    /// Full HTTP(S) chat-completions endpoint, including the API mount path.
    pub endpoint: String,
    /// Model ID as advertised by the server.
    pub model: String,
    /// Optional system instruction replacing the default single-letter contract.
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// Optional `MiniJinja` user prompt using `state`, `question` and `options`.
    #[serde(default)]
    pub user_template: Option<String>,
    /// Temperature used when normalizing label logits, e.g. the model's fitted
    /// calibration temperature. Defaults to one.
    #[serde(default = "unit_temperature")]
    pub calibration_temperature: f64,
    /// Optional server-specific chat-template settings, such as `enable_thinking`.
    #[serde(default)]
    pub chat_template_kwargs: BTreeMap<String, Value>,
}
fn unit_temperature() -> f64 {
    1.0
}

/// A configuration could not be loaded, validated or compiled.
#[derive(Debug, Error)]
pub enum LocalError {
    /// Layered configuration was malformed.
    #[error(transparent)]
    Config(#[from] verona_config::load::ConfigError),
    /// An invalid endpoint, model, template or temperature.
    #[error("invalid local decision configuration: {0}")]
    Invalid(&'static str),
    /// The HTTP client could not be initialized.
    #[error(transparent)]
    Http(#[from] HttpError),
}

/// Keyless local inference. Each question gets one independent forward pass.
/// Missing option scores cause escalation rather than an invented probability.
#[derive(Debug)]
pub struct LocalBackend {
    http: HttpClient,
    endpoint: Url,
    config: LocalConfig,
    templates: Environment<'static>,
    name: String,
}

impl LocalBackend {
    /// Build a backend with the host's shared HTTP client.
    ///
    /// # Errors
    /// Rejects invalid configuration and malformed prompt templates.
    pub fn new(config: LocalConfig, http: HttpClient) -> Result<Self, LocalError> {
        let endpoint = Url::parse(&config.endpoint).map_err(|_| LocalError::Invalid("endpoint"))?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(LocalError::Invalid(
                "expected an HTTP(S) endpoint without credentials, query or fragment",
            ));
        }
        if config.model.trim().is_empty() {
            return Err(LocalError::Invalid("empty model ID"));
        }
        if !config.calibration_temperature.is_finite() || config.calibration_temperature <= 0.0 {
            return Err(LocalError::Invalid(
                "calibration temperature must be finite and positive",
            ));
        }
        let mut templates = Environment::new();
        templates.set_undefined_behavior(UndefinedBehavior::Strict);
        templates
            .add_template_owned(
                "user",
                config
                    .user_template
                    .clone()
                    .unwrap_or_else(|| DEFAULT_TEMPLATE.into()),
            )
            .map_err(|_| LocalError::Invalid("invalid user prompt template"))?;
        let name = format!("local/{}", config.model);
        Ok(Self {
            http,
            endpoint,
            config,
            templates,
            name,
        })
    }

    /// Load the optional host-owned decision.local section. A repository cannot
    /// choose the endpoint to which the caller sends its decision state.
    ///
    /// # Errors
    /// Reports invalid host settings or an unavailable HTTP transport.
    pub fn from_config(config: &Config) -> Result<Option<Self>, LocalError> {
        let host = config.host_settings()?;
        let local = host
            .section::<DecisionSection<LocalConfig>>(&DECISION)?
            .and_then(|s| s.local);
        local
            .map(|settings| Self::new(settings, HttpClient::new(HttpConfig::default())?))
            .transpose()
    }

    fn body(
        &self,
        state: &DecisionState,
        question: &DecisionQuestion,
    ) -> Result<Vec<u8>, DecisionError> {
        let labels = question.labels();
        if labels.len() > MARKERS.len() {
            return Err(DecisionError::Unsupported {
                message: "a chat top-logprob response can score at most 20 offered options".into(),
            });
        }
        let mut options = String::new();
        for (i, (label, marker)) in labels.iter().zip(MARKERS).enumerate() {
            if i > 0 {
                options.push('\n');
            }
            let _ = write!(options, "{}. {label}", char::from(*marker));
            if let QuestionKind::Choice { options: described } = question.kind() {
                let _ = write!(options, " -- {}", described[i].description);
            }
        }
        let render = || {
            self.templates.get_template("user")?.render(minijinja::context! {
            state => state.to_string(), question => question.instructions(), options => options,
        })
        };
        let user = render().map_err(|_| DecisionError::Unsupported {
            message: "could not render the configured decision prompt".into(),
        })?;
        let mut body = json!({"model": self.config.model, "stream":false, "max_tokens":1, "temperature":1,
        "logprobs":true, "top_logprobs":20, "messages":[
            {"role":"system","content":self.config.system_prompt.as_deref().unwrap_or(DEFAULT_SYSTEM)},
            {"role":"user","content":user}
        ]});
        if !self.config.chat_template_kwargs.is_empty() {
            body["chat_template_kwargs"] = json!(&self.config.chat_template_kwargs);
        }
        serde_json::to_vec(&body).map_err(|_| invalid("invalid decision request"))
    }

    async fn score(
        &self,
        body: Vec<u8>,
        question: &DecisionQuestion,
    ) -> Result<DecisionAnswer, DecisionError> {
        let budget = TokenBudget::for_body(&body, Some(1));
        let request = self
            .http
            .post(self.endpoint.clone())
            .header("Content-Type", "application/json")
            .body(body)
            .build()
            .map_err(|_| invalid("could not build request"))?;
        let response = self
            .http
            .execute_model(request, "local-decision", Credentials::None, budget)
            .await
            .map_err(transport)?;
        let bytes =
            response
                .bytes_limited(MAX_RESPONSE_BYTES)
                .await
                .map_err(|error| match error {
                    BodyError::TooLarge { .. } => invalid("oversized one-token response"),
                    BodyError::Read(error) => transport(error),
                })?;
        let wire: Completion = serde_json::from_slice(&bytes)
            .map_err(|_| invalid("expected chat completion with token log probabilities"))?;
        let [choice] = wire.choices.as_slice() else {
            return Err(invalid("expected one completion choice"));
        };
        let [position] = choice.logprobs.content.as_slice() else {
            return Err(invalid("expected exactly one scored token position"));
        };
        position.answer(question, self.config.calibration_temperature)
    }
}

#[async_trait]
impl DecisionBackend for LocalBackend {
    fn name(&self) -> &str {
        &self.name
    }
    async fn answer(
        &self,
        state: &DecisionState,
        questions: &[DecisionQuestion],
    ) -> Result<DecisionResponse, DecisionError> {
        let start = Instant::now();
        let mut answers = Vec::with_capacity(questions.len());
        for question in questions {
            answers.push(self.score(self.body(state, question)?, question).await?);
        }
        Ok(DecisionResponse {
            answers,
            usage: DecisionUsage {
                cost_usd: None,
                latency: start.elapsed(),
            },
        })
    }
}

fn invalid(message: &'static str) -> DecisionError {
    DecisionError::InvalidResponse {
        message: message.into(),
    }
}
fn transport(error: HttpError) -> DecisionError {
    match error {
        HttpError::FirstByteTimeout { after } | HttpError::IdleTimeout { after, .. } => {
            DecisionError::Timeout { after }
        }
        err => DecisionError::Unavailable {
            message: err.status().map_or_else(
                || "local inference transport failed".into(),
                |s| format!("local inference server returned {s}"),
            ),
        },
    }
}

#[derive(Deserialize)]
struct Completion {
    choices: Vec<Choice>,
}
#[derive(Deserialize)]
struct Choice {
    logprobs: Logprobs,
}
#[derive(Deserialize)]
struct Logprobs {
    content: Vec<Position>,
}
#[derive(Deserialize)]
struct Position {
    #[serde(flatten)]
    sampled: Token,
    top_logprobs: Vec<Token>,
}
#[derive(Deserialize)]
struct Token {
    token: String,
    logprob: f64,
}

impl Position {
    fn answer(
        &self,
        question: &DecisionQuestion,
        temperature: f64,
    ) -> Result<DecisionAnswer, DecisionError> {
        let count = question.labels().len();
        let mut seen = std::collections::BTreeSet::new();
        let mut label_scores = vec![f64::NEG_INFINITY; count];
        for token in self
            .top_logprobs
            .iter()
            .chain(std::iter::once(&self.sampled))
        {
            // The sampled token is also normally in top_logprobs. Count a
            // textual token only once, including at the boundary of the top K.
            if !seen.insert(&token.token) {
                continue;
            }
            if !token.logprob.is_finite() || token.logprob > 0.0 {
                return Err(invalid("invalid token log probability"));
            }
            let [marker] = token.token.trim_ascii().as_bytes() else {
                continue;
            };
            if let Some(i) = MARKERS[..count].iter().position(|m| m == marker) {
                // OpenAI uses -9999 for a sampled token without a usable score.
                if token.logprob.to_bits() != (-9999.0_f64).to_bits() {
                    let previous = label_scores[i];
                    label_scores[i] = if previous.is_finite() {
                        let larger = previous.max(token.logprob);
                        larger + (previous.min(token.logprob) - larger).exp().ln_1p()
                    } else {
                        token.logprob
                    };
                }
            }
        }
        if label_scores.iter().any(|p| !p.is_finite()) {
            return Err(invalid(
                "server omitted a log probability for an offered option",
            ));
        }
        // Calibrate each option after combining its possible first tokens.
        let max = label_scores
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let weights: Vec<_> = label_scores
            .into_iter()
            .map(|p| ((p - max) / temperature).exp())
            .collect();
        let sum: f64 = weights.iter().sum();
        DecisionAnswer::for_question(question, weights.into_iter().map(|w| w / sum))
            .map_err(|_| invalid("could not normalize option scores"))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::question::DecisionOption;

    #[tokio::test]
    async fn reserves_one_output_token_for_the_label() {
        crate::admission::check("local-decision", None, 1, async |server, http, body| {
            let config =
                serde_json::from_value(json!({"endpoint":server.uri(),"model":"fixture"})).unwrap();
            let client = LocalBackend::new(config, http).unwrap();
            let question = DecisionQuestion::yes_no("Continue?").unwrap();
            drop(client.score(body, &question).await);
        })
        .await;
    }

    #[test]
    fn calibrating_equal_option_mass_is_independent_of_token_spelling_count() {
        let position: Position = serde_json::from_value(json!({
            "token": "B", "logprob": 0.4_f64.ln(),
            "top_logprobs":[{"token":"A","logprob":0.2_f64.ln()}, {"token":" A","logprob":0.2_f64.ln()}, {"token":"B","logprob":0.4_f64.ln()}]
        })).unwrap();
        let q = DecisionQuestion::yes_no("continue?").unwrap();
        for temperature in [0.25, 1.0, 2.0, 8.0] {
            assert!((position.answer(&q, temperature).unwrap().confidence() - 0.5).abs() < 1e-12);
        }
    }

    proptest! {
        #[test]
        fn normalizing_log_scores_preserves_order_and_is_invariant_under_a_common_shift(
            scores in prop::collection::vec(-700_i32..=0, 2..=20),
            shift in 0_i32..700, temperature in 1_u16..200,
        ) {
            let question = DecisionQuestion::choice("Select", (0..scores.len())
                .map(|i| DecisionOption::new(i.to_string(), "fixture"))).unwrap();
            let score = |offset| {
                let top = scores.iter().zip(MARKERS).map(|(s,m)| json!({
                    "token":char::from(*m).to_string(), "logprob":f64::from(*s-offset)/10.0
                })).collect::<Vec<_>>();
                let position: Position = serde_json::from_value(json!({"token":"A","logprob":top[0]["logprob"],"top_logprobs":top})).unwrap();
                position.answer(&question, f64::from(temperature)/10.0).unwrap()
            };
            let initial = score(0);
            let shifted = score(shift);
            prop_assert_eq!(initial.top(), shifted.top());
            prop_assert!((initial.probabilities().iter().map(|p| p.probability).sum::<f64>()-1.0).abs() < 1e-12);
            for (a,b) in initial.probabilities().iter().zip(shifted.probabilities()) {
                prop_assert!((a.probability-b.probability).abs() < 1e-12);
            }
        }
    }
}
