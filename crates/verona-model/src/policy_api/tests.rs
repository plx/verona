//! Two independent policy versions exercised through stored journal events (#254).

use super::*;
use crate::{
    apply::{AnyEvent, Payload},
    control::ControlChange,
    fold::harness::{Session, id, obj},
    id::{AttemptId, IdGen},
    proposal::{InformedBy, ProposalSurface, SignalHint, SignalKind},
    scope::{Declaration, Scope},
    transition::{Enter, enter},
};
use proptest::prelude::*;

fn enable(s: &mut Session, decision: DecisionKind, mode: ApprovalMode) {
    s.commit(Payload::ControlChanged(ControlChange::ApprovalMode {
        decision,
        mode,
    }))
    .unwrap();
}

fn select(s: &mut Session, reviewer: &dyn Reviewer, signal: bool) {
    let default = PolicyId::new("default", 1).unwrap();
    let selected = reviewer.policy_id();
    s.commit(Payload::PolicySelected(PolicySet {
        scope_regime: default.clone(),
        approval: if signal { &default } else { selected }.clone(),
        signal_resolution: if signal { selected } else { &default }.clone(),
        projection: default.clone(),
        relief: default.clone(),
        capability: default,
    }))
    .unwrap();
}

fn reopen(s: &Session) -> SessionState {
    let events: Vec<_> = s
        .events
        .iter()
        .map(|event| {
            let row = event.to_stored().unwrap();
            AnyEvent::from_stored(&row.columns, &row.bytes).unwrap()
        })
        .collect();
    SessionState::replay(&events).unwrap()
}

fn propose(s: &mut Session, kind: ProposalKind) -> ProposalId {
    let proposal = Proposal {
        id: s.ids.next_id(),
        proposed_by: ActorRef::Model {
            invocation_id: Some(id(42)),
        },
        attempt_id: s.stack().last().copied(),
        kind,
        surface: ProposalSurface::ToolCall,
        body_ref: obj("proposal"),
        informed_by: Some(InformedBy {
            pressure: None,
            outstanding_operations: vec![s.ids.next_id()],
        }),
        defined_by: s.next_at(),
    };
    let id = proposal.id;
    s.commit(Payload::ProposalRecorded(proposal)).unwrap();
    id
}

struct FinishPolicy {
    id: PolicyId,
    inference: InvocationId,
}

impl Reviewer for FinishPolicy {
    fn policy_id(&self) -> &PolicyId {
        &self.id
    }
    fn invocation_id(&self) -> Option<InvocationId> {
        Some(self.inference)
    }

    fn review(&self, _: &SessionState, proposal: &Proposal) -> Judgment {
        let pending = proposal
            .informed_by
            .as_ref()
            .is_some_and(|info| !info.outstanding_operations.is_empty());
        if pending && self.id.version() >= 2 {
            Judgment {
                decision: Decision::Reject,
                reason_ref: Some(obj("finish outstanding work first")),
            }
        } else {
            Judgment {
                decision: Decision::Accept,
                reason_ref: None,
            }
        }
    }
}

fn policy(version: u32) -> FinishPolicy {
    FinishPolicy {
        id: PolicyId::new("finish", version).unwrap(),
        inference: id(86),
    }
}

#[test]
fn two_versions_judge_one_proposal_and_only_the_recorded_ruling_survives_replay() {
    let mut s = Session::new();
    s.enter("draw a map");
    enable(&mut s, DecisionKind::LifecycleProposal, ApprovalMode::Auto);
    let proposal = propose(&mut s, ProposalKind::Finish);
    let v1 = policy(1);
    let v2 = policy(2);
    select(&mut s, &v1, false);
    let first = review(&s.state, proposal, &v1, s.next_at()).unwrap();
    assert_eq!(first.decision, Decision::Accept);
    assert_eq!(first.policy_id, v1.id);
    select(&mut s, &v2, false);
    assert!(matches!(
        review(&s.state, proposal, &v1, s.next_at()),
        Err(ReviewError::WrongPolicy(_))
    ));
    let final_verdict = review(&s.state, proposal, &v2, s.next_at()).unwrap();
    assert_eq!(first.proposal_id, final_verdict.proposal_id);
    assert_eq!(final_verdict.decision, Decision::Reject);
    assert_eq!(
        final_verdict.reason_ref,
        Some(obj("finish outstanding work first"))
    );
    assert_eq!(final_verdict.policy_id, v2.id);
    assert_eq!(
        final_verdict.decided_by,
        ActorRef::Model {
            invocation_id: Some(id(86))
        }
    );
    assert_eq!(final_verdict.mode, ApprovalMode::Auto);
    let at = s
        .commit(Payload::VerdictRecorded(final_verdict.clone()))
        .unwrap();
    assert_eq!(at, final_verdict.defined_by);
    let restored = reopen(&s);
    assert_eq!(
        restored.context.proposal(proposal).unwrap().verdict,
        Some(final_verdict)
    );
    assert_eq!(restored.head_revision_id, s.head());
    assert!(review(&restored, proposal, &v2, s.next_at()).is_err());
}

#[test]
fn mode_is_independent_for_dispositions_and_the_proposer_cannot_rule() {
    let mut s = Session::new();
    let policy = policy(1);
    select(&mut s, &policy, false);
    enable(&mut s, DecisionKind::LifecycleProposal, ApprovalMode::Auto);
    let disposition = propose(&mut s, ProposalKind::Disposition);
    let change = propose(&mut s, ProposalKind::Succeed);
    assert!(review(&s.state, change, &policy, s.next_at()).is_ok());
    for mode in [ApprovalMode::AcceptAll, ApprovalMode::Manual] {
        enable(&mut s, DecisionKind::Disposition, mode);
        assert_eq!(
            review(&s.state, disposition, &policy, s.next_at()),
            Err(ReviewError::WrongMode(DecisionKind::Disposition))
        );
    }
    enable(&mut s, DecisionKind::Disposition, ApprovalMode::Auto);
    assert!(review(&s.state, disposition, &policy, s.next_at()).is_ok());
    let other = EventRef {
        session_id: id(99),
        ..s.next_at()
    };
    assert_eq!(
        review(&s.state, disposition, &policy, other),
        Err(ReviewError::WrongSession)
    );
    let self_review = FinishPolicy {
        inference: id(42),
        ..policy
    };
    assert_eq!(
        review(&s.state, change, &self_review, s.next_at()),
        Err(ReviewError::SelfReview)
    );
    let raised = propose(&mut s, ProposalKind::Raise);
    assert_eq!(
        review(&s.state, raised, &self_review, s.next_at()),
        Err(ReviewError::RequiresSignal)
    );
}

struct Router(PolicyId, ResolutionVerdict);

impl Reviewer for Router {
    fn policy_id(&self) -> &PolicyId {
        &self.0
    }

    fn resolve(
        &self,
        _: &SessionState,
        _: &Signal,
        candidates: &[ConsideredAttempt],
    ) -> ResolutionVerdict {
        assert!(candidates.iter().all(|c| !c.chosen));
        self.1.clone()
    }
}

fn ancestors(hints: &[bool]) -> (Session, SignalId, Vec<AttemptId>) {
    let mut s = Session::new();
    let mut attempts = Vec::new();
    for &hinted in hints {
        let mut scope = s.scope_draft("investigate", Declaration::Upfront);
        if hinted {
            scope.signal_hints.push(SignalHint {
                kinds: vec![SignalKind::GOAL_MOOT],
                note_ref: None,
            });
        }
        let attempt_id = s.ids.next_id();
        let transition = enter(
            &s.state,
            Enter {
                expected_head: s.head(),
                revision_id: s.ids.next_id(),
                scope: Scope::new(scope),
                attempt_id,
                marker_id: s.ids.next_id(),
                initial: vec![s.content("goal brief")],
                decision: s.accept(ProposalKind::Enter, None),
                trigger: None,
                defined_by: s.next_at(),
            },
        )
        .unwrap();
        s.commit_transition(transition);
        attempts.push(attempt_id);
    }
    let raiser = s.enter("raise");
    let signal = s.ids.next_id();
    s.commit(Payload::SignalRaised(Signal {
        id: signal,
        raised_by: raiser,
        kind: SignalKind::GOAL_MOOT,
        payload_ref: obj("finding"),
        requested_receiver: None,
        defined_by: s.next_at(),
    }))
    .unwrap();
    enable(&mut s, DecisionKind::SignalResolution, ApprovalMode::Auto);
    (s, signal, attempts)
}

#[test]
fn resume_escalation_and_invalid_receivers_cannot_choose_an_unrelated_attempt() {
    let (mut s, signal, _) = ancestors(&[false, true]);
    let key = PolicyId::new("routing", 1).unwrap();
    let raiser = *s.stack().last().unwrap();
    let mut router = Router(key, ResolutionVerdict::UnwindTo { receiver: raiser });
    select(&mut s, &router, false);
    assert!(matches!(
        resolve(&s.state, signal, &router, s.next_at()),
        Err(ReviewError::WrongPolicy(_))
    ));
    select(&mut s, &router, true);
    assert!(matches!(
        resolve(&s.state, signal, &router, s.next_at()),
        Err(ReviewError::Transition(TransitionError::Unwind(
            UnwindError::NotAnAncestor { .. }
        )))
    ));
    router.1 = ResolutionVerdict::Resume {
        guidance_ref: obj("continue"),
    };
    let resume = resolve(&s.state, signal, &router, s.next_at()).unwrap();
    assert_eq!(resume.verdict, router.1);
    assert!(resume.considered.iter().all(|c| !c.chosen));
    router.1 = ResolutionVerdict::Escalate;
    let escalate = resolve(&s.state, signal, &router, s.next_at()).unwrap();
    s.commit(Payload::SignalResolved(escalate)).unwrap();
    assert!(reopen(&s).signals.get(signal).unwrap().is_escalated());
    assert!(resolve(&s.state, signal, &router, s.next_at()).is_err());
}

proptest! {
    #[test]
    fn hints_do_not_limit_the_choice_and_all_candidates_survive_replay(
        hints in prop::collection::vec(any::<bool>(), 1..7),
        choice in 0_usize..7
    ) {
        let (mut s, signal, attempts) = ancestors(&hints);
        let receiver = attempts[choice % attempts.len()];
        let router = Router(PolicyId::new("routing", 2).unwrap(), ResolutionVerdict::UnwindTo { receiver });
        select(&mut s, &router, true);
        let selected = resolve(&s.state, signal, &router, s.next_at()).unwrap();
        prop_assert_eq!(selected.considered.len(), attempts.len());
        for (c, (id, matched)) in selected.considered.iter().zip(attempts.iter().zip(&hints).rev()) {
            prop_assert_eq!((c.attempt_id, c.hint_matched, c.chosen), (*id, *matched, *id == receiver));
        }
        prop_assert_eq!(&selected.policy_id, &router.0);
        s.commit(Payload::SignalResolved(selected.clone())).unwrap();
        let restored = reopen(&s);
        prop_assert_eq!(restored.signals.get(signal).unwrap().resolution.as_ref(), Some(&selected));
    }
}
