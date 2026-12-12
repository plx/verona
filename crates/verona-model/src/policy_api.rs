//! Reviewing lifecycle proposals and choosing signal receivers (#254).
//!
//! The host selects a versioned [`PolicySet`] by event, then consults a
//! [`Reviewer`] only where the corresponding mode is [`ApprovalMode::Auto`].
//! A reviewer is a pure interpretation of evidence the host already collected.
//! A model-backed implementation supplies its result here after inference.
//! These functions do no I/O and never execute a transition or a tool.
//!
//! Append the returned verdict or resolution using the same session head
//! used for review (spec 14.1). On conflict, re-evaluate against current
//! controls and evidence. Replay applies the recorded event without calling
//! the policy. After escalation the question belongs to the user.
//!
//! Manual decisions and standing permissions stay with the host. The
//! accept-all host rule can still embed its verdict in a transition or
//! use [`crate::unwind::resolve_default`] for a signal (spec 7, 8.3, 17).

use crate::{
    control::{ApprovalMode, DecisionKind},
    id::{InvocationId, ObjectRef, PolicyId, ProposalId, SignalId},
    policy::PolicySet,
    proposal::{
        ConsideredAttempt, Decision, Proposal, ProposalKind, ResolutionVerdict, Signal,
        SignalResolution, Verdict,
    },
    refs::{ActorRef, EventRef},
    state::SessionState,
    transition::TransitionError,
    unwind::{UnwindError, hints_at, raiser_position},
};

/// A policy's assessment of the proposal body. The host supplies the event,
/// and the session supplies the policy identity, mode and proposal ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Judgment {
    /// What to do with this proposal.
    pub decision: Decision,
    /// Explanation to return to the proposer, when recorded.
    pub reason_ref: Option<ObjectRef>,
}

/// An independent reviewer in auto mode. Implement the decisions the
/// reviewer supports. The default for every other question is escalation.
///
/// Implementations receive the live stack, controls, outstanding operations
/// and recorded evidence through [`SessionState`]. The versioned policy
/// determines how to weigh them. A recommendation cannot change the identity
/// or order of the input proposals and receiver candidates.
pub trait Reviewer {
    /// Version of the policy or prompt used by this reviewer.
    fn policy_id(&self) -> &PolicyId;

    /// The reviewer's own invocation, if the evidence came from one.
    /// The host is responsible for authenticating the reviewer and its
    /// evidence. A matching invocation ID detects direct self-review.
    /// Distinct or absent IDs alone cannot establish independence.
    fn invocation_id(&self) -> Option<InvocationId> {
        None
    }

    /// Assess one lifecycle or disposition proposal, including a proposed
    /// revision of a goal. A raise is decided by [`Self::resolve`] instead.
    fn review(&self, _state: &SessionState, _proposal: &Proposal) -> Judgment {
        Judgment {
            decision: Decision::Escalate,
            reason_ref: None,
        }
    }

    /// Consider all open ancestors from the raiser's parent outward.
    /// A hint is evidence. Any listed ancestor can receive the signal.
    fn resolve(
        &self,
        _state: &SessionState,
        _signal: &Signal,
        _candidates: &[ConsideredAttempt],
    ) -> ResolutionVerdict {
        ResolutionVerdict::Escalate
    }
}

/// A request for review that cannot produce a record.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReviewError {
    /// The destination event belongs to another journal.
    #[error("review event belongs to a different session")]
    WrongSession,
    /// The user has not opted into auto review for this kind of decision.
    #[error("auto review is not active for {0:?}")]
    WrongMode(DecisionKind),
    /// The selected policy is absent or its version differs.
    #[error("reviewer does not match the selected policy for {0:?}")]
    WrongPolicy(DecisionKind),
    /// The proposing invocation cannot review its own request.
    #[error("the proposal requires an independent review")]
    SelfReview,
    /// A raise needs a signal resolution, not a second decision record.
    #[error("resolve the raised signal instead")]
    RequiresSignal,
    /// The proposal or signal is unknown, already reviewed or invalid.
    #[error(transparent)]
    Transition(#[from] TransitionError),
}

fn selected(
    state: &SessionState,
    kind: DecisionKind,
    at: EventRef,
    reviewer: &dyn Reviewer,
    select: impl FnOnce(&PolicySet) -> &PolicyId,
) -> Result<PolicyId, ReviewError> {
    if state.session_id != Some(at.session_id) {
        return Err(ReviewError::WrongSession);
    }
    if state.controls.approval.get(kind) != ApprovalMode::Auto {
        return Err(ReviewError::WrongMode(kind));
    }
    state
        .policies
        .as_ref()
        .map(select)
        .filter(|id| *id == reviewer.policy_id())
        .cloned()
        .ok_or(ReviewError::WrongPolicy(kind))
}

/// Produce a [`crate::apply::Payload::VerdictRecorded`] payload for an
/// outstanding proposal. The returned record does not mutate the journal.
///
/// # Errors
/// Rejects unknown, previously reviewed or raised proposals, self-review,
/// and a different session, approval mode or selected policy.
pub fn review(
    state: &SessionState,
    id: ProposalId,
    reviewer: &dyn Reviewer,
    at: EventRef,
) -> Result<Verdict, ReviewError> {
    let record = state
        .context
        .proposal(id)
        .ok_or(TransitionError::UnknownProposal(id))?;
    if record.verdict.is_some() {
        return Err(TransitionError::AlreadyDecided(id).into());
    }
    let proposal = &record.proposal;
    let kind = match proposal.kind {
        ProposalKind::Raise => return Err(ReviewError::RequiresSignal),
        ProposalKind::Disposition => DecisionKind::Disposition,
        _ => DecisionKind::LifecycleProposal,
    };
    let policy_id = selected(state, kind, at, reviewer, |p| &p.approval)?;
    let invocation_id = reviewer.invocation_id();
    let decided_by = ActorRef::Model { invocation_id };
    if invocation_id.is_some() && decided_by == proposal.proposed_by {
        return Err(ReviewError::SelfReview);
    }
    let judgment = reviewer.review(state, proposal);
    Ok(Verdict {
        proposal_id: id,
        mode: ApprovalMode::Auto,
        decided_by,
        policy_id,
        decision: judgment.decision,
        reason_ref: judgment.reason_ref,
        defined_by: at,
    })
}

/// Produce a [`crate::apply::Payload::SignalResolved`] payload from all the
/// receiver candidates supplied to the reviewer. Only the selected ancestor
/// is marked chosen. Resume and escalation leave every candidate unchosen.
///
/// # Errors
/// Rejects a different session, mode or policy, a signal already considered,
/// an absent raiser or a receiver outside the open ancestors.
pub fn resolve(
    state: &SessionState,
    id: SignalId,
    reviewer: &dyn Reviewer,
    at: EventRef,
) -> Result<SignalResolution, ReviewError> {
    let policy_id = selected(state, DecisionKind::SignalResolution, at, reviewer, |p| {
        &p.signal_resolution
    })?;
    let record = state
        .signals
        .get(id)
        .ok_or(TransitionError::from(UnwindError::UnknownSignal(id)))?;
    if record.resolution.is_some() {
        return Err(TransitionError::from(UnwindError::AlreadyResolved(id)).into());
    }
    let signal = &record.signal;
    let stack = state.context.stack()?;
    let index = raiser_position(&stack, signal.raised_by).map_err(TransitionError::from)?;
    let mut considered: Vec<_> = stack.frames()[..index]
        .iter()
        .rev()
        .map(|frame| ConsideredAttempt {
            attempt_id: frame.attempt_id,
            hint_matched: hints_at(state, frame.attempt_id, signal),
            chosen: false,
            reason_ref: None,
        })
        .collect();
    let resolver = ActorRef::Model {
        invocation_id: reviewer.invocation_id(),
    };
    let verdict = reviewer.resolve(state, signal, &considered);
    if let ResolutionVerdict::UnwindTo { receiver } = verdict {
        let chosen = considered
            .iter_mut()
            .find(|c| c.attempt_id == receiver)
            .ok_or(TransitionError::from(UnwindError::NotAnAncestor {
                raiser: signal.raised_by,
                attempt: receiver,
            }))?;
        chosen.chosen = true;
    }
    Ok(SignalResolution {
        signal_id: id,
        resolver,
        policy_id,
        considered,
        verdict,
        defined_by: at,
    })
}

#[cfg(test)]
mod tests;
