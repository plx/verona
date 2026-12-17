//! The decision backend trait, its response and error types, and a scripted
//! in-memory backend for tests.
//!
//! Owned by #57: Decision model types and backend trait.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use verona_types::Usd;

use crate::answer::DecisionAnswer;
use crate::question::{DecisionQuestion, DecisionState};

/// A source of answers to decision questions.
///
/// A backend answers one or more questions about the same state in one
/// call. It returns one answer per question, in the questions' order, each
/// listing the question's options in order. Callers treat every error, and
/// any response that breaks this contract, as a reason to escalate to the
/// LLM; see [`consult`](crate::mode::consult).
#[async_trait]
pub trait DecisionBackend: Send + Sync + fmt::Debug {
    /// A stable name for this backend and its model, recorded with each
    /// consultation, such as `jev` or `rules`.
    fn name(&self) -> &str;

    /// Answers `questions` about `state`.
    ///
    /// # Errors
    ///
    /// Returns a [`DecisionError`] if the backend cannot answer. The caller
    /// escalates to the LLM and carries on.
    async fn answer(
        &self,
        state: &DecisionState,
        questions: &[DecisionQuestion],
    ) -> Result<DecisionResponse, DecisionError>;
}

/// What a backend returns for one call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionResponse {
    /// One answer per question, in the questions' order.
    pub answers: Vec<DecisionAnswer>,
    /// What the call cost and how long it took.
    pub usage: DecisionUsage,
}

impl DecisionResponse {
    /// A response with the given answers and no cost or latency, as a
    /// scripted or rules backend returns.
    #[must_use]
    pub fn free(answers: Vec<DecisionAnswer>) -> Self {
        Self {
            answers,
            usage: DecisionUsage::default(),
        }
    }
}

/// The cost and latency of one backend call. For a batch, these cover every
/// question in it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct DecisionUsage {
    /// The cost in US dollars, if the backend knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<Usd>,
    /// How long the call took.
    pub latency: Duration,
}

/// Why a backend could not answer. Every variant escalates to the LLM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecisionError {
    /// The backend could not be reached or refused the call.
    #[error("decision backend unavailable: {message}")]
    Unavailable {
        /// What went wrong.
        message: String,
    },
    /// The backend did not answer in time.
    #[error("decision backend timed out after {after:?}")]
    Timeout {
        /// How long the caller waited.
        after: Duration,
    },
    /// The backend answered with something that could not be used.
    #[error("decision backend returned an invalid response: {message}")]
    InvalidResponse {
        /// What was wrong with it.
        message: String,
    },
    /// The backend cannot answer this kind of question or state.
    #[error("decision backend cannot answer: {message}")]
    Unsupported {
        /// Why not.
        message: String,
    },
}

/// One step of a [`ScriptedBackend`]'s script.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum ScriptStep {
    /// Return this response.
    Respond {
        /// The response to return.
        response: DecisionResponse,
    },
    /// Fail with this error.
    Fail {
        /// The error to return.
        error: DecisionError,
    },
}

/// A call a [`ScriptedBackend`] received.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptedCall {
    /// The state it was asked about.
    pub state: DecisionState,
    /// The questions it was asked.
    pub questions: Vec<DecisionQuestion>,
}

/// An in-memory backend that replays a script, for tests.
///
/// Each call takes the next [`ScriptStep`] and records what it was asked.
/// Once the script runs out, calls fail with
/// [`DecisionError::Unavailable`], which escalates like any other failure.
/// The backend does not check that scripted answers fit the questions, so a
/// test can script a malformed response on purpose.
#[derive(Debug)]
pub struct ScriptedBackend {
    name: String,
    steps: Mutex<VecDeque<ScriptStep>>,
    calls: Mutex<Vec<ScriptedCall>>,
}

impl ScriptedBackend {
    /// Creates a backend with an empty script.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self::with_steps(name, [])
    }

    /// Creates a backend that replays `steps` in order.
    #[must_use]
    pub fn with_steps(
        name: impl Into<String>,
        steps: impl IntoIterator<Item = ScriptStep>,
    ) -> Self {
        Self {
            name: name.into(),
            steps: Mutex::new(steps.into_iter().collect()),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Appends a step that returns `answers` at no cost.
    #[must_use]
    pub fn then_answer(self, answers: Vec<DecisionAnswer>) -> Self {
        self.then_respond(DecisionResponse::free(answers))
    }

    /// Appends a step that returns `response`.
    #[must_use]
    pub fn then_respond(self, response: DecisionResponse) -> Self {
        self.push(ScriptStep::Respond { response });
        self
    }

    /// Appends a step that fails with `error`. Available to this crate's
    /// tests and with the `test-support` feature.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn then_fail(self, error: DecisionError) -> Self {
        self.push(ScriptStep::Fail { error });
        self
    }

    /// Appends a step to the script, even while the backend is in use.
    pub fn push(&self, step: ScriptStep) {
        lock(&self.steps).push_back(step);
    }

    /// The steps not yet replayed.
    #[must_use]
    pub fn remaining(&self) -> usize {
        lock(&self.steps).len()
    }

    /// The calls received so far, oldest first.
    #[must_use]
    pub fn calls(&self) -> Vec<ScriptedCall> {
        lock(&self.calls).clone()
    }
}

#[async_trait]
impl DecisionBackend for ScriptedBackend {
    fn name(&self) -> &str {
        &self.name
    }

    async fn answer(
        &self,
        state: &DecisionState,
        questions: &[DecisionQuestion],
    ) -> Result<DecisionResponse, DecisionError> {
        lock(&self.calls).push(ScriptedCall {
            state: state.clone(),
            questions: questions.to_vec(),
        });
        match lock(&self.steps).pop_front() {
            Some(ScriptStep::Respond { response }) => Ok(response),
            Some(ScriptStep::Fail { error }) => Err(error),
            None => Err(DecisionError::Unavailable {
                message: format!("scripted backend {:?} has no steps left", self.name),
            }),
        }
    }
}

/// Locks a mutex, recovering the data if another thread panicked while
/// holding it. The script and call log stay usable after a failed test.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Test helpers shared by this crate's unit tests.
#[cfg(test)]
pub(crate) mod test_support {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    /// Drives a future to completion on the current thread. The scripted
    /// backend never waits, so this needs no async runtime.
    pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                return output;
            }
            std::thread::yield_now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::block_on;
    use super::*;

    fn state() -> DecisionState {
        DecisionState::builder().section("Task", "Fix it.").build()
    }

    #[test]
    fn scripted_backend_replays_steps_then_runs_dry() {
        let question = DecisionQuestion::yes_no("Done?").unwrap();
        let answer = DecisionAnswer::yes_no(0.9).unwrap();
        let backend = ScriptedBackend::new("scripted")
            .then_answer(vec![answer.clone()])
            .then_fail(DecisionError::Timeout {
                after: Duration::from_secs(2),
            });
        assert_eq!(backend.name(), "scripted");
        assert_eq!(backend.remaining(), 2);

        let questions = [question.clone()];
        let first = block_on(backend.answer(&state(), &questions)).unwrap();
        assert_eq!(first.answers, [answer]);
        assert_eq!(first.usage, DecisionUsage::default());

        let second = block_on(backend.answer(&state(), &questions));
        assert!(matches!(second, Err(DecisionError::Timeout { .. })));

        let third = block_on(backend.answer(&state(), &questions));
        assert!(matches!(third, Err(DecisionError::Unavailable { .. })));

        let calls = backend.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].questions, [question]);
        assert_eq!(calls[0].state, state());
    }

    #[test]
    fn scripted_backend_works_behind_dyn() {
        let backend: Box<dyn DecisionBackend> =
            Box::new(ScriptedBackend::new("dyn").then_answer(Vec::new()));
        let response = block_on(backend.answer(&state(), &[])).unwrap();
        assert_eq!(response, DecisionResponse::free(Vec::new()));
    }

    #[test]
    fn script_steps_and_responses_round_trip_through_json() {
        let steps = vec![
            ScriptStep::Respond {
                response: DecisionResponse {
                    answers: vec![DecisionAnswer::yes_no(0.5).unwrap()],
                    usage: DecisionUsage {
                        cost_usd: Usd::new(0.0002),
                        latency: Duration::from_millis(40),
                    },
                },
            },
            ScriptStep::Fail {
                error: DecisionError::Unsupported {
                    message: "no yes/no".into(),
                },
            },
        ];
        let json = serde_json::to_value(&steps).unwrap();
        assert_eq!(json[0]["step"], "respond");
        assert_eq!(json[1]["error"]["kind"], "unsupported");
        assert_eq!(
            serde_json::from_value::<Vec<ScriptStep>>(json).unwrap(),
            steps
        );

        let free = serde_json::to_value(DecisionResponse::free(Vec::new())).unwrap();
        assert!(free["usage"].get("cost_usd").is_none());
    }

    #[test]
    fn usage_records_keep_their_bytes_and_refuse_a_negative_cost() {
        let usage = DecisionUsage {
            cost_usd: Usd::new(7.56e-6),
            latency: Duration::from_millis(40),
        };
        let text = r#"{"cost_usd":7.56e-6,"latency":{"secs":0,"nanos":40000000}}"#;
        assert_eq!(serde_json::to_string(&usage).unwrap(), text);
        assert_eq!(serde_json::from_str::<DecisionUsage>(text).unwrap(), usage);
        let negative = r#"{"cost_usd":-0.01,"latency":{"secs":0,"nanos":0}}"#;
        let error = serde_json::from_str::<DecisionUsage>(negative).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("non-negative number of US dollars, not -0.01"),
            "{error}"
        );
    }

    #[test]
    fn errors_have_readable_messages() {
        let error = DecisionError::Timeout {
            after: Duration::from_millis(1500),
        };
        assert_eq!(error.to_string(), "decision backend timed out after 1.5s");
    }
}
