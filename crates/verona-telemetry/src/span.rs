//! Span helpers and naming conventions (#74, #631).
//!
//! Every span Verona opens for a unit of work from the data model comes from
//! one of the helpers here, so names and fields stay uniform across crates
//! and log consumers can rely on them. Ids are recorded with their `Display`
//! form. Spans nest: an operation started by an invocation's tool call is
//! opened inside the attempt's span, and each sink shows the parent spans, so
//! a span carries only its own id.
//!
//! # Span names and fields
//!
//! All spans are at `INFO`. A field marked *later* is declared empty and
//! recorded when the work ends: `outcome` with [`record_outcome`], and the
//! token counts from the usage the journal records for the invocation.
//!
//! | Span | Helper | Fields |
//! | --- | --- | --- |
//! | `session` | [`session_span`] | `session_id` |
//! | `attempt` | [`attempt_span`] | `attempt_id`, `scope_id` |
//! | `invocation` | [`invocation_span`] | `invocation_id`, `provider`, `model`, `outcome` (later), `input_tokens` (later), `output_tokens` (later) |
//! | `operation` | [`operation_span`] | `operation_id`, `kind`, `operation_name`, `outcome` (later) |
//!
//! - `session` covers the work done for one session journal.
//! - `attempt` covers one execution of a scope.
//! - `invocation` covers one model inference, from preparing the request to
//!   the end of the response stream, retries included.
//! - `operation` covers one tool call, script, background job, or other
//!   execution. `kind` is an [`OperationKind`]. `operation_name` is the tool
//!   or job name. JSON reserves `name` for the span itself.
//! - `outcome` is an [`Outcome`]: `ok`, `error`, or `cancelled`.
//!
//! The names and fields are also exported as constants in [`names`] and
//! [`fields`] for code that matches on them.
//!
//! # Conventions for other spans and events
//!
//! - Span names are short `snake_case` nouns for the work they cover. Fields
//!   are `snake_case`, and ids end in `_id`.
//! - Put ids and counts in fields, not in the message.
//! - Never put content (prompt text, model output, tool input or output) in a
//!   span or an event at `info` or above. Use
//!   [`ContentSummary`](crate::init::ContentSummary) for its size and
//!   [`record_content`](crate::init::record_content) for the text itself.

use std::fmt::Display;

use tracing::Span;
use tracing::field::Empty;
use verona_types::{BilledTokens, ModelId, ProviderId};

/// Span names.
pub mod names {
    /// The span for a session.
    pub const SESSION: &str = "session";
    /// The span for a scope attempt.
    pub const ATTEMPT: &str = "attempt";
    /// The span for a model invocation.
    pub const INVOCATION: &str = "invocation";
    /// The span for an operation.
    pub const OPERATION: &str = "operation";
}

/// Span field names.
pub mod fields {
    /// The session id.
    pub const SESSION_ID: &str = "session_id";
    /// The attempt id.
    pub const ATTEMPT_ID: &str = "attempt_id";
    /// The id of the scope an attempt executes.
    pub const SCOPE_ID: &str = "scope_id";
    /// The invocation id.
    pub const INVOCATION_ID: &str = "invocation_id";
    /// The provider an invocation is sent to.
    pub const PROVIDER: &str = "provider";
    /// The model an invocation uses.
    pub const MODEL: &str = "model";
    /// Input tokens billed for an invocation.
    pub const INPUT_TOKENS: &str = "input_tokens";
    /// Output tokens billed for an invocation.
    pub const OUTPUT_TOKENS: &str = "output_tokens";
    /// The operation id.
    pub const OPERATION_ID: &str = "operation_id";
    /// The [`OperationKind`](super::OperationKind) of an operation.
    pub const KIND: &str = "kind";
    /// The tool, script, or job name of an operation.
    pub const NAME: &str = "operation_name";
    /// The [`Outcome`](super::Outcome) of an invocation or operation.
    pub const OUTCOME: &str = "outcome";
}

/// What an operation runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationKind {
    /// A tool call.
    Tool,
    /// A script.
    Script,
    /// A background job.
    Job,
    /// Any other execution.
    Other,
}

impl OperationKind {
    /// The value recorded in the `kind` field.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Script => "script",
            Self::Job => "job",
            Self::Other => "other",
        }
    }
}

/// How an invocation or operation ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It finished normally.
    Ok,
    /// It failed.
    Error,
    /// It was cancelled before it finished.
    Cancelled,
}

impl Outcome {
    /// The value recorded in the `outcome` field.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Opens the `session` span as a root, independent of other active writers.
pub fn session_span(session_id: impl Display) -> Span {
    if crate::init::unobserved() {
        return Span::none();
    }
    tracing::info_span!(parent: None, "session", session_id = %session_id)
}

/// Opens the `attempt` span for one execution of `scope_id`.
pub fn attempt_span(attempt_id: impl Display, scope_id: impl Display) -> Span {
    tracing::info_span!("attempt", attempt_id = %attempt_id, scope_id = %scope_id)
}

/// Opens the `invocation` span. `provider` is the provider's registration
/// key, not an adapter id.
pub fn invocation_span(
    invocation_id: impl Display,
    provider: &ProviderId,
    model: &ModelId,
) -> Span {
    tracing::info_span!(
        "invocation",
        invocation_id = %invocation_id,
        provider = provider.as_str(),
        model = model.as_str(),
        outcome = Empty,
        input_tokens = Empty,
        output_tokens = Empty,
    )
}

/// Opens the `operation` span. `name` is the tool, script, or job name.
pub fn operation_span(operation_id: impl Display, kind: OperationKind, name: &str) -> Span {
    tracing::info_span!(
        "operation",
        operation_id = %operation_id,
        kind = kind.as_str(),
        operation_name = name,
        outcome = Empty,
    )
}

/// Records the `outcome` field on an invocation or operation span.
pub fn record_outcome(span: &Span, outcome: Outcome) {
    #[expect(
        clippy::disallowed_methods,
        reason = "#1072 moves the outcome to a typed late field"
    )]
    span.record(fields::OUTCOME, outcome.as_str());
}

/// Records token counts on an invocation span. A count the provider did not
/// report stays empty.
pub(crate) fn record_counts(
    span: &Span,
    input: Option<BilledTokens>,
    output: Option<BilledTokens>,
) {
    if let Some(input) = input {
        #[expect(
            clippy::disallowed_methods,
            reason = "#1072 moves the input count to a typed late field"
        )]
        span.record(fields::INPUT_TOKENS, input.get());
    }
    if let Some(output) = output {
        #[expect(
            clippy::disallowed_methods,
            reason = "#1072 moves the output count to a typed late field"
        )]
        span.record(fields::OUTPUT_TOKENS, output.get());
    }
}

/// The engine can move a writer to another worker thread. Use the original
/// dispatcher for both new children and their terminal events. The
/// synchronous closure cannot keep a span guard across an await.
pub(crate) fn within<T>(parent: &Span, work: impl FnOnce() -> T) -> Option<T> {
    parent.with_subscriber(|(_, dispatcher)| {
        tracing::dispatcher::with_default(dispatcher, || parent.in_scope(work))
    })
}

pub(crate) fn finished(span: &Span, outcome: Outcome) {
    within(span, || {
        record_outcome(span, outcome);
        tracing::info!("finished");
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::tests::capture;
    use crate::init::{LogConfig, LogFormat};

    fn field_names(span: &Span) -> Vec<&'static str> {
        span.metadata()
            .expect("span is enabled")
            .fields()
            .iter()
            .map(|f| f.name())
            .collect()
    }

    fn json() -> LogConfig {
        LogConfig {
            stderr: Some(LogFormat::Json),
            ..LogConfig::default()
        }
    }

    #[test]
    fn spans_use_the_documented_names_and_fields() {
        let out = capture(&json(), None, || {
            let cases = [
                (session_span("s1"), names::SESSION, vec![fields::SESSION_ID]),
                (
                    attempt_span("a1", "sc1"),
                    names::ATTEMPT,
                    vec![fields::ATTEMPT_ID, fields::SCOPE_ID],
                ),
                (
                    invocation_span("i1", &"anthropic".into(), &"claude".into()),
                    names::INVOCATION,
                    vec![
                        fields::INVOCATION_ID,
                        fields::PROVIDER,
                        fields::MODEL,
                        fields::OUTCOME,
                        fields::INPUT_TOKENS,
                        fields::OUTPUT_TOKENS,
                    ],
                ),
                (
                    operation_span("o1", OperationKind::Tool, "read"),
                    names::OPERATION,
                    vec![
                        fields::OPERATION_ID,
                        fields::KIND,
                        fields::NAME,
                        fields::OUTCOME,
                    ],
                ),
            ];
            for (span, name, expected) in cases {
                assert_eq!(span.metadata().expect("enabled").name(), name);
                assert_eq!(field_names(&span), expected);
            }
        });
        assert_eq!(out, "", "opening spans logs nothing by itself");
    }

    #[test]
    fn nested_spans_show_ids_in_events() {
        let out = capture(&json(), None, || {
            let session = session_span("sess-1");
            let _s = session.enter();
            let attempt = attempt_span("att-2", "scope-3");
            let _a = attempt.enter();
            let invocation =
                invocation_span("inv-4", &"anthropic".into(), &"claude-opus-5-5".into());
            let _i = invocation.enter();
            record_counts(
                &invocation,
                Some(BilledTokens::new(1200)),
                Some(BilledTokens::new(34)),
            );
            record_outcome(&invocation, Outcome::Ok);
            tracing::info!("response complete");
        });
        for needle in [
            r#""message":"response complete""#,
            r#""session_id":"sess-1""#,
            r#""attempt_id":"att-2""#,
            r#""scope_id":"scope-3""#,
            r#""invocation_id":"inv-4""#,
            r#""provider":"anthropic""#,
            r#""model":"claude-opus-5-5""#,
            r#""input_tokens":1200"#,
            r#""output_tokens":34"#,
            r#""outcome":"ok""#,
        ] {
            assert!(out.contains(needle), "missing {needle}: {out}");
        }
    }

    #[test]
    fn unreported_counts_stay_empty() {
        let out = capture(&json(), None, || {
            let invocation = invocation_span("inv-5", &"openai".into(), &"gpt-6.2".into());
            let _i = invocation.enter();
            record_counts(&invocation, None, Some(BilledTokens::new(34)));
            tracing::info!("response complete");
        });
        assert!(out.contains(r#""output_tokens":34"#), "{out}");
        assert!(!out.contains("input_tokens"), "{out}");
    }

    #[test]
    fn operation_span_in_human_output() {
        let out = capture(&LogConfig::default(), None, || {
            let op = operation_span("op-9", OperationKind::Script, "build");
            let _o = op.enter();
            record_outcome(&op, Outcome::Cancelled);
            tracing::warn!("stopped");
        });
        assert!(
            out.contains(
                r#"operation{operation_id=op-9 kind="script" operation_name="build" outcome="cancelled"}"#
            ),
            "{out}"
        );
        assert!(out.contains("stopped"), "{out}");
    }

    #[test]
    fn kind_and_outcome_strings() {
        assert_eq!(OperationKind::Tool.as_str(), "tool");
        assert_eq!(OperationKind::Job.as_str(), "job");
        assert_eq!(OperationKind::Other.as_str(), "other");
        assert_eq!(Outcome::Error.as_str(), "error");
    }
}
