//! Capture a selected path and check its still-live decision boundary (#255).

use serde::{Deserialize, Serialize};
use verona_content::block::{ContentBlock, ToolCallBlock};
use verona_content::item::Role;
use verona_decision::question::{DecisionState, Keep};
use verona_model::{
    id::{AttemptId, EpochId, InvocationId, OperationId, RevisionId, SessionId},
    refs::{EntryRef, EventRef, SourceRef},
};
use verona_permissions::provenance::Observations;
use verona_provider::event::DecodedResponse;
use verona_telemetry::init::{Redact, SecretList};
use verona_types::Blake3Digest;

use super::{ConsultationError, Session, hash};
use crate::{
    prepare::{selected_observations, sequence},
    scope_tools::materialize::StoreMaterializer,
};

/// The thing being considered. Tool proposals are always observational. Their
/// operation identity is allocated before the scheduler asks for approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Subject {
    /// A session-level question, for example which role to suggest next.
    Session,
    /// The output of a particular invocation.
    Invocation {
        /// The invocation that produced the output.
        invocation_id: InvocationId,
    },
    /// A prepared tool call before any approval or execution outcome exists.
    Tool {
        /// The invocation that proposed the action, if model-originated.
        invocation_id: Option<InvocationId>,
        /// The operation the scheduler intends to request.
        operation_id: OperationId,
        /// Includes the exact call ID, name, arguments, toolset and caller.
        call: ToolCallBlock,
        /// Effective working directory at preparation.
        cwd: String,
    },
}

impl Subject {
    pub(super) fn invocation(&self) -> Option<InvocationId> {
        match self {
            Self::Session => None,
            Self::Invocation { invocation_id } => Some(*invocation_id),
            Self::Tool { invocation_id, .. } => *invocation_id,
        }
    }

    pub(super) fn operation(&self) -> Option<OperationId> {
        match self {
            Self::Tool { operation_id, .. } => Some(*operation_id),
            _ => None,
        }
    }
}

/// State whose change invalidates a pending consultation. The event sequence
/// is recorded separately. Unrelated journal traffic does not invalidate it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Boundary {
    /// Owning session.
    pub session_id: SessionId,
    /// Current context epoch.
    pub epoch_id: EpochId,
    /// Live path at freeze.
    pub revision: RevisionId,
    /// Top attempt at freeze, if any.
    pub attempt_id: Option<AttemptId>,
    /// Most recent control change, or the session creation event.
    pub control_revision: EventRef,
    /// Active grants, applied configuration, policies, received messages and
    /// their dispositions, and the originating invocation's dispatch status.
    pub evidence_hash: Blake3Digest,
}

impl Boundary {
    pub(super) fn capture(s: &Session, subject: &Subject) -> Result<Self, ConsultationError> {
        let state = s.state();
        let invocation = subject
            .invocation()
            .map(|id| {
                state
                    .invocations
                    .get(id)
                    .ok_or(ConsultationError::UnknownInvocation)
            })
            .transpose()?;
        let grants: Vec<_> = state.grants.active().collect();
        let inbox: Vec<_> = state
            .inbox
            .messages()
            .map(|m| (m.received_by, m.handled.as_ref().map(|h| h.handled_by)))
            .collect();
        let configuration: Vec<_> = state
            .config
            .applied()
            .map(|layer| layer.applied_by)
            .collect();
        Ok(Self {
            session_id: s.id(),
            epoch_id: state.epoch_id.ok_or(ConsultationError::NoContext)?,
            revision: state.head_revision_id.ok_or(ConsultationError::NoContext)?,
            #[expect(
                clippy::map_err_ignore,
                reason = "applied events always derive a stack, so the only error is that no epoch has started"
            )]
            attempt_id: state
                .context
                .stack()
                .map_err(|_| ConsultationError::NoContext)?
                .top()
                .map(|a| a.attempt_id),
            control_revision: state
                .controls
                .revision
                .or(state.session.created_by)
                .ok_or(ConsultationError::NoContext)?,
            evidence_hash: hash(&(grants, configuration, &state.policies, inbox, invocation))?,
        })
    }
}

/// Exact material sent to the backend. A missing segment is explicit, and
/// provider-bound reasoning and binary content never cross this boundary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Context {
    /// Capped, ordered sections with character omissions recorded per section.
    pub state: DecisionState,
    /// Number of deliberately omitted non-text or opaque blocks.
    pub omitted_blocks: usize,
    /// A referenced object, scope projection or selected target is unavailable.
    pub unavailable: bool,
    /// Selected observations or their summaries limit the answer to evidence.
    /// Older datasets did not record this flag. Replay never reruns a decision.
    #[serde(default, skip_serializing_if = "super::is_default")]
    pub untrusted: bool,
}

impl Context {
    pub(super) fn capture(
        s: &Session,
        subject: &Subject,
        cap: usize,
        secrets: Option<&SecretList>,
    ) -> Result<Self, ConsultationError> {
        let path = s
            .state()
            .context
            .head()
            .ok_or(ConsultationError::NoContext)?;
        let materializer =
            StoreMaterializer::for_invocation(s.store(), s.state(), subject.invocation());
        let mut builder = DecisionState::builder().max_chars(cap);
        if subject.operation().is_some() {
            builder = builder.section("Prepared action", serde_json::to_string(subject)?);
        }
        // Screen complete JSON rows before capping. A cut must not expose
        // the suffix of a registered credential in an observation.
        let sensitive = |row: &str| secrets.is_some_and(|list| list.redact(row) != row);
        let mut sensitive_target = false;
        let mut transcript = String::new();
        let mut omitted = 0;
        let entries = path.entries();
        let segments = sequence::materialize(&entries, path.epoch_id(), &materializer);
        let unavailable = segments.is_err();
        // Classify the same selected rows as invocation preparation before
        // rendering flattens tool results, strips blocks or promotes a target.
        // Keep entry provenance too, including summaries of archived evidence.
        let direct = Observations::in_items(
            segments
                .iter()
                .flatten()
                .flatten()
                .map(|item| &item.request.item),
        );
        let mut sources: Vec<_> = entries
            .into_iter()
            .zip(segments.iter().flatten())
            .filter(|(_, items)| !items.is_empty())
            .map(|(entry, _)| SourceRef::Entry {
                entry: EntryRef {
                    session_id: s.id(),
                    entry_id: entry.id(),
                },
            })
            .collect();
        let mut missing_target = matches!(subject, Subject::Invocation { .. });
        for item in segments.into_iter().flatten().flatten() {
            let request = item.request;
            let prior_omissions = omitted;
            let mut blocks = Vec::new();
            for block in &request.item.content {
                blocks.push(visible(block, &mut omitted));
            }
            // An invocation ID alone must never retrieve an output that the
            // current path no longer selects. Verify the selected row, then
            // move its visible blocks to the front without charging them twice.
            if missing_target
                && let Subject::Invocation { invocation_id } = *subject
                && request.item.role == Role::Assistant
                && item
                    .sources
                    .contains(&SourceRef::Invocation { invocation_id })
                && prior_omissions == omitted
                && !blocks.is_empty()
                && matches_output(s, invocation_id, &request.item.content)
            {
                let target = (subject, request.source.as_str(), &blocks);
                let text = serde_json::to_string(&target)?;
                sensitive_target = sensitive(&text);
                builder = builder.section("Target invocation", text);
                blocks = vec![serde_json::json!({"target_invocation":invocation_id})];
                missing_target = false;
            }
            sources.extend(item.sources);
            let row = (request.source.as_str(), request.item.role, blocks);
            transcript.push_str(&serde_json::to_string(&row)?);
            transcript.push('\n');
        }
        let suppressed = sensitive_target || sensitive(&transcript);
        let unavailable = unavailable || suppressed;
        let state = if suppressed {
            DecisionState::builder().max_chars(cap).build()
        } else {
            builder
                .capped_section("Recent context", transcript, cap, Keep::Tail)
                .build()
        };
        let target_cut = matches!(subject, Subject::Invocation { .. })
            && state
                .sections()
                .first()
                .is_some_and(|s| s.truncation.is_some());
        Ok(Self {
            state,
            omitted_blocks: omitted,
            unavailable: unavailable || missing_target || target_cut,
            untrusted: selected_observations(s, &sources, Some(direct)) == Observations::Present,
        })
    }
}

fn matches_output(session: &Session, id: InvocationId, selected: &[ContentBlock]) -> bool {
    session
        .state()
        .invocations
        .get(id)
        .and_then(|record| record.output_ref)
        // absent-ok: `Context::unavailable` records a target that cannot be
        // read.
        .and_then(|object| crate::controls::read_object::<DecodedResponse>(session, object).ok())
        .is_some_and(|output| output.is_complete() && output.blocks == selected)
}

fn visible(block: &ContentBlock, omitted: &mut usize) -> serde_json::Value {
    use serde_json::json;
    match block {
        ContentBlock::Text(text) => json!({"text":text.text}),
        ContentBlock::ToolCall(call) => json!({"tool_call":call}),
        ContentBlock::ToolResult(result) => {
            let content: Vec<_> = result
                .content
                .iter()
                .map(|part| visible(part, omitted))
                .collect();
            json!({"tool_result":result.call_id,"error":result.is_error,"content":content})
        }
        other => {
            *omitted += 1;
            json!({"omitted": other.kind()})
        }
    }
}
