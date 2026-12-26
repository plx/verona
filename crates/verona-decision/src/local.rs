//! Score typed options with one-token log probabilities from a local or private
//! OpenAI-compatible chat completions server (#163).

use std::{
    collections::BTreeMap,
    fmt::{self, Write},
};

use async_trait::async_trait;
use minijinja::{Environment, UndefinedBehavior};
use serde::{
    Deserialize, Deserializer,
    de::{DeserializeOwned, Error as _, IgnoredAny, Unexpected},
};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::time::Instant;
use verona_config::{
    load::{Config, ConfigError},
    schema::DECISION,
};
use verona_provider::{
    adapter::Credentials,
    http::{BodyError, HttpClient, HttpConfig, HttpError},
    ratelimit::{QuotaScope, TokenBudget},
};
use verona_types::{HttpEndpoint, ModelId, endpoint::ApiRoot};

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
pub(super) struct DecisionSection<L, S = IgnoredAny, J = IgnoredAny> {
    // The engine resolves the registry independently of provider construction.
    #[serde(rename = "points")]
    _points: Option<IgnoredAny>,
    // #269 is resolved by the host at the scheduler boundary.
    #[serde(rename = "shadow")]
    _shadow: Option<IgnoredAny>,
    #[serde(default)]
    pub(super) rules: Vec<crate::rules::Rule>,
    local: Option<L>,
    pub(super) subq: Option<S>,
    pub(super) jev: Option<J>,
}

/// Read `[decision]` from the host settings for a remote backend.
pub(super) fn host_section<S, J>(
    config: &Config,
) -> Result<Option<DecisionSection<IgnoredAny, S, J>>, ConfigError>
where
    S: DeserializeOwned,
    J: DeserializeOwned,
{
    config.host_settings()?.section(&DECISION)
}

/// Host settings for one served model or model family.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalConfig {
    /// Full HTTP(S) chat-completions endpoint, including the API mount path.
    #[serde(deserialize_with = "endpoint")]
    pub endpoint: HttpEndpoint<ApiRoot>,
    /// Model ID as advertised by the server.
    pub model: ModelId,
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

/// Leaves out `chat_template_kwargs`, which can hold a token, and the prompts.
impl fmt::Debug for LocalConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalConfig")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("calibration_temperature", &self.calibration_temperature)
            .finish_non_exhaustive()
    }
}

fn endpoint<'de, D: Deserializer<'de>>(de: D) -> Result<HttpEndpoint<ApiRoot>, D::Error> {
    #[expect(
        clippy::map_err_ignore,
        reason = "the settings loader shows only what was expected here (#1267), and this says the whole rule"
    )]
    String::deserialize(de)?.parse().map_err(|_| {
        D::Error::invalid_value(
            Unexpected::Other("endpoint"),
            &"an HTTP or HTTPS URL without a user name, password, query or fragment",
        )
    })
}

/// A configuration could not be loaded, validated or compiled.
#[derive(Debug, Error)]
pub enum LocalError {
    /// Layered configuration was malformed.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// An empty model ID or an unusable calibration temperature.
    #[error("invalid local decision configuration: {0}")]
    Invalid(&'static str),
    /// The prompt template does not parse. This holds what is wrong with it
    /// and the line, never its text.
    #[error("invalid user prompt template: {0}")]
    Template(String),
    /// The HTTP client could not be initialized.
    #[error(transparent)]
    Http(#[from] HttpError),
}

/// Keyless local inference. Each question gets one independent forward pass.
/// Missing option scores cause escalation rather than an invented probability.
#[derive(Debug)]
pub struct LocalBackend {
    http: HttpClient,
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
        if config.model.as_str().trim().is_empty() {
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
            .map_err(|error| LocalError::Template(template_fault(&error)))?;
        let name = format!("local/{}", config.model);
        Ok(Self {
            http,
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

    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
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
        let user = render().map_err(|error| DecisionError::Unsupported {
            message: format!(
                "could not render the configured decision prompt: {}",
                template_fault(&error)
            ),
        })?;
        let mut body = json!({"model": self.config.model, "stream":false, "max_tokens":1, "temperature":1,
        "logprobs":true, "top_logprobs":20, "messages":[
            {"role":"system","content":self.config.system_prompt.as_deref().unwrap_or(DEFAULT_SYSTEM)},
            {"role":"user","content":user}
        ]});
        if !self.config.chat_template_kwargs.is_empty() {
            body["chat_template_kwargs"] = json!(&self.config.chat_template_kwargs);
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "the body is already a JSON value, so there is no cause to keep"
        )]
        serde_json::to_vec(&body).map_err(|_| invalid("invalid decision request"))
    }

    async fn score(
        &self,
        body: Vec<u8>,
        question: &DecisionQuestion,
    ) -> Result<DecisionAnswer, DecisionError> {
        let budget = TokenBudget::for_body(&body, Some(1));
        #[expect(
            clippy::map_err_ignore,
            reason = "the endpoint is checked with the settings and the request has no credential, and reqwest's error can quote the endpoint"
        )]
        let request = self
            .http
            .post(self.config.endpoint.as_url().clone())
            .header("Content-Type", "application/json")
            .body(body)
            .build()
            .map_err(|_| invalid("could not build request"))?;
        let response = self
            .http
            .execute_model(
                request,
                QuotaScope::new("local-decision"),
                Credentials::None,
                budget,
            )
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
        #[expect(
            clippy::map_err_ignore,
            reason = "serde's error can quote the server's answer, which an error never copies"
        )]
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

/// What is wrong with the prompt template, and where. The error's own detail
/// can quote the template or a value from the decision state.
fn template_fault(error: &minijinja::Error) -> String {
    let kind = error.kind();
    match error.line() {
        Some(line) => format!("{kind} on line {line}"),
        None => kind.to_string(),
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
        #[expect(
            clippy::map_err_ignore,
            reason = "the answer's error can quote an option, and it says only that a weight is not a probability"
        )]
        DecisionAnswer::for_question(question, weights.into_iter().map(|w| w / sum))
            .map_err(|_| invalid("could not normalize option scores"))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::{jev::JevConfig, question::DecisionOption, subq::SubqConfig};

    #[test]
    fn the_loader_knows_exactly_the_keys_of_the_section_and_its_subq_and_jev_tables() {
        fn refusal<T: DeserializeOwned>() -> serde_json::Error {
            let Err(error) = serde_json::from_value::<T>(json!({"mystery": 1})) else {
                panic!("an unknown key is accepted");
            };
            error
        }
        let rejected = [
            (&[][..], refusal::<DecisionSection<LocalConfig>>()),
            (&["subq"][..], refusal::<SubqConfig>()),
            (&["jev"][..], refusal::<JevConfig>()),
        ];
        assert_eq!(DECISION.known_keys.len(), rejected.len());
        for (known, (table, error)) in DECISION.known_keys.iter().zip(rejected) {
            assert_eq!(known.table, table);
            // The error lists the fields of the type.
            assert_eq!(
                error.to_string(),
                serde_json::Error::unknown_field("mystery", known.keys).to_string(),
                "update DECISION.known_keys in crates/verona-config/src/schema.rs"
            );
        }
    }

    #[test]
    fn a_value_in_place_of_a_remote_backend_table_is_refused_and_not_shown() {
        use verona_config::load::Loader;
        type Read = fn(&Config) -> Result<bool, ConfigError>;
        let readers: [(&str, Read); 2] = [
            ("subq", |c| SubqConfig::from_config(c).map(|s| s.is_some())),
            ("jev", |c| JevConfig::from_config(c).map(|s| s.is_some())),
        ];
        for (table, read) in readers {
            let load = |setting: &str| {
                let setting = format!("decision.{table}{setting}");
                Loader::new().flag(setting).load().unwrap()
            };
            assert!(read(&load(".timeout_ms=5")).unwrap());
            assert!(!read(&Loader::new().load().unwrap()).unwrap());
            for (setting, expected) in [
                (
                    "=private-sentinel",
                    format!("`decision.{table}`: invalid value, expected a table"),
                ),
                (
                    ".mystery=private-sentinel",
                    format!("`decision.{table}.mystery`: unknown field `mystery`"),
                ),
            ] {
                let message = read(&load(setting)).unwrap_err().to_string();
                assert!(message.contains(&expected), "{message}");
                assert!(!message.contains("private-sentinel"), "{message}");
            }
        }
    }

    #[test]
    fn an_error_says_what_was_expected_without_the_value() {
        use verona_config::load::Loader;
        type Read = fn(&Config) -> String;
        // The whole error, with its `Debug` form after it.
        fn shown<T, E: std::error::Error>(result: Result<T, E>) -> String {
            let Err(error) = result else {
                panic!("the settings are accepted");
            };
            format!("{error}\n{error:?}")
        }
        let local: Read = |c| shown(LocalBackend::from_config(c));
        let subq: Read = |c| shown(SubqConfig::from_config(c));
        let jev: Read = |c| shown(JevConfig::from_config(c));
        let settings = "endpoint='https://h/v1', model='m', chat_template_kwargs={token='private'}";
        let number = "expected a whole number of milliseconds from 1 to 60000";
        for (read, table, value, at_fault, expected) in [
            (
                local,
                "local",
                format!("{{{settings}"),
                "",
                "expected a table",
            ),
            (
                local,
                "local",
                format!("{{{settings}, calibration_temperature='private'}}"),
                ".calibration_temperature",
                "expected f64",
            ),
            (
                local,
                "local",
                "{endpoint='https://user:private@h/v1'}".to_owned(),
                ".endpoint",
                "expected an HTTP or HTTPS URL without a user name, password, query or fragment",
            ),
            (
                subq,
                "subq",
                "{timeout_ms='private'}".to_owned(),
                ".timeout_ms",
                number,
            ),
            (
                jev,
                "jev",
                "{timeout_ms=0}".to_owned(),
                ".timeout_ms",
                number,
            ),
        ] {
            let flag = format!("decision.{table}={value}");
            let text = read(&Loader::new().flag(flag).load().unwrap());
            assert_eq!(
                text.lines().next().unwrap(),
                format!(
                    "command-line overrides (flags layer): key `decision.{table}{at_fault}`: \
                     invalid value, {expected}"
                )
            );
            assert!(!text.contains("private"), "{text}");
        }
    }

    #[test]
    fn debug_output_leaves_out_template_settings_and_prompts() {
        let config: LocalConfig = serde_json::from_value(json!({
            "endpoint": "https://h/v1", "model": "classifier",
            "system_prompt": "private", "user_template": "private",
            "chat_template_kwargs": {"token": "private"}
        }))
        .unwrap();
        assert_eq!(config.chat_template_kwargs["token"], "private");
        let text = format!("{config:?}");
        assert!(text.contains("https://h/v1"), "{text}");
        assert!(text.contains("classifier"), "{text}");
        assert!(!text.contains("private"), "{text}");
        let http = HttpClient::new(HttpConfig::default()).unwrap();
        let backend = LocalBackend::new(config, http).unwrap();
        let text = format!("{backend:?}\n{backend:#?}");
        assert!(text.contains("local/classifier"), "{text}");
        assert!(!text.contains("private"), "{text}");
    }

    #[tokio::test]
    async fn reserves_one_output_token_for_the_label() {
        crate::admission::check(
            &QuotaScope::new("local-decision"),
            None,
            1,
            async |server, http, body| {
                let config =
                    serde_json::from_value(json!({"endpoint":server.uri(),"model":"fixture"}))
                        .unwrap();
                let client = LocalBackend::new(config, http).unwrap();
                let question = DecisionQuestion::yes_no("Continue?").unwrap();
                drop(client.score(body, &question).await);
            },
        )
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
