//! Same-session handoff under hard context pressure (spec 10.1–10.3, #271).
//!
//! The host obtains a summary from the conversation compaction role. This policy
//! preserves inputs anchored to the session verbatim, continues each open
//! attempt, and records individual sources and dispositions for the rest of the
//! working sequence. An entry anchored to an attempt leaves with it, because
//! every open attempt closes. The host adds what the successors need (#1320).

use std::collections::BTreeSet;
use verona_model::{
    cut::ProtocolRules,
    entry::{Anchor, ContextEntry, EntryBody, Retention},
    epoch::EpochReason,
    id::{EntryId, IdGen, InvocationId, ObjectRef, PolicyId, RevisionId},
    operation::{OperationDisposition, OperationDispositionKind, OperationOwner},
    policy::TransitionCost,
    rebuild::{Disposition, Dropped, Method, Rebuild, Style, rebuild},
    refs::{EntryRef, EventRef, SourceRef},
    revision::{Trigger, TriggerKind},
    rewind::copy_of,
    scope::{AttemptClosure, ClosureDisposition, Execution, ScopeAttempt},
    state::SessionState,
    transition::{ContextTransition, LifecycleDecision, NewEntry, TransitionError},
    tree::Path,
};

/// The role for summarizing a conversation to continue its session.
pub const ROLE: &str = "compaction";

/// The policy identity recorded on measurements and replacement transitions.
#[must_use]
pub fn policy() -> PolicyId {
    #[expect(
        clippy::expect_used,
        reason = "the literal policy name uses only a-z, '.' and '_'"
    )]
    static ID: std::sync::LazyLock<PolicyId> = std::sync::LazyLock::new(|| {
        PolicyId::new("context.pressure_handoff", 1).expect("valid static policy")
    });
    ID.clone()
}

/// Working entries eligible for the summary, in their original sequence order.
/// Open markers are re-emitted, and an anchored entry is carried verbatim or
/// leaves with its attempt.
#[must_use]
pub fn sources(path: &Path) -> Vec<EntryId> {
    path.entries()
        .into_iter()
        .filter(|e| !e.body.is_scope_marker() && e.base.retention.anchor().is_none())
        .map(ContextEntry::id)
        .collect()
}

/// Whether the handoff carries a copy of this entry: an input anchored to the
/// session.
#[must_use]
pub fn is_carried(entry: &ContextEntry) -> bool {
    !entry.body.is_scope_marker() && entry.base.retention.anchor() == Some(Anchor::Session)
}

/// Facts used to commit a completed compaction. Source IDs are the live entries
/// actually represented by the summary. Omitted detail remains in the prior epoch.
#[derive(Debug)]
pub struct Handoff {
    /// Revision whose working entries were selected before the role was called.
    pub from_revision: RevisionId,
    /// Immutable summary as a model-visible content item.
    pub summary: ObjectRef,
    /// The invocation that authored it.
    pub invocation: InvocationId,
    /// Working entries represented by that invocation and its output.
    pub sources: Vec<EntryId>,
    /// The input or goal the next request must serve.
    pub focus: ObjectRef,
    /// The initial hard-pressure and summary-completion events.
    pub evidence: Vec<EventRef>,
    /// Accepted host decision when continuing live attempts.
    pub decision: Option<LifecycleDecision>,
    /// Estimated rebill and previously live provider-bound content dropped.
    pub cost: TransitionCost,
    /// Frozen preamble carried into the new epoch.
    pub preamble: ObjectRef,
    /// Event that will atomically record the handoff.
    pub at: EventRef,
}

impl Handoff {
    /// Builds the replacement using the recorded source revision and native
    /// provider rules. Outstanding work anchored to continued attempts moves
    /// with them, leaving a disposition in each closure.
    ///
    /// # Errors
    /// If the layout, continuations or protocol are inconsistent with the session.
    pub fn transition(
        self,
        state: &SessionState,
        ids: impl IdGen,
        rules: &dyn ProtocolRules,
    ) -> Result<ContextTransition, TransitionError> {
        let path = state.context.head().ok_or(TransitionError::NoEpoch)?;
        let revision_id = ids.next_id();
        let session = self.at.session_id;
        let reference = |entry_id| EntryRef {
            session_id: session,
            entry_id,
        };
        let mut represented: BTreeSet<_> = self.sources.iter().copied().collect();
        let stack = path.stack()?;
        let mut layout = Vec::new();
        for e in path.entries() {
            if is_carried(e) {
                layout.push((copy_of(session, e, ids.next_id()), Method::Copy));
                represented.insert(e.id());
            }
        }
        let mut opened = Vec::new();
        let mut closed = Vec::new();
        let mut parent = None;
        for frame in stack.frames() {
            let id = ids.next_id();
            let marker = ids.next_id();
            let old = frame.attempt_id;
            let attempt = state
                .attempts
                .get(old)
                .ok_or(TransitionError::MalformedAttempt(old))?;
            let mut opening = copy_of(
                session,
                state
                    .context
                    .tree()
                    .and_then(|t| t.get(frame.marker))
                    .ok_or(TransitionError::NoEpoch)?,
                marker,
            );
            opening.body = EntryBody::ScopeOpen { attempt_id: id };
            layout.push((opening, Method::Copy));
            represented.insert(frame.marker);
            opened.push(ScopeAttempt {
                id,
                scope_id: attempt.scope_id,
                parent_attempt_id: parent,
                retry_of: None,
                continues: Some(old),
                execution: Execution::Inline,
                opened_by: Some(reference(marker)),
                covers: None,
                child_session_id: None,
                started_revision_id: revision_id,
                defined_by: self.at,
            });
            closed.push(continue_work(state, old, id, self.focus, self.at));
            parent = Some(id);
        }
        closed.reverse();
        let mut summary = NewEntry::new(
            ids.next_id(),
            EntryBody::Content {
                content_ref: self.summary,
                source_refs: vec![SourceRef::Invocation {
                    invocation_id: self.invocation,
                }],
                origin_attempt_id: parent,
                protocol_group_id: None,
            },
        );
        summary.derived_from = self.sources.into_iter().map(reference).collect();
        layout.push((summary, Method::Authored));
        let dropped = omitted(path, &represented, reference);
        rebuild(
            state,
            Rebuild {
                from_revision: self.from_revision,
                to_epoch: ids.next_id(),
                revision_id,
                preamble_ref: self.preamble,
                reason: EpochReason::Rebuild,
                style: Style::Handoff,
                layout,
                dropped,
                opened,
                closed,
                decision: self.decision,
                trigger: Trigger {
                    kind: TriggerKind::Pressure,
                    evidence: self.evidence,
                },
                focus_ref: Some(self.focus),
                cost: self.cost,
                defined_by: self.at,
            },
            rules,
        )
    }
}

fn continue_work(
    state: &SessionState,
    old: verona_model::id::AttemptId,
    id: verona_model::id::AttemptId,
    focus: ObjectRef,
    at: EventRef,
) -> AttemptClosure {
    AttemptClosure {
        attempt_id: old,
        disposition: ClosureDisposition::Continued,
        reason_ref: Some(focus),
        outcome_id: None,
        operations: state
            .operations
            .outstanding_anchored_to(old)
            .map(|op| OperationDisposition {
                operation_id: op.id,
                disposition: OperationDispositionKind::Retained,
                new_owner: Some(OperationOwner::Attempt(id)),
            })
            .collect(),
        defined_by: at,
    }
}

fn omitted(
    path: &Path,
    represented: &BTreeSet<EntryId>,
    reference: impl Fn(EntryId) -> EntryRef,
) -> Vec<Dropped> {
    path.entries()
        .into_iter()
        .filter(|e| !represented.contains(&e.id()))
        .map(|e| Dropped {
            entry: reference(e.id()),
            disposition: if matches!(e.base.retention, Retention::Rederivable { .. }) {
                Disposition::Rederivable
            } else {
                Disposition::Archived
            },
        })
        .collect()
}
