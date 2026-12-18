//! Structured questions for a session client and their recorded answers (#229).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fmt::Debug, sync::Arc};
use verona_model::id::OperationId;
use verona_tools::{
    context::ToolContext,
    meta::{ConcurrencyClass, ToolMeta},
    result::{ToolError, ToolResult},
    tool::Tool,
};

/// The built-in tool name.
pub const NAME: &str = "ask_user";
const MAX_QUESTION: usize = 4096;
const MAX_OPTION: usize = 256;
const MAX_ANSWER: usize = 4096;

/// A single question with a finite, ordered set of choices.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Question {
    /// The question shown to the person.
    pub question: String,
    /// Two to four distinct labels. Numbered choices start at one.
    pub options: Vec<String>,
    /// Whether the person may give another answer in their own words.
    #[serde(default)]
    pub allow_free_text: bool,
}

pub use verona_protocol::command::QuestionAnswer as Answer;

fn valid_text(value: &str, limit: usize) -> bool {
    !value.trim().is_empty() && value.chars().count() <= limit
}

impl Question {
    /// Parses and validates tool arguments before requesting user input.
    ///
    /// # Errors
    ///
    /// Rejects incomplete questions, duplicate labels and choice counts outside two to four.
    pub fn parse(args: Value) -> Result<Self, ToolError> {
        let question: Self = serde_json::from_value(args)
            .map_err(|error| ToolError::invalid_arguments(error.to_string()))?;
        if !valid_text(&question.question, MAX_QUESTION)
            || !(2..=4).contains(&question.options.len())
            || question.options.iter().enumerate().any(|(i, option)| {
                !valid_text(option, MAX_OPTION)
                    || option.chars().any(char::is_control)
                    || question.options[..i]
                        .iter()
                        .any(|previous| previous.trim() == option.trim())
            })
        {
            return Err(ToolError::invalid_arguments(
                "supply a question and two to four distinct, single-line options",
            ));
        }
        Ok(question)
    }

    /// Returns the exact selected label or validated free-text answer.
    ///
    /// # Errors
    ///
    /// Rejects out-of-range options and disallowed, empty or oversized free text.
    pub fn resolve<'a>(&'a self, answer: &'a Answer) -> Result<&'a str, ToolError> {
        match answer {
            Answer::Option { number } => number
                .checked_sub(1)
                .and_then(|n| self.options.get(usize::from(n)))
                .map(String::as_str)
                .ok_or_else(|| {
                    ToolError::invalid_arguments("option number is outside the choices")
                }),
            Answer::Text { text } if self.allow_free_text && valid_text(text, MAX_ANSWER) => {
                Ok(text)
            }
            Answer::Text { .. } => Err(ToolError::invalid_arguments(
                "this free-text answer is unavailable, empty or too long",
            )),
        }
    }
}

/// Whether an answer came from the client or from the configured fallback.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerSource {
    /// A person selected or supplied the answer.
    Client,
    /// The host selected its configured answer for an unattended session.
    HeadlessDefault,
    /// The interactive deadline expired.
    TimeoutDefault,
}

/// A local check for answers subject to constraints beyond the visible choices.
/// Checks must be synchronous and side-effect free. Return a safe diagnostic
/// without including any private form values.
pub type AnswerCheck = Arc<dyn Fn(&Answer) -> Result<(), ToolError> + Send + Sync>;

/// Host interface for presenting the question and recording the chosen answer.
#[async_trait]
pub trait QuestionHost: Debug + Send + Sync {
    /// Returns after durably recording the answer for this operation.
    ///
    /// # Errors
    ///
    /// Returns cancellation, invalid configuration, or a recording error.
    async fn ask(
        &self,
        operation: OperationId,
        question: &Question,
    ) -> Result<(Answer, AnswerSource), ToolError>;

    /// Ask with an additional local validation check. Interactive hosts can
    /// check before recording an answer to keep invalid submissions pending.
    /// The default implementation checks the answer returned by [`Self::ask`].
    ///
    /// # Errors
    ///
    /// Returns any host or validation error.
    async fn ask_checked(
        &self,
        operation: OperationId,
        question: &Question,
        check: AnswerCheck,
    ) -> Result<(Answer, AnswerSource), ToolError> {
        let (answer, source) = self.ask(operation, question).await?;
        check(&answer)?;
        Ok((answer, source))
    }
}

/// Ask one structured question through the current session's host.
#[derive(Debug)]
pub struct AskUserTool;

#[async_trait]
impl Tool for AskUserTool {
    fn name(&self) -> &'static str {
        NAME
    }
    fn description(&self) -> &'static str {
        "Ask the user a question with two to four distinct options. Set allow_free_text to accept an alternative written answer. Unattended sessions use the host's configured default."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","additionalProperties":false,"required":["question","options"],"properties":{
            "question":{"type":"string","minLength":1,"maxLength":MAX_QUESTION},
            "options":{"type":"array","minItems":2,"maxItems":4,"uniqueItems":true,
                "items":{"type":"string","minLength":1,"maxLength":MAX_OPTION}},
            "allow_free_text":{"type":"boolean"}
        }})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only().with_concurrency(ConcurrencyClass::Write)
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let question = Question::parse(args)?;
        let host = ctx.environment_as::<Arc<dyn QuestionHost>>()?;
        let (answer, source) = tokio::select! {
            biased;
            () = ctx.cancellation().cancelled() => return Err(ToolError::Cancelled),
            selected = host.ask(ctx.operation_id(), &question) => selected?,
        };
        let text = question.resolve(&answer)?;
        Ok(ToolResult::text(text)
            .with_structured(json!({"answer":answer,"text":text,"source":source})))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn accepted_option_resolves_to_the_exact_numbered_label(count in 2_usize..=4, number in 0_u8..8) {
            let labels = (1..=count).map(|i|format!("Choice {i}")).collect::<Vec<_>>();
            let question=Question::parse(json!({"question":"Choose","options":labels})).unwrap();
            let answer=Answer::Option {number};
            prop_assert_eq!(question.resolve(&answer).ok(), number.checked_sub(1).and_then(|n|labels.get(usize::from(n))).map(String::as_str));
        }
    }

    #[test]
    fn invalid_options_and_unrequested_free_text_are_rejected() {
        assert!(Question::parse(json!({"question":"?","options":["a"," a "]})).is_err());
        assert!(Question::parse(json!({"question":"?","options":["a","b\nc"]})).is_err());
        assert!(Question::parse(json!({"question":"?","options":["only"]})).is_err());
        let mut question = Question::parse(json!({"question":"?","options":["a","b"]})).unwrap();
        let free = Answer::Text {
            text: "the third choice".into(),
        };
        assert!(question.resolve(&free).is_err());
        question.allow_free_text = true;
        assert_eq!(question.resolve(&free).unwrap(), "the third choice");
    }
}
