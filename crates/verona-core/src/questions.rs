//! Present ask-user operations to the active session's clients and record answers (#229).
mod external;
pub(crate) use external::External;

use crate::{inputs::Incoming, interrupt::Steering};
use async_trait::async_trait;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::{oneshot, watch};
use verona_config::schema::ASK_USER;
use verona_content::item::{Item, Role};
use verona_model::{id::OperationId, refs::ActorRef};
use verona_protocol::{
    command::ClientCommandId,
    event::{ErrorInfo, ErrorKind},
    wire::PendingQuestion,
};
use verona_telemetry::init::{Redact, SecretList};
use verona_tools::result::ToolError;
use verona_tools_session::ask_user::{Answer, AnswerCheck, AnswerSource, Question, QuestionHost};
use verona_types::{Millis, error::ErrorChain};

/// One-based fallback choice. Check it while the config reader can
/// still locate the field, and again when reading a recorded layer.
#[derive(Deserialize)]
#[serde(try_from = "u8")]
struct DefaultOption(u8);

impl TryFrom<u8> for DefaultOption {
    type Error = &'static str;

    fn try_from(number: u8) -> Result<Self, Self::Error> {
        match number {
            1..=4 => Ok(Self(number)),
            _ => Err("ask_user.default_option must be 1 through 4"),
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    default_option: DefaultOption,
    timeout_ms: Millis<1, 86_400_000>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_option: DefaultOption(1),
            timeout_ms: const { Millis::new(30_000).expect("30 seconds is in range") },
        }
    }
}

impl Settings {
    pub(crate) fn read(value: Option<toml::Value>) -> Result<Self, ToolError> {
        value
            .map(toml::Value::try_into)
            .transpose()
            .map(Option::unwrap_or_default)
            .map_err(failed)
    }
}

fn failed(error: impl std::error::Error) -> ToolError {
    ToolError::failed(ErrorChain::new(&error).to_string())
}
fn invalid(error: impl std::fmt::Display) -> ErrorInfo {
    ErrorInfo::new(ErrorKind::InvalidCommand, error.to_string())
}

struct Submission {
    answer: Answer,
    command: ClientCommandId,
    committed: oneshot::Sender<Result<(), ErrorInfo>>,
}

struct Entry {
    question: Question,
    check: Option<AnswerCheck>,
    reply: oneshot::Sender<Submission>,
}
type Pending = BTreeMap<OperationId, Entry>;

#[derive(Default)]
pub(crate) struct Broker {
    pending: Mutex<Pending>,
    updates: watch::Sender<Vec<PendingQuestion>>,
    awaiting: Mutex<BTreeMap<OperationId, external::Waiting>>,
}

impl std::fmt::Debug for Broker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuestionBroker").finish_non_exhaustive()
    }
}

struct Registration<'a> {
    broker: &'a Broker,
    operation: OperationId,
}
impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut pending = self.broker.lock();
        if pending.remove(&self.operation).is_some() {
            self.broker.publish(&pending);
        }
    }
}

impl Broker {
    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn publish(&self, pending: &Pending) {
        self.updates.send_replace(
            pending
                .iter()
                .map(|(&operation, entry)| PendingQuestion {
                    operation,
                    question: entry.question.question.clone(),
                    options: entry.question.options.clone(),
                    allow_free_text: entry.question.allow_free_text,
                })
                .collect(),
        );
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Vec<PendingQuestion>> {
        self.updates.subscribe()
    }

    fn register(
        &self,
        operation: OperationId,
        question: Question,
        check: Option<AnswerCheck>,
    ) -> (Registration<'_>, oneshot::Receiver<Submission>) {
        let (reply, rx) = oneshot::channel();
        let mut pending = self.lock();
        pending.insert(
            operation,
            Entry {
                question,
                check,
                reply,
            },
        );
        self.publish(&pending);
        (
            Registration {
                broker: self,
                operation,
            },
            rx,
        )
    }

    pub(crate) async fn answer(
        &self,
        operation: OperationId,
        answer: Answer,
        command: ClientCommandId,
    ) -> Result<(), ErrorInfo> {
        let (committed, receipt) = oneshot::channel();
        {
            let mut pending = self.lock();
            let entry = pending
                .get(&operation)
                .ok_or_else(|| invalid("question is no longer pending"))?;
            entry.question.resolve(&answer).map_err(invalid)?;
            if let Some(check) = &entry.check {
                check(&answer).map_err(invalid)?;
            }
            #[expect(
                clippy::expect_used,
                reason = "the lock has been held since the lookup above found this question"
            )]
            let entry = pending
                .remove(&operation)
                .expect("validated pending question");
            self.publish(&pending);
            #[expect(
                clippy::map_err_ignore,
                reason = "a send fails only when the question is gone, which the message says, and its error holds the answer"
            )]
            entry
                .reply
                .send(Submission {
                    answer,
                    command,
                    committed,
                })
                .map_err(|_| invalid("question has been withdrawn"))?;
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "the receipt fails only when its sender is gone, which the message says"
        )]
        receipt
            .await
            .map_err(|_| invalid("question was interrupted before recording its answer"))?
    }
}

#[derive(Debug)]
pub(crate) struct Host {
    pub(crate) broker: Arc<Broker>,
    pub(crate) writer: Steering,
    pub(crate) secrets: Arc<SecretList>,
}

#[async_trait]
impl QuestionHost for Host {
    async fn ask(
        &self,
        operation: OperationId,
        question: &Question,
    ) -> Result<(Answer, AnswerSource), ToolError> {
        let value = self
            .writer
            .with_writer(|session| {
                session
                    .settings()
                    .map(|s| s.ambient.get(ASK_USER.name).cloned())
            })
            .await
            .map_err(failed)?
            .map_err(failed)?;
        let settings = Settings::read(value)?;
        let fallback = Answer::Option {
            number: settings.default_option.0,
        };
        let session_has_client = self.broker.updates.receiver_count() > 0;
        let mut submission = None;
        let source = if session_has_client {
            let visible = Question {
                question: self.secrets.redact(&question.question).into_owned(),
                options: question
                    .options
                    .iter()
                    .map(|option| self.secrets.redact(option).into_owned())
                    .collect(),
                allow_free_text: question.allow_free_text,
            };
            let (_registration, reply) = self.broker.register(operation, visible, None);
            match tokio::time::timeout(settings.timeout_ms.duration(), reply).await {
                Ok(Ok(value)) => {
                    submission = Some(value);
                    AnswerSource::Client
                }
                Ok(Err(_)) => return Err(ToolError::Cancelled),
                Err(_) => AnswerSource::TimeoutDefault,
            }
        } else {
            AnswerSource::HeadlessDefault
        };
        let (answer, command, receipt) = match submission {
            Some(s) => (s.answer, Some(s.command), Some(s.committed)),
            None => (fallback, None, None),
        };
        let answer_text = self.secrets.redact(question.resolve(&answer)?);
        let label = match source {
            AnswerSource::Client => "User answer",
            AnswerSource::HeadlessDefault => "Configured headless answer",
            AnswerSource::TimeoutDefault => "Configured timeout answer",
        };
        let mut input = Incoming::plain(Item::text(
            Role::User,
            format!("{label} to ask_user {operation}: {answer_text}"),
        ));
        if source != AnswerSource::Client {
            input.actor = ActorRef::Harness;
        }
        let saved = self.writer.send_input(Arc::new(input), command).await;
        if let Some(receipt) = receipt {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only when nobody waits for the answer any more, and the error is returned below"
            )]
            let _ = receipt.send(saved.as_ref().map(|_| ()).map_err(|error| {
                ErrorInfo::new(ErrorKind::Storage, ErrorChain::new(error).to_string())
            }));
        }
        saved.map_err(failed)?;
        Ok((answer, source))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verona_model::id::{IdGen, SequentialIdGen};

    #[test]
    fn settings_check_each_range_where_they_are_read() {
        let read = |text: &str| Settings::read(Some(toml::from_str(text).unwrap()));
        assert_eq!(read("").unwrap().timeout_ms.get(), 30_000);
        for count in [1, 86_400_000] {
            let settings = read(&format!("timeout_ms = {count}")).unwrap();
            assert_eq!(settings.timeout_ms.get(), count);
        }
        for text in ["timeout_ms = 0", "timeout_ms = 86400001"] {
            let Err(error) = read(text) else {
                panic!("{text} was accepted")
            };
            let error = error.to_string();
            assert!(
                error.contains("expected a whole number of milliseconds from 1 to 86400000"),
                "{error}"
            );
        }
        for text in ["default_option = 0", "default_option = 5"] {
            let Err(error) = read(text) else {
                panic!("{text} was accepted")
            };
            let error = error.to_string();
            assert!(
                error.contains("ask_user.default_option must be 1 through 4"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn invalid_answers_remain_pending_and_withdrawal_is_scoped_to_one_session() {
        let ids = SequentialIdGen::new();
        let operation = ids.next_id();
        let question =
            Question::parse(serde_json::json!({"question":"Which?","options":["One","Two"]}))
                .unwrap();
        let first = Broker::default();
        let second = Broker::default();
        let listener = first.subscribe();
        let (lease, _reply) = first.register(operation, question, None);
        assert_eq!(listener.borrow().len(), 1);
        let late_observer = first.subscribe();
        assert_eq!(late_observer.borrow()[0].operation, operation);
        let choice = Answer::Option { number: 1 };
        assert!(
            second
                .answer(operation, choice.clone(), "foreign".into())
                .await
                .is_err()
        );
        assert!(
            first
                .answer(
                    operation,
                    Answer::Text {
                        text: "invalid".into()
                    },
                    "bad".into()
                )
                .await
                .is_err()
        );
        assert_eq!(listener.borrow().len(), 1);
        drop(lease);
        assert!(listener.borrow().is_empty());
        assert!(
            first
                .answer(operation, choice, "late".into())
                .await
                .is_err()
        );
    }
}
