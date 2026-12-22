//! Decision modes, thresholds per decision point, and the rule that decides
//! whether an answer is used or the LLM is asked instead.
//!
//! Owned by #57: Decision model types and backend trait.
//!
//! A decision point is a place in the engine where a decision model may be
//! consulted. Points are named by string keys ([`DecisionPointKey`]) so that
//! configuration can add them without a code change. Each point has a
//! [`DecisionPolicy`]: a [`DecisionMode`] and a [`Threshold`].
//! [`DecisionPolicy::resolve`] applies the policy to a backend's result and
//! returns a [`Resolution`]: use the answer, or escalate to the LLM.
//! A backend failure always escalates.

use std::borrow::{Borrow, Cow};
use std::fmt;
use std::str::FromStr;

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error as _, Unexpected},
};

use crate::answer::{AnswerError, DecisionAnswer};
use crate::backend::{DecisionBackend, DecisionError, DecisionUsage};
use crate::question::{DecisionQuestion, DecisionState};

/// How a decision point shares control between a decision model and the
/// LLM, after the `JevAgentHarness` paper (arXiv 2610.21412).
///
/// [`DecisionPolicy::resolve`] treats the modes alike except
/// [`Replace`](Self::Replace): an answer is used when its confidence reaches
/// the point's threshold, and the LLM decides otherwise. What using an answer
/// means differs by mode, as each variant says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionMode {
    /// The decision model makes the choice and the LLM is not asked. The
    /// threshold is ignored: any well-formed answer is used. The LLM is asked
    /// only when the backend fails.
    Replace,
    /// The decision model makes the choice when it is confident enough, and
    /// the LLM makes it otherwise.
    Cascade,
    /// The LLM makes the choice. A confident answer is passed to it as
    /// advice, such as a shortlist; otherwise it decides unaided.
    Assist,
    /// The LLM proposes an action and the decision model approves it or sends
    /// it back. A confident answer is the verdict; otherwise the LLM's own
    /// judgment stands. This is an ordinary routing mode. It never grants
    /// tool permission or supplies an approval fallback.
    Guard,
    /// The decision model decides whether an optional step runs. A confident
    /// answer is the decision; otherwise the LLM is asked.
    Trigger,
}

impl DecisionMode {
    /// Every mode, in declaration order.
    pub const ALL: [Self; 5] = [
        Self::Replace,
        Self::Cascade,
        Self::Assist,
        Self::Guard,
        Self::Trigger,
    ];

    /// The mode's name as configuration spells it, such as `cascade`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Replace => "replace",
            Self::Cascade => "cascade",
            Self::Assist => "assist",
            Self::Guard => "guard",
            Self::Trigger => "trigger",
        }
    }

    /// Whether this mode compares an answer's confidence to the threshold.
    /// Every mode does except [`Replace`](Self::Replace).
    #[must_use]
    pub fn uses_threshold(self) -> bool {
        !matches!(self, Self::Replace)
    }
}

impl fmt::Display for DecisionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DecisionMode {
    type Err = UnknownMode;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str() == s)
            .ok_or_else(|| UnknownMode { name: s.to_owned() })
    }
}

/// A mode name that is not one of [`DecisionMode::ALL`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("unknown decision mode {name:?}; expected replace, cascade, assist, guard or trigger")]
pub struct UnknownMode {
    /// The name given.
    pub name: String,
}

/// The string key that names a decision point, such as `tool_selection` or
/// `stop_check`.
///
/// A key is not empty and has no whitespace. Otherwise it is free text, so
/// configuration can name new points without a code change. Code names a
/// point it knows when it is compiled with [`Self::from_static`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(into = "String")]
pub struct DecisionPointKey(Cow<'static, str>);

/// Why a string is not a [`DecisionPointKey`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("decision point key {key:?} must be non-empty and contain no whitespace")]
pub struct InvalidPointKey {
    /// The key given.
    pub key: String,
}

impl DecisionPointKey {
    /// Creates a key.
    ///
    /// # Errors
    ///
    /// Returns an error if `key` is empty or contains whitespace.
    pub fn new(key: impl Into<String>) -> Result<Self, InvalidPointKey> {
        let key = key.into();
        if key.is_empty() || key.chars().any(char::is_whitespace) {
            return Err(InvalidPointKey { key });
        }
        Ok(Self(Cow::Owned(key)))
    }

    /// Names a point known when the code is compiled, such as a point the
    /// engine reserves. It cannot fail at run time: in a `const` item an
    /// invalid key is a compile error.
    ///
    /// The key must be printable ASCII with no space, which is stricter than
    /// [`Self::new`] so that the check can run at compile time. Every key it
    /// accepts, `new` accepts too.
    ///
    /// ```
    /// use verona_decision::mode::DecisionPointKey;
    ///
    /// const STOP_CHECK: DecisionPointKey = DecisionPointKey::from_static("stop_check");
    /// assert_eq!(STOP_CHECK, DecisionPointKey::new("stop_check").unwrap());
    /// ```
    ///
    /// # Panics
    ///
    /// If `key` is empty or has a byte that is not printable ASCII. In a
    /// `const` item the panic is a compile error.
    #[must_use]
    pub const fn from_static(key: &'static str) -> Self {
        let bytes = key.as_bytes();
        assert!(!bytes.is_empty(), "a decision point key is not empty");
        let mut i = 0;
        while i < bytes.len() {
            assert!(
                bytes[i].is_ascii_graphic(),
                "a static decision point key is printable ASCII with no space"
            );
            i += 1;
        }
        Self(Cow::Borrowed(key))
    }

    /// The key as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DecisionPointKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Borrow<str> for DecisionPointKey {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for DecisionPointKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for DecisionPointKey {
    type Err = InvalidPointKey;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for DecisionPointKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(String::deserialize(deserializer)?).map_err(|InvalidPointKey { key }| {
            D::Error::invalid_value(Unexpected::Str(&key), &"a nonempty key without whitespace")
        })
    }
}

impl From<DecisionPointKey> for String {
    fn from(key: DecisionPointKey) -> Self {
        key.0.into_owned()
    }
}

/// A cutoff from zero to one inclusive that a probability or a confidence
/// has to reach. A value equal to the threshold reaches it.
///
/// A decision point uses an answer whose confidence reaches its threshold.
/// Offline approval evaluation applies one to the top option's probability
/// and another to the answer's confidence (`eval::policy::Cutoffs`).
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize)]
#[serde(into = "f64")]
pub struct Threshold(f64);

/// A threshold outside zero to one.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("threshold {value} is not between 0 and 1")]
pub struct InvalidThreshold {
    /// The value given.
    pub value: f64,
}

/// Text that is not a [`Threshold`]: not a number, or a number outside zero
/// to one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("threshold {text:?} is not a number between 0 and 1")]
pub struct ParseThresholdError {
    /// The text given.
    pub text: String,
}

impl Threshold {
    /// Creates a threshold.
    ///
    /// # Errors
    ///
    /// Returns an error if `value` is not between zero and one inclusive.
    pub const fn new(value: f64) -> Result<Self, InvalidThreshold> {
        // Written without a range so that it can run in a `const`. NaN fails
        // both comparisons.
        if value >= 0.0 && value <= 1.0 {
            Ok(Self(value))
        } else {
            Err(InvalidThreshold { value })
        }
    }

    /// The threshold as a number.
    #[must_use]
    pub const fn value(self) -> f64 {
        self.0
    }

    /// Whether `value`, a probability or a confidence, reaches this
    /// threshold.
    #[must_use]
    pub fn admits(self, value: f64) -> bool {
        value >= self.0
    }
}

impl FromStr for Threshold {
    type Err = ParseThresholdError;

    /// Parses a decimal number from zero to one, such as `0.9`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse::<f64>()
            .ok()
            .and_then(|value| Self::new(value).ok())
            .ok_or_else(|| ParseThresholdError { text: s.to_owned() })
    }
}

impl<'de> Deserialize<'de> for Threshold {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(f64::deserialize(deserializer)?).map_err(|InvalidThreshold { value }| {
            D::Error::invalid_value(Unexpected::Float(value), &"a number from 0 to 1")
        })
    }
}

impl From<Threshold> for f64 {
    fn from(threshold: Threshold) -> Self {
        threshold.0
    }
}

/// How one decision point uses a decision model: its mode and threshold.
///
/// Configuration maps each [`DecisionPointKey`] to a policy. The threshold
/// is meant to be fitted per point from recorded sessions.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionPolicy {
    /// How the point shares control with the LLM.
    pub mode: DecisionMode,
    /// The confidence an answer needs to be used. Ignored in
    /// [`DecisionMode::Replace`].
    pub threshold: Threshold,
}

impl DecisionPolicy {
    /// Creates a policy.
    #[must_use]
    pub fn new(mode: DecisionMode, threshold: Threshold) -> Self {
        Self { mode, threshold }
    }

    /// Decides whether to use the backend's answer to `question` or escalate
    /// to the LLM.
    ///
    /// The answer is used when it fits the question and either the mode is
    /// [`Replace`](DecisionMode::Replace) or its confidence reaches the
    /// threshold. A backend error, or an answer that does not fit the
    /// question, always escalates.
    #[must_use]
    pub fn resolve(
        &self,
        question: &DecisionQuestion,
        result: Result<DecisionAnswer, DecisionError>,
    ) -> Resolution {
        let answer = match result {
            Ok(answer) => answer,
            Err(error) => return Resolution::escalate(Escalation::BackendFailed { error }),
        };
        if let Err(problem) = answer.check_fits(question) {
            return Resolution::escalate(Escalation::AnswerMismatch {
                problem: MismatchProblem::Answer(problem),
            });
        }
        if !self.mode.uses_threshold() || self.threshold.admits(answer.confidence()) {
            Resolution::Use { answer }
        } else {
            Resolution::escalate(Escalation::BelowThreshold {
                answer,
                threshold: self.threshold,
            })
        }
    }
}

/// The outcome of applying a [`DecisionPolicy`] to a backend's result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Resolution {
    /// Use the answer, as the point's [`DecisionMode`] describes.
    Use {
        /// The answer to use.
        answer: DecisionAnswer,
    },
    /// Do not use the decision model here: the LLM decides.
    Escalate {
        /// Why.
        escalation: Escalation,
    },
}

impl Resolution {
    fn escalate(escalation: Escalation) -> Self {
        Self::Escalate { escalation }
    }

    /// Whether the answer is used.
    #[must_use]
    pub fn is_use(&self) -> bool {
        matches!(self, Self::Use { .. })
    }

    /// The answer to use, if the point uses one.
    #[must_use]
    pub fn used_answer(&self) -> Option<&DecisionAnswer> {
        match self {
            Self::Use { answer } => Some(answer),
            Self::Escalate { .. } => None,
        }
    }

    /// Why the point escalated, if it did.
    #[must_use]
    pub fn escalation(&self) -> Option<&Escalation> {
        match self {
            Self::Use { .. } => None,
            Self::Escalate { escalation } => Some(escalation),
        }
    }
}

/// Why a decision point escalated to the LLM.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Escalation {
    /// The answer's confidence fell short of the threshold. The answer is
    /// kept so it can be recorded and compared with what the LLM chose.
    BelowThreshold {
        /// The answer that was not confident enough.
        answer: DecisionAnswer,
        /// The threshold it missed.
        threshold: Threshold,
    },
    /// The backend failed.
    BackendFailed {
        /// The backend's error.
        error: DecisionError,
    },
    /// The backend answered, but not in a form that fits the question.
    AnswerMismatch {
        /// What was wrong.
        problem: MismatchProblem,
    },
}

/// How a backend's answers failed to fit the questions asked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MismatchProblem {
    /// The backend returned a different number of answers than questions.
    AnswerCount {
        /// How many answers were expected.
        expected: usize,
        /// How many came back.
        got: usize,
    },
    /// An answer did not list the question's options in order.
    Answer(AnswerError),
}

/// The result of [`consult`]: the resolution, plus what the call cost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Consultation {
    /// Whether to use the answer or escalate.
    pub resolution: Resolution,
    /// The cost and latency the backend reported, absent when it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<DecisionUsage>,
}

/// Asks `backend` one question about `state` and applies `policy` to the
/// result.
///
/// This never fails: a backend error, or a response without exactly one
/// fitting answer, becomes [`Resolution::Escalate`], so the caller falls back
/// to the LLM and carries on.
pub async fn consult(
    backend: &dyn DecisionBackend,
    policy: &DecisionPolicy,
    state: &DecisionState,
    question: &DecisionQuestion,
) -> Consultation {
    match backend.answer(state, std::slice::from_ref(question)).await {
        Ok(response) => {
            let got = response.answers.len();
            let resolution = match <[DecisionAnswer; 1]>::try_from(response.answers) {
                Ok([answer]) => policy.resolve(question, Ok(answer)),
                Err(_) => Resolution::escalate(Escalation::AnswerMismatch {
                    problem: MismatchProblem::AnswerCount { expected: 1, got },
                }),
            };
            Consultation {
                resolution,
                usage: Some(response.usage),
            }
        }
        Err(error) => Consultation {
            resolution: policy.resolve(question, Err(error)),
            usage: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use verona_types::Usd;

    use super::*;
    use crate::backend::test_support::block_on;
    use crate::backend::{DecisionResponse, ScriptedBackend};
    use crate::question::DecisionOption;

    fn threshold(value: f64) -> Threshold {
        Threshold::new(value).unwrap()
    }

    fn policy(mode: DecisionMode, value: f64) -> DecisionPolicy {
        DecisionPolicy::new(mode, threshold(value))
    }

    fn done() -> DecisionQuestion {
        DecisionQuestion::yes_no("Is the task complete?").unwrap()
    }

    fn state() -> DecisionState {
        DecisionState::builder()
            .section("Task", "Fix the failing test.")
            .build()
    }

    /// The thresholded modes, which share accept and escalate behavior.
    const THRESHOLDED: [DecisionMode; 4] = [
        DecisionMode::Cascade,
        DecisionMode::Assist,
        DecisionMode::Guard,
        DecisionMode::Trigger,
    ];

    #[test]
    fn thresholded_modes_use_confident_answers() {
        for mode in THRESHOLDED {
            let answer = DecisionAnswer::yes_no(0.9).unwrap();
            let resolution = policy(mode, 0.8).resolve(&done(), Ok(answer.clone()));
            assert_eq!(resolution, Resolution::Use { answer }, "{mode}");
        }
    }

    #[test]
    fn thresholded_modes_use_answers_at_the_threshold() {
        for mode in THRESHOLDED {
            let answer = DecisionAnswer::yes_no(0.8).unwrap();
            let resolution = policy(mode, 0.8).resolve(&done(), Ok(answer));
            assert!(resolution.is_use(), "{mode}");
        }
    }

    #[test]
    fn thresholded_modes_escalate_unconfident_answers() {
        for mode in THRESHOLDED {
            // A "no" at 0.6 is the top option, below the 0.8 threshold.
            let answer = DecisionAnswer::yes_no(0.4).unwrap();
            let resolution = policy(mode, 0.8).resolve(&done(), Ok(answer.clone()));
            assert_eq!(
                resolution.escalation(),
                Some(&Escalation::BelowThreshold {
                    answer,
                    threshold: threshold(0.8),
                }),
                "{mode}"
            );
            assert_eq!(resolution.used_answer(), None);
        }
    }

    #[test]
    fn thresholded_modes_use_reported_confidence() {
        for mode in THRESHOLDED {
            let answer = DecisionAnswer::yes_no(0.95)
                .unwrap()
                .with_confidence(0.5)
                .unwrap();
            let resolution = policy(mode, 0.8).resolve(&done(), Ok(answer));
            assert!(!resolution.is_use(), "{mode}");
        }
    }

    #[test]
    fn replace_uses_any_fitting_answer() {
        let answer = DecisionAnswer::yes_no(0.55).unwrap();
        let resolution = policy(DecisionMode::Replace, 0.99).resolve(&done(), Ok(answer.clone()));
        assert_eq!(resolution.used_answer(), Some(&answer));
    }

    #[test]
    fn replace_escalates_on_failure() {
        let error = DecisionError::Unavailable {
            message: "down".into(),
        };
        let resolution = policy(DecisionMode::Replace, 0.0).resolve(&done(), Err(error.clone()));
        assert_eq!(
            resolution.escalation(),
            Some(&Escalation::BackendFailed { error })
        );
    }

    #[test]
    fn every_mode_escalates_on_backend_failure() {
        for mode in DecisionMode::ALL {
            let error = DecisionError::Timeout {
                after: Duration::from_secs(1),
            };
            // A zero threshold would accept any answer at all.
            let resolution = policy(mode, 0.0).resolve(&done(), Err(error));
            assert!(
                matches!(
                    resolution.escalation(),
                    Some(Escalation::BackendFailed { .. })
                ),
                "{mode}"
            );
        }
    }

    #[test]
    fn every_mode_escalates_on_an_answer_that_does_not_fit() {
        let question = DecisionQuestion::choice(
            "Which tool next?",
            [
                DecisionOption::new("read", "Read a file."),
                DecisionOption::new("edit", "Edit a file."),
            ],
        )
        .unwrap();
        for mode in DecisionMode::ALL {
            let answer = DecisionAnswer::yes_no(1.0).unwrap();
            let resolution = policy(mode, 0.0).resolve(&question, Ok(answer));
            assert!(
                matches!(
                    resolution.escalation(),
                    Some(Escalation::AnswerMismatch {
                        problem: MismatchProblem::Answer(AnswerError::OptionMismatch { .. })
                    })
                ),
                "{mode}"
            );
        }
    }

    #[test]
    fn consult_uses_a_confident_answer_and_reports_usage() {
        let usage = DecisionUsage {
            cost_usd: Usd::new(0.0001),
            latency: Duration::from_millis(30),
        };
        let answer = DecisionAnswer::yes_no(0.97).unwrap();
        let backend = ScriptedBackend::new("scripted").then_respond(DecisionResponse {
            answers: vec![answer.clone()],
            usage,
        });
        let consultation = block_on(consult(
            &backend,
            &policy(DecisionMode::Guard, 0.9),
            &state(),
            &done(),
        ));
        assert_eq!(consultation.resolution, Resolution::Use { answer });
        assert_eq!(consultation.usage, Some(usage));
        assert_eq!(backend.calls()[0].questions, [done()]);
    }

    #[test]
    fn consult_escalates_below_threshold() {
        let backend = ScriptedBackend::new("scripted")
            .then_answer(vec![DecisionAnswer::yes_no(0.7).unwrap()]);
        let consultation = block_on(consult(
            &backend,
            &policy(DecisionMode::Cascade, 0.9),
            &state(),
            &done(),
        ));
        assert!(matches!(
            consultation.resolution.escalation(),
            Some(Escalation::BelowThreshold { .. })
        ));
        assert!(consultation.usage.is_some());
    }

    #[test]
    fn consult_escalates_when_the_backend_fails() {
        let backend = ScriptedBackend::new("scripted").then_fail(DecisionError::Timeout {
            after: Duration::from_secs(5),
        });
        let consultation = block_on(consult(
            &backend,
            &policy(DecisionMode::Replace, 0.0),
            &state(),
            &done(),
        ));
        assert!(matches!(
            consultation.resolution.escalation(),
            Some(Escalation::BackendFailed {
                error: DecisionError::Timeout { .. }
            })
        ));
        assert_eq!(consultation.usage, None);
    }

    #[test]
    fn consult_escalates_when_the_script_runs_dry() {
        let backend = ScriptedBackend::new("empty");
        let consultation = block_on(consult(
            &backend,
            &policy(DecisionMode::Replace, 0.0),
            &state(),
            &done(),
        ));
        assert!(!consultation.resolution.is_use());
    }

    #[test]
    fn consult_escalates_on_the_wrong_number_of_answers() {
        let answer = DecisionAnswer::yes_no(0.99).unwrap();
        for answers in [Vec::new(), vec![answer.clone(), answer]] {
            let got = answers.len();
            let backend = ScriptedBackend::new("scripted").then_answer(answers);
            let consultation = block_on(consult(
                &backend,
                &policy(DecisionMode::Replace, 0.0),
                &state(),
                &done(),
            ));
            assert_eq!(
                consultation.resolution.escalation(),
                Some(&Escalation::AnswerMismatch {
                    problem: MismatchProblem::AnswerCount { expected: 1, got }
                })
            );
        }
    }

    #[test]
    fn thresholds_must_be_probabilities() {
        assert!(Threshold::new(0.0).is_ok());
        assert!(Threshold::new(1.0).is_ok());
        assert!(Threshold::new(1.01).is_err());
        assert!(Threshold::new(-0.1).is_err());
        assert!(Threshold::new(f64::NAN).is_err());
        assert!(serde_json::from_str::<Threshold>("1.5").is_err());
    }

    #[test]
    fn point_keys_are_validated_strings() {
        let key = DecisionPointKey::new("stop_check").unwrap();
        assert_eq!(key.as_str(), "stop_check");
        assert_eq!(key.to_string(), "stop_check");
        assert!(DecisionPointKey::new("").is_err());
        assert!(DecisionPointKey::new("stop check").is_err());
        assert_eq!(serde_json::to_value(&key).unwrap(), "stop_check");
        assert!(serde_json::from_str::<DecisionPointKey>("\"\"").is_err());
    }

    #[test]
    fn static_keys_equal_the_same_checked_keys() {
        const ROUTING: DecisionPointKey = DecisionPointKey::from_static("routing");
        for text in [
            "routing",
            "stop_check",
            "approval_assessment",
            "tool.select-v2",
        ] {
            let key = DecisionPointKey::from_static(text);
            assert_eq!(key, DecisionPointKey::new(text).unwrap());
            assert_eq!(key.as_str(), text);
            assert_eq!(serde_json::to_value(&key).unwrap(), text);
        }
        let points = BTreeMap::from([(DecisionPointKey::new("routing").unwrap(), 1)]);
        assert_eq!(points.get(&ROUTING), Some(&1));
        assert_eq!(points.get("routing"), Some(&1));
        assert_eq!(String::from(ROUTING), "routing");
    }

    #[test]
    fn static_keys_are_printable_ascii() {
        for text in ["", "stop check", "tab\tkey", "r\u{e9}sum\u{e9}"] {
            assert!(
                std::panic::catch_unwind(|| DecisionPointKey::from_static(text)).is_err(),
                "{text:?}"
            );
        }
    }

    #[test]
    fn thresholds_parse_from_decimal_text() {
        assert_eq!("0.9".parse::<Threshold>().unwrap().value(), 0.9);
        assert_eq!("1".parse::<Threshold>().unwrap().value(), 1.0);
        assert_eq!("0".parse::<Threshold>().unwrap().value(), 0.0);
        for text in ["", "high", "1.01", "-0.1", "NaN", "inf"] {
            assert_eq!(
                text.parse::<Threshold>(),
                Err(ParseThresholdError {
                    text: text.to_owned()
                }),
                "{text:?}"
            );
        }
    }

    #[test]
    fn modes_parse_and_print_their_config_names() {
        for mode in DecisionMode::ALL {
            assert_eq!(mode.as_str().parse::<DecisionMode>(), Ok(mode));
            assert_eq!(
                serde_json::to_value(mode).unwrap(),
                serde_json::Value::from(mode.as_str())
            );
        }
        assert!("shadow".parse::<DecisionMode>().is_err());
    }

    #[test]
    fn policies_deserialize_from_config_keyed_by_point() {
        let json = serde_json::json!({
            "routing": {"mode": "cascade", "threshold": 0.85},
            "stop_check": {"mode": "guard", "threshold": 0.9},
        });
        let points: BTreeMap<DecisionPointKey, DecisionPolicy> =
            serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            points.get("stop_check"),
            Some(&policy(DecisionMode::Guard, 0.9))
        );
        assert_eq!(serde_json::to_value(&points).unwrap(), json);
    }

    #[test]
    fn resolutions_round_trip_through_json() {
        let answer = DecisionAnswer::yes_no(0.4).unwrap();
        let resolutions = [
            Resolution::Use {
                answer: answer.clone(),
            },
            Resolution::escalate(Escalation::BelowThreshold {
                answer,
                threshold: threshold(0.8),
            }),
            Resolution::escalate(Escalation::BackendFailed {
                error: DecisionError::InvalidResponse {
                    message: "not JSON".into(),
                },
            }),
            Resolution::escalate(Escalation::AnswerMismatch {
                problem: MismatchProblem::AnswerCount {
                    expected: 1,
                    got: 0,
                },
            }),
        ];
        for resolution in resolutions {
            let json = serde_json::to_value(&resolution).unwrap();
            assert_eq!(
                serde_json::from_value::<Resolution>(json).unwrap(),
                resolution
            );
        }
        let json = serde_json::to_value(Resolution::escalate(Escalation::BelowThreshold {
            answer: DecisionAnswer::yes_no(0.5).unwrap(),
            threshold: threshold(0.75),
        }))
        .unwrap();
        assert_eq!(json["outcome"], "escalate");
        assert_eq!(json["escalation"]["reason"], "below_threshold");
        assert_eq!(json["escalation"]["threshold"], 0.75);
    }

    #[test]
    fn consultations_round_trip_through_json() {
        let consultation = Consultation {
            resolution: Resolution::Use {
                answer: DecisionAnswer::yes_no(0.9).unwrap(),
            },
            usage: Some(DecisionUsage {
                cost_usd: None,
                latency: Duration::from_millis(12),
            }),
        };
        let json = serde_json::to_value(&consultation).unwrap();
        assert_eq!(
            serde_json::from_value::<Consultation>(json).unwrap(),
            consultation
        );
    }
}
