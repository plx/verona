//! Unwinding: raise, signal resolution, and handlers (spec 8.3). Owned by
//! #102.
//!
//! Leaving several levels at once is a signal that the harness resolves to a
//! receiving attempt. The raiser names a kind of situation, not a
//! destination. The harness walks up the stack for the attempt best placed
//! to receive it, then collapses everything above that attempt in one
//! transition, recording a host-run [`UnwindStep`] for each attempt it
//! closes.
//!
//! # Raise and resolution
//!
//! A raise is a proposal whose body is the [`Signal`] (spec 7). It is
//! recorded by a `signal.raised` event, and the reducer refuses one whose
//! raiser is not open, or whose requested receiver is not an open ancestor
//! of the raiser.
//!
//! Its [`SignalResolution`], recorded by `signal.resolved`, plays the part of
//! the verdict. There are three resolutions (spec 8.3):
//!
//! - **unwind to** a receiver, an open ancestor of the raiser. [`unwind`]
//!   carries it out.
//! - **resume**: guidance is appended and the raiser continues, with
//!   nothing unwound. [`resume`] appends it.
//! - **escalate**: no attempt will receive the signal, and the question
//!   goes to the user, who holds the root goal. The signal stays at the
//!   session level ([`SignalIndex::escalated`]) until a later resolution
//!   decides it.
//!
//! The reducer checks what a resolution records against the stack: each
//! attempt considered is an open ancestor of the raiser, listed from the
//! raiser's parent upward, with `hint_matched` true exactly when its scope
//! hints at the signal's kind, and only the receiver chosen.
//!
//! [`resolve_default`] is the default resolver, which needs no model: the
//! requested receiver if the signal names one, otherwise the nearest
//! ancestor whose scope hints at the kind, otherwise the direct parent. A
//! raiser with no parent escalates. Hints are not exclusive handlers: any
//! attempt can receive any signal, and the absence of a hint excludes
//! nothing.
//!
//! # The unwind
//!
//! With `task`, `strategy`, and `discovery` open, a signal from discovery
//! received by task cuts to **strategy's resume point**: the resume point of
//! the receiver's direct child. It closes discovery and strategy as
//! `unwound` and keeps task's work from before strategy started. The cut
//! adds a `scope_result` entry representing the direct child, whose outcome
//! carries the signal, followed by the carry set (spec 4.6). One outcome,
//! authored by the raiser, explains the whole unwind; the other closures
//! record none.
//!
//! # Unwind steps
//!
//! Each attempt the transition closes gets an [`UnwindStep`], in the order
//! the host runs them: from the top of the stack outward. A step records
//!
//! - the removed entries from the attempt's own region that the carry set
//!   passes along,
//! - the attempt closure's operation dispositions, which must cover every
//!   outstanding operation anchored to the attempt (invariant 18),
//! - the grants scoped to the attempt and the capabilities loaded in its
//!   region, which the closure releases, and
//! - a model-authored contribution, when policy asks for one.
//!
//! The reducer derives every field but the contribution from the journal
//! and refuses a step that says otherwise. By default no step calls a
//! model.
//!
//! # Closing several levels on success
//!
//! [`finish_through`] is the same transition with different dispositions: a
//! finish that closes every attempt up to and including the one named,
//! recording `completed` for those whose goals were met and `unwound` for
//! the rest (spec 8.3). Its result represents the attempt named.

use std::collections::{BTreeMap, BTreeSet};

use crate::carry::anchor_open;
use crate::cut::ProtocolRules;
use crate::entry::{CapabilityAction, EntryBody};
use crate::id::{
    AttemptId, EntryId, IdGen, ObjectRef, PolicyId, ProjectionId, RevisionId, SignalId,
};
use crate::operation::OperationDisposition;
use crate::outcome::Outcome;
use crate::proposal::{
    ConsideredAttempt, Released, ResolutionVerdict, Signal, SignalResolution, UnwindStep,
};
use crate::refs::{ActorRef, EntryRef, EventRef};
use crate::revision::Trigger;
use crate::scope::{AttemptClosure, ClosureDisposition};
use crate::state::SessionState;
use crate::transition::{
    Append, ContextTransition, LifecycleDecision, NewEntry, TransitionDraft, TransitionError,
    TransitionOperation, append, check_contract, derive_with_steps,
};
use crate::tree::{AttemptStack, OpenAttempt, Path, TreeError};

/// A raised signal, its latest resolution, and the unwind that carried it
/// out (spec 8.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalRecord {
    /// The signal, as raised.
    pub signal: Signal,
    /// The latest resolution, once one is recorded. An escalated resolution
    /// can be followed by the decision of the authority above.
    pub resolution: Option<SignalResolution>,
    /// The unwind that carried the resolution out, once one has.
    pub carried_out_by: Option<EventRef>,
}

impl SignalRecord {
    /// Whether the signal waits on the user: its latest resolution
    /// escalated it, so no attempt receives it (spec 8.3).
    #[must_use]
    pub fn is_escalated(&self) -> bool {
        self.resolution
            .as_ref()
            .is_some_and(|r| r.verdict == ResolutionVerdict::Escalate)
    }
}

/// Every signal the session has raised, by id (spec 8.3).
///
/// Like everything in [`SessionState`], this is a projection of the journal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SignalIndex {
    records: BTreeMap<SignalId, SignalRecord>,
}

impl SignalIndex {
    /// The signal with this id, with its resolution.
    #[must_use]
    pub fn get(&self, id: SignalId) -> Option<&SignalRecord> {
        self.records.get(&id)
    }

    /// Every signal, by id.
    pub fn iter(&self) -> impl Iterator<Item = &SignalRecord> {
        self.records.values()
    }

    /// How many signals have been raised.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether no signal has been raised.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The signals no attempt receives: they reached the session level and
    /// wait on the user (spec 8.3).
    pub fn escalated(&self) -> impl Iterator<Item = &SignalRecord> {
        self.records.values().filter(|r| r.is_escalated())
    }

    /// Records that an unwind carried the signal out. Called by the reducer
    /// after the transition has been checked.
    pub(crate) fn mark_carried_out(&mut self, id: SignalId, at: EventRef) {
        if let Some(record) = self.records.get_mut(&id) {
            record.carried_out_by = Some(at);
        }
    }
}

/// Why a signal, a resolution, or an unwind was refused (spec 8.3). The state
/// is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnwindError {
    /// A signal with this id was already raised.
    #[error("signal {0} was already raised")]
    DuplicateSignal(SignalId),
    /// No signal with this id was raised.
    #[error("signal {0} was never raised")]
    UnknownSignal(SignalId),
    /// The raiser is not an open attempt.
    #[error("the raiser {0} is not open")]
    RaiserNotOpen(AttemptId),
    /// A requested receiver, a receiver, or a considered attempt is not an
    /// open ancestor of the raiser.
    #[error("{attempt} is not an open ancestor of the raiser {raiser}")]
    NotAnAncestor {
        /// The raiser.
        raiser: AttemptId,
        /// The attempt named.
        attempt: AttemptId,
    },
    /// The signal already has a final resolution.
    #[error("signal {0} was already resolved")]
    AlreadyResolved(SignalId),
    /// An unwind already carried the signal out.
    #[error("signal {0} was already carried out")]
    AlreadyCarriedOut(SignalId),
    /// The signal has no resolution yet.
    #[error("signal {0} has not been resolved")]
    Unresolved(SignalId),
    /// The signal's resolution does not unwind to a receiver.
    #[error("signal {0} was not resolved to a receiver")]
    NotUnwound(SignalId),
    /// The signal's resolution does not resume the raiser.
    #[error("signal {0} was not resolved as resume")]
    NotResumed(SignalId),
    /// The attempts considered are not listed from the raiser's parent
    /// upward, or one is listed twice.
    #[error("the attempts considered for signal {0} are not in order from the raiser's parent up")]
    ConsideredOutOfOrder(SignalId),
    /// A considered attempt's `hint_matched` does not say whether its scope
    /// hints at the signal's kind.
    #[error("whether {attempt}'s scope hints at signal {signal} is recorded wrongly")]
    HintMismatch {
        /// The signal.
        signal: SignalId,
        /// The attempt considered.
        attempt: AttemptId,
    },
    /// A considered attempt is chosen that is not the receiver.
    #[error("only the receiver of signal {0} may be marked chosen")]
    ChoiceMismatch(SignalId),
    /// An unwind does not name the signal it carries out.
    #[error("an unwind carries out a signal and its resolution")]
    MissingSignal,
    /// A signal decision on a transition that is not an unwind.
    #[error("only an unwind carries out a signal")]
    SignalOutsideUnwind,
    /// The unwind's outcome does not carry the signal it carries out.
    #[error("the unwind's outcome must carry signal {0}")]
    OutcomeWithoutSignal(SignalId),
    /// An unwind step does not match what the journal says about the
    /// attempt it closes.
    #[error("the unwind step for {attempt} is wrong: {reason}")]
    WrongStep {
        /// The attempt the step is for.
        attempt: AttemptId,
        /// What is wrong.
        reason: &'static str,
    },
    /// The unwind steps are not one per closed attempt, from the top of the
    /// stack outward.
    #[error("the unwind steps must name {expected:?}, in order, but name {found:?}")]
    StepsMismatch {
        /// The attempts closed, from the top of the stack outward.
        expected: Vec<AttemptId>,
        /// The attempts the steps name.
        found: Vec<AttemptId>,
    },
    /// A transition that closes only one level records unwind steps.
    #[error("only a transition that closes several levels records unwind steps")]
    UnexpectedSteps,
}

/// Records a raised signal (`signal.raised`). The raiser must be open, and a
/// requested receiver must be an open ancestor of the raiser.
pub(crate) fn record_signal(
    state: &mut SessionState,
    signal: &Signal,
) -> Result<(), TransitionError> {
    if state.signals.records.contains_key(&signal.id) {
        return Err(UnwindError::DuplicateSignal(signal.id).into());
    }
    let stack = state.context.stack()?;
    let raiser = raiser_position(&stack, signal.raised_by)?;
    if let Some(requested) = signal.requested_receiver {
        ancestor_position(&stack, raiser, signal.raised_by, requested)?;
    }
    state.signals.records.insert(
        signal.id,
        SignalRecord {
            signal: signal.clone(),
            resolution: None,
            carried_out_by: None,
        },
    );
    Ok(())
}

/// Records a signal's resolution (`signal.resolved`), after checking it
/// against the stack. A resolution that escalated can be followed by the
/// decision of the authority above.
pub(crate) fn record_resolution(
    state: &mut SessionState,
    resolution: &SignalResolution,
) -> Result<(), TransitionError> {
    let id = resolution.signal_id;
    let record = state
        .signals
        .records
        .get(&id)
        .ok_or(UnwindError::UnknownSignal(id))?;
    if record.carried_out_by.is_some() {
        return Err(UnwindError::AlreadyCarriedOut(id).into());
    }
    if record.resolution.is_some() && !record.is_escalated() {
        return Err(UnwindError::AlreadyResolved(id).into());
    }
    check_resolution(state, &record.signal, resolution)?;
    if let Some(record) = state.signals.records.get_mut(&id) {
        record.resolution = Some(resolution.clone());
    }
    Ok(())
}

/// Checks what a resolution records against the current stack.
fn check_resolution(
    state: &SessionState,
    signal: &Signal,
    resolution: &SignalResolution,
) -> Result<(), TransitionError> {
    let stack = state.context.stack()?;
    let raiser = raiser_position(&stack, signal.raised_by)?;
    let mut previous = raiser;
    for considered in &resolution.considered {
        let position = ancestor_position(&stack, raiser, signal.raised_by, considered.attempt_id)?;
        if position >= previous {
            return Err(UnwindError::ConsideredOutOfOrder(signal.id).into());
        }
        previous = position;
        if considered.hint_matched != hints_at(state, considered.attempt_id, signal) {
            return Err(UnwindError::HintMismatch {
                signal: signal.id,
                attempt: considered.attempt_id,
            }
            .into());
        }
    }
    let receiver = match resolution.verdict {
        ResolutionVerdict::UnwindTo { receiver } => {
            ancestor_position(&stack, raiser, signal.raised_by, receiver)?;
            Some(receiver)
        }
        ResolutionVerdict::Resume { .. } | ResolutionVerdict::Escalate => None,
    };
    if resolution
        .considered
        .iter()
        .any(|c| c.chosen && Some(c.attempt_id) != receiver)
    {
        return Err(UnwindError::ChoiceMismatch(signal.id).into());
    }
    Ok(())
}

/// The raiser's position on the stack.
fn raiser_position(stack: &AttemptStack, raiser: AttemptId) -> Result<usize, UnwindError> {
    stack
        .frames()
        .iter()
        .position(|frame| frame.attempt_id == raiser)
        .ok_or(UnwindError::RaiserNotOpen(raiser))
}

/// The position of `attempt`, which must be open below the raiser at
/// `raiser_at`.
fn ancestor_position(
    stack: &AttemptStack,
    raiser_at: usize,
    raiser: AttemptId,
    attempt: AttemptId,
) -> Result<usize, UnwindError> {
    stack.frames()[..raiser_at]
        .iter()
        .position(|frame| frame.attempt_id == attempt)
        .ok_or(UnwindError::NotAnAncestor { raiser, attempt })
}

/// Whether the scope of `attempt` hints at the signal's kind.
fn hints_at(state: &SessionState, attempt: AttemptId, signal: &Signal) -> bool {
    state
        .attempts
        .get(attempt)
        .and_then(|a| state.scopes.get(a.scope_id))
        .is_some_and(|scope| scope.hints_at(&signal.kind))
}

/// Resolves a signal with the default resolver (spec 8.3), which needs no
/// model.
///
/// It considers the raiser's ancestors from the parent upward and chooses
/// the first that applies:
///
/// 1. the signal's `requested_receiver`, if it names one;
/// 2. the nearest ancestor whose scope hints at the signal's kind;
/// 3. the direct parent.
///
/// It records each attempt it considered, up to the one chosen; when no
/// scope hints at the kind it considers them all and chooses the parent. A
/// raiser with no parent escalates: the question goes to the user. The
/// default resolver never resumes. The resolver is the harness.
///
/// # Errors
///
/// Fails when the signal was never raised, the raiser is no longer open, or
/// the requested receiver is no longer an open ancestor.
pub fn resolve_default(
    state: &SessionState,
    signal_id: SignalId,
    policy_id: PolicyId,
    defined_by: EventRef,
) -> Result<SignalResolution, TransitionError> {
    let signal = &state
        .signals
        .get(signal_id)
        .ok_or(UnwindError::UnknownSignal(signal_id))?
        .signal;
    let stack = state.context.stack()?;
    let raiser = raiser_position(&stack, signal.raised_by)?;
    let ancestors = stack.frames()[..raiser].iter().rev();
    if let Some(requested) = signal.requested_receiver {
        ancestor_position(&stack, raiser, signal.raised_by, requested)?;
    }

    let mut considered = Vec::new();
    let mut receiver = None;
    for frame in ancestors {
        let hint_matched = hints_at(state, frame.attempt_id, signal);
        let chosen = match signal.requested_receiver {
            Some(requested) => frame.attempt_id == requested,
            None => hint_matched,
        };
        considered.push(ConsideredAttempt {
            attempt_id: frame.attempt_id,
            hint_matched,
            chosen,
            reason_ref: None,
        });
        if chosen {
            receiver = Some(frame.attempt_id);
            break;
        }
    }
    if receiver.is_none()
        && let Some(parent) = considered.first_mut()
    {
        parent.chosen = true;
        receiver = Some(parent.attempt_id);
    }
    let verdict = match receiver {
        Some(receiver) => ResolutionVerdict::UnwindTo { receiver },
        None => ResolutionVerdict::Escalate,
    };
    Ok(SignalResolution {
        signal_id,
        resolver: ActorRef::Harness,
        policy_id,
        considered,
        verdict,
        defined_by,
    })
}

/// A request to carry out a signal resolved to a receiver (spec 8.2, 8.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unwind {
    /// The revision the caller believes is selected.
    pub expected_head: Option<RevisionId>,
    /// The new revision's id.
    pub revision_id: RevisionId,
    /// The signal, raised and resolved to a receiver.
    pub signal_id: SignalId,
    /// The one outcome that explains the whole unwind, authored by the
    /// raiser. It is for the receiver's direct child, which the result entry
    /// represents, and its `signal_id` names the signal.
    pub outcome: Outcome,
    /// The projection of the outcome the result entry shows.
    pub projection_id: ProjectionId,
    /// The result entry's id.
    pub result_entry_id: EntryId,
    /// For each closing attempt, a disposition for each outstanding
    /// operation anchored to it (spec 12.2, invariant 18). An attempt with
    /// none may be left out.
    pub operations: BTreeMap<AttemptId, Vec<OperationDisposition>>,
    /// Model-authored notes, for the closing attempts where policy asked
    /// for one. By default there are none.
    pub contributions: BTreeMap<AttemptId, ObjectRef>,
    /// Why now.
    pub trigger: Option<Trigger>,
    /// The event the transition will be committed as.
    pub defined_by: EventRef,
}

/// Carries out a signal resolved to a receiver (spec 8.2, 8.3).
///
/// The transition cuts back to the resume point of the receiver's direct
/// child and adds a result entry representing that child, whose outcome
/// carries the signal, then the carry set: every removed entry anchored to
/// the session or to an attempt that stays open, copied in its original
/// order with ids from `ids` (spec 4.6). It closes the raiser and every
/// attempt up to the receiver's direct child as `unwound`, from the top of
/// the stack outward, with one [`UnwindStep`] each. The receiver stays open.
///
/// # Errors
///
/// See [`crate::transition::derive_context`]. An unwind is also refused when
/// the signal was not resolved to a receiver, was already carried out, or
/// when the raiser or the receiver is no longer where the resolution found
/// it.
pub fn unwind<R: ProtocolRules + ?Sized, G: IdGen>(
    state: &SessionState,
    command: Unwind,
    rules: &R,
    ids: &G,
) -> Result<ContextTransition, TransitionError> {
    let stack = state.context.stack()?;
    let receiver = resolved_receiver(state, command.signal_id)?;
    let raiser = state
        .signals
        .get(command.signal_id)
        .map(|r| r.signal.raised_by)
        .ok_or(UnwindError::UnknownSignal(command.signal_id))?;
    let raiser_at = raiser_position(&stack, raiser)?;
    let outer = ancestor_position(&stack, raiser_at, raiser, receiver)? + 1;
    collapse(
        state,
        Collapse {
            operation: TransitionOperation::Unwind,
            outer,
            disposition: |_| ClosureDisposition::Unwound,
            reason_ref: None,
            expected_head: command.expected_head,
            revision_id: command.revision_id,
            outcome: command.outcome,
            projection_id: command.projection_id,
            result_entry_id: command.result_entry_id,
            operations: command.operations,
            contributions: command.contributions,
            decision: LifecycleDecision::Signal {
                signal_id: command.signal_id,
            },
            trigger: command.trigger,
            defined_by: command.defined_by,
        },
        rules,
        ids,
    )
}

/// A request to finish every attempt up to and including an outer one
/// (spec 8.2, 8.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishThrough {
    /// The revision the caller believes is selected.
    pub expected_head: Option<RevisionId>,
    /// The new revision's id.
    pub revision_id: RevisionId,
    /// The outermost attempt to close. The result entry represents it.
    pub through: AttemptId,
    /// How `through` ended: completed, failed, or abandoned.
    pub disposition: ClosureDisposition,
    /// Why `through` ended, if there is more to say.
    pub reason_ref: Option<ObjectRef>,
    /// The attempts above `through` whose goals were met. They close as
    /// `completed`, and the rest as `unwound`.
    pub met: BTreeSet<AttemptId>,
    /// The outcome of `through`.
    pub outcome: Outcome,
    /// The projection of the outcome the result entry shows.
    pub projection_id: ProjectionId,
    /// The result entry's id.
    pub result_entry_id: EntryId,
    /// For each closing attempt, a disposition for each outstanding
    /// operation anchored to it (spec 12.2, invariant 18).
    pub operations: BTreeMap<AttemptId, Vec<OperationDisposition>>,
    /// Model-authored notes, for the closing attempts where policy asked
    /// for one.
    pub contributions: BTreeMap<AttemptId, ObjectRef>,
    /// The accepted finish proposal and its verdict. It concerns the top
    /// attempt, the one that proposed it.
    pub decision: LifecycleDecision,
    /// Why now.
    pub trigger: Option<Trigger>,
    /// The event the transition will be committed as.
    pub defined_by: EventRef,
}

/// Finishes every attempt up to and including `through`: closing several
/// levels on success is the same transition as an unwind with different
/// dispositions (spec 8.3).
///
/// The transition cuts back to the resume point of `through`, and adds a
/// result entry for its outcome and the carry set. The attempts above it
/// close as `completed` if their goals were met and as `unwound`
/// otherwise, with one [`UnwindStep`] each. When `through` is the top
/// attempt, this is an ordinary finish, with no steps.
///
/// # Errors
///
/// See [`crate::transition::derive_context`]. A finish through an attempt
/// that is not open is refused.
pub fn finish_through<R: ProtocolRules + ?Sized, G: IdGen>(
    state: &SessionState,
    command: FinishThrough,
    rules: &R,
    ids: &G,
) -> Result<ContextTransition, TransitionError> {
    let stack = state.context.stack()?;
    let outer = stack
        .frames()
        .iter()
        .position(|frame| frame.attempt_id == command.through)
        .ok_or(TransitionError::NoOpenAttempt)?;
    let through = command.through;
    let through_disposition = command.disposition;
    let met = command.met;
    collapse(
        state,
        Collapse {
            operation: TransitionOperation::Finish,
            outer,
            disposition: |attempt| {
                if attempt == through {
                    through_disposition
                } else if met.contains(&attempt) {
                    ClosureDisposition::Completed
                } else {
                    ClosureDisposition::Unwound
                }
            },
            reason_ref: command.reason_ref,
            expected_head: command.expected_head,
            revision_id: command.revision_id,
            outcome: command.outcome,
            projection_id: command.projection_id,
            result_entry_id: command.result_entry_id,
            operations: command.operations,
            contributions: command.contributions,
            decision: command.decision,
            trigger: command.trigger,
            defined_by: command.defined_by,
        },
        rules,
        ids,
    )
}

/// Appends the guidance for a signal resolved as resume: the raiser
/// continues, and nothing unwinds (spec 8.3).
///
/// # Errors
///
/// See [`crate::transition::append`]. Refused when the signal was not
/// resolved as resume, or the raiser is no longer open.
pub fn resume(
    state: &SessionState,
    signal_id: SignalId,
    command: Append,
) -> Result<ContextTransition, TransitionError> {
    let record = state
        .signals
        .get(signal_id)
        .ok_or(UnwindError::UnknownSignal(signal_id))?;
    match record.resolution.as_ref().map(|r| &r.verdict) {
        Some(ResolutionVerdict::Resume { .. }) => {}
        Some(_) => return Err(UnwindError::NotResumed(signal_id).into()),
        None => return Err(UnwindError::Unresolved(signal_id).into()),
    }
    raiser_position(&state.context.stack()?, record.signal.raised_by)?;
    append(state, command)
}

/// The receiver of a signal that is resolved to one and not yet carried
/// out.
fn resolved_receiver(state: &SessionState, signal_id: SignalId) -> Result<AttemptId, UnwindError> {
    let record = state
        .signals
        .get(signal_id)
        .ok_or(UnwindError::UnknownSignal(signal_id))?;
    if record.carried_out_by.is_some() {
        return Err(UnwindError::AlreadyCarriedOut(signal_id));
    }
    match record.resolution.as_ref().map(|r| &r.verdict) {
        Some(ResolutionVerdict::UnwindTo { receiver }) => Ok(*receiver),
        Some(_) => Err(UnwindError::NotUnwound(signal_id)),
        None => Err(UnwindError::Unresolved(signal_id)),
    }
}

/// What [`collapse`] needs to close every attempt from `outer` up.
struct Collapse<F> {
    operation: TransitionOperation,
    /// The position on the stack of the outermost attempt to close.
    outer: usize,
    disposition: F,
    /// Recorded on the outermost closure.
    reason_ref: Option<ObjectRef>,
    expected_head: Option<RevisionId>,
    revision_id: RevisionId,
    outcome: Outcome,
    projection_id: ProjectionId,
    result_entry_id: EntryId,
    operations: BTreeMap<AttemptId, Vec<OperationDisposition>>,
    contributions: BTreeMap<AttemptId, ObjectRef>,
    decision: LifecycleDecision,
    trigger: Option<Trigger>,
    defined_by: EventRef,
}

/// Builds and validates a transition that closes every attempt from
/// `outer` up: an unwind, or a finish through an outer attempt.
fn collapse<F, R, G>(
    state: &SessionState,
    mut spec: Collapse<F>,
    rules: &R,
    ids: &G,
) -> Result<ContextTransition, TransitionError>
where
    F: Fn(AttemptId) -> ClosureDisposition,
    R: ProtocolRules + ?Sized,
    G: IdGen,
{
    let session_id = state.session_id.ok_or(TransitionError::NoSession)?;
    let live = state.context.head().ok_or(TransitionError::NoEpoch)?;
    let stack = live.stack()?;
    let frames = stack.frames();
    let outer: OpenAttempt = *frames
        .get(spec.outer)
        .ok_or(TransitionError::NoOpenAttempt)?;
    let closing: Vec<AttemptId> = frames[spec.outer..]
        .iter()
        .rev()
        .map(|frame| frame.attempt_id)
        .collect();

    let mut added = vec![NewEntry::new(
        spec.result_entry_id,
        EntryBody::ScopeResult {
            represented_attempt_id: outer.attempt_id,
            outcome_id: spec.outcome.id,
            projection_id: spec.projection_id,
        },
    )];
    let basis = live
        .prefix_through(outer.resume_point)
        .ok_or(TransitionError::Tree(TreeError::ForeignPath))?;
    let stays_open = basis.stack()?;
    for removed in live.after(&basis).unwrap_or_default() {
        let Some(anchor) = removed.base.retention.anchor() else {
            continue;
        };
        if anchor_open(anchor, &stays_open) {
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

    let closures: Vec<AttemptClosure> = closing
        .iter()
        .map(|&attempt_id| {
            let is_outer = attempt_id == outer.attempt_id;
            AttemptClosure {
                attempt_id,
                disposition: (spec.disposition)(attempt_id),
                reason_ref: if is_outer { spec.reason_ref } else { None },
                outcome_id: is_outer.then_some(spec.outcome.id),
                operations: spec.operations.remove(&attempt_id).unwrap_or_default(),
                defined_by: spec.defined_by,
            }
        })
        .collect();

    let steps = if spec.operation == TransitionOperation::Unwind || closures.len() > 1 {
        let carried: Vec<EntryRef> = added
            .iter()
            .skip(1)
            .flat_map(|e| e.derived_from.iter().copied())
            .collect();
        let mut steps = expected_steps(state, live, outer.resume_point, &carried, &closures)?;
        for step in &mut steps {
            step.contribution_ref = spec.contributions.remove(&step.attempt_id);
        }
        steps
    } else {
        Vec::new()
    };

    derive_with_steps(
        state,
        TransitionDraft {
            expected_head: spec.expected_head,
            revision_id: spec.revision_id,
            operation: spec.operation,
            basis: outer.resume_point,
            added,
            scopes: Vec::new(),
            opened: Vec::new(),
            closed: closures,
            outcomes: vec![spec.outcome],
            decision: Some(spec.decision),
            trigger: spec.trigger,
            defined_by: spec.defined_by,
        },
        steps,
        rules,
    )
}

/// The unwind steps the journal implies for `closures`, in their order,
/// without contributions.
///
/// `live` is the path before the transition, `basis` the last retained
/// entry, and `carried` the sources of the carry set's copies.
fn expected_steps(
    state: &SessionState,
    live: &Path,
    basis: Option<EntryId>,
    carried: &[EntryRef],
    closures: &[AttemptClosure],
) -> Result<Vec<UnwindStep>, TransitionError> {
    let prefix = live
        .prefix_through(basis)
        .ok_or(TransitionError::Tree(TreeError::ForeignPath))?;
    let carried_ids: BTreeSet<EntryId> = carried.iter().map(|r| r.entry_id).collect();
    // Which open attempt's own region each removed entry lies in, and what
    // each region loaded and did not pass along.
    let mut owner: BTreeMap<EntryId, AttemptId> = BTreeMap::new();
    let mut loads: BTreeMap<AttemptId, Vec<ObjectRef>> = BTreeMap::new();
    let mut stack = prefix.stack()?;
    for entry in live.after(&prefix).unwrap_or_default() {
        stack.apply(entry)?;
        // A succession in place keeps the body (spec 8.4): the successor
        // takes over the region, and what it loaded, from the attempt it
        // replaces.
        if let EntryBody::ScopeSuccession {
            from_attempt_id,
            to_attempt_id,
        } = entry.body
        {
            for region in owner.values_mut() {
                if *region == from_attempt_id {
                    *region = to_attempt_id;
                }
            }
            if let Some(loaded) = loads.remove(&from_attempt_id) {
                loads.insert(to_attempt_id, loaded);
            }
        }
        let Some(top) = stack.top() else {
            continue;
        };
        owner.insert(entry.id(), top.attempt_id);
        if let EntryBody::Capability {
            action,
            capability_ref,
        } = entry.body
            && !carried_ids.contains(&entry.id())
        {
            let loaded = loads.entry(top.attempt_id).or_default();
            match action {
                CapabilityAction::Add => loaded.push(capability_ref),
                CapabilityAction::Remove => loaded.retain(|c| *c != capability_ref),
            }
        }
    }
    Ok(closures
        .iter()
        .map(|closure| UnwindStep {
            attempt_id: closure.attempt_id,
            carried: carried
                .iter()
                .filter(|r| owner.get(&r.entry_id) == Some(&closure.attempt_id))
                .copied()
                .collect(),
            operations: closure.operations.clone(),
            released: Released {
                grants: state
                    .grants
                    .ending_with(closure.attempt_id)
                    .map(|grant| grant.id)
                    .collect(),
                capabilities: loads.remove(&closure.attempt_id).unwrap_or_default(),
            },
            contribution_ref: None,
        })
        .collect())
}

/// Whether the transition closes several levels at once under the rules of
/// spec 8.3: an unwind, or a finish that closes more than the top attempt.
pub(crate) fn closes_several_levels(transition: &ContextTransition) -> bool {
    match transition.operation {
        TransitionOperation::Unwind => true,
        TransitionOperation::Finish => transition.closed.len() > 1,
        _ => false,
    }
}

/// Refuses unwind steps on a transition that closes at most one level.
pub(crate) fn check_no_steps(transition: &ContextTransition) -> Result<(), TransitionError> {
    if transition.unwind_steps.is_empty() {
        Ok(())
    } else {
        Err(UnwindError::UnexpectedSteps.into())
    }
}

/// The shape of a transition that closes several levels at once: an unwind,
/// or a finish through an outer attempt (spec 8.2, 8.3). `before` is the
/// stack before the transition.
#[expect(
    clippy::too_many_lines,
    reason = "one check per spec rule, in spec order"
)]
pub(crate) fn check_collapse(
    state: &SessionState,
    transition: &ContextTransition,
    before: &AttemptStack,
) -> Result<(), TransitionError> {
    let operation = transition.operation;
    let malformed = |reason: &'static str| TransitionError::Malformed { operation, reason };
    let frames = before.frames();

    // Which levels close.
    let (outer_at, signal_id) = if operation == TransitionOperation::Unwind {
        let Some(LifecycleDecision::Signal { signal_id }) = transition.decision else {
            return Err(UnwindError::MissingSignal.into());
        };
        let receiver = resolved_receiver(state, signal_id)?;
        let raiser = state
            .signals
            .get(signal_id)
            .map(|r| r.signal.raised_by)
            .ok_or(UnwindError::UnknownSignal(signal_id))?;
        let raiser_at = raiser_position(before, raiser)?;
        let receiver_at = ancestor_position(before, raiser_at, raiser, receiver)?;
        (receiver_at + 1, Some(signal_id))
    } else {
        let through = transition
            .closed
            .last()
            .map(|c| c.attempt_id)
            .ok_or(TransitionError::NoOpenAttempt)?;
        let at = frames
            .iter()
            .position(|frame| frame.attempt_id == through)
            .ok_or(malformed("must finish through an open attempt"))?;
        (at, None)
    };
    let outer = frames[outer_at];
    let closing: Vec<AttemptId> = frames[outer_at..]
        .iter()
        .rev()
        .map(|frame| frame.attempt_id)
        .collect();
    let closed: Vec<AttemptId> = transition.closed.iter().map(|c| c.attempt_id).collect();
    if closed != closing {
        return Err(malformed(
            "must close every attempt from the top of the stack down to the outermost, in that order",
        ));
    }
    if !transition.opened.is_empty() || !transition.scopes.is_empty() {
        return Err(malformed("must open nothing"));
    }
    if transition.revision.basis != outer.resume_point {
        return Err(malformed(
            "must cut back to the resume point of the outermost attempt it closes",
        ));
    }

    // One outcome, on the outermost closure, explains the whole transition.
    let [outcome] = transition.outcomes.as_slice() else {
        return Err(malformed("must record exactly one outcome"));
    };
    if outcome.attempt_id != outer.attempt_id {
        return Err(malformed(
            "must record its outcome for the outermost attempt",
        ));
    }
    if let Some(signal_id) = signal_id
        && outcome.signal_id != Some(signal_id)
    {
        return Err(UnwindError::OutcomeWithoutSignal(signal_id).into());
    }
    check_contract(outcome)?;
    for closure in &transition.closed {
        let is_outer = closure.attempt_id == outer.attempt_id;
        if closure.outcome_id != is_outer.then_some(outcome.id) {
            return Err(malformed(
                "must record its outcome on the outermost closure only",
            ));
        }
        let allowed = match (operation, is_outer) {
            (TransitionOperation::Unwind, _) => {
                matches!(closure.disposition, ClosureDisposition::Unwound)
            }
            (_, true) => matches!(
                closure.disposition,
                ClosureDisposition::Completed
                    | ClosureDisposition::Failed
                    | ClosureDisposition::Abandoned
            ),
            (_, false) => matches!(
                closure.disposition,
                ClosureDisposition::Completed | ClosureDisposition::Unwound
            ),
        };
        if !allowed {
            return Err(malformed(if operation == TransitionOperation::Unwind {
                "must close every attempt as unwound"
            } else {
                "must close the attempt named as completed, failed, or abandoned, and the rest as completed or unwound"
            }));
        }
    }

    let entries = &transition.entries;
    if !matches!(entries.first().map(|e| &e.body),
        Some(EntryBody::ScopeResult { represented_attempt_id, .. })
            if *represented_attempt_id == outer.attempt_id)
        || !entries.iter().skip(1).all(|e| e.base.is_copy())
    {
        return Err(malformed(
            "must add a result entry for the outermost attempt and then only carried copies",
        ));
    }

    // The steps, one per closure, from the top of the stack outward.
    let live = state.context.head().ok_or(TransitionError::NoEpoch)?;
    let carried: Vec<EntryRef> = entries
        .iter()
        .skip(1)
        .flat_map(|e| e.base.derived_from.iter().copied())
        .collect();
    let expected = expected_steps(
        state,
        live,
        outer.resume_point,
        &carried,
        &transition.closed,
    )?;
    check_steps(&expected, &transition.unwind_steps)?;
    Ok(())
}

/// Compares recorded unwind steps with the ones the journal implies. The
/// contribution is the one field the journal cannot imply.
fn check_steps(expected: &[UnwindStep], found: &[UnwindStep]) -> Result<(), UnwindError> {
    let names = |steps: &[UnwindStep]| steps.iter().map(|s| s.attempt_id).collect::<Vec<_>>();
    if names(expected) != names(found) {
        return Err(UnwindError::StepsMismatch {
            expected: names(expected),
            found: names(found),
        });
    }
    for (want, got) in expected.iter().zip(found) {
        let wrong = |reason| UnwindError::WrongStep {
            attempt: got.attempt_id,
            reason,
        };
        if got.carried != want.carried {
            return Err(wrong(
                "it must list the removed entries from its region that are carried",
            ));
        }
        if got.operations != want.operations {
            return Err(wrong("its operation dispositions must be its closure's"));
        }
        let sorted =
            |grants: &[crate::id::GrantId]| grants.iter().copied().collect::<BTreeSet<_>>();
        if sorted(&got.released.grants) != sorted(&want.released.grants)
            || got.released.grants.len() != want.released.grants.len()
        {
            return Err(wrong(
                "it must release exactly the grants scoped to the attempt",
            ));
        }
        if got.released.capabilities != want.released.capabilities {
            return Err(wrong(
                "it must release exactly the capabilities loaded in the attempt's region",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::Map;

    use super::*;
    use crate::apply::{AnyEvent, ApplyError, Payload, SCHEMA_VERSION};
    use crate::control::{ApprovalMode, Grant, GrantScope};
    use crate::entry::{ContextEntry, Retention};
    use crate::epoch::{Epoch, EpochReason};
    use crate::event::{JournalEvent, SessionEvent};
    use crate::fold::harness::id;
    use crate::id::{OperationId, ProtocolGroupId, Seq, SequentialIdGen, SessionId};
    use crate::operation::{OperationDispositionKind, OperationOwner, OperationRecord};
    use crate::outcome::{Elided, Projection, Rung};
    use crate::proposal::{
        Decision, Proposal, ProposalKind, ProposalSurface, SignalHint, SignalKind, Verdict,
    };
    use crate::refs::Timestamp;
    use crate::scope::{Declaration, Scope, ScopeDraft};
    use crate::transition::{Enter, Succeed, enter, succeed};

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

    fn policy() -> PolicyId {
        PolicyId::new("signal_resolution.default", 1).unwrap()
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
                caused_by: Vec::new(),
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

        fn replay(&self) -> SessionState {
            SessionState::replay(&self.events).unwrap()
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

        fn append(&mut self, added: Vec<NewEntry>) -> Vec<EntryId> {
            let ids = added.iter().map(|e| e.id).collect();
            let command = self.append_command(added);
            let t = append(&self.state, command).unwrap();
            self.commit_transition(t);
            ids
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
            let added = (0..n).map(|_| self.content("work")).collect();
            self.append(added)
        }

        fn accept(&self, kind: ProposalKind, attempt_id: Option<AttemptId>) -> LifecycleDecision {
            let at = self.next_at();
            let proposal = Proposal {
                id: self.ids.next_id(),
                kind,
                proposed_by: model(),
                surface: ProposalSurface::Host,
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
                decision: Decision::Accept,
                reason_ref: None,
                defined_by: at,
            };
            LifecycleDecision::Embedded {
                proposal: Box::new(proposal),
                verdict: Box::new(verdict),
            }
        }

        /// Enters a scope whose hints name `hints`.
        fn enter(&mut self, goal: &str, hints: &[SignalKind]) -> AttemptId {
            let signal_hints = if hints.is_empty() {
                Vec::new()
            } else {
                vec![SignalHint {
                    kinds: hints.to_vec(),
                    note_ref: None,
                }]
            };
            let scope = Scope::new(ScopeDraft {
                id: self.ids.next_id(),
                goal_ref: obj(goal),
                goal_brief_ref: None,
                outcome_contract_ref: None,
                signal_hints,
                goal_authority: model(),
                declared: Declaration::Upfront,
                revises: None,
                template_ref: None,
                defined_by: self.next_at(),
            });
            let attempt_id = self.ids.next_id();
            let command = Enter {
                expected_head: self.head(),
                revision_id: self.ids.next_id(),
                scope,
                attempt_id,
                marker_id: self.ids.next_id(),
                initial: vec![self.content("goal brief")],
                decision: self.accept(ProposalKind::Enter, None),
                trigger: None,
                defined_by: self.next_at(),
            };
            let t = enter(&self.state, command).unwrap();
            self.commit_transition(t);
            attempt_id
        }

        fn signal(
            &self,
            raised_by: AttemptId,
            kind: SignalKind,
            requested_receiver: Option<AttemptId>,
        ) -> Signal {
            Signal {
                id: self.ids.next_id(),
                kind,
                raised_by,
                payload_ref: obj("what was found"),
                requested_receiver,
                defined_by: self.next_at(),
            }
        }

        /// Raises a signal and resolves it with the default resolver.
        fn raise(
            &mut self,
            raised_by: AttemptId,
            kind: SignalKind,
            requested_receiver: Option<AttemptId>,
        ) -> (SignalId, SignalResolution) {
            let signal = self.signal(raised_by, kind, requested_receiver);
            let signal_id = signal.id;
            self.commit(Payload::SignalRaised(signal)).unwrap();
            let resolution =
                resolve_default(&self.state, signal_id, policy(), self.next_at()).unwrap();
            self.commit(Payload::SignalResolved(resolution.clone()))
                .unwrap();
            (signal_id, resolution)
        }

        fn outcome(&self, attempt_id: AttemptId, signal_id: Option<SignalId>) -> Outcome {
            let at = self.next_at();
            Outcome {
                id: self.ids.next_id(),
                attempt_id,
                narrative_ref: Some(obj("narrative")),
                structured_ref: None,
                projections: vec![Projection {
                    id: self.ids.next_id(),
                    rung: Rung::new("result"),
                    content_ref: Some(obj("result")),
                    selected_entries: Vec::new(),
                    stated_facts: Vec::new(),
                    elided: Elided::default(),
                    authored_by: model(),
                    first_hand: true,
                    defined_by: at,
                }],
                exports: Vec::new(),
                notes: Vec::new(),
                source_refs: Vec::new(),
                signal_id,
                contract_check: None,
                template_ref: None,
                defined_by: at,
            }
        }

        fn unwind_command(&self, signal_id: SignalId) -> Unwind {
            let record = self.state.signals.get(signal_id).unwrap();
            let Some(ResolutionVerdict::UnwindTo { receiver }) =
                record.resolution.as_ref().map(|r| r.verdict.clone())
            else {
                panic!("not resolved to a receiver");
            };
            let frames = self.state.context.stack().unwrap();
            let at = frames
                .frames()
                .iter()
                .position(|f| f.attempt_id == receiver)
                .unwrap();
            let child = frames.frames()[at + 1].attempt_id;
            let outcome = self.outcome(child, Some(signal_id));
            Unwind {
                expected_head: self.head(),
                revision_id: self.ids.next_id(),
                signal_id,
                projection_id: outcome.projections[0].id,
                outcome,
                result_entry_id: self.ids.next_id(),
                operations: BTreeMap::new(),
                contributions: BTreeMap::new(),
                trigger: None,
                defined_by: self.next_at(),
            }
        }

        fn operation(&mut self, attempt: AttemptId) -> OperationId {
            let record = OperationRecord::requested(
                self.ids.next_id(),
                ses(),
                Some(attempt),
                None,
                obj("request"),
            );
            let op = record.id;
            self.commit(Payload::OperationRequested(record)).unwrap();
            op
        }

        fn grant(&mut self, attempt_id: AttemptId) -> crate::id::GrantId {
            let grant = Grant {
                id: self.ids.next_id(),
                permits_ref: obj("permits"),
                scope: GrantScope::Attempt { attempt_id },
                granted_by: ActorRef::User,
                defined_by: self.next_at(),
            };
            let grant_id = grant.id;
            self.commit(Payload::GrantGiven(grant)).unwrap();
            grant_id
        }
    }

    fn transition_error(err: ApplyError) -> TransitionError {
        match err {
            ApplyError::Transition(err) => err,
            other => panic!("expected a transition error, got {other:?}"),
        }
    }

    fn cancel(operation_id: OperationId) -> OperationDisposition {
        OperationDisposition {
            operation_id,
            disposition: OperationDispositionKind::CancellationRequested,
            new_owner: None,
        }
    }

    /// Spec 15.1: discovery finds that the strategy cannot work and raises
    /// `goal_infeasible`. Task hints at that kind, so the default resolver
    /// prefers it to the direct parent, and one transition closes discovery
    /// and the strategy, keeping task's path P (spec 8.3, invariant 18).
    #[test]
    #[expect(clippy::too_many_lines, reason = "the spec example, end to end")]
    fn spec_15_1_collapse_and_unwinding() {
        let mut s = Session::new();
        s.work(1);
        let task = s.enter("task", &[SignalKind::GOAL_INFEASIBLE]);
        s.work(2);
        let p = s.live();

        // R1: enter the strategy and do preliminary work, which loads a
        // capability and is given a grant.
        let a1 = s.enter("use installed tools", &[]);
        let capability = obj("tool search");
        s.append(vec![NewEntry::new(
            s.ids.next_id(),
            EntryBody::Capability {
                action: CapabilityAction::Add,
                capability_ref: capability,
            },
        )]);
        s.work(1);
        let grant = s.grant(a1);
        let a1_op = s.operation(a1);

        // R2: enter discovery and investigate. A user message arrives, which
        // is anchored to the session and must be carried.
        let d1 = s.enter("find suitable tools", &[]);
        s.work(2);
        let user = s
            .content("user correction")
            .with_retention(Retention::SESSION);
        let user_id = user.id;
        s.append(vec![user]);
        let d1_op = s.operation(d1);
        assert_eq!(s.stack(), vec![task, a1, d1]);

        // D1 raises. The default resolver considers A1 (no hint), then task
        // (hint, chosen).
        let (signal_id, resolution) = s.raise(d1, SignalKind::GOAL_INFEASIBLE, None);
        assert_eq!(
            resolution.verdict,
            ResolutionVerdict::UnwindTo { receiver: task }
        );
        let considered: Vec<_> = resolution
            .considered
            .iter()
            .map(|c| (c.attempt_id, c.hint_matched, c.chosen))
            .collect();
        assert_eq!(considered, vec![(a1, false, false), (task, true, true)]);
        assert_eq!(resolution.resolver, ActorRef::Harness);

        // Invariant 18: without dispositions for the operations anchored to
        // D1 and A1, the unwind is refused.
        assert!(matches!(
            unwind(&s.state, s.unwind_command(signal_id), &Rules, &s.ids),
            Err(TransitionError::OperationDispositions { .. })
        ));
        let mut command = s.unwind_command(signal_id);
        command.operations.insert(d1, vec![cancel(d1_op)]);
        assert!(matches!(
            unwind(&s.state, command.clone(), &Rules, &s.ids),
            Err(TransitionError::OperationDispositions { attempt, .. }) if attempt == a1
        ));
        command.operations.insert(a1, vec![cancel(a1_op)]);
        let outcome_id = command.outcome.id;
        let t = unwind(&s.state, command, &Rules, &s.ids).unwrap();

        // R5x: the basis is A1's resume point, the last entry of P.
        assert_eq!(t.operation, TransitionOperation::Unwind);
        assert_eq!(t.revision.basis, p.last().copied());
        assert!(matches!(
            t.entries[0].body,
            EntryBody::ScopeResult { represented_attempt_id, outcome_id: o, .. }
                if represented_attempt_id == a1 && o == outcome_id
        ));
        assert_eq!(t.entries.len(), 2);
        assert_eq!(
            t.entries[1].base.derived_from,
            vec![EntryRef {
                session_id: ses(),
                entry_id: user_id
            }]
        );
        // Both close as unwound; only A1's closure records the outcome.
        let closed: Vec<_> = t
            .closed
            .iter()
            .map(|c| (c.attempt_id, c.disposition, c.outcome_id))
            .collect();
        assert_eq!(
            closed,
            vec![
                (d1, ClosureDisposition::Unwound, None),
                (a1, ClosureDisposition::Unwound, Some(outcome_id)),
            ]
        );
        // One step per closed attempt, from the raiser outward.
        let [d1_step, a1_step] = t.unwind_steps.as_slice() else {
            panic!("expected two steps, got {:?}", t.unwind_steps);
        };
        assert_eq!(d1_step.attempt_id, d1);
        assert_eq!(
            d1_step.carried,
            vec![EntryRef {
                session_id: ses(),
                entry_id: user_id
            }]
        );
        assert_eq!(d1_step.operations, vec![cancel(d1_op)]);
        assert_eq!(d1_step.released, Released::default());
        assert_eq!(a1_step.attempt_id, a1);
        assert_eq!(a1_step.carried, Vec::<EntryRef>::new());
        assert_eq!(a1_step.operations, vec![cancel(a1_op)]);
        assert_eq!(a1_step.released.grants, vec![grant]);
        assert_eq!(a1_step.released.capabilities, vec![capability]);
        assert!(a1_step.contribution_ref.is_none());

        let t = s.commit_transition(t);
        // The receiver stays open and its path P survives.
        assert_eq!(s.stack(), vec![task]);
        let mut expected = p.clone();
        expected.extend(t.revision.added.iter().copied());
        assert_eq!(s.live(), expected);
        assert!(s.state.context.is_closed(d1) && s.state.context.is_closed(a1));
        assert_eq!(
            s.state.signals.get(signal_id).unwrap().carried_out_by,
            Some(t.revision.defined_by)
        );
        assert_eq!(s.replay(), s.state);

        // A signal is carried out once.
        assert!(matches!(
            check_collapse(&s.state, &t, &s.state.context.stack().unwrap()),
            Err(TransitionError::Unwind(UnwindError::AlreadyCarriedOut(_)))
        ));
    }

    /// The boundary rule (spec 8.3): a signal from discovery received by
    /// task cuts to strategy's resume point, and keeps task's work from
    /// before strategy started.
    #[test]
    fn boundary_rule_keeps_the_receivers_earlier_work() {
        let mut s = Session::new();
        let task = s.enter("task", &[]);
        let before_strategy = s.work(2);
        let strategy = s.enter("strategy", &[]);
        s.work(1);
        let discovery = s.enter("discovery", &[]);
        s.work(1);

        // Requested receiver: the default resolver walks up to it.
        let (signal_id, resolution) = s.raise(discovery, SignalKind::PREMISE_INVALID, Some(task));
        assert_eq!(
            resolution.verdict,
            ResolutionVerdict::UnwindTo { receiver: task }
        );
        assert_eq!(
            resolution
                .considered
                .iter()
                .map(|c| (c.attempt_id, c.chosen))
                .collect::<Vec<_>>(),
            vec![(strategy, false), (task, true)]
        );
        let t = unwind(&s.state, s.unwind_command(signal_id), &Rules, &s.ids).unwrap();
        assert_eq!(t.revision.basis, before_strategy.last().copied());
        s.commit_transition(t);
        assert_eq!(s.stack(), vec![task]);
        let live = s.live();
        assert!(before_strategy.iter().all(|e| live.contains(e)));
        assert_eq!(
            s.state.context.closure(discovery).unwrap().disposition,
            ClosureDisposition::Unwound
        );
        assert_eq!(s.replay(), s.state);
    }

    /// A hint is evidence, not a limit: a requested receiver without one
    /// receives the signal past a nearer ancestor whose scope hints at it.
    #[test]
    fn a_requested_receiver_wins_over_a_nearer_hint() {
        let mut s = Session::new();
        let task = s.enter("task", &[]);
        let strategy = s.enter("strategy", &[SignalKind::GOAL_MOOT]);
        let discovery = s.enter("discovery", &[]);

        let (signal_id, resolution) = s.raise(discovery, SignalKind::GOAL_MOOT, Some(task));
        assert_eq!(
            resolution.verdict,
            ResolutionVerdict::UnwindTo { receiver: task }
        );
        assert_eq!(
            resolution
                .considered
                .iter()
                .map(|c| (c.attempt_id, c.hint_matched, c.chosen))
                .collect::<Vec<_>>(),
            vec![(strategy, true, false), (task, false, true)]
        );
        let t = unwind(&s.state, s.unwind_command(signal_id), &Rules, &s.ids).unwrap();
        s.commit_transition(t);
        assert_eq!(s.stack(), vec![task]);
        assert_eq!(s.replay(), s.state);
    }

    /// Without a hint or a request, the direct parent receives: a one-level
    /// unwind that closes only the raiser, still with its step.
    #[test]
    fn direct_parent_receives_by_default() {
        let mut s = Session::new();
        let task = s.enter("task", &[SignalKind::GOAL_MOOT]);
        let strategy = s.enter("strategy", &[]);
        let discovery = s.enter("discovery", &[]);
        s.work(1);

        let (signal_id, resolution) = s.raise(discovery, SignalKind::NEEDS_DECISION, None);
        assert_eq!(
            resolution.verdict,
            ResolutionVerdict::UnwindTo { receiver: strategy }
        );
        // Every ancestor was considered; none hinted, so the parent is
        // chosen.
        assert_eq!(
            resolution
                .considered
                .iter()
                .map(|c| (c.attempt_id, c.hint_matched, c.chosen))
                .collect::<Vec<_>>(),
            vec![(strategy, false, true), (task, false, false)]
        );
        let t = unwind(&s.state, s.unwind_command(signal_id), &Rules, &s.ids).unwrap();
        assert_eq!(t.closed.len(), 1);
        assert_eq!(t.unwind_steps.len(), 1);
        s.commit_transition(t);
        assert_eq!(s.stack(), vec![task, strategy]);
        assert_eq!(s.replay(), s.state);
    }

    /// A signal no attempt receives reaches the session level: the root
    /// attempt has no parent, so the default resolver escalates. The user's
    /// later resolution decides it.
    #[test]
    fn unreceived_signals_reach_the_session_level() {
        let mut s = Session::new();
        let task = s.enter("task", &[]);
        s.work(1);
        let (signal_id, resolution) = s.raise(task, SignalKind::GOAL_INFEASIBLE, None);
        assert_eq!(resolution.verdict, ResolutionVerdict::Escalate);
        assert_eq!(resolution.considered, Vec::<ConsideredAttempt>::new());
        assert_eq!(
            s.state
                .signals
                .escalated()
                .map(|r| r.signal.id)
                .collect::<Vec<_>>(),
            vec![signal_id]
        );
        // Nothing unwinds an escalated signal.
        let append = s.append_command(vec![s.content("guidance")]);
        assert!(matches!(
            resume(&s.state, signal_id, append),
            Err(TransitionError::Unwind(UnwindError::NotResumed(_)))
        ));

        // The user resolves it as resume, and the raiser continues.
        let user = SignalResolution {
            signal_id,
            resolver: ActorRef::User,
            policy_id: policy(),
            considered: Vec::new(),
            verdict: ResolutionVerdict::Resume {
                guidance_ref: obj("keep going"),
            },
            defined_by: s.next_at(),
        };
        s.commit(Payload::SignalResolved(user.clone())).unwrap();
        assert_eq!(s.state.signals.escalated().count(), 0);
        // A final resolution is not replaced.
        let err = s.commit(Payload::SignalResolved(user)).unwrap_err();
        assert!(matches!(
            transition_error(err),
            TransitionError::Unwind(UnwindError::AlreadyResolved(_))
        ));
        let append = s.append_command(vec![s.content("guidance")]);
        let t = resume(&s.state, signal_id, append).unwrap();
        assert!(!t.changes_lifecycle());
        s.commit_transition(t);
        assert_eq!(s.stack(), vec![task]);
        assert_eq!(s.replay(), s.state);
    }

    /// A resolution that names no receiver still records the ancestors it
    /// considered, whether it escalates the signal or resumes the raiser.
    #[test]
    fn a_resolution_without_a_receiver_lists_the_ancestors_considered() {
        let mut s = Session::new();
        let task = s.enter("task", &[SignalKind::GOAL_MOOT]);
        let strategy = s.enter("strategy", &[]);
        let discovery = s.enter("discovery", &[]);
        let signal = s.signal(discovery, SignalKind::GOAL_MOOT, None);
        let signal_id = signal.id;
        s.commit(Payload::SignalRaised(signal)).unwrap();

        let considered = [(strategy, false), (task, true)]
            .map(|(attempt_id, hint_matched)| ConsideredAttempt {
                attempt_id,
                hint_matched,
                chosen: false,
                reason_ref: None,
            })
            .to_vec();
        for verdict in [
            ResolutionVerdict::Escalate,
            ResolutionVerdict::Resume {
                guidance_ref: obj("keep going"),
            },
        ] {
            let resolution = SignalResolution {
                signal_id,
                resolver: model(),
                policy_id: policy(),
                considered: considered.clone(),
                verdict,
                defined_by: s.next_at(),
            };
            s.commit(Payload::SignalResolved(resolution.clone()))
                .unwrap();
            let record = s.state.signals.get(signal_id).unwrap();
            assert_eq!(record.resolution.as_ref(), Some(&resolution));
        }
        assert_eq!(s.stack(), vec![task, strategy, discovery]);
        assert_eq!(s.replay(), s.state);
    }

    /// The reducer checks a signal and its resolution against the stack.
    #[test]
    fn raises_and_resolutions_are_checked() {
        let mut s = Session::new();
        let task = s.enter("task", &[SignalKind::GOAL_MOOT]);
        let strategy = s.enter("strategy", &[]);
        let discovery = s.enter("discovery", &[]);

        // A requested receiver must be an open ancestor of the raiser.
        let bad = s.signal(strategy, SignalKind::GOAL_MOOT, Some(discovery));
        let err = s.commit(Payload::SignalRaised(bad)).unwrap_err();
        assert!(matches!(
            transition_error(err),
            TransitionError::Unwind(UnwindError::NotAnAncestor { .. })
        ));
        let stranger: AttemptId = s.ids.next_id();
        let bad = s.signal(stranger, SignalKind::GOAL_MOOT, None);
        let err = s.commit(Payload::SignalRaised(bad)).unwrap_err();
        assert!(matches!(
            transition_error(err),
            TransitionError::Unwind(UnwindError::RaiserNotOpen(_))
        ));

        let signal = s.signal(discovery, SignalKind::GOAL_MOOT, None);
        let signal_id = signal.id;
        s.commit(Payload::SignalRaised(signal.clone())).unwrap();
        let err = s.commit(Payload::SignalRaised(signal)).unwrap_err();
        assert!(matches!(
            transition_error(err),
            TransitionError::Unwind(UnwindError::DuplicateSignal(_))
        ));

        let good = resolve_default(&s.state, signal_id, policy(), s.next_at()).unwrap();
        assert_eq!(good.verdict, ResolutionVerdict::UnwindTo { receiver: task });
        let refused = |s: &mut Session, resolution: SignalResolution| {
            transition_error(s.commit(Payload::SignalResolved(resolution)).unwrap_err())
        };

        // A wrong hint flag.
        let mut r = good.clone();
        r.considered[0].hint_matched = true;
        assert!(matches!(
            refused(&mut s, r),
            TransitionError::Unwind(UnwindError::HintMismatch { .. })
        ));
        // Out of order.
        let mut r = good.clone();
        r.considered.reverse();
        assert!(matches!(
            refused(&mut s, r),
            TransitionError::Unwind(UnwindError::ConsideredOutOfOrder(_))
        ));
        // A chosen attempt that is not the receiver.
        let mut r = good.clone();
        r.considered[0].chosen = true;
        assert!(matches!(
            refused(&mut s, r),
            TransitionError::Unwind(UnwindError::ChoiceMismatch(_))
        ));
        // A receiver that is not an ancestor.
        let mut r = good.clone();
        r.verdict = ResolutionVerdict::UnwindTo {
            receiver: discovery,
        };
        assert!(matches!(
            refused(&mut s, r),
            TransitionError::Unwind(UnwindError::NotAnAncestor { .. })
        ));
        // An unwind before any resolution.
        assert!(matches!(
            resolved_receiver(&s.state, signal_id),
            Err(UnwindError::Unresolved(_))
        ));

        s.commit(Payload::SignalResolved(good.clone())).unwrap();
        assert!(matches!(
            refused(&mut s, good),
            TransitionError::Unwind(UnwindError::AlreadyResolved(_))
        ));
        assert_eq!(s.replay(), s.state);
    }

    #[test]
    fn unwind_checks_the_outermost_outcome_contract() {
        let mut s = Session::new();
        let task = s.enter("task", &[]);
        s.enter("strategy", &[]);
        let discovery = s.enter("discovery", &[]);
        let (signal_id, _) = s.raise(discovery, SignalKind::GOAL_MOOT, Some(task));
        let t = unwind(&s.state, s.unwind_command(signal_id), &Rules, &s.ids).unwrap();
        crate::transition::assert_contract_results(&s.state, t);
    }

    /// A committed unwind that breaks a rule of spec 8.3 is refused by the
    /// reducer, so it cannot be replayed into a state.
    #[test]
    fn tampered_unwinds_are_refused() {
        let mut s = Session::new();
        let task = s.enter("task", &[]);
        let strategy = s.enter("strategy", &[]);
        let discovery = s.enter("discovery", &[]);
        s.work(1);
        let grant = s.grant(strategy);
        let (signal_id, _) = s.raise(discovery, SignalKind::GOAL_MOOT, Some(task));
        let good = unwind(&s.state, s.unwind_command(signal_id), &Rules, &s.ids).unwrap();

        let refused = |s: &mut Session, t: ContextTransition| {
            transition_error(
                s.commit(Payload::ContextTransitionCommitted(Box::new(t)))
                    .unwrap_err(),
            )
        };

        // Missing steps.
        let mut t = good.clone();
        t.unwind_steps.pop();
        assert!(matches!(
            refused(&mut s, t),
            TransitionError::Unwind(UnwindError::StepsMismatch { .. })
        ));
        // A step that does not release the attempt's grant.
        let mut t = good.clone();
        t.unwind_steps[1].released.grants.clear();
        assert!(matches!(
            refused(&mut s, t),
            TransitionError::Unwind(UnwindError::WrongStep { attempt, .. }) if attempt == strategy
        ));
        assert_eq!(good.unwind_steps[1].released.grants, vec![grant]);
        // A closure that is not unwound.
        let mut t = good.clone();
        t.closed[0].disposition = ClosureDisposition::Failed;
        assert!(matches!(
            refused(&mut s, t),
            TransitionError::Malformed { .. }
        ));
        // An outcome that does not carry the signal.
        let mut t = good.clone();
        t.outcomes[0].signal_id = None;
        assert!(matches!(
            refused(&mut s, t),
            TransitionError::Unwind(UnwindError::OutcomeWithoutSignal(_))
        ));
        // An unwind decided by an ordinary proposal, not a signal.
        let mut t = good.clone();
        t.decision = Some(s.accept(ProposalKind::Raise, Some(discovery)));
        assert!(matches!(
            refused(&mut s, t),
            TransitionError::Unwind(UnwindError::MissingSignal)
        ));
        // A signal decision on a finish.
        let mut t = good.clone();
        t.operation = TransitionOperation::Finish;
        t.closed[1].disposition = ClosureDisposition::Completed;
        assert!(matches!(
            refused(&mut s, t),
            TransitionError::Unwind(UnwindError::SignalOutsideUnwind)
        ));
        // Steps on a transition that closes one level.
        let mut t = append(&s.state, s.append_command(vec![s.content("x")])).unwrap();
        t.unwind_steps = good.unwind_steps.clone();
        assert!(matches!(
            refused(&mut s, t),
            TransitionError::Unwind(UnwindError::UnexpectedSteps)
        ));
        // A cut that keeps too little: task's own resume point.
        let mut t = good.clone();
        t.revision.basis = None;
        assert!(
            s.commit(Payload::ContextTransitionCommitted(Box::new(t)))
                .is_err()
        );

        // The untampered transition commits and round-trips through JSON.
        let json = serde_json::to_value(&good).unwrap();
        assert_eq!(json["decision"]["type"], "signal");
        assert_eq!(json["unwind_steps"].as_array().unwrap().len(), 2);
        let back: ContextTransition = serde_json::from_value(json).unwrap();
        assert_eq!(back, good);
        s.commit_transition(good);
        assert_eq!(s.stack(), vec![task]);
        assert_eq!(s.replay(), s.state);
    }

    /// Closing several levels on success (spec 8.3): a finish through an
    /// outer attempt, `completed` for the attempts whose goals were met and
    /// `unwound` for the rest.
    #[test]
    fn finish_through_closes_several_levels() {
        let mut s = Session::new();
        let task = s.enter("task", &[]);
        let before = s.work(1);
        let outer = s.enter("outer", &[]);
        let middle = s.enter("middle", &[]);
        let inner = s.enter("inner", &[]);
        s.work(1);

        let outcome = s.outcome(outer, None);
        let command = FinishThrough {
            expected_head: s.head(),
            revision_id: s.ids.next_id(),
            through: outer,
            disposition: ClosureDisposition::Completed,
            reason_ref: None,
            met: BTreeSet::from([inner]),
            projection_id: outcome.projections[0].id,
            outcome,
            result_entry_id: s.ids.next_id(),
            operations: BTreeMap::new(),
            contributions: BTreeMap::from([(middle, obj("what middle held"))]),
            decision: s.accept(ProposalKind::Finish, Some(inner)),
            trigger: None,
            defined_by: s.next_at(),
        };

        // A through that is not open is refused.
        let mut bad = command.clone();
        bad.through = s.ids.next_id();
        assert!(matches!(
            finish_through(&s.state, bad, &Rules, &s.ids),
            Err(TransitionError::NoOpenAttempt)
        ));
        // The attempt named must not close as unwound.
        let mut bad = command.clone();
        bad.disposition = ClosureDisposition::Unwound;
        assert!(matches!(
            finish_through(&s.state, bad, &Rules, &s.ids),
            Err(TransitionError::Malformed { .. })
        ));

        let t = finish_through(&s.state, command, &Rules, &s.ids).unwrap();
        assert_eq!(t.operation, TransitionOperation::Finish);
        assert_eq!(t.revision.basis, before.last().copied());
        let closed: Vec<_> = t
            .closed
            .iter()
            .map(|c| (c.attempt_id, c.disposition))
            .collect();
        assert_eq!(
            closed,
            vec![
                (inner, ClosureDisposition::Completed),
                (middle, ClosureDisposition::Unwound),
                (outer, ClosureDisposition::Completed),
            ]
        );
        assert_eq!(
            t.unwind_steps
                .iter()
                .map(|step| (step.attempt_id, step.contribution_ref))
                .collect::<Vec<_>>(),
            vec![
                (inner, None),
                (middle, Some(obj("what middle held"))),
                (outer, None)
            ]
        );
        s.commit_transition(t);
        assert_eq!(s.stack(), vec![task]);
        assert_eq!(s.replay(), s.state);

        // Through the top attempt it is an ordinary finish, with no steps.
        let top = s.enter("top", &[]);
        let outcome = s.outcome(top, None);
        let command = FinishThrough {
            expected_head: s.head(),
            revision_id: s.ids.next_id(),
            through: top,
            disposition: ClosureDisposition::Completed,
            reason_ref: None,
            met: BTreeSet::new(),
            projection_id: outcome.projections[0].id,
            outcome,
            result_entry_id: s.ids.next_id(),
            operations: BTreeMap::new(),
            contributions: BTreeMap::new(),
            decision: s.accept(ProposalKind::Finish, Some(top)),
            trigger: None,
            defined_by: s.next_at(),
        };
        let t = finish_through(&s.state, command, &Rules, &s.ids).unwrap();
        assert_eq!(t.unwind_steps, Vec::<UnwindStep>::new());
        s.commit_transition(t);
        assert_eq!(s.stack(), vec![task]);
        assert_eq!(s.replay(), s.state);
    }

    /// A succession in place keeps the body (spec 8.4), so the successor's
    /// step covers what the attempt it replaced loaded and received.
    #[test]
    fn steps_follow_a_succession_in_place() {
        let mut s = Session::new();
        let task = s.enter("task", &[]);
        let strategy = s.enter("strategy", &[]);
        let capability = obj("loaded before the succession");
        s.append(vec![NewEntry::new(
            s.ids.next_id(),
            EntryBody::Capability {
                action: CapabilityAction::Add,
                capability_ref: capability,
            },
        )]);
        let user = s.content("user message").with_retention(Retention::SESSION);
        let user_id = user.id;
        s.append(vec![user]);

        let old_scope = s.state.attempts.get(strategy).unwrap().scope_id;
        let successor = s
            .state
            .scopes
            .get(old_scope)
            .unwrap()
            .successor(ScopeDraft {
                id: s.ids.next_id(),
                goal_ref: obj("revised strategy"),
                goal_brief_ref: None,
                outcome_contract_ref: None,
                signal_hints: Vec::new(),
                goal_authority: model(),
                declared: Declaration::Upfront,
                revises: None,
                template_ref: None,
                defined_by: s.next_at(),
            });
        let revised = s.ids.next_id();
        let command = Succeed {
            expected_head: s.head(),
            revision_id: s.ids.next_id(),
            successor,
            attempt_id: revised,
            marker_id: s.ids.next_id(),
            revised_goal: s.content("revised goal"),
            reason_ref: None,
            operations: Vec::new(),
            decision: s.accept(ProposalKind::Succeed, Some(strategy)),
            trigger: None,
            defined_by: s.next_at(),
        };
        let t = succeed(&s.state, command).unwrap();
        s.commit_transition(t);
        let discovery = s.enter("discovery", &[]);
        assert_eq!(s.stack(), vec![task, revised, discovery]);

        let (signal_id, _) = s.raise(discovery, SignalKind::GOAL_MOOT, Some(task));
        let t = unwind(&s.state, s.unwind_command(signal_id), &Rules, &s.ids).unwrap();
        let [_, revised_step] = t.unwind_steps.as_slice() else {
            panic!("expected two steps, got {:?}", t.unwind_steps);
        };
        assert_eq!(revised_step.attempt_id, revised);
        assert_eq!(revised_step.released.capabilities, vec![capability]);
        assert_eq!(
            revised_step.carried,
            vec![EntryRef {
                session_id: ses(),
                entry_id: user_id
            }]
        );
        s.commit_transition(t);
        assert_eq!(s.stack(), vec![task]);
        assert_eq!(s.replay(), s.state);
    }

    /// Operations anchored to an unwound attempt can be transferred to the
    /// receiver, which stays open (spec 12.2).
    #[test]
    fn unwind_can_transfer_operations_to_the_receiver() {
        let mut s = Session::new();
        let task = s.enter("task", &[]);
        let strategy = s.enter("strategy", &[]);
        let op = s.operation(strategy);
        let (signal_id, _) = s.raise(strategy, SignalKind::GOAL_MOOT, None);
        let mut command = s.unwind_command(signal_id);
        command.operations.insert(
            strategy,
            vec![OperationDisposition {
                operation_id: op,
                disposition: OperationDispositionKind::Transferred,
                new_owner: Some(OperationOwner::Attempt(task)),
            }],
        );
        let t = unwind(&s.state, command, &Rules, &s.ids).unwrap();
        s.commit_transition(t);
        assert_eq!(
            s.state.operations.get(op).unwrap().anchor,
            crate::operation::OperationAnchor::Attempt(task)
        );
        assert_eq!(s.replay(), s.state);
    }
}
