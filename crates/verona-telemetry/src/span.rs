//! Span helpers and naming conventions (#74, #631, #1072).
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
//! recorded through a typed [`Late`] handle when the work ends. The journal
//! supplies usage. A missing count stays absent.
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
//!   execution. `kind` is an [`OperationKind`]. Only registered, reviewed
//!   tool names appear in `operation_name`. JSON reserves `name` for the span.
//! - [`ModelLabels`] checks provider and model spellings as a pair. Unapproved
//!   provider, model and operation names become `unknown` locally and in OTLP.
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
//!   span or event at any level. Use [`ContentSummary`](crate::init::ContentSummary)
//!   for byte and line counts.

use std::collections::BTreeSet;

use verona_log::{
    Late, Loggable, ModelLabels, RenderResult, Span, Visible,
    policy::{Public, Rules},
};
use verona_model::id::{AttemptId, InvocationId, OperationId, ScopeId, SessionId};
use verona_types::{BilledTokens, BuiltinTool, ModelId, ProviderId};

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

impl Loggable for OperationKind {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text(self.as_str())
    }
}

impl Loggable for Outcome {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text(self.as_str())
    }
}

/// A public spelling for a registered operation, or `unknown`.
/// This table approves labels independently of tool discovery and routing.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct OperationName(&'static str);

impl OperationName {
    // Only emit literals from this finite vocabulary. Never copy aliases,
    // configured names, qualified extensions or server names into a log.
    const APPROVED: &[&str] = &[
        BuiltinTool::ApplyPatch.name(),
        BuiltinTool::ArchiveLoad.name(),
        BuiltinTool::ArchiveSearch.name(),
        BuiltinTool::AskUser.name(),
        BuiltinTool::CallTool.name(),
        BuiltinTool::ChildSend.name(),
        BuiltinTool::ChildSpawn.name(),
        BuiltinTool::ChildWait.name(),
        BuiltinTool::Edit.name(),
        BuiltinTool::Glob.name(),
        BuiltinTool::Grep.name(),
        BuiltinTool::List.name(),
        BuiltinTool::LoadSkill.name(),
        BuiltinTool::Lsp.name(),
        BuiltinTool::LspDiagnostics.name(),
        BuiltinTool::MultiEdit.name(),
        BuiltinTool::Read.name(),
        BuiltinTool::ReadSpill.name(),
        BuiltinTool::RunScript.name(),
        BuiltinTool::ScopeEnter.name(),
        BuiltinTool::ScopeExport.name(),
        BuiltinTool::ScopeFinish.name(),
        BuiltinTool::ScopeFold.name(),
        BuiltinTool::ScopeNote.name(),
        BuiltinTool::ScopeRaise.name(),
        BuiltinTool::ScopeRetry.name(),
        BuiltinTool::ScopeRewind.name(),
        BuiltinTool::ScopeSucceed.name(),
        BuiltinTool::ScriptTools.name(),
        BuiltinTool::Shell.name(),
        BuiltinTool::SubmitPlan.name(),
        BuiltinTool::ToolSearch.name(),
        BuiltinTool::UpdatePlan.name(),
        BuiltinTool::ViewImage.name(),
        BuiltinTool::WebFetch.name(),
        BuiltinTool::WebSearch.name(),
        BuiltinTool::Write.name(),
    ];

    /// No approved name.
    pub const UNKNOWN: Self = Self("unknown");

    /// The approved literal, or `unknown`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }

    /// Check the exact qualified name. An unregistered request returns
    /// `None`. A registered tool keeps its kind even if its name is hidden.
    #[must_use]
    pub fn registered(name: &str, tools: &BTreeSet<String>) -> Option<Self> {
        if !tools.contains(name) {
            return None;
        }
        Some(
            Self::APPROVED
                .binary_search(&name)
                .map_or(Self::UNKNOWN, |i| Self(Self::APPROVED[i])),
        )
    }
}

impl Loggable for OperationName {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text(self.as_str())
    }
}

/// Opens the `session` span as a root, independent of other active writers.
pub fn session_span(session_id: SessionId) -> Span {
    if !Span::has_subscriber() {
        return Span::none();
    }
    verona_log::span!(parent: None, INFO, "session"; session_id)
}

/// Opens the `attempt` span for one execution of `scope_id`.
pub fn attempt_span(attempt_id: AttemptId, scope_id: ScopeId) -> Span {
    verona_log::span!(INFO, "attempt"; attempt_id, scope_id)
}

/// Typed updates for one invocation. Leave unreported counts unset.
#[derive(Debug)]
pub struct InvocationFields {
    /// How the invocation ended.
    pub outcome: Late<Outcome>,
    /// Billed input including cache reads and writes.
    pub input_tokens: Late<BilledTokens>,
    /// Billed output.
    pub output_tokens: Late<BilledTokens>,
}

/// Opens the `invocation` span. The provider is its registration key.
#[must_use]
pub fn invocation_span(
    invocation_id: InvocationId,
    provider: &ProviderId,
    model: &ModelId,
) -> (Span, InvocationFields) {
    invocation_with_labels(invocation_id, ModelLabels::new(provider, model))
}

/// The committed writer selects one reviewed pair for both sinks (#1073).
pub(crate) fn invocation_with_labels(
    invocation_id: InvocationId,
    labels: ModelLabels,
) -> (Span, InvocationFields) {
    let (span, fields) = verona_log::span!(INFO, "invocation";
        invocation_id, provider = labels.provider(), model = labels.model(),
        outcome: Outcome, input_tokens: BilledTokens, output_tokens: BilledTokens);
    (
        span,
        InvocationFields {
            outcome: fields.outcome,
            input_tokens: fields.input_tokens,
            output_tokens: fields.output_tokens,
        },
    )
}

/// Opens the `operation` span and returns its typed outcome setter.
pub fn operation_span(
    operation_id: OperationId,
    kind: OperationKind,
    operation_name: OperationName,
) -> (Span, Late<Outcome>) {
    let (span, fields) = verona_log::span!(INFO, "operation";
        operation_id, kind, operation_name, outcome: Outcome);
    (span, fields.outcome)
}

pub(crate) fn finished(span: &Span, field: &Late<Outcome>, outcome: Outcome) {
    if !span.is_disabled() {
        span.in_scope(|| {
            field.record(&outcome);
            verona_log::info!("finished");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::{LogConfig, LogFormat, tests::capture};
    use verona_model::id::{IdGen, SequentialIdGen};

    #[test]
    fn only_short_reviewed_spellings_survive_exact_registration() {
        let names = OperationName::APPROVED;
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
        for &name in names {
            assert!(!name.is_empty() && name.len() <= 32 && name != "unknown");
            assert!(name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
            assert_eq!(OperationName::registered(name, &BTreeSet::new()), None);
            let tools = BTreeSet::from([name.to_owned()]);
            assert_eq!(
                OperationName::registered(name, &tools).unwrap().as_str(),
                name
            );
        }
        for alias in [
            "Read",
            "read ",
            "read\n",
            "extension__read",
            &"a".repeat(1000),
        ] {
            let tools = BTreeSet::from([alias.to_owned()]);
            assert_eq!(
                OperationName::registered(alias, &tools),
                Some(OperationName::UNKNOWN)
            );
        }
    }

    #[test]
    fn opening_spans_alone_logs_nothing() {
        let ids = SequentialIdGen::new();
        let out = capture(&LogConfig::default(), None, || {
            let session = session_span(ids.next_id());
            session.in_scope(|| {
                let attempt = attempt_span(ids.next_id(), ids.next_id());
                attempt.in_scope(|| {
                    let (call, _) =
                        invocation_span(ids.next_id(), &"anthropic".into(), &"claude".into());
                    let (op, _) = operation_span(
                        ids.next_id(),
                        OperationKind::Script,
                        OperationName::UNKNOWN,
                    );
                    assert!(!call.is_disabled() && !op.is_disabled());
                });
            });
        });
        assert_eq!(out, "");
    }

    #[test]
    fn nested_spans_show_ids_in_events() {
        let ids = SequentialIdGen::new();
        let session = ids.next_id();
        let attempt = ids.next_id();
        let scope = ids.next_id();
        let invocation = ids.next_id();
        let config = LogConfig {
            stderr: Some(LogFormat::Json),
            ..LogConfig::default()
        };
        let out = capture(&config, None, || {
            session_span(session).in_scope(|| {
                attempt_span(attempt, scope).in_scope(|| {
                    let (call, fields) =
                        invocation_span(invocation, &"anthropic".into(), &"claude-opus-5-5".into());
                    fields.input_tokens.record(&BilledTokens::new(1200));
                    fields.output_tokens.record(&BilledTokens::new(34));
                    finished(&call, &fields.outcome, Outcome::Ok);
                });
            });
        });
        let event: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(event["fields"]["message"], "finished");
        assert_eq!(event["spans"][0]["session_id"], session.to_string());
        assert_eq!(event["spans"][1]["attempt_id"], attempt.to_string());
        assert_eq!(event["spans"][1]["scope_id"], scope.to_string());
        let span = &event["span"];
        assert_eq!(span["invocation_id"], invocation.to_string());
        assert_eq!(span["provider"], "anthropic");
        assert_eq!(span["model"], "claude-opus-5-5");
        assert_eq!(span["input_tokens"], 1200);
        assert_eq!(span["output_tokens"], 34);
        assert_eq!(span["outcome"], "ok");
    }

    #[test]
    fn unreported_counts_stay_empty() {
        let config = LogConfig {
            stderr: Some(LogFormat::Json),
            ..LogConfig::default()
        };
        let out = capture(&config, None, || {
            let (call, fields) = invocation_span(
                SequentialIdGen::new().next_id(),
                &"openai".into(),
                &"gpt-6.2".into(),
            );
            fields.output_tokens.record(&BilledTokens::new(34));
            finished(&call, &fields.outcome, Outcome::Ok);
        });
        assert!(out.contains(r#""output_tokens":34"#), "{out}");
        assert!(!out.contains("input_tokens"), "{out}");
    }

    #[test]
    fn operation_span_in_human_output() {
        let id = SequentialIdGen::new().next_id();
        let out = capture(&LogConfig::default(), None, || {
            let (op, outcome) = operation_span(id, OperationKind::Script, OperationName::UNKNOWN);
            finished(&op, &outcome, Outcome::Cancelled);
        });
        assert!(out.contains(&id.to_string()), "{out}");
        assert!(
            out.contains(r#"kind="script" operation_name="unknown" outcome="cancelled""#),
            "{out}"
        );
        assert!(out.contains("finished"), "{out}");
    }

    #[test]
    fn kind_and_outcome_strings() {
        assert_eq!(OperationKind::Tool.as_str(), "tool");
        assert_eq!(OperationKind::Job.as_str(), "job");
        assert_eq!(OperationKind::Other.as_str(), "other");
        assert_eq!(Outcome::Error.as_str(), "error");
    }
}
