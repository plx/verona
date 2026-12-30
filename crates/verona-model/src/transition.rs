//! Transitions: the primitive, enter, finish, and succeed in place (spec 5,
//! 7, 8.1, 8.2, 8.4). Owned by #97.
//!
//! Every change to the live context goes through one atomic transition. A
//! transition is committed as one `context.transition_committed` event whose
//! payload is a [`ContextTransition`]: the new [`ContextRevision`], the
//! entries it adds, the scopes and attempts it opens, the attempts it closes,
//! the outcomes it records, and the proposal and verdict behind it. There is
//! no intermediate state such as "attempt closed but its marker still
//! selected" (spec 8.1).
//!
//! # The primitive
//!
//! [`derive_context`] is the internal host operation of spec 8.1. It takes a
//! [`TransitionDraft`], places the added entries after the basis, records the
//! actual preceding head and the retained basis (invariant 5), and validates
//! the result against the session state. The reducer validates the same
//! record again when the event is applied, so a journal that holds a
//! transition the validator refuses cannot be replayed into a state.
//!
//! The validator checks, before anything changes:
//!
//! - the expected head and the recorded preceding head (invariant 5);
//! - the class: an extend adds after the current head, and a cut-and-extend
//!   keeps a legal ancestor ([`LegalCut`], spec 4.4, 5.4);
//! - retention: every removed anchored entry whose anchor stays open is
//!   carried (spec 4.6, invariant 9);
//! - lifecycle correspondence in both directions: attempts that leave the
//!   derived stack are exactly the attempts closed, attempts that join it are
//!   exactly the fresh attempts opened, with parent links that match the
//!   nesting, and a succession marker is one closure and one opening (spec
//!   8.1, invariants 10, 11, 12);
//! - a disposition for each outstanding operation anchored to a closing
//!   attempt (spec 12.2, invariant 18);
//! - an accepted proposal and its verdict for every lifecycle change
//!   (spec 7, invariant 13).
//!
//! # The operations
//!
//! - [`enter`] appends an opening marker and the initial content, and opens
//!   a fresh attempt of a fresh scope (spec 8.2). When the scope was entered
//!   through a tool call, the first initial entry is the opening
//!   acknowledgment that answers the call while the attempt is open
//!   (spec 13.2).
//! - [`finish`] cuts back to the top attempt's resume point and adds a result
//!   entry for its outcome and the carry set (spec 8.2, 4.6).
//! - [`succeed`] appends a succession marker and the revised goal. The top
//!   attempt closes as superseded and a fresh attempt of a scope that revises
//!   its scope takes its place (spec 8.4).
//! - [`append`] adds content with no lifecycle change.
//! - [`crate::retry::retry`], [`crate::rewind::rewind`] and
//!   [`crate::fold::fold`] are the cut-and-extend operations of spec 8.5 and
//!   8.6. Their shape rules live in their own modules, and [`derive_context`]
//!   runs them through the same validator.
//!
//! Each returns the validated [`ContextTransition`] to commit. Committing it
//! and applying the event is the caller's business; this crate does no I/O.
//!
//! # Proposals and verdicts
//!
//! A lifecycle change carries a [`LifecycleDecision`]. Under the accept-all
//! approval mode the proposal and its verdict are embedded in the transition
//! (spec 7). Otherwise they are recorded first as `proposal.recorded` and
//! `proposal.verdict_recorded` events, and the transition names the proposal.
//! Either way both are recorded, and the reducer refuses a lifecycle change
//! without an accepting verdict.
//!
//! # Not yet here
//!
//! Continue fresh belongs to later work. The reducer refuses a
//! transition for those operations with [`TransitionError::Unsupported`]
//! until their rules are added. An unwind and a finish `through` an outer
//! attempt, which close several levels at once, are built and checked by
//! [`crate::unwind`] (#102).

pub mod region;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::carry::{CarryError, anchor_open};
use crate::cut::{CutError, LegalCut, ProtocolRules};
use crate::entry::{Anchor, ContextEntry, EntryBase, EntryBody, Retention};
use crate::id::{
    AttemptId, CheckpointId, EntryId, EpochId, IdGen, ObjectRef, OperationId, OutcomeId,
    ProjectionId, ProposalId, RevisionId, ScopeId, SessionId, SignalId,
};
use crate::operation::{OperationDisposition, OperationDispositionKind, OperationOwner};
use crate::outcome::{ContractResult, Outcome};
use crate::policy::TransitionCost;
use crate::proposal::{Decision, Proposal, ProposalKind, ProposalSurface, UnwindStep, Verdict};
use crate::refs::{EntryRef, EventRef};
use crate::revision::{ContextRevision, RevisionShapeError, Trigger};
use crate::scope::{AttemptClosure, ClosureDisposition, Execution, Scope, ScopeAttempt};
use crate::state::SessionState;
use crate::tree::{AttemptStack, EntryTree, Path, StackError, TreeError};
use crate::unwind::UnwindError;

/// The three classes of transition (spec 5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionClass {
    /// The current head plus one or more entries.
    Extend,
    /// A legal ancestor of the current head plus zero or more entries.
    CutAndExtend,
    /// A new epoch with a complete layout.
    Rebuild,
}

/// The semantic operation a transition performs (spec 3.3, 8.2).
///
/// A client reads this instead of inferring the meaning of a change to the
/// sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransitionOperation {
    /// Content added after the head, with no lifecycle change.
    #[serde(rename = "context.append")]
    Append,
    /// A capability entry added after the head.
    #[serde(rename = "capability.load")]
    LoadCapability,
    /// A fresh attempt opened by a marker and its initial content.
    #[serde(rename = "scope.enter")]
    Enter,
    /// The top attempt closed and replaced by its result.
    #[serde(rename = "scope.finish")]
    Finish,
    /// Attempts closed by a signal and its resolution (spec 8.3).
    #[serde(rename = "scope.unwind")]
    Unwind,
    /// The top attempt superseded in place by a successor (spec 8.4).
    #[serde(rename = "scope.succeed")]
    Succeed,
    /// The current attempt replaced by a fresh one and a handoff (spec 8.4).
    #[serde(rename = "scope.continue")]
    ContinueFresh,
    /// A new try at the same purpose (spec 8.5).
    #[serde(rename = "scope.retry")]
    Retry,
    /// A line of work pruned inside an open attempt (spec 8.6).
    #[serde(rename = "context.rewind")]
    Rewind,
    /// Finished work settled into a retroactive scope's result (spec 8.6).
    #[serde(rename = "context.fold")]
    Fold,
    /// A new epoch (spec 10.3).
    #[serde(rename = "epoch.rebuild")]
    Rebuild,
}

impl TransitionOperation {
    /// The class of transition the operation uses (spec 8.2).
    #[must_use]
    pub const fn class(self) -> TransitionClass {
        match self {
            Self::Append | Self::LoadCapability | Self::Enter | Self::Succeed => {
                TransitionClass::Extend
            }
            Self::Finish
            | Self::Unwind
            | Self::ContinueFresh
            | Self::Retry
            | Self::Rewind
            | Self::Fold => TransitionClass::CutAndExtend,
            Self::Rebuild => TransitionClass::Rebuild,
        }
    }

    /// The proposal kind that asks for the operation, when exactly one does
    /// (spec 7).
    #[must_use]
    pub const fn proposal_kind(self) -> Option<ProposalKind> {
        match self {
            Self::Enter => Some(ProposalKind::Enter),
            Self::Finish => Some(ProposalKind::Finish),
            Self::Unwind => Some(ProposalKind::Raise),
            Self::Succeed => Some(ProposalKind::Succeed),
            Self::Retry => Some(ProposalKind::Retry),
            Self::Rewind => Some(ProposalKind::Rewind),
            Self::Fold => Some(ProposalKind::Fold),
            Self::Append | Self::LoadCapability | Self::ContinueFresh | Self::Rebuild => None,
        }
    }

    /// Whether this version applies the operation.
    const fn is_supported(self) -> bool {
        matches!(
            self,
            Self::Append
                | Self::LoadCapability
                | Self::Enter
                | Self::Finish
                | Self::Unwind
                | Self::Succeed
                | Self::Retry
                | Self::Rewind
                | Self::Fold
                | Self::Rebuild
        )
    }
}

/// The proposal and verdict behind a lifecycle change (spec 7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LifecycleDecision {
    /// Both embedded in the transition. Used when every proposal is accepted
    /// by rule, as under the accept-all approval mode.
    Embedded {
        /// The proposal.
        proposal: Box<Proposal>,
        /// Its verdict.
        verdict: Box<Verdict>,
    },
    /// Recorded earlier as `proposal.recorded` and
    /// `proposal.verdict_recorded` events.
    Recorded {
        /// The proposal the transition carries out.
        proposal_id: ProposalId,
    },
    /// A raise, recorded earlier as `signal.raised`, and its resolution,
    /// recorded as `signal.resolved`, which plays the part of the verdict
    /// (spec 7, 8.3). Only an unwind carries one out.
    Signal {
        /// The signal the unwind carries out.
        signal_id: SignalId,
    },
}

/// The payload of `context.transition_committed` (spec 3.3, 8.1).
///
/// One committed transition: the accepted semantic operation and its actual
/// values. The revision records the actual preceding head and the retained
/// basis (invariant 5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextTransition {
    /// The semantic operation.
    pub operation: TransitionOperation,
    /// The class of transition.
    pub class: TransitionClass,
    /// Epoch, provenance and dispositions for a complete replacement layout (spec 10.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuild: Option<Box<crate::rebuild::Record>>,
    /// The new context revision.
    pub revision: ContextRevision,
    /// The added entries, in order. Their ids are `revision.added`. They
    /// include the carry set: copies of removed entries (spec 4.6).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<ContextEntry>,
    /// Scopes the transition introduces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<Scope>,
    /// Attempts the transition opens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opened: Vec<ScopeAttempt>,
    /// Attempts the transition closes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed: Vec<AttemptClosure>,
    /// Outcomes the transition records (spec 9.1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<Outcome>,
    /// The proposal and verdict behind a lifecycle change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<LifecycleDecision>,
    /// Why the transition happened now (spec 10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Trigger>,
    /// The checkpoint the cut was chosen by, when it was one (spec 15.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<CheckpointId>,
    /// What a cut-and-extend cost: the cache re-bill from the cut and the
    /// bound content no longer replayed (spec 4.5, 17). Estimated by the
    /// caller; the validator does not judge it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<TransitionCost>,
    /// The host's step for each attempt closed when several levels close at
    /// once, from the top of the stack outward (spec 8.3). Empty for every
    /// other transition.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unwind_steps: Vec<UnwindStep>,
}

impl ContextTransition {
    /// Whether the transition opens or closes an attempt.
    #[must_use]
    pub fn changes_lifecycle(&self) -> bool {
        !self.opened.is_empty() || !self.closed.is_empty()
    }
}

/// An entry for a transition to add, before the primitive places it.
///
/// The primitive fills in the epoch, the parent, and the defining event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEntry {
    /// The entry's id.
    pub id: EntryId,
    /// How long it stays in the live context (spec 4.6).
    pub retention: Retention,
    /// What it was copied from. Empty for an original entry.
    pub derived_from: Vec<EntryRef>,
    /// The kind and its fields.
    pub body: EntryBody,
}

impl NewEntry {
    /// An original entry with region retention.
    #[must_use]
    pub const fn new(id: EntryId, body: EntryBody) -> Self {
        Self {
            id,
            retention: Retention::Region,
            derived_from: Vec::new(),
            body,
        }
    }

    /// The same entry with another retention.
    #[must_use]
    pub const fn with_retention(mut self, retention: Retention) -> Self {
        self.retention = retention;
        self
    }
}

/// The input to [`derive_context`]: the primitive of spec 8.1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitionDraft {
    /// The revision the caller believes is selected. A mismatch is refused.
    pub expected_head: Option<RevisionId>,
    /// The new revision's id.
    pub revision_id: RevisionId,
    /// The semantic operation. Its class is the transition's class.
    pub operation: TransitionOperation,
    /// The last retained entry. For an extend, the current head entry.
    pub basis: Option<EntryId>,
    /// The entries to add after the basis, in order, carry included.
    pub added: Vec<NewEntry>,
    /// Scopes introduced.
    pub scopes: Vec<Scope>,
    /// Attempts opened.
    pub opened: Vec<ScopeAttempt>,
    /// Attempts closed.
    pub closed: Vec<AttemptClosure>,
    /// Outcomes recorded.
    pub outcomes: Vec<Outcome>,
    /// The proposal and verdict, for a lifecycle change.
    pub decision: Option<LifecycleDecision>,
    /// Why now.
    pub trigger: Option<Trigger>,
    /// The event the transition will be committed as.
    pub defined_by: EventRef,
}

/// Builds and validates one transition (spec 8.1).
///
/// The added entries are placed after `draft.basis` in the current epoch.
/// The revision records the selected revision as its preceding head and
/// `draft.basis` as its basis. `rules` judges protocol groups for a cut.
///
/// # Errors
///
/// Returns a [`TransitionError`] if the head is stale or the transition
/// would break a rule the reducer enforces. The state is not changed.
pub fn derive_context<R: ProtocolRules + ?Sized>(
    state: &SessionState,
    draft: TransitionDraft,
    rules: &R,
) -> Result<ContextTransition, TransitionError> {
    derive_with_steps(state, draft, Vec::new(), rules)
}

/// [`derive_context`], with the unwind steps of a transition that closes
/// several levels at once (spec 8.3).
pub(crate) fn derive_with_steps<R: ProtocolRules + ?Sized>(
    state: &SessionState,
    draft: TransitionDraft,
    unwind_steps: Vec<UnwindStep>,
    rules: &R,
) -> Result<ContextTransition, TransitionError> {
    if draft.expected_head != state.head_revision_id {
        return Err(TransitionError::StaleHead {
            expected: draft.expected_head,
            selected: state.head_revision_id,
        });
    }
    let live = state.context.live()?;
    let epoch_id = live.tree.epoch_id();
    let entries = place(epoch_id, draft.basis, draft.defined_by, draft.added);
    let added: Vec<EntryId> = entries.iter().map(ContextEntry::id).collect();
    let revision = ContextRevision {
        id: draft.revision_id,
        epoch_id,
        head: added.last().copied().or(draft.basis),
        previous_head: state.head_revision_id,
        basis: draft.basis,
        added,
        defined_by: draft.defined_by,
    };
    let transition = ContextTransition {
        operation: draft.operation,
        class: draft.operation.class(),
        rebuild: None,
        revision,
        entries,
        scopes: draft.scopes,
        opened: draft.opened,
        closed: draft.closed,
        outcomes: draft.outcomes,
        decision: draft.decision,
        trigger: draft.trigger,
        checkpoint: None,
        cost: None,
        unwind_steps,
    };
    check(state, &transition, rules)?;
    Ok(transition)
}

/// Places new entries after `after`, chaining each to the one before.
pub(crate) fn place(
    epoch_id: EpochId,
    after: Option<EntryId>,
    defined_by: EventRef,
    added: Vec<NewEntry>,
) -> Vec<ContextEntry> {
    let mut parent = after;
    added
        .into_iter()
        .map(|new| {
            let entry = ContextEntry {
                base: EntryBase {
                    id: new.id,
                    epoch_id,
                    parent,
                    retention: new.retention,
                    derived_from: new.derived_from,
                    defined_by,
                },
                body: new.body,
            };
            parent = Some(new.id);
            entry
        })
        .collect()
}

/// Content to append with no lifecycle change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Append {
    /// The revision the caller believes is selected.
    pub expected_head: Option<RevisionId>,
    /// The new revision's id.
    pub revision_id: RevisionId,
    /// The entries to add.
    pub added: Vec<NewEntry>,
    /// The event the transition will be committed as.
    pub defined_by: EventRef,
}

/// Appends content after the head (spec 8.2).
///
/// # Errors
///
/// See [`derive_context`].
pub fn append(state: &SessionState, command: Append) -> Result<ContextTransition, TransitionError> {
    append_as(state, command, TransitionOperation::Append)
}

/// Appends capability additions or removals as a `capability.load` transition (spec 11.1).
///
/// # Errors
///
/// Rejects a stale head or a sequence containing any other entry kind.
pub fn load_capability(
    state: &SessionState,
    command: Append,
) -> Result<ContextTransition, TransitionError> {
    append_as(state, command, TransitionOperation::LoadCapability)
}

fn append_as(
    state: &SessionState,
    command: Append,
    operation: TransitionOperation,
) -> Result<ContextTransition, TransitionError> {
    let basis = state.context.live()?.head.head_id();
    derive_context(
        state,
        TransitionDraft {
            expected_head: command.expected_head,
            revision_id: command.revision_id,
            operation,
            basis,
            added: command.added,
            scopes: Vec::new(),
            opened: Vec::new(),
            closed: Vec::new(),
            outcomes: Vec::new(),
            decision: None,
            trigger: None,
            defined_by: command.defined_by,
        },
        &Recorded,
    )
}

/// A request to enter a scope (spec 8.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enter {
    /// The revision the caller believes is selected.
    pub expected_head: Option<RevisionId>,
    /// The new revision's id.
    pub revision_id: RevisionId,
    /// The fresh scope. Its goal is immutable (spec 6.2).
    pub scope: Scope,
    /// The fresh attempt's id.
    pub attempt_id: AttemptId,
    /// The opening marker's id.
    pub marker_id: EntryId,
    /// Initial content after the marker. When the scope is entered through a
    /// tool call, the first is the opening acknowledgment: a content entry in
    /// the entering call's protocol group that carries the attempt's handle
    /// and the goal brief (spec 13.2).
    pub initial: Vec<NewEntry>,
    /// The accepted proposal and its verdict.
    pub decision: LifecycleDecision,
    /// Why now.
    pub trigger: Option<Trigger>,
    /// The event the transition will be committed as.
    pub defined_by: EventRef,
}

/// Enters a scope: an extend that adds an opening marker and the initial
/// content, and opens a fresh attempt nested in the top attempt (spec 8.2).
///
/// # Errors
///
/// See [`derive_context`].
pub fn enter(state: &SessionState, command: Enter) -> Result<ContextTransition, TransitionError> {
    let session_id = state.session_id.ok_or(TransitionError::NoSession)?;
    let live = state.context.live()?;
    let stack = live.head.stack()?;
    let mut added = vec![NewEntry::new(
        command.marker_id,
        EntryBody::ScopeOpen {
            attempt_id: command.attempt_id,
        },
    )];
    added.extend(command.initial);
    let attempt = ScopeAttempt {
        id: command.attempt_id,
        scope_id: command.scope.id(),
        parent_attempt_id: stack.top().map(|frame| frame.attempt_id),
        retry_of: None,
        continues: None,
        execution: Execution::Inline,
        opened_by: Some(EntryRef {
            session_id,
            entry_id: command.marker_id,
        }),
        covers: None,
        child_session_id: None,
        started_revision_id: command.revision_id,
        defined_by: command.defined_by,
    };
    derive_context(
        state,
        TransitionDraft {
            expected_head: command.expected_head,
            revision_id: command.revision_id,
            operation: TransitionOperation::Enter,
            basis: live.head.head_id(),
            added,
            scopes: vec![command.scope],
            opened: vec![attempt],
            closed: Vec::new(),
            outcomes: Vec::new(),
            decision: Some(command.decision),
            trigger: command.trigger,
            defined_by: command.defined_by,
        },
        &Recorded,
    )
}

/// A request to finish the top attempt (spec 8.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finish {
    /// The revision the caller believes is selected.
    pub expected_head: Option<RevisionId>,
    /// The new revision's id.
    pub revision_id: RevisionId,
    /// How the attempt ended: completed, failed, or abandoned.
    pub disposition: ClosureDisposition,
    /// Why, if there is more to say.
    pub reason_ref: Option<ObjectRef>,
    /// The attempt's outcome. No field is mandatory (spec 9.1).
    pub outcome: Outcome,
    /// The projection of the outcome the result entry shows.
    pub projection_id: ProjectionId,
    /// The result entry's id.
    pub result_entry_id: EntryId,
    /// A disposition for each outstanding operation anchored to the attempt
    /// (spec 12.2).
    pub operations: Vec<OperationDisposition>,
    /// The accepted proposal and its verdict.
    pub decision: LifecycleDecision,
    /// Why now.
    pub trigger: Option<Trigger>,
    /// The event the transition will be committed as.
    pub defined_by: EventRef,
}

/// Finishes the top attempt: a cut back to its resume point, then a result
/// entry for its outcome and the carry set (spec 8.2).
///
/// The carry set follows the anchored-retention rule (spec 4.6): every
/// removed entry anchored to the session, or to an attempt that stays open,
/// is copied after the result in its original order, with ids from `ids`.
/// The result entry answers the tool call that entered the scope, if one
/// did, in place of the acknowledgment the cut removes (spec 13.2).
///
/// # Errors
///
/// See [`derive_context`]. A finish with no open attempt is refused.
pub fn finish<R: ProtocolRules + ?Sized, G: IdGen>(
    state: &SessionState,
    command: Finish,
    rules: &R,
    ids: &G,
) -> Result<ContextTransition, TransitionError> {
    let session_id = state.session_id.ok_or(TransitionError::NoSession)?;
    let live = state.context.live()?;
    let stack = live.head.stack()?;
    let top = *stack.top().ok_or(TransitionError::NoOpenAttempt)?;
    let mut added = vec![NewEntry::new(
        command.result_entry_id,
        EntryBody::ScopeResult {
            represented_attempt_id: top.attempt_id,
            outcome_id: command.outcome.id,
            projection_id: command.projection_id,
        },
    )];
    let basis = live
        .head
        .prefix_through(top.resume_point)
        .ok_or(TransitionError::Tree(TreeError::ForeignPath))?;
    for removed in live.head.after(&basis).unwrap_or_default() {
        let Some(anchor) = removed.base.retention.anchor() else {
            continue;
        };
        if anchor != Anchor::Attempt(top.attempt_id) && anchor_open(anchor, &stack) {
            added.push(NewEntry {
                id: ids.next_id(),
                retention: removed.base.retention,
                derived_from: vec![EntryRef {
                    session_id,
                    entry_id: removed.id(),
                }],
                body: removed.body.clone(),
            });
        }
    }
    let closure = AttemptClosure {
        attempt_id: top.attempt_id,
        disposition: command.disposition,
        reason_ref: command.reason_ref,
        outcome_id: Some(command.outcome.id),
        operations: command.operations,
        defined_by: command.defined_by,
    };
    derive_context(
        state,
        TransitionDraft {
            expected_head: command.expected_head,
            revision_id: command.revision_id,
            operation: TransitionOperation::Finish,
            basis: top.resume_point,
            added,
            scopes: Vec::new(),
            opened: Vec::new(),
            closed: vec![closure],
            outcomes: vec![command.outcome],
            decision: Some(command.decision),
            trigger: command.trigger,
            defined_by: command.defined_by,
        },
        rules,
    )
}

/// A request to replace the top attempt's scope in place (spec 8.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Succeed {
    /// The revision the caller believes is selected.
    pub expected_head: Option<RevisionId>,
    /// The new revision's id.
    pub revision_id: RevisionId,
    /// The successor scope. It must revise the top attempt's scope; build it
    /// with [`Scope::successor`].
    pub successor: Scope,
    /// The successor attempt's id.
    pub attempt_id: AttemptId,
    /// The succession marker's id.
    pub marker_id: EntryId,
    /// The revised goal, added as content after the marker so the model
    /// sees it.
    pub revised_goal: NewEntry,
    /// Why the goal changed, if there is more to say.
    pub reason_ref: Option<ObjectRef>,
    /// A disposition for each outstanding operation anchored to the
    /// superseded attempt (spec 12.2), such as a transfer to the successor.
    pub operations: Vec<OperationDisposition>,
    /// The accepted proposal and its verdict.
    pub decision: LifecycleDecision,
    /// Why now.
    pub trigger: Option<Trigger>,
    /// The event the transition will be committed as.
    pub defined_by: EventRef,
}

/// Succeeds the top attempt in place: an extend that appends a succession
/// marker and the revised goal. The top attempt closes as superseded, and
/// its successor takes its place on the stack and inherits its resume point
/// (spec 8.4). Only the top attempt can be succeeded in place, so no open
/// descendant is left working under a replaced goal.
///
/// # Errors
///
/// See [`derive_context`]. A succession with no open attempt is refused.
pub fn succeed(
    state: &SessionState,
    command: Succeed,
) -> Result<ContextTransition, TransitionError> {
    let session_id = state.session_id.ok_or(TransitionError::NoSession)?;
    let live = state.context.live()?;
    let stack = live.head.stack()?;
    let top = *stack.top().ok_or(TransitionError::NoOpenAttempt)?;
    let parent = stack.frames().iter().rev().nth(1).map(|f| f.attempt_id);
    let added = vec![
        NewEntry::new(
            command.marker_id,
            EntryBody::ScopeSuccession {
                from_attempt_id: top.attempt_id,
                to_attempt_id: command.attempt_id,
            },
        ),
        command.revised_goal,
    ];
    let attempt = ScopeAttempt {
        id: command.attempt_id,
        scope_id: command.successor.id(),
        parent_attempt_id: parent,
        retry_of: None,
        continues: None,
        execution: Execution::Inline,
        opened_by: Some(EntryRef {
            session_id,
            entry_id: command.marker_id,
        }),
        covers: None,
        child_session_id: None,
        started_revision_id: command.revision_id,
        defined_by: command.defined_by,
    };
    let closure = AttemptClosure {
        attempt_id: top.attempt_id,
        disposition: ClosureDisposition::Superseded,
        reason_ref: command.reason_ref,
        outcome_id: None,
        operations: command.operations,
        defined_by: command.defined_by,
    };
    derive_context(
        state,
        TransitionDraft {
            expected_head: command.expected_head,
            revision_id: command.revision_id,
            operation: TransitionOperation::Succeed,
            basis: live.head.head_id(),
            added,
            scopes: vec![command.successor],
            opened: vec![attempt],
            closed: vec![closure],
            outcomes: Vec::new(),
            decision: Some(command.decision),
            trigger: command.trigger,
            defined_by: command.defined_by,
        },
        &Recorded,
    )
}

/// The protocol judgment the reducer uses: the one recorded at commit.
///
/// Whether a protocol group is complete is the adapter's rule, and it was
/// applied by [`derive_context`] when the transition was committed. Replay
/// performs no new inference (spec 3.5) and must not depend on which adapter
/// is active, so the reducer accepts every group as the committed transition
/// left it. Extending needs no protocol judgment at all (spec 4.4).
#[derive(Debug, Clone, Copy, Default)]
struct Recorded;

impl ProtocolRules for Recorded {
    fn group_complete(
        &self,
        _group: crate::id::ProtocolGroupId,
        _sequence: &[&ContextEntry],
    ) -> bool {
        true
    }
}

/// The context side of a session: the current epoch's entry tree and its
/// selected path, every committed revision, and the lifecycle records
/// transitions committed (spec 4, 5, 6, 7, 9).
///
/// Like everything in [`SessionState`], this is a projection of the journal.
#[derive(Debug, Clone, Default)]
pub struct ContextState {
    live: Option<LiveContext>,
    archived: BTreeMap<EpochId, std::sync::Arc<LiveContext>>,
    revisions: BTreeMap<RevisionId, ContextRevision>,
    closures: BTreeMap<AttemptId, AttemptClosure>,
    outcomes: BTreeMap<OutcomeId, Outcome>,
    proposals: BTreeMap<ProposalId, ProposalRecord>,
}

impl PartialEq for ContextState {
    fn eq(&self, other: &Self) -> bool {
        self.live == other.live
            && self.archived == other.archived
            && self.revisions == other.revisions
            && self.closures == other.closures
            && self.outcomes == other.outcomes
            && self.proposals == other.proposals
    }
}

impl Eq for ContextState {}

/// The current epoch's entries and the selected path through them.
#[derive(Debug, Clone)]
struct LiveContext {
    tree: EntryTree,
    head: Path,
}

impl PartialEq for LiveContext {
    fn eq(&self, other: &Self) -> bool {
        self.tree.epoch_id() == other.tree.epoch_id()
            && self.tree.len() == other.tree.len()
            && self.head == other.head
    }
}

/// A proposal, its verdict once decided, and the transition that carried it
/// out once committed (spec 7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalRecord {
    /// The proposal.
    pub proposal: Proposal,
    /// The latest verdict, if one has been recorded.
    pub verdict: Option<Verdict>,
    /// The transition that carried the proposal out, if one has.
    pub committed_by: Option<EventRef>,
}

impl ContextState {
    fn live(&self) -> Result<&LiveContext, TransitionError> {
        self.live.as_ref().ok_or(TransitionError::NoEpoch)
    }

    /// The current epoch's entry tree, once an epoch has started.
    #[must_use]
    pub fn tree(&self) -> Option<&EntryTree> {
        self.live.as_ref().map(|live| &live.tree)
    }

    /// The immutable tree of a recorded epoch, including previous epochs.
    #[must_use]
    pub fn epoch_tree(&self, epoch: EpochId) -> Option<&EntryTree> {
        self.tree()
            .filter(|t| t.epoch_id() == epoch)
            .or_else(|| self.archived.get(&epoch).map(|old| &old.tree))
    }

    /// The tree containing a session-local entry, including archived branches and epochs.
    #[must_use]
    pub fn tree_containing(&self, entry: EntryId) -> Option<&EntryTree> {
        self.tree().filter(|t| t.contains(entry)).or_else(|| {
            self.archived
                .values()
                .map(|old| &old.tree)
                .find(|tree| tree.contains(entry))
        })
    }

    /// The live context: the selected path in the current epoch.
    #[must_use]
    pub fn head(&self) -> Option<&Path> {
        self.live.as_ref().map(|live| &live.head)
    }

    /// The open attempts, derived from the live path (spec 4.7).
    ///
    /// # Errors
    ///
    /// Fails when no epoch has started, or when the path's markers do not
    /// derive a stack, which applied transitions never produce.
    pub fn stack(&self) -> Result<AttemptStack, TransitionError> {
        Ok(self.live()?.head.stack()?)
    }

    /// A committed revision.
    #[must_use]
    pub fn revision(&self, id: RevisionId) -> Option<&ContextRevision> {
        self.revisions.get(&id)
    }

    /// Every committed revision, by id.
    pub fn revisions(&self) -> impl Iterator<Item = &ContextRevision> {
        self.revisions.values()
    }

    /// The closure of an attempt, once it has closed.
    #[must_use]
    pub fn closure(&self, attempt_id: AttemptId) -> Option<&AttemptClosure> {
        self.closures.get(&attempt_id)
    }

    /// Whether an attempt has closed. A closed attempt is never reopened
    /// (invariant 11).
    #[must_use]
    pub fn is_closed(&self, attempt_id: AttemptId) -> bool {
        self.closures.contains_key(&attempt_id)
    }

    /// A recorded outcome.
    #[must_use]
    pub fn outcome(&self, id: OutcomeId) -> Option<&Outcome> {
        self.outcomes.get(&id)
    }

    /// All proposals recorded through this state's journal position, in
    /// ascending proposal ID order (spec 7, 16). Includes embedded decisions,
    /// proposals awaiting a verdict and rejections with no transition.
    /// Each record has the latest verdict at this position, if any.
    ///
    /// See [`SessionState::signals`] for raised signals and their resolutions.
    pub fn proposals(&self) -> impl ExactSizeIterator<Item = &ProposalRecord> {
        self.proposals.values()
    }

    /// A recorded proposal, with its verdict and commit.
    #[must_use]
    pub fn proposal(&self, id: ProposalId) -> Option<&ProposalRecord> {
        self.proposals.get(&id)
    }

    /// The proposal carried out by a committed transition, if it carried
    /// one. Its surface identifies scopes entered through a model tool call.
    #[must_use]
    pub fn proposal_committed_at(&self, at: EventRef) -> Option<&Proposal> {
        self.proposals
            .values()
            .find(|record| record.committed_by == Some(at))
            .map(|record| &record.proposal)
    }

    /// Starts an epoch: a new, empty tree, selected at its start.
    fn start_epoch(&mut self, epoch_id: EpochId) {
        let initial = LiveContext {
            tree: EntryTree::new(epoch_id),
            head: Path::empty(epoch_id),
        };
        if let Some(previous) = self.live.replace(initial) {
            self.archived
                .insert(previous.tree.epoch_id(), std::sync::Arc::new(previous));
        }
    }

    /// Records a proposal (`proposal.recorded`).
    pub(crate) fn record_proposal(&mut self, proposal: &Proposal) -> Result<(), TransitionError> {
        if self.proposals.contains_key(&proposal.id) {
            return Err(TransitionError::DuplicateProposal(proposal.id));
        }
        self.proposals.insert(
            proposal.id,
            ProposalRecord {
                proposal: proposal.clone(),
                verdict: None,
                committed_by: None,
            },
        );
        Ok(())
    }

    /// Records a verdict (`proposal.verdict_recorded`). A verdict that
    /// escalated can be followed by the decision of the authority above.
    pub(crate) fn record_verdict(&mut self, verdict: &Verdict) -> Result<(), TransitionError> {
        let record = self
            .proposals
            .get_mut(&verdict.proposal_id)
            .ok_or(TransitionError::UnknownProposal(verdict.proposal_id))?;
        if record
            .verdict
            .as_ref()
            .is_some_and(|v| v.decision != Decision::Escalate)
        {
            return Err(TransitionError::AlreadyDecided(verdict.proposal_id));
        }
        record.verdict = Some(verdict.clone());
        Ok(())
    }
}

/// Starts an epoch (`epoch.started`, spec 4.3): the session's current epoch,
/// with a new, empty entry tree selected at its start.
pub(crate) fn start_epoch(
    state: &mut SessionState,
    epoch: &crate::epoch::Epoch,
) -> Result<(), TransitionError> {
    // Old journals can describe an epoch boundary with an epoch.started event
    // followed by ordinary appends. Recover that history and retain its previous
    // tree. Current writers require the complete layout in one transition.
    if state.context.epoch_tree(epoch.id).is_some()
        || (state.epoch_id.is_some()
            && (epoch.rebuilt_from != state.head_revision_id
                || !matches!(
                    epoch.reason,
                    crate::epoch::EpochReason::Rebuild | crate::epoch::EpochReason::PreambleChange
                )))
    {
        return Err(TransitionError::Malformed {
            operation: TransitionOperation::Rebuild,
            reason: "invalid legacy epoch boundary",
        });
    }
    state.epoch_id = Some(epoch.id);
    state.context.start_epoch(epoch.id);
    Ok(())
}

/// How the validated transition changes the tree.
enum Plan {
    Extend,
    Cut(LegalCut),
    Rebuild(LiveContext),
}

/// Applies a committed transition to `state` (spec 8.1). Called by the
/// reducer for `context.transition_committed`.
///
/// Every check runs before the first change, so a refused transition leaves
/// the state unchanged.
pub(crate) fn apply_transition(
    state: &mut SessionState,
    transition: &ContextTransition,
    at: EventRef,
) -> Result<(), TransitionError> {
    let revision = &transition.revision;
    if revision.defined_by != at || transition.entries.iter().any(|e| e.base.defined_by != at) {
        return Err(TransitionError::DefinedElsewhere);
    }
    let plan = check(state, transition, &Recorded)?;

    let live = state
        .context
        .live
        .as_mut()
        .ok_or(TransitionError::NoEpoch)?;
    match plan {
        Plan::Extend => live.head = live.tree.extend(&live.head, transition.entries.clone())?,
        Plan::Cut(cut) => live.head = live.tree.cut_and_extend(cut)?,
        Plan::Rebuild(new) => {
            let previous = std::mem::replace(live, new);
            state.epoch_id = Some(revision.epoch_id);
            state
                .context
                .archived
                .insert(previous.tree.epoch_id(), std::sync::Arc::new(previous));
        }
    }

    for scope in &transition.scopes {
        state.scopes.insert(scope.clone());
    }
    for attempt in &transition.opened {
        state.attempts.insert(attempt.clone());
    }
    for closure in &transition.closed {
        for disposition in &closure.operations {
            if let Some(record) = state.operations.get_mut(disposition.operation_id) {
                crate::apply::apply_disposition(record, disposition);
            }
        }
        state
            .context
            .closures
            .insert(closure.attempt_id, closure.clone());
    }
    for outcome in &transition.outcomes {
        state.context.outcomes.insert(outcome.id, outcome.clone());
    }
    match &transition.decision {
        Some(LifecycleDecision::Embedded { proposal, verdict }) => {
            state.context.proposals.insert(
                proposal.id,
                ProposalRecord {
                    proposal: (**proposal).clone(),
                    verdict: Some((**verdict).clone()),
                    committed_by: Some(at),
                },
            );
        }
        Some(LifecycleDecision::Recorded { proposal_id }) => {
            if let Some(record) = state.context.proposals.get_mut(proposal_id) {
                record.committed_by = Some(at);
            }
        }
        Some(LifecycleDecision::Signal { signal_id }) => {
            state.signals.mark_carried_out(*signal_id, at);
        }
        None => {}
    }
    state
        .context
        .revisions
        .insert(revision.id, revision.clone());
    state.head_revision_id = Some(revision.id);
    Ok(())
}

/// Validates a transition against the state without changing anything.
pub(crate) fn validate_transition<R: ProtocolRules + ?Sized>(
    state: &SessionState,
    transition: &ContextTransition,
    rules: &R,
) -> Result<(), TransitionError> {
    check(state, transition, rules).map(|_| ())
}

fn check_revision(
    state: &SessionState,
    transition: &ContextTransition,
) -> Result<(), TransitionError> {
    let revision = &transition.revision;
    if state.context.revisions.contains_key(&revision.id) {
        return Err(TransitionError::DuplicateRevision(revision.id));
    }
    if let Some(entry) = transition
        .entries
        .iter()
        .find(|e| state.context.tree_containing(e.id()).is_some())
    {
        return Err(TreeError::DuplicateEntry { entry: entry.id() }.into());
    }
    revision.check_shape()?;
    if transition
        .entries
        .iter()
        .map(ContextEntry::id)
        .ne(revision.added.iter().copied())
    {
        return Err(TransitionError::EntriesMismatch);
    }
    // Invariant 5: the actual preceding head.
    if revision.previous_head != state.head_revision_id {
        return Err(TransitionError::StaleHead {
            expected: revision.previous_head,
            selected: state.head_revision_id,
        });
    }

    Ok(())
}

fn check<R: ProtocolRules + ?Sized>(
    state: &SessionState,
    transition: &ContextTransition,
    rules: &R,
) -> Result<Plan, TransitionError> {
    let operation = transition.operation;
    if !operation.is_supported() {
        return Err(TransitionError::Unsupported(operation));
    }
    if transition.class != operation.class() {
        return Err(TransitionError::ClassMismatch {
            operation,
            class: transition.class,
        });
    }
    let session_id = state.session_id.ok_or(TransitionError::NoSession)?;
    let live = state.context.live()?;
    let revision = &transition.revision;
    if transition.rebuild.is_some() != (operation == TransitionOperation::Rebuild) {
        return Err(TransitionError::Malformed {
            operation,
            reason: "epoch record must accompany exactly a rebuild",
        });
    }
    if operation != TransitionOperation::Rebuild && revision.epoch_id != live.tree.epoch_id() {
        return Err(TransitionError::WrongEpoch {
            expected: live.tree.epoch_id(),
            found: revision.epoch_id,
        });
    }
    check_revision(state, transition)?;

    let before = live.head.stack()?;
    let (plan, after) = match transition.class {
        TransitionClass::Extend => {
            if revision.basis != live.head.head_id() {
                return Err(TransitionError::BasisNotHead {
                    basis: revision.basis,
                    head: live.head.head_id(),
                });
            }
            if transition.entries.is_empty() {
                return Err(TreeError::NothingAdded.into());
            }
            live.tree.check_added(&live.head, &transition.entries)?;
            let mut after = before.clone();
            for entry in &transition.entries {
                after.apply(entry)?;
            }
            (Plan::Extend, after)
        }
        TransitionClass::CutAndExtend => {
            let cut = LegalCut::validate(
                &live.tree,
                &live.head,
                revision.basis,
                transition.entries.clone(),
                rules,
            )?;
            cut.check_carry(&[])?;
            let after = cut.stack().clone();
            (Plan::Cut(cut), after)
        }
        TransitionClass::Rebuild => {
            let (tree, head) = crate::rebuild::validate(state, transition, &before, rules)?;
            let after = head.stack()?;
            (Plan::Rebuild(LiveContext { tree, head }), after)
        }
    };

    // A transition that closes several levels at once has the shape rules
    // of spec 8.3; `check_operation` covers the rest.
    if crate::unwind::closes_several_levels(transition) {
        crate::unwind::check_collapse(state, transition, &before)?;
    } else {
        crate::unwind::check_no_steps(transition)?;
        check_operation(state, transition, &before)?;
    }
    if let Plan::Cut(cut) = &plan {
        match operation {
            TransitionOperation::Retry => crate::retry::check(state, transition, cut)?,
            TransitionOperation::Rewind => crate::rewind::check(state, transition, cut)?,
            TransitionOperation::Fold => crate::fold::check(state, transition, cut)?,
            _ => {}
        }
    }
    check_lifecycle(state, session_id, transition, &before, &after)?;
    check_decision(state, transition)?;
    Ok(plan)
}

/// Lifecycle correspondence in both directions (spec 8.1, invariants 10,
/// 11, 12, 18).
#[expect(
    clippy::too_many_lines,
    reason = "one check per spec rule, in spec order"
)]
fn check_lifecycle(
    state: &SessionState,
    session_id: SessionId,
    transition: &ContextTransition,
    before: &AttemptStack,
    after: &AttemptStack,
) -> Result<(), TransitionError> {
    let before_ids: BTreeSet<AttemptId> = before.attempt_ids().into_iter().collect();
    let after_ids: BTreeSet<AttemptId> = after.attempt_ids().into_iter().collect();
    let left: BTreeSet<AttemptId> = before_ids.difference(&after_ids).copied().collect();
    let joined: BTreeSet<AttemptId> = after_ids.difference(&before_ids).copied().collect();

    let mut closed = BTreeSet::new();
    for closure in &transition.closed {
        if !closed.insert(closure.attempt_id) {
            return Err(TransitionError::ClosuresMismatch {
                left: left.into_iter().collect(),
                closed: transition.closed.iter().map(|c| c.attempt_id).collect(),
            });
        }
    }
    let mut opened = BTreeSet::new();
    for attempt in &transition.opened {
        if state.attempts.get(attempt.id).is_some() || !opened.insert(attempt.id) {
            return Err(TransitionError::Reopened(attempt.id));
        }
    }
    // A retroactive attempt opens and closes in one transition and is never
    // on the stack (spec 8.2, 8.6). Only a fold creates one; its shape is
    // checked by `crate::fold`.
    let retroactive: BTreeSet<AttemptId> = opened.intersection(&closed).copied().collect();
    if !retroactive.is_empty() && transition.operation != TransitionOperation::Fold {
        return Err(TransitionError::Malformed {
            operation: transition.operation,
            reason: "opens and closes an attempt in one transition",
        });
    }
    let closed_live: BTreeSet<AttemptId> = closed.difference(&retroactive).copied().collect();
    if closed_live != left {
        return Err(TransitionError::ClosuresMismatch {
            left: left.into_iter().collect(),
            closed: closed_live.into_iter().collect(),
        });
    }
    let opened_live: BTreeSet<AttemptId> = opened.difference(&retroactive).copied().collect();
    if opened_live != joined {
        return Err(TransitionError::OpeningsMismatch {
            joined: joined.into_iter().collect(),
            opened: opened_live.into_iter().collect(),
        });
    }

    let mut new_scopes = BTreeSet::new();
    for scope in &transition.scopes {
        if state.scopes.get(scope.id()).is_some() || !new_scopes.insert(scope.id()) {
            return Err(TransitionError::DuplicateScope(scope.id()));
        }
    }
    let scope_of = |attempt: AttemptId| -> Option<ScopeId> {
        state.attempts.get(attempt).map(|a| a.scope_id).or_else(|| {
            transition
                .opened
                .iter()
                .find(|a| a.id == attempt)
                .map(|a| a.scope_id)
        })
    };
    let find_scope = |id: ScopeId| -> Option<&Scope> {
        state
            .scopes
            .get(id)
            .or_else(|| transition.scopes.iter().find(|s| s.id() == id))
    };

    let frames = after.frames();
    for attempt in &transition.opened {
        if find_scope(attempt.scope_id).is_none() {
            return Err(TransitionError::UnknownScope(attempt.scope_id));
        }
        if retroactive.contains(&attempt.id) {
            continue;
        }
        let position = frames
            .iter()
            .position(|frame| frame.attempt_id == attempt.id)
            .ok_or(TransitionError::Reopened(attempt.id))?;
        let parent = position.checked_sub(1).map(|p| frames[p].attempt_id);
        let marker = EntryRef {
            session_id,
            entry_id: frames[position].marker,
        };
        if attempt.parent_attempt_id != parent
            || attempt.execution != Execution::Inline
            || attempt.opened_by != Some(marker)
            || attempt.started_revision_id != transition.revision.id
            || attempt.covers.is_some()
            || attempt.child_session_id.is_some()
            // Retry provenance is checked by `crate::retry`.
            || (attempt.retry_of.is_some() && transition.operation != TransitionOperation::Retry)
            || (attempt.continues.is_some() && transition.operation != TransitionOperation::Rebuild)
        {
            return Err(TransitionError::MalformedAttempt(attempt.id));
        }
    }

    for closure in &transition.closed {
        // Invariant 18.
        let required: BTreeSet<OperationId> = state
            .operations
            .outstanding_anchored_to(closure.attempt_id)
            .map(|record| record.id)
            .collect();
        let given: Vec<OperationId> = closure.operations.iter().map(|d| d.operation_id).collect();
        let given_set: BTreeSet<OperationId> = given.iter().copied().collect();
        if given_set.len() != given.len() || given_set != required {
            return Err(TransitionError::OperationDispositions {
                attempt: closure.attempt_id,
                required: required.into_iter().collect(),
                given,
            });
        }
        // Spec 12.2: retaining or transferring moves the anchor, to an owner
        // that outlives the closure.
        for disposition in &closure.operations {
            let moves = matches!(
                disposition.disposition,
                OperationDispositionKind::Retained | OperationDispositionKind::Transferred
            );
            let survives = match disposition.new_owner {
                Some(OperationOwner::Attempt(owner)) => after.is_open(owner),
                Some(OperationOwner::Session(_)) => true,
                None => false,
            };
            if moves && !survives {
                return Err(TransitionError::OwnerNotOpen {
                    attempt: closure.attempt_id,
                    operation: disposition.operation_id,
                });
            }
        }
        if let Some(outcome_id) = closure.outcome_id
            && !transition
                .outcomes
                .iter()
                .any(|o| o.id == outcome_id && o.attempt_id == closure.attempt_id)
        {
            return Err(TransitionError::UnknownOutcome(outcome_id));
        }
    }

    let mut outcome_ids = BTreeSet::new();
    for outcome in &transition.outcomes {
        if state.context.outcomes.contains_key(&outcome.id) || !outcome_ids.insert(outcome.id) {
            return Err(TransitionError::DuplicateOutcome(outcome.id));
        }
        if !closed.contains(&outcome.attempt_id) {
            return Err(TransitionError::OutcomeForOpenAttempt(outcome.attempt_id));
        }
    }

    for entry in &transition.entries {
        match entry.body {
            EntryBody::ScopeResult {
                represented_attempt_id,
                outcome_id,
                projection_id,
            } if !entry.base.is_copy() => {
                if !closed.contains(&represented_attempt_id) {
                    return Err(TransitionError::OutcomeForOpenAttempt(
                        represented_attempt_id,
                    ));
                }
                let outcome = transition
                    .outcomes
                    .iter()
                    .find(|o| o.id == outcome_id && o.attempt_id == represented_attempt_id)
                    .ok_or(TransitionError::UnknownOutcome(outcome_id))?;
                if !outcome.projections.iter().any(|p| p.id == projection_id) {
                    return Err(TransitionError::UnknownProjection(projection_id));
                }
            }
            EntryBody::ScopeSuccession {
                from_attempt_id,
                to_attempt_id,
            } => {
                let superseded = transition.closed.iter().any(|c| {
                    c.attempt_id == from_attempt_id
                        && c.disposition == ClosureDisposition::Superseded
                });
                if !superseded || !opened.contains(&to_attempt_id) {
                    return Err(TransitionError::MalformedSuccession {
                        from: from_attempt_id,
                        to: to_attempt_id,
                    });
                }
                let old_scope = scope_of(from_attempt_id);
                let revises = scope_of(to_attempt_id)
                    .and_then(find_scope)
                    .and_then(Scope::revises);
                if old_scope.is_none() || revises != old_scope {
                    return Err(TransitionError::NotARevision {
                        from: from_attempt_id,
                        to: to_attempt_id,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// An unmet contract rejects the proposal before its attempt can close
/// (spec 9.4). Each operation decides whether it requires an outcome.
pub(crate) fn check_contract(outcome: &Outcome) -> Result<(), TransitionError> {
    match outcome.contract_check.as_ref().map(|check| check.result) {
        None | Some(ContractResult::Met | ContractResult::Waived) => Ok(()),
        Some(ContractResult::Unmet) => Err(TransitionError::ContractUnmet(outcome.id)),
    }
}

/// The shape each supported operation must have (spec 8.2, 8.4).
#[expect(
    clippy::too_many_lines,
    reason = "one check per spec rule, in spec order"
)]
fn check_operation(
    state: &SessionState,
    transition: &ContextTransition,
    before: &AttemptStack,
) -> Result<(), TransitionError> {
    let operation = transition.operation;
    let malformed = |reason: &'static str| TransitionError::Malformed { operation, reason };
    let entries = &transition.entries;
    let structural = |entry: &&ContextEntry| {
        entry.body.is_scope_marker()
            || (matches!(entry.body, EntryBody::ScopeResult { .. }) && !entry.base.is_copy())
    };
    match operation {
        TransitionOperation::Append | TransitionOperation::LoadCapability => {
            if transition.changes_lifecycle()
                || !transition.scopes.is_empty()
                || !transition.outcomes.is_empty()
                || entries.iter().any(|e| structural(&e))
            {
                return Err(malformed("adds lifecycle structure"));
            }
            if operation == TransitionOperation::LoadCapability
                && !entries
                    .iter()
                    .all(|e| matches!(e.body, EntryBody::Capability { .. }))
            {
                return Err(malformed("adds an entry that is not a capability"));
            }
        }
        TransitionOperation::Enter => {
            let [attempt] = transition.opened.as_slice() else {
                return Err(malformed("must open exactly one attempt"));
            };
            if !transition.closed.is_empty() || !transition.outcomes.is_empty() {
                return Err(malformed("must close nothing"));
            }
            if !matches!(entries.first().map(|e| &e.body),
                Some(EntryBody::ScopeOpen { attempt_id }) if *attempt_id == attempt.id)
                || entries.iter().skip(1).any(|e| structural(&e))
            {
                return Err(malformed(
                    "must add its opening marker first and no other structure",
                ));
            }
            if decision_proposal_surface(state, transition) == Some(ProposalSurface::ToolCall)
                && !matches!(
                    entries.get(1).map(|e| &e.body),
                    Some(EntryBody::Content {
                        protocol_group_id: Some(_),
                        ..
                    })
                )
            {
                return Err(malformed(
                    "entered through a tool call, so the opening acknowledgment must follow the marker",
                ));
            }
        }
        TransitionOperation::Finish => {
            let top = before.top().ok_or(TransitionError::NoOpenAttempt)?;
            let [closure] = transition.closed.as_slice() else {
                return Err(malformed("must close exactly the top attempt"));
            };
            if closure.attempt_id != top.attempt_id {
                return Err(malformed("must close exactly the top attempt"));
            }
            if !transition.opened.is_empty() || !transition.scopes.is_empty() {
                return Err(malformed("must open nothing"));
            }
            if !matches!(
                closure.disposition,
                ClosureDisposition::Completed
                    | ClosureDisposition::Failed
                    | ClosureDisposition::Abandoned
            ) {
                return Err(malformed("must close as completed, failed, or abandoned"));
            }
            if transition.revision.basis != top.resume_point {
                return Err(malformed("must cut back to the attempt's resume point"));
            }
            let [outcome] = transition.outcomes.as_slice() else {
                return Err(malformed("must record exactly one outcome"));
            };
            if closure.outcome_id != Some(outcome.id) {
                return Err(malformed("must close with its outcome"));
            }
            check_contract(outcome)?;
            if !matches!(entries.first().map(|e| &e.body),
                Some(EntryBody::ScopeResult { represented_attempt_id, .. })
                    if *represented_attempt_id == top.attempt_id)
                || !entries.iter().skip(1).all(|e| e.base.is_copy())
            {
                return Err(malformed(
                    "must add its result entry and then only carried copies",
                ));
            }
        }
        TransitionOperation::Succeed => {
            let top = before.top().ok_or(TransitionError::NoOpenAttempt)?;
            let ([closure], [attempt]) =
                (transition.closed.as_slice(), transition.opened.as_slice())
            else {
                return Err(malformed("must close one attempt and open its successor"));
            };
            if closure.attempt_id != top.attempt_id {
                return Err(malformed("applies to the top attempt only"));
            }
            if closure.outcome_id.is_some() || !transition.outcomes.is_empty() {
                return Err(malformed("records no outcome"));
            }
            if !matches!(entries.first().map(|e| &e.body),
                Some(EntryBody::ScopeSuccession { from_attempt_id, to_attempt_id })
                    if *from_attempt_id == top.attempt_id && *to_attempt_id == attempt.id)
                || !matches!(
                    entries.get(1).map(|e| &e.body),
                    Some(EntryBody::Content { .. })
                )
                || entries.iter().skip(1).any(|e| structural(&e))
            {
                return Err(malformed(
                    "must add its succession marker, then the revised goal as content",
                ));
            }
        }
        // Checked against the cut by `crate::retry`, `crate::rewind` and
        // `crate::fold`.
        TransitionOperation::Retry
        | TransitionOperation::Rewind
        | TransitionOperation::Fold
        | TransitionOperation::Rebuild => {}
        TransitionOperation::Unwind | TransitionOperation::ContinueFresh => {
            return Err(TransitionError::Unsupported(operation));
        }
    }
    Ok(())
}

/// The surface of the proposal behind the transition, whether it is embedded
/// or was recorded earlier.
fn decision_proposal_surface(
    state: &SessionState,
    transition: &ContextTransition,
) -> Option<ProposalSurface> {
    match &transition.decision {
        Some(LifecycleDecision::Embedded { proposal, .. }) => Some(proposal.surface),
        Some(LifecycleDecision::Recorded { proposal_id }) => state
            .context
            .proposal(*proposal_id)
            .map(|record| record.proposal.surface),
        Some(LifecycleDecision::Signal { .. }) | None => None,
    }
}

/// Every lifecycle change has a recorded, accepted proposal (spec 7,
/// invariant 13).
fn check_decision(
    state: &SessionState,
    transition: &ContextTransition,
) -> Result<(), TransitionError> {
    // A rewind is a proposal even when it closes nothing (spec 7, 8.6).
    let needs_decision =
        transition.changes_lifecycle() || transition.operation.proposal_kind().is_some();
    let Some(decision) = &transition.decision else {
        if needs_decision {
            return Err(TransitionError::MissingDecision);
        }
        return Ok(());
    };
    if !needs_decision {
        return Err(TransitionError::UnexpectedDecision);
    }
    let (proposal, verdict) = match decision {
        LifecycleDecision::Embedded { proposal, verdict } => {
            if state.context.proposals.contains_key(&proposal.id) {
                return Err(TransitionError::DuplicateProposal(proposal.id));
            }
            (&**proposal, &**verdict)
        }
        // The signal and its resolution are checked with the unwind itself.
        LifecycleDecision::Signal { .. } => {
            if transition.operation != TransitionOperation::Unwind {
                return Err(UnwindError::SignalOutsideUnwind.into());
            }
            return Ok(());
        }
        LifecycleDecision::Recorded { proposal_id } => {
            let record = state
                .context
                .proposals
                .get(proposal_id)
                .ok_or(TransitionError::UnknownProposal(*proposal_id))?;
            if record.committed_by.is_some() {
                return Err(TransitionError::AlreadyCommitted(*proposal_id));
            }
            let verdict = record
                .verdict
                .as_ref()
                .ok_or(TransitionError::NotAccepted(*proposal_id))?;
            (&record.proposal, verdict)
        }
    };
    if verdict.proposal_id != proposal.id
        || !matches!(
            verdict.decision,
            Decision::Accept | Decision::AcceptModified
        )
    {
        return Err(TransitionError::NotAccepted(proposal.id));
    }
    if let Some(kind) = transition.operation.proposal_kind()
        && proposal.kind != kind
    {
        return Err(TransitionError::WrongProposalKind {
            expected: kind,
            found: proposal.kind,
        });
    }
    // A rewind or fold names the attempt it runs in, which it does not
    // close; `crate::rewind` and `crate::fold` check that target.
    let names_closed = !matches!(
        transition.operation,
        TransitionOperation::Rewind | TransitionOperation::Fold
    );
    if let (true, Some(target), [closure, ..]) = (
        names_closed,
        proposal.attempt_id,
        transition.closed.as_slice(),
    ) && target != closure.attempt_id
    {
        return Err(TransitionError::WrongProposalTarget {
            proposal: target,
            closed: closure.attempt_id,
        });
    }
    Ok(())
}

/// Why a transition was refused. The state is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransitionError {
    /// No event has named the session yet.
    #[error("no session: no event has been applied")]
    NoSession,
    /// No epoch has started, so there is no context to change.
    #[error("no epoch has started")]
    NoEpoch,
    /// The operation's rules are not in this version yet.
    #[error("`{0:?}` transitions are not supported yet")]
    Unsupported(TransitionOperation),
    /// The class does not match the operation's class (spec 8.2).
    #[error("`{operation:?}` is not a `{class:?}` transition")]
    ClassMismatch {
        /// The operation.
        operation: TransitionOperation,
        /// The recorded class.
        class: TransitionClass,
    },
    /// The revision belongs to another epoch.
    #[error("revision is in epoch {found}, but the current epoch is {expected}")]
    WrongEpoch {
        /// The current epoch.
        expected: EpochId,
        /// The revision's epoch.
        found: EpochId,
    },
    /// A revision with this id was already committed.
    #[error("revision {0} was already committed")]
    DuplicateRevision(RevisionId),
    /// The revision's head and added entries are inconsistent.
    #[error(transparent)]
    Shape(#[from] RevisionShapeError),
    /// The entries do not match the revision's `added` list.
    #[error("the transition's entries do not match its revision's added entries")]
    EntriesMismatch,
    /// The revision or an entry names a different defining event.
    #[error("the transition's records name a different defining event")]
    DefinedElsewhere,
    /// The expected or recorded preceding head is not the selected revision
    /// (invariant 5, spec 14.3).
    #[error("expected head {expected:?}, but {selected:?} is selected")]
    StaleHead {
        /// The head the transition was built against.
        expected: Option<RevisionId>,
        /// The selected revision.
        selected: Option<RevisionId>,
    },
    /// An extend's basis is not the current head entry.
    #[error("an extend's basis {basis:?} must be the head {head:?}")]
    BasisNotHead {
        /// The recorded basis.
        basis: Option<EntryId>,
        /// The current head entry.
        head: Option<EntryId>,
    },
    /// The entry tree refused the change.
    #[error(transparent)]
    Tree(#[from] TreeError),
    /// The cut is not legal (spec 4.4, 5.4).
    #[error(transparent)]
    Cut(#[from] CutError),
    /// An anchored entry would leave uncarried (spec 4.6, invariant 9).
    #[error(transparent)]
    Carry(#[from] CarryError),
    /// There is no open attempt to finish or succeed.
    #[error("no attempt is open")]
    NoOpenAttempt,
    /// The attempts closed are not exactly the attempts that leave the
    /// derived stack (spec 8.1, invariant 12).
    #[error("attempts {left:?} leave the stack, but {closed:?} are closed")]
    ClosuresMismatch {
        /// The attempts that leave the stack.
        left: Vec<AttemptId>,
        /// The attempts the transition closes.
        closed: Vec<AttemptId>,
    },
    /// The attempts opened are not exactly the attempts that join the
    /// derived stack (spec 8.1, invariant 12).
    #[error("attempts {joined:?} join the stack, but {opened:?} are opened")]
    OpeningsMismatch {
        /// The attempts that join the stack.
        joined: Vec<AttemptId>,
        /// The attempts the transition opens.
        opened: Vec<AttemptId>,
    },
    /// An opened attempt's id was used before. A closed attempt is never
    /// reopened under its old id (invariant 11).
    #[error("attempt {0} already exists")]
    Reopened(AttemptId),
    /// An opened attempt's record does not match its place on the stack:
    /// its parent, its marker, its starting revision, or its execution.
    #[error("attempt {0} does not match its place on the stack")]
    MalformedAttempt(AttemptId),
    /// A scope with this id already exists. A goal is never changed; it is
    /// replaced (invariant 11).
    #[error("scope {0} already exists")]
    DuplicateScope(ScopeId),
    /// An opened attempt names a scope that does not exist.
    #[error("scope {0} does not exist")]
    UnknownScope(ScopeId),
    /// A closure's operation dispositions do not cover exactly the
    /// outstanding operations anchored to the attempt (invariant 18).
    #[error("closing {attempt} needs dispositions for {required:?}, got {given:?}")]
    OperationDispositions {
        /// The closing attempt.
        attempt: AttemptId,
        /// The outstanding operations anchored to it.
        required: Vec<OperationId>,
        /// The operations the closure gives dispositions for.
        given: Vec<OperationId>,
    },
    /// A retained or transferred operation names no owner, or an attempt
    /// that is not open after the transition, so its anchor would not move
    /// (spec 12.2).
    #[error(
        "operation {operation}, retained or transferred by closing {attempt}, needs an owner that stays open"
    )]
    OwnerNotOpen {
        /// The closing attempt.
        attempt: AttemptId,
        /// The operation.
        operation: OperationId,
    },
    /// An outcome or result names an outcome the transition does not
    /// record for that attempt.
    #[error("outcome {0} is not recorded for the attempt")]
    UnknownOutcome(OutcomeId),
    /// A result names a projection its outcome does not have.
    #[error("projection {0} is not one of the outcome's projections")]
    UnknownProjection(ProjectionId),
    /// An outcome with this id was already recorded.
    #[error("outcome {0} was already recorded")]
    DuplicateOutcome(OutcomeId),
    /// An outcome or result is for an attempt the transition does not close.
    #[error("attempt {0} is not closed by this transition")]
    OutcomeForOpenAttempt(AttemptId),
    /// A succession marker without a superseded closure and an opening.
    #[error("succession from {from} to {to} needs a superseded closure and an opening")]
    MalformedSuccession {
        /// The attempt replaced.
        from: AttemptId,
        /// The successor.
        to: AttemptId,
    },
    /// The successor's scope does not revise the replaced attempt's scope
    /// (spec 6.2, 8.4).
    #[error("the scope of {to} does not revise the scope of {from}")]
    NotARevision {
        /// The attempt replaced.
        from: AttemptId,
        /// The successor.
        to: AttemptId,
    },
    /// The transition does not have the shape its operation requires.
    #[error("`{operation:?}` {reason}")]
    Malformed {
        /// The operation.
        operation: TransitionOperation,
        /// What is wrong.
        reason: &'static str,
    },
    /// The outcome does not meet its contract, so the finish is a rejected
    /// proposal, not a closure (spec 9.4).
    #[error("outcome {0} does not meet its contract")]
    ContractUnmet(OutcomeId),
    /// A lifecycle change has no proposal and verdict (invariant 13).
    #[error("a lifecycle change needs a proposal and an accepting verdict")]
    MissingDecision,
    /// A decision on a transition that changes no lifecycle.
    #[error("a transition with no lifecycle change carries no proposal")]
    UnexpectedDecision,
    /// A proposal with this id was already recorded.
    #[error("proposal {0} was already recorded")]
    DuplicateProposal(ProposalId),
    /// No proposal with this id was recorded.
    #[error("proposal {0} was never recorded")]
    UnknownProposal(ProposalId),
    /// The proposal already has a final verdict.
    #[error("proposal {0} was already decided")]
    AlreadyDecided(ProposalId),
    /// The proposal was already carried out by a transition.
    #[error("proposal {0} was already carried out")]
    AlreadyCommitted(ProposalId),
    /// The proposal has no accepting verdict.
    #[error("proposal {0} was not accepted")]
    NotAccepted(ProposalId),
    /// The proposal asks for another operation.
    #[error("the transition needs a `{expected:?}` proposal, not `{found:?}`")]
    WrongProposalKind {
        /// The kind the operation needs.
        expected: ProposalKind,
        /// The proposal's kind.
        found: ProposalKind,
    },
    /// The proposal names another attempt than the one the transition closes.
    #[error("the proposal targets {proposal}, but the transition closes {closed}")]
    WrongProposalTarget {
        /// The attempt the proposal names.
        proposal: AttemptId,
        /// The attempt the transition closes.
        closed: AttemptId,
    },
    /// A signal, its resolution, or an unwind was refused (spec 8.3).
    #[error(transparent)]
    Unwind(#[from] UnwindError),
}

impl From<StackError> for TransitionError {
    fn from(error: StackError) -> Self {
        Self::Tree(TreeError::Stack(error))
    }
}

/// Replay each contract result against the same otherwise valid closure.
#[cfg(test)]
pub(crate) fn assert_contract_results(before: &SessionState, mut transition: ContextTransition) {
    use crate::outcome::ContractCheck;
    use crate::refs::ActorRef;

    let at = transition.revision.defined_by;
    let id = transition.outcomes[0].id;
    let check = |result| ContractCheck {
        contract_ref: ObjectRef::of(b"contract"),
        result,
        checked_by: ActorRef::Harness,
    };
    for result in [
        None,
        Some(ContractResult::Met),
        Some(ContractResult::Waived),
    ] {
        transition.outcomes[0].contract_check = result.map(check);
        let mut state = before.clone();
        apply_transition(&mut state, &transition, at).unwrap();
        assert_eq!(state.context.outcome(id), Some(&transition.outcomes[0]));
    }
    transition.outcomes[0].contract_check = Some(check(ContractResult::Unmet));
    let mut state = before.clone();
    assert!(matches!(
        apply_transition(&mut state, &transition, at),
        Err(TransitionError::ContractUnmet(bad)) if bad == id
    ));
    assert_eq!(&state, before);
}

#[cfg(test)]
mod tests {
    use serde_json::Map;

    use super::*;
    use crate::apply::{AnyEvent, ApplyError, Payload, SCHEMA_VERSION};
    use crate::control::ApprovalMode;
    use crate::epoch::{Epoch, EpochReason};
    use crate::event::{JournalEvent, SessionEvent};
    use crate::fold::harness::id;
    use crate::id::{PolicyId, ProtocolGroupId, Seq, SequentialIdGen};
    use crate::operation::OperationRecord;
    use crate::outcome::{Elided, Projection, Rung};
    use crate::refs::{ActorRef, Timestamp};
    use crate::scope::{Declaration, ScopeDraft};

    fn ses() -> SessionId {
        id(1)
    }

    fn obj(name: &str) -> ObjectRef {
        ObjectRef::of(name.as_bytes())
    }

    fn model() -> ActorRef {
        ActorRef::Model {
            invocation_id: None,
        }
    }

    /// A provider rule for tests: a group is complete when it has two
    /// members, or when a scope result follows its first member.
    struct Rules;

    impl ProtocolRules for Rules {
        fn group_complete(&self, group: ProtocolGroupId, sequence: &[&ContextEntry]) -> bool {
            let in_group = |e: &&&ContextEntry| crate::cut::protocol_group(e) == Some(group);
            let Some(first) = sequence.iter().position(|e| in_group(&e)) else {
                return false;
            };
            sequence.iter().filter(in_group).count() >= 2
                || sequence[first..]
                    .iter()
                    .any(|e| matches!(e.body, EntryBody::ScopeResult { .. }))
        }
    }

    /// A session whose journal is built and applied one event at a time.
    struct Session {
        state: SessionState,
        events: Vec<AnyEvent>,
        ids: SequentialIdGen,
    }

    impl Session {
        fn new() -> Self {
            let mut session = Self {
                state: SessionState::default(),
                events: Vec::new(),
                ids: SequentialIdGen::new(),
            };
            let epoch_id = session.ids.next_id();
            let at = session.next_at();
            session
                .commit(Payload::EpochStarted(Epoch {
                    id: epoch_id,
                    session_id: ses(),
                    preamble_ref: obj("preamble"),
                    reason: EpochReason::SessionStart,
                    rebuilt_from: None,
                    defined_by: at,
                }))
                .unwrap();
            session
        }

        fn seq(&self) -> u64 {
            u64::try_from(self.events.len()).unwrap() + 1
        }

        fn next_at(&self) -> EventRef {
            EventRef {
                session_id: ses(),
                event_id: id(0xE000 + u128::from(self.seq())),
            }
        }

        fn commit(&mut self, data: Payload) -> Result<EventRef, ApplyError> {
            self.commit_caused(data, Vec::new())
        }

        fn commit_caused(
            &mut self,
            data: Payload,
            caused_by: Vec<EventRef>,
        ) -> Result<EventRef, ApplyError> {
            let seq = self.seq();
            let event = JournalEvent::Known(SessionEvent {
                id: id(0xE000 + u128::from(seq)),
                session_id: ses(),
                seq: Seq::new(seq),
                recorded_at: Timestamp::from_millis(
                    1_765_400_000_000_i64.saturating_add_unsigned(seq),
                ),
                occurred_at: None,
                kind: data.kind(),
                schema_version: SCHEMA_VERSION,
                actor: ActorRef::Harness,
                caused_by,
                attribution: None,
                command_id: None,
                data,
                unknown_fields: Map::new(),
            });
            let at = event.event_ref();
            self.state.apply(&event)?;
            self.events.push(event);
            Ok(at)
        }

        fn commit_transition(&mut self, transition: ContextTransition) -> ContextTransition {
            self.commit(Payload::ContextTransitionCommitted(Box::new(
                transition.clone(),
            )))
            .unwrap();
            transition
        }

        fn head(&self) -> Option<RevisionId> {
            self.state.head_revision_id
        }

        fn stack(&self) -> Vec<AttemptId> {
            self.state.context.stack().unwrap().attempt_ids()
        }

        fn live(&self) -> Vec<EntryId> {
            self.state.context.head().unwrap().ids()
        }

        fn content(&self, name: &str) -> NewEntry {
            NewEntry::new(
                self.ids.next_id(),
                EntryBody::Content {
                    content_ref: obj(name),
                    source_refs: Vec::new(),
                    origin_attempt_id: None,
                    protocol_group_id: None,
                },
            )
        }

        fn scope(&self, goal: &str) -> Scope {
            Scope::new(self.scope_draft(goal))
        }

        fn scope_draft(&self, goal: &str) -> ScopeDraft {
            ScopeDraft {
                id: self.ids.next_id(),
                goal_ref: obj(goal),
                goal_brief_ref: None,
                outcome_contract_ref: None,
                signal_hints: Vec::new(),
                goal_authority: model(),
                declared: Declaration::Upfront,
                revises: None,
                template_ref: None,
                defined_by: self.next_at(),
            }
        }

        fn accept(
            &self,
            kind: ProposalKind,
            attempt_id: Option<AttemptId>,
            surface: ProposalSurface,
        ) -> LifecycleDecision {
            let (proposal, verdict) = self.proposal(kind, attempt_id, surface, Decision::Accept);
            LifecycleDecision::Embedded {
                proposal: Box::new(proposal),
                verdict: Box::new(verdict),
            }
        }

        fn proposal(
            &self,
            kind: ProposalKind,
            attempt_id: Option<AttemptId>,
            surface: ProposalSurface,
            decision: Decision,
        ) -> (Proposal, Verdict) {
            let at = self.next_at();
            let proposal = Proposal {
                id: self.ids.next_id(),
                kind,
                proposed_by: model(),
                surface,
                attempt_id,
                body_ref: obj("proposal body"),
                informed_by: None,
                defined_by: at,
            };
            let verdict = Verdict {
                proposal_id: proposal.id,
                mode: ApprovalMode::AcceptAll,
                decided_by: ActorRef::Harness,
                policy_id: PolicyId::new("approval.accept_all", 1).unwrap(),
                decision,
                reason_ref: None,
                defined_by: at,
            };
            (proposal, verdict)
        }

        fn outcome(&self, attempt_id: AttemptId) -> (Outcome, ProjectionId) {
            let at = self.next_at();
            let projection = Projection {
                id: self.ids.next_id(),
                rung: Rung::new("result"),
                content_ref: Some(obj("result")),
                selected_entries: Vec::new(),
                stated_facts: Vec::new(),
                elided: Elided::default(),
                authored_by: model(),
                first_hand: true,
                defined_by: at,
            };
            let projection_id = projection.id;
            let outcome = Outcome {
                id: self.ids.next_id(),
                attempt_id,
                narrative_ref: Some(obj("narrative")),
                structured_ref: None,
                projections: vec![projection],
                exports: Vec::new(),
                notes: Vec::new(),
                source_refs: Vec::new(),
                signal_id: None,
                contract_check: None,
                template_ref: None,
                defined_by: at,
            };
            (outcome, projection_id)
        }

        fn append_command(&self, added: Vec<NewEntry>) -> Append {
            Append {
                expected_head: self.head(),
                revision_id: self.ids.next_id(),
                added,
                defined_by: self.next_at(),
            }
        }

        /// Appends `n` content entries and returns their ids.
        fn work(&mut self, n: usize) -> Vec<EntryId> {
            let added: Vec<NewEntry> = (0..n).map(|_| self.content("work")).collect();
            let ids = added.iter().map(|e| e.id).collect();
            let t = append(&self.state, self.append_command(added)).unwrap();
            self.commit_transition(t);
            ids
        }

        fn enter_command(&self, goal: &str) -> Enter {
            Enter {
                expected_head: self.head(),
                revision_id: self.ids.next_id(),
                scope: self.scope(goal),
                attempt_id: self.ids.next_id(),
                marker_id: self.ids.next_id(),
                initial: vec![self.content("goal brief")],
                decision: self.accept(ProposalKind::Enter, None, ProposalSurface::Host),
                trigger: None,
                defined_by: self.next_at(),
            }
        }

        fn enter(&mut self, goal: &str) -> (AttemptId, ContextTransition) {
            let command = self.enter_command(goal);
            let attempt = command.attempt_id;
            let t = enter(&self.state, command).unwrap();
            (attempt, self.commit_transition(t))
        }

        fn finish_command(&self) -> Finish {
            let top = self
                .state
                .context
                .stack()
                .unwrap()
                .top()
                .unwrap()
                .attempt_id;
            let (outcome, projection_id) = self.outcome(top);
            Finish {
                expected_head: self.head(),
                revision_id: self.ids.next_id(),
                disposition: ClosureDisposition::Completed,
                reason_ref: None,
                outcome,
                projection_id,
                result_entry_id: self.ids.next_id(),
                operations: Vec::new(),
                decision: self.accept(ProposalKind::Finish, Some(top), ProposalSurface::Host),
                trigger: None,
                defined_by: self.next_at(),
            }
        }

        fn finish(&mut self) -> ContextTransition {
            let t = finish(&self.state, self.finish_command(), &Rules, &self.ids).unwrap();
            self.commit_transition(t)
        }

        fn succeed_command(&self) -> Succeed {
            let top = self
                .state
                .context
                .stack()
                .unwrap()
                .top()
                .unwrap()
                .attempt_id;
            let old_scope = self.state.attempts.get(top).unwrap().scope_id;
            let successor = self
                .state
                .scopes
                .get(old_scope)
                .unwrap()
                .successor(self.scope_draft("revised goal"));
            Succeed {
                expected_head: self.head(),
                revision_id: self.ids.next_id(),
                successor,
                attempt_id: self.ids.next_id(),
                marker_id: self.ids.next_id(),
                revised_goal: self.content("revised goal"),
                reason_ref: None,
                operations: Vec::new(),
                decision: self.accept(ProposalKind::Succeed, Some(top), ProposalSurface::Host),
                trigger: None,
                defined_by: self.next_at(),
            }
        }

        fn replay(&self) -> SessionState {
            let json: Vec<String> = self
                .events
                .iter()
                .map(|e| serde_json::to_string(e).unwrap())
                .collect();
            let events: Vec<AnyEvent> = json
                .iter()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert!(events.iter().all(|e| matches!(e, JournalEvent::Known(_))));
            SessionState::replay(&events).unwrap()
        }
    }

    fn result_of(entry: Option<&ContextEntry>) -> Option<AttemptId> {
        match entry?.body {
            EntryBody::ScopeResult {
                represented_attempt_id,
                ..
            } => Some(represented_attempt_id),
            _ => None,
        }
    }

    /// Worked example 15.1: collapse, with the revisions' preceding heads
    /// and bases.
    #[test]
    fn worked_example_collapse() {
        let mut s = Session::new();
        // P, with the root task attempt open.
        s.work(1);
        let (task, _) = s.enter("task");
        let p = s.work(2);
        let r0 = s.head().unwrap();
        assert_eq!(s.stack(), vec![task]);

        // R1: enter strategy A1, preliminary work a.
        let (a1, _) = s.enter("use installed tools");
        let a = s.work(2);
        let r1 = s.head().unwrap();
        assert_eq!(s.stack(), vec![task, a1]);

        // R2: enter discovery D1, investigate.
        let (d1, _) = s.enter("search for suitable tools");
        s.work(3);
        let r2 = s.head().unwrap();
        assert_eq!(s.stack(), vec![task, a1, d1]);

        // R3: discovery finishes.
        let r3 = s.finish();
        assert_eq!(r3.revision.previous_head, Some(r2));
        assert_eq!(r3.revision.basis, a.last().copied());
        assert_eq!(r3.revision.added.len(), 1);
        assert_eq!(result_of(r3.entries.first()), Some(d1));
        assert_eq!(s.stack(), vec![task, a1]);
        assert!(s.state.context.revision(r1).is_some());

        // R4: try the discovered route.
        s.work(2);
        let r4 = s.head().unwrap();

        // R5: strategy ends.
        let r5 = s.finish();
        assert_eq!(r5.revision.previous_head, Some(r4));
        assert_eq!(r5.revision.basis, p.last().copied());
        assert_eq!(r5.revision.added.len(), 1);
        assert_eq!(result_of(r5.entries.first()), Some(a1));
        assert_eq!(s.stack(), vec![task]);

        // The live path is P, result(A1).
        let live = s.live();
        let p_len = live.iter().position(|e| *e == p[1]).unwrap() + 1;
        assert_eq!(live.len(), p_len + 1);
        assert!(s.state.context.revision(r0).is_some());
        for attempt in [d1, a1] {
            let closure = s.state.context.closure(attempt).unwrap();
            assert_eq!(closure.disposition, ClosureDisposition::Completed);
            assert!(
                s.state
                    .context
                    .outcome(closure.outcome_id.unwrap())
                    .is_some()
            );
        }

        assert_eq!(s.replay(), s.state);
    }

    /// Invariant 5: every transition records its actual preceding head and
    /// its retained basis, and a stale head is refused.
    #[test]
    fn transitions_record_preceding_head_and_basis() {
        let mut s = Session::new();
        let first =
            s.commit_transition(append(&s.state, s.append_command(vec![s.content("x")])).unwrap());
        assert_eq!(first.revision.previous_head, None);
        assert_eq!(first.revision.basis, None);

        let before = s.head();
        let head_entry = s.state.context.head().unwrap().head_id();
        let (_, entered) = s.enter("goal");
        assert_eq!(entered.revision.previous_head, before);
        assert_eq!(entered.revision.basis, head_entry);

        // A command built against an older head is refused.
        let mut stale = s.append_command(vec![s.content("y")]);
        stale.expected_head = before;
        assert!(matches!(
            append(&s.state, stale),
            Err(TransitionError::StaleHead { .. })
        ));

        // So is a committed record whose preceding head is not selected.
        let mut forged = append(&s.state, s.append_command(vec![s.content("z")])).unwrap();
        forged.revision.previous_head = before;
        let head = s.head();
        let err = s
            .commit(Payload::ContextTransitionCommitted(Box::new(forged)))
            .unwrap_err();
        assert!(matches!(
            err,
            ApplyError::Transition(TransitionError::StaleHead { .. })
        ));
        assert_eq!(s.head(), head);
    }

    /// Invariant 11: a closed attempt is never reopened under its old id,
    /// and a goal is replaced, never changed.
    #[test]
    fn closed_attempts_stay_closed_and_goals_are_replaced() {
        let mut s = Session::new();
        s.work(1);
        let (a, entered) = s.enter("goal");
        s.work(1);
        s.finish();
        assert!(s.state.context.is_closed(a));

        let mut again = s.enter_command("goal again");
        again.attempt_id = a;
        assert!(matches!(
            enter(&s.state, again),
            Err(TransitionError::Reopened(id)) if id == a
        ));

        // Entering under an existing scope id would change its goal.
        let mut same_scope = s.enter_command("other goal");
        let old = entered.scopes[0].clone();
        same_scope.scope = Scope::new(ScopeDraft {
            id: old.id(),
            ..s.scope_draft("other goal")
        });
        assert!(matches!(
            enter(&s.state, same_scope),
            Err(TransitionError::DuplicateScope(_))
        ));

        // A succession must name a scope that revises the old one.
        s.enter("first");
        let mut unrelated = s.succeed_command();
        unrelated.successor = s.scope("unrelated");
        assert!(matches!(
            succeed(&s.state, unrelated),
            Err(TransitionError::NotARevision { .. })
        ));
    }

    /// Invariant 12: closure commits together with the removal or
    /// supersession of the marker, and markers correspond to openings.
    #[test]
    fn closures_and_markers_correspond() {
        let mut s = Session::new();
        s.work(1);
        let (a, _) = s.enter("goal");
        s.work(1);

        // A finish whose closure is dropped leaves the attempt on no stack
        // without a closure.
        let mut unclosed = finish(&s.state, s.finish_command(), &Rules, &s.ids).unwrap();
        unclosed.closed.clear();
        let err = s
            .commit(Payload::ContextTransitionCommitted(Box::new(unclosed)))
            .unwrap_err();
        assert!(matches!(
            err,
            ApplyError::Transition(TransitionError::Malformed { .. })
        ));

        // A closure without removing the marker is refused.
        let (outcome, _) = s.outcome(a);
        let draft = TransitionDraft {
            expected_head: s.head(),
            revision_id: s.ids.next_id(),
            operation: TransitionOperation::Append,
            basis: s.state.context.head().unwrap().head_id(),
            added: vec![s.content("x")],
            scopes: Vec::new(),
            opened: Vec::new(),
            closed: vec![AttemptClosure {
                attempt_id: a,
                disposition: ClosureDisposition::Completed,
                reason_ref: None,
                outcome_id: Some(outcome.id),
                operations: Vec::new(),
                defined_by: s.next_at(),
            }],
            outcomes: vec![outcome],
            decision: None,
            trigger: None,
            defined_by: s.next_at(),
        };
        assert!(matches!(
            derive_context(&s.state, draft.clone(), &Rules),
            Err(TransitionError::Malformed { .. })
        ));
        // The correspondence rule itself refuses it, whatever the operation.
        let t = ContextTransition {
            operation: TransitionOperation::Append,
            rebuild: None,
            class: TransitionClass::Extend,
            revision: ContextRevision {
                id: draft.revision_id,
                epoch_id: s.state.context.tree().unwrap().epoch_id(),
                head: Some(draft.added[0].id),
                previous_head: s.head(),
                basis: draft.basis,
                added: vec![draft.added[0].id],
                defined_by: draft.defined_by,
            },
            entries: place(
                s.state.context.tree().unwrap().epoch_id(),
                draft.basis,
                draft.defined_by,
                draft.added,
            ),
            scopes: Vec::new(),
            opened: Vec::new(),
            closed: draft.closed,
            outcomes: draft.outcomes,
            unwind_steps: Vec::new(),
            decision: None,
            trigger: None,
            checkpoint: None,
            cost: None,
        };
        let stack = s.state.context.stack().unwrap();
        assert!(matches!(
            check_lifecycle(&s.state, ses(), &t, &stack, &stack),
            Err(TransitionError::ClosuresMismatch { .. })
        ));

        // A marker appended without opening its attempt is refused.
        let marker = NewEntry::new(
            s.ids.next_id(),
            EntryBody::ScopeOpen {
                attempt_id: s.ids.next_id(),
            },
        );
        assert!(matches!(
            append(&s.state, s.append_command(vec![marker])),
            Err(TransitionError::Malformed { .. })
        ));

        // An opening without its marker is refused too.
        let mut no_marker = s.enter_command("goal");
        no_marker.marker_id = s.ids.next_id();
        let mut t = enter(&s.state, no_marker).unwrap();
        t.opened[0].opened_by = Some(EntryRef {
            session_id: ses(),
            entry_id: s.ids.next_id(),
        });
        let err = s
            .commit(Payload::ContextTransitionCommitted(Box::new(t)))
            .unwrap_err();
        assert!(matches!(
            err,
            ApplyError::Transition(TransitionError::MalformedAttempt(_))
        ));
        assert_eq!(s.stack(), vec![a]);
    }

    proptest::proptest! {
        #[test]
        fn proposals_follow_id_order_across_insertion_orders(
            numbers in proptest::collection::vec(1_u16..1000, 0..20),
        ) {
            let mut session = Session::new();
            let mut expected = BTreeSet::new();
            for number in numbers {
                let proposal_id = id(u128::from(number));
                if expected.insert(proposal_id) {
                    let (mut proposal, _) = session.proposal(
                        ProposalKind::Enter, None, ProposalSurface::Host, Decision::Accept,
                    );
                    proposal.id = proposal_id;
                    session.commit(Payload::ProposalRecorded(proposal)).unwrap();
                }
            }
            let context = &session.state.context;
            proptest::prop_assert_eq!(context.proposals().len(), expected.len());
            let observed: Vec<_> = context.proposals().map(|r| r.proposal.id).collect();
            proptest::prop_assert_eq!(observed, expected.into_iter().collect::<Vec<_>>());
            for record in context.proposals() {
                proptest::prop_assert_eq!(context.proposal(record.proposal.id), Some(record));
                proptest::prop_assert!(record.verdict.is_none() && record.committed_by.is_none());
            }
        }
    }

    #[test]
    fn escalation_and_final_verdict_share_one_record_beside_an_embedded_decision() {
        let mut s = Session::new();
        let (proposal, mut verdict) = s.proposal(
            ProposalKind::Enter,
            None,
            ProposalSurface::Host,
            Decision::Escalate,
        );
        let pending = proposal.id;
        s.commit(Payload::ProposalRecorded(proposal)).unwrap();
        verdict.defined_by = s.next_at();
        s.commit(Payload::VerdictRecorded(verdict.clone())).unwrap();
        assert_eq!(
            s.state.context.proposals().next().unwrap().verdict.as_ref(),
            Some(&verdict)
        );

        verdict.defined_by = s.next_at();
        verdict.decision = Decision::Reject;
        verdict.decided_by = ActorRef::User;
        verdict.reason_ref = Some(obj("declined"));
        s.commit(Payload::VerdictRecorded(verdict.clone())).unwrap();
        let (_, entered) = s.enter("accepted by rule");
        let mut records = s.state.context.proposals();
        assert_eq!(records.len(), 2);
        let rejected = s.state.context.proposal(pending).unwrap();
        assert_eq!(rejected.verdict.as_ref(), Some(&verdict));
        assert!(rejected.committed_by.is_none());
        let embedded = records.find(|r| r.proposal.id != pending).unwrap();
        assert_eq!(embedded.committed_by, Some(entered.revision.defined_by));
        assert_eq!(
            embedded.verdict.as_ref().unwrap().decision,
            Decision::Accept
        );
    }

    /// Invariant 13: every lifecycle change has a recorded proposal and an
    /// accepting verdict.
    #[test]
    fn lifecycle_changes_need_an_accepted_proposal() {
        let mut s = Session::new();
        s.work(1);

        // Without a decision.
        let mut t = enter(&s.state, s.enter_command("goal")).unwrap();
        t.decision = None;
        let err = s
            .commit(Payload::ContextTransitionCommitted(Box::new(t)))
            .unwrap_err();
        assert!(matches!(
            err,
            ApplyError::Transition(TransitionError::MissingDecision)
        ));

        // With a rejecting verdict.
        let mut rejected = s.enter_command("goal");
        let (proposal, verdict) = s.proposal(
            ProposalKind::Enter,
            None,
            ProposalSurface::Host,
            Decision::Reject,
        );
        rejected.decision = LifecycleDecision::Embedded {
            proposal: Box::new(proposal),
            verdict: Box::new(verdict),
        };
        assert!(matches!(
            enter(&s.state, rejected),
            Err(TransitionError::NotAccepted(_))
        ));

        // With a proposal of another kind.
        let mut wrong = s.enter_command("goal");
        wrong.decision = s.accept(ProposalKind::Fold, None, ProposalSurface::Host);
        assert!(matches!(
            enter(&s.state, wrong),
            Err(TransitionError::WrongProposalKind { .. })
        ));

        // Manual mode: the proposal and verdict are recorded first, and the
        // transition names the proposal.
        let (proposal, mut verdict) = s.proposal(
            ProposalKind::Enter,
            None,
            ProposalSurface::Host,
            Decision::Accept,
        );
        verdict.mode = ApprovalMode::Manual;
        verdict.decided_by = ActorRef::User;
        let proposal_id = proposal.id;
        s.commit(Payload::ProposalRecorded(proposal)).unwrap();
        let mut pending = s.enter_command("goal");
        pending.decision = LifecycleDecision::Recorded { proposal_id };
        assert!(matches!(
            enter(&s.state, pending),
            Err(TransitionError::NotAccepted(_))
        ));
        s.commit(Payload::VerdictRecorded(verdict)).unwrap();
        let mut accepted = s.enter_command("goal");
        accepted.decision = LifecycleDecision::Recorded { proposal_id };
        let t = enter(&s.state, accepted).unwrap();
        let at = t.revision.defined_by;
        s.commit_transition(t);
        let record = s.state.context.proposal(proposal_id).unwrap();
        assert_eq!(record.committed_by, Some(at));

        // A proposal is carried out once.
        let mut twice = s.enter_command("goal");
        twice.decision = LifecycleDecision::Recorded { proposal_id };
        assert!(matches!(
            enter(&s.state, twice),
            Err(TransitionError::AlreadyCommitted(_))
        ));

        // Embedded proposals are recorded by the transition.
        let (_, entered) = s.enter("embedded");
        let Some(LifecycleDecision::Embedded { proposal, .. }) = entered.decision else {
            panic!("embedded decision");
        };
        assert!(s.state.context.proposal(proposal.id).is_some());

        // Appends carry no proposal.
        let mut with_decision = append(&s.state, s.append_command(vec![s.content("x")])).unwrap();
        with_decision.decision = Some(s.accept(ProposalKind::Enter, None, ProposalSurface::Host));
        let err = s
            .commit(Payload::ContextTransitionCommitted(Box::new(with_decision)))
            .unwrap_err();
        assert!(matches!(
            err,
            ApplyError::Transition(TransitionError::UnexpectedDecision)
        ));
        assert_eq!(s.replay(), s.state);
    }

    /// Spec 8.4: succeed in place is an extend; the successor inherits the
    /// resume point, and finishing it yields P, result(A2).
    #[test]
    fn succeed_in_place_then_finish() {
        let mut s = Session::new();
        let p = s.work(2);
        let (a, _) = s.enter("goal");
        s.work(2);
        let first = s.live()[p.len()..].to_vec();
        let before = s.state.context.stack().unwrap().top().copied().unwrap();
        let head_entry = s.state.context.head().unwrap().head_id();

        let command = s.succeed_command();
        let a2 = command.attempt_id;
        let t = s.commit_transition(succeed(&s.state, command).unwrap());
        assert_eq!(t.class, TransitionClass::Extend);
        assert_eq!(t.revision.basis, head_entry);
        assert_eq!(s.stack(), vec![a2]);
        let frame = s.state.context.stack().unwrap().top().copied().unwrap();
        assert_eq!(frame.resume_point, before.resume_point);
        assert_eq!(
            s.state.context.closure(a).unwrap().disposition,
            ClosureDisposition::Superseded
        );
        let successor = s.state.attempts.get(a2).unwrap();
        let old = s.state.attempts.get(a).unwrap();
        assert_eq!(
            s.state.scopes.get(successor.scope_id).unwrap().revises(),
            Some(old.scope_id)
        );

        s.work(1);
        let both = s.live()[p.len()..].to_vec();
        s.finish();
        assert_eq!(
            s.state.covered_region(a),
            Ok(region::CoveredRegion::Scope(first))
        );
        assert_eq!(
            s.replay().covered_region(a2),
            Ok(region::CoveredRegion::Scope(both))
        );
        assert_eq!(s.stack(), Vec::<AttemptId>::new());
        let live = s.live();
        assert_eq!(&live[..2], p.as_slice());
        assert_eq!(live.len(), 3);
        let tree = s.state.context.tree().unwrap();
        assert_eq!(result_of(tree.get(live[2])), Some(a2));
        assert_eq!(s.replay(), s.state);
    }

    /// Spec 8.4: in-place succession applies to the top attempt only.
    #[test]
    fn succession_of_an_attempt_with_open_descendants_is_refused() {
        let mut s = Session::new();
        s.work(1);
        let (a, _) = s.enter("outer");
        s.work(1);
        let (b, _) = s.enter("inner");
        let mut command = s.succeed_command();
        // Aim the succession at the outer attempt.
        let old_scope = s.state.attempts.get(a).unwrap().scope_id;
        command.successor = s
            .state
            .scopes
            .get(old_scope)
            .unwrap()
            .successor(s.scope_draft("revised outer"));
        let mut t = succeed(&s.state, command).unwrap_err();
        assert!(matches!(t, TransitionError::NotARevision { .. }));

        // Hand-build the same thing with the right scope: still refused.
        let command = s.succeed_command();
        let mut built = succeed(&s.state, command).unwrap();
        built.closed[0].attempt_id = a;
        if let EntryBody::ScopeSuccession {
            from_attempt_id, ..
        } = &mut built.entries[0].body
        {
            *from_attempt_id = a;
        }
        t = s
            .commit(Payload::ContextTransitionCommitted(Box::new(built)))
            .map(|_| ())
            .map_err(|e| match e {
                ApplyError::Transition(t) => t,
                other => panic!("{other}"),
            })
            .unwrap_err();
        assert!(matches!(t, TransitionError::Malformed { .. }), "{t}");
        assert_eq!(s.stack(), vec![a, b]);
    }

    /// Spec 4.6: a finish carries removed entries whose anchor stays open.
    #[test]
    fn finish_carries_session_anchored_entries() {
        let mut s = Session::new();
        s.work(1);
        let (outer, _) = s.enter("outer");
        let (inner, _) = s.enter("inner");
        let user = s
            .content("do not touch the tests")
            .with_retention(Retention::SESSION);
        let to_outer = s
            .content("notice for outer")
            .with_retention(Retention::anchored_to(outer));
        let to_inner = s
            .content("notice for inner")
            .with_retention(Retention::anchored_to(inner));
        let (user_id, outer_id) = (user.id, to_outer.id);
        s.commit_transition(
            append(&s.state, s.append_command(vec![user, to_outer, to_inner])).unwrap(),
        );

        let t = s.finish();
        assert_eq!(result_of(t.entries.first()), Some(inner));
        let carried: Vec<EntryId> = t.entries[1..]
            .iter()
            .flat_map(|e| e.base.derived_from.iter().map(|r| r.entry_id))
            .collect();
        assert_eq!(carried, vec![user_id, outer_id]);

        // Dropping the carry is refused (invariant 9).
        s.enter("again");
        let user = s.content("keep this").with_retention(Retention::SESSION);
        s.commit_transition(append(&s.state, s.append_command(vec![user])).unwrap());
        let mut dropped = finish(&s.state, s.finish_command(), &Rules, &s.ids).unwrap();
        dropped.entries.truncate(1);
        dropped.revision.added.truncate(1);
        dropped.revision.head = dropped.revision.added.last().copied();
        let err = s
            .commit(Payload::ContextTransitionCommitted(Box::new(dropped)))
            .unwrap_err();
        assert!(matches!(
            err,
            ApplyError::Transition(TransitionError::Carry(_))
        ));
    }

    /// Invariant 18: closing an attempt records a disposition for each
    /// outstanding operation anchored to it.
    #[test]
    fn closure_settles_anchored_operations() {
        let mut s = Session::new();
        s.work(1);
        let (outer, _) = s.enter("outer");
        let (inner, _) = s.enter("inner");
        let op = |s: &Session, attempt| {
            OperationRecord::requested(s.ids.next_id(), ses(), Some(attempt), None, obj("request"))
        };
        let mine = op(&s, inner);
        let above = op(&s, outer);
        let mine_id = mine.id;
        s.commit(Payload::OperationRequested(mine)).unwrap();
        s.commit(Payload::OperationRequested(above)).unwrap();

        assert!(matches!(
            finish(&s.state, s.finish_command(), &Rules, &s.ids),
            Err(TransitionError::OperationDispositions { .. })
        ));
        // Retaining or transferring must move the anchor to an owner that
        // stays open: not nowhere, and not the closing attempt.
        for new_owner in [None, Some(OperationOwner::Attempt(inner))] {
            let mut command = s.finish_command();
            command.operations = vec![OperationDisposition {
                operation_id: mine_id,
                disposition: OperationDispositionKind::Retained,
                new_owner,
            }];
            assert!(matches!(
                finish(&s.state, command, &Rules, &s.ids),
                Err(TransitionError::OwnerNotOpen { .. })
            ));
        }
        let mut command = s.finish_command();
        command.operations = vec![OperationDisposition {
            operation_id: mine_id,
            disposition: OperationDispositionKind::Transferred,
            new_owner: Some(OperationOwner::Attempt(outer)),
        }];
        let t = finish(&s.state, command, &Rules, &s.ids).unwrap();
        s.commit_transition(t);
        let record = s.state.operations.get(mine_id).unwrap();
        assert_eq!(
            record.anchor,
            crate::operation::OperationAnchor::Attempt(outer)
        );
        assert_eq!(s.replay(), s.state);
    }

    #[test]
    fn adopted_work_requires_a_disposition_at_its_recipient_attempts_closure() {
        use crate::operation::{OperationAdopted, OperationAnchor, OperationTransfer};

        let mut s = Session::new();
        s.work(1);
        let (attempt, _) = s.enter("receive work");
        let donor = s.ids.next_id();
        let mut operation =
            OperationRecord::requested(s.ids.next_id(), donor, None, None, obj("donor request"));
        operation.state = crate::operation::OperationState::Running;
        let transferred_by = EventRef {
            session_id: donor,
            event_id: s.ids.next_id(),
        };
        let adoption = OperationAdopted {
            transfer: OperationTransfer {
                operation,
                recipient: ses(),
                transferred_by,
            },
            anchor: OperationAnchor::Attempt(attempt),
        };
        s.commit_caused(Payload::OperationAdopted(adoption), vec![transferred_by])
            .unwrap();
        assert_eq!(
            s.state.operations.outstanding_anchored_to(attempt).count(),
            1
        );
        assert!(matches!(
            finish(&s.state, s.finish_command(), &Rules, &s.ids),
            Err(TransitionError::OperationDispositions { .. })
        ));
        assert_eq!(s.replay(), s.state);
    }

    /// Spec 13.2: a scope entered through a tool call is answered by its
    /// acknowledgment while open and by its result once finished.
    #[test]
    fn entering_call_is_answered_at_every_step() {
        let mut s = Session::new();
        let group: ProtocolGroupId = s.ids.next_id();
        let mut call = s.content("call(enter)");
        if let EntryBody::Content {
            protocol_group_id, ..
        } = &mut call.body
        {
            *protocol_group_id = Some(group);
        }
        let call_id = call.id;
        s.commit_transition(append(&s.state, s.append_command(vec![call])).unwrap());

        // Without the acknowledgment the enter is refused.
        let mut bare = s.enter_command("goal");
        bare.decision = s.accept(ProposalKind::Enter, None, ProposalSurface::ToolCall);
        bare.initial.clear();
        assert!(matches!(
            enter(&s.state, bare),
            Err(TransitionError::Malformed { .. })
        ));

        // The same holds when the proposal was recorded before the transition.
        let (proposal, verdict) = s.proposal(
            ProposalKind::Enter,
            None,
            ProposalSurface::ToolCall,
            Decision::Accept,
        );
        let proposal_id = proposal.id;
        s.commit(Payload::ProposalRecorded(proposal)).unwrap();
        s.commit(Payload::VerdictRecorded(verdict)).unwrap();
        let mut bare = s.enter_command("goal");
        bare.decision = LifecycleDecision::Recorded { proposal_id };
        bare.initial.clear();
        assert!(matches!(
            enter(&s.state, bare),
            Err(TransitionError::Malformed { .. })
        ));

        let mut command = s.enter_command("goal");
        command.decision = s.accept(ProposalKind::Enter, None, ProposalSurface::ToolCall);
        let mut ack = s.content("ack: handle and goal brief");
        if let EntryBody::Content {
            protocol_group_id, ..
        } = &mut ack.body
        {
            *protocol_group_id = Some(group);
        }
        command.initial = vec![ack];
        s.commit_transition(enter(&s.state, command).unwrap());
        s.work(2);

        let t = s.finish();
        assert_eq!(t.revision.basis, Some(call_id));
        let live = s.live();
        assert_eq!(live.len(), 2);
        assert_eq!(live[0], call_id);
    }

    /// Spec 9.4: a draft outcome that does not meet its contract is a
    /// rejected proposal, not a closure.
    #[test]
    fn finish_checks_the_contract_after_the_disposition() {
        let mut s = Session::new();
        s.work(1);
        s.enter("goal");
        let mut command = s.finish_command();
        let valid = finish(&s.state, command.clone(), &Rules, &s.ids).unwrap();
        assert_contract_results(&s.state, valid);
        command.outcome.contract_check = Some(crate::outcome::ContractCheck {
            contract_ref: obj("contract"),
            result: ContractResult::Unmet,
            checked_by: ActorRef::Harness,
        });
        let id = command.outcome.id;
        assert!(matches!(
            finish(&s.state, command.clone(), &Rules, &s.ids),
            Err(TransitionError::ContractUnmet(bad)) if bad == id
        ));
        command.disposition = ClosureDisposition::Unwound;
        assert!(matches!(
            finish(&s.state, command, &Rules, &s.ids),
            Err(TransitionError::Malformed {
                operation: TransitionOperation::Finish,
                reason: "must close as completed, failed, or abandoned",
            })
        ));
    }

    #[test]
    fn operations_not_yet_supported_are_refused() {
        let s = Session::new();
        let mut t = append(&s.state, s.append_command(vec![s.content("x")])).unwrap();
        t.operation = TransitionOperation::ContinueFresh;
        t.class = TransitionClass::CutAndExtend;
        assert!(matches!(
            check(&s.state, &t, &Rules),
            Err(TransitionError::Unsupported(
                TransitionOperation::ContinueFresh
            ))
        ));
    }

    #[test]
    fn operation_names_and_wire_form() {
        let json = serde_json::to_value(TransitionOperation::Succeed).unwrap();
        assert_eq!(json, serde_json::json!("scope.succeed"));
        let class = serde_json::to_value(TransitionClass::CutAndExtend).unwrap();
        assert_eq!(class, serde_json::json!("cut_and_extend"));
    }
}
