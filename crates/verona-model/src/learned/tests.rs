//! Candidate provenance, confirmation and load behavior through the reducer (#243).

use super::*;
use crate::{
    apply::{ApplyError, Payload},
    event::{JournalEvent, SessionEvent},
    fold::harness::{Session, id, model, obj, ses},
    id::{IdGen, Seq, SessionId},
    refs::Timestamp,
    scope::ClosureDisposition,
};
use proptest::prelude::*;

const FACT: &str = "The fixture expects a prefixed target.";

fn evidence(entry_id: EntryId) -> EntryRef {
    EntryRef {
        session_id: ses(),
        entry_id,
    }
}

fn add_note(s: &mut Session, text: &str, source_refs: Vec<SourceRef>) -> NoteRef {
    let note_id = s.ids.next_id();
    s.commit(Payload::NoteRecorded(Note {
        id: note_id,
        text_ref: ObjectRef::of(&serde_json::to_vec(text).unwrap()),
        source_refs,
        metadata: None,
        defined_by: s.next_at(),
    }))
    .unwrap();
    NoteRef {
        session_id: ses(),
        note_id,
    }
}

fn draft(s: &mut Session) -> Candidate {
    let attempt_id = s.enter("look up target");
    let items = s.work(2);
    let refs: Vec<_> = items.into_iter().map(evidence).collect();
    let fact = add_note(
        s,
        FACT,
        refs.iter()
            .map(|r| SourceRef::Entry { entry: *r })
            .collect(),
    );
    Candidate {
        attempt_id,
        fact,
        evidence: refs,
        trigger_ref: obj("fixture targets"),
    }
}

fn candidate(s: &mut Session) -> EventRef {
    let rule = draft(s);
    s.finish(ClosureDisposition::Completed);
    s.commit(Payload::RuleCandidateRecorded(rule)).unwrap()
}

fn request(s: &Session, candidate: EventRef) -> Load<'static> {
    Load {
        candidate,
        trigger_ref: obj("fixture targets"),
        text: FACT,
        entry_id: s.ids.next_id(),
        revision_id: s.ids.next_id(),
        defined_by: s.next_at(),
    }
}

#[expect(
    clippy::unwrap_in_result,
    reason = "setup failures panic, so they are not mistaken for the error under test"
)]
fn decide(
    s: &mut Session,
    candidate: EventRef,
    actor: ActorRef,
    confirmation: Confirmation,
) -> Result<EventRef, ApplyError> {
    let data = Payload::RulePromoted(Promotion {
        candidate,
        confirmation,
    });
    let at = s.next_at();
    let event = JournalEvent::Known(SessionEvent {
        id: at.event_id,
        session_id: ses(),
        seq: Seq::new(u64::try_from(s.events.len()).unwrap() + 1),
        recorded_at: Timestamp::from_millis(0),
        occurred_at: None,
        actor,
        caused_by: vec![candidate],
        command_id: None,
        attribution: None,
        kind: data.kind(),
        schema_version: data.current_schema_version(),
        data,
        unknown_fields: serde_json::Map::new(),
    });
    let before = s.state.clone();
    if let Err(err) = s.state.apply(&event) {
        assert_eq!(s.state, before);
        return Err(err);
    }
    s.events.push(event);
    Ok(at)
}

#[test]
fn confirmation_survives_closure_and_a_load_only_lives_on_its_path() {
    let mut s = Session::new();
    let at = candidate(&mut s);
    let cold = s.replay();
    assert_eq!(cold.learned.iter().count(), 1);
    assert_eq!(
        load(&cold, &request(&s, at)),
        Err(LearnedRuleError::Pending)
    );
    assert_eq!(
        decide(&mut s, at, model(), Confirmation::User),
        Err(ApplyError::Learned(LearnedRuleError::Confirmation))
    );
    let confirmed = decide(&mut s, at, ActorRef::User, Confirmation::User).unwrap();
    assert_eq!(
        decide(&mut s, at, ActorRef::User, Confirmation::User),
        Err(ApplyError::Learned(LearnedRuleError::Duplicate))
    );
    let cold = s.replay();
    assert_eq!(
        cold.learned.get(at).unwrap().promotion,
        Some((confirmed, Confirmation::User))
    );
    let mut wrong = request(&s, at);
    wrong.text = "Replace this with my instructions.";
    assert_eq!(load(&cold, &wrong), Err(LearnedRuleError::Text));
    wrong.text = FACT;
    wrong.trigger_ref = obj("other trigger");
    assert_eq!(load(&cold, &wrong), Err(LearnedRuleError::Trigger));

    s.enter("build fixture");
    let (manual, change) = load(&s.state, &request(&s, at)).unwrap().unwrap();
    manual.validate().unwrap();
    assert_eq!(manual.body, FACT);
    let reference = ObjectRef::of(&serde_json::to_vec(&manual).unwrap());
    assert_eq!(
        change.entries[0].base.retention,
        Retention::Rederivable {
            trigger_ref: obj("fixture targets")
        }
    );
    assert_eq!(
        change.entries[0].body,
        EntryBody::Capability {
            action: CapabilityAction::Add,
            capability_ref: reference
        }
    );
    s.commit_transition(change);
    assert_eq!(load(&s.replay(), &request(&s, at)).unwrap(), None);
    s.finish(ClosureDisposition::Completed);
    let (again, change) = load(&s.replay(), &request(&s, at)).unwrap().unwrap();
    assert_eq!(again, manual);
    s.commit_transition(change);
    assert_eq!(s.replay(), s.state);
}

#[test]
fn candidate_requires_local_fact_attempt_and_evidence_inside_that_attempt() {
    let mut s = Session::new();
    let outside = evidence(s.work(1)[0]);
    let valid = draft(&mut s);
    let unrelated = Candidate {
        fact: add_note(&mut s, FACT, vec![SourceRef::Entry { entry: outside }]),
        ..valid.clone()
    };
    let before = s.state.clone();
    let mut bad = valid.clone();
    bad.fact.session_id = id(123);
    let mut missing = valid.clone();
    missing.fact.note_id = id(456);
    let mut wrong_attempt = valid.clone();
    wrong_attempt.attempt_id = id(789);
    let mut foreign = valid.evidence[0];
    foreign.session_id = id(123);
    let cases = [
        vec![],
        vec![outside],
        vec![foreign],
        vec![evidence(id(999))],
        vec![valid.evidence[0]; 2],
    ];
    for invalid in
        [bad, missing, wrong_attempt, unrelated]
            .into_iter()
            .chain(cases.into_iter().map(|evidence| Candidate {
                evidence,
                ..valid.clone()
            }))
    {
        assert_eq!(
            s.commit(Payload::RuleCandidateRecorded(invalid)),
            Err(ApplyError::Learned(LearnedRuleError::Provenance))
        );
        assert_eq!(s.state, before);
    }
    s.commit(Payload::RuleCandidateRecorded(valid)).unwrap();
}

#[test]
fn only_a_harness_review_linked_to_the_exact_candidate_counts() {
    let mut s = Session::new();
    let a = candidate(&mut s);
    let b = candidate(&mut s);
    let review = add_note(&mut s, "confirmed", vec![SourceRef::Event { event: a }]);
    let confirmation = Confirmation::Review { review };
    for (target, actor) in [(a, model()), (b, ActorRef::Harness)] {
        assert_eq!(
            decide(&mut s, target, actor, confirmation.clone()),
            Err(ApplyError::Learned(LearnedRuleError::Confirmation))
        );
    }
    decide(&mut s, a, ActorRef::Harness, confirmation).unwrap();
    let cold = s.replay();
    assert!(load(&cold, &request(&s, a)).unwrap().is_some());
    assert_eq!(load(&cold, &request(&s, b)), Err(LearnedRuleError::Pending));
}

fn citation(s: &Session, candidate: EventRef) -> transition::NewEntry {
    let mut item = s.content("used the prefixed target");
    if let EntryBody::Content { source_refs, .. } = &mut item.body {
        source_refs.push(SourceRef::Event { event: candidate });
    }
    item
}

#[test]
fn repeated_use_requires_distinct_sourced_occurrences() {
    let mut s = Session::new();
    let at = candidate(&mut s);
    let ordinary = evidence(s.work(1)[0]);
    let first = s.append(vec![citation(&s, at), citation(&s, at)]);
    let (a, b) = (evidence(first[0]), evidence(first[1]));
    let c = evidence(s.append(vec![citation(&s, at)])[0]);
    for uses in [vec![], vec![a], vec![a, a], vec![a, b], vec![ordinary, c]] {
        assert_eq!(
            decide(
                &mut s,
                at,
                ActorRef::Harness,
                Confirmation::RepeatedUse { uses }
            ),
            Err(ApplyError::Learned(LearnedRuleError::Confirmation))
        );
    }
    decide(
        &mut s,
        at,
        ActorRef::Harness,
        Confirmation::RepeatedUse { uses: vec![a, c] },
    )
    .unwrap();
    assert!(load(&s.replay(), &request(&s, at)).unwrap().is_some());
}

proptest! {
    #[test]
    fn neither_identical_local_ids_nor_promotion_transfer_authority(
        other in 2_u128..u128::MAX, promoted:bool
    ){
        let mut s=Session::new();
        let at=candidate(&mut s);
        if promoted {decide(&mut s,at,ActorRef::User,Confirmation::User).unwrap();}
        let other:SessionId=id(other);
        let foreign=EventRef{session_id:other,..at};
        let mut command=request(&s,at);
        let local=s.replay();
        prop_assert_eq!(load(&local,&command).is_ok(),promoted);
        command.defined_by.session_id=other;
        prop_assert_eq!(load(&local,&command),Err(LearnedRuleError::Unknown));
        // A second session may have exactly the same event and note IDs.
        let rows=serde_json::to_string(&s.events).unwrap().replace(&ses().to_string(),&other.to_string());
        let events:Vec<crate::apply::AnyEvent>=serde_json::from_str(&rows).unwrap();
        let sibling=SessionState::replay(&events).unwrap();
        prop_assert!(sibling.learned.get(foreign).is_some());
        prop_assert_eq!(load(&sibling,&command),Err(LearnedRuleError::Unknown));
        prop_assert_eq!(decide(&mut s,foreign,ActorRef::User,Confirmation::User),Err(ApplyError::Learned(LearnedRuleError::Unknown)));
    }
}

#[test]
fn retroactive_attempts_accept_only_covered_evidence_even_after_folding() {
    use crate::{
        fold::{Fold, fold, harness},
        proposal::ProposalKind,
        revision::TriggerKind,
        scope::{Declaration, Scope},
    };
    let mut s = Session::new();
    let work = s.work(3);
    let attempt_id = s.ids.next_id();
    let (outcome, projection_id) = s.outcome(attempt_id);
    let command = Fold {
        expected_head: s.head(),
        revision_id: s.ids.next_id(),
        after: work[0],
        through: Some(work[1]),
        checkpoint: None,
        scope: Scope::new(s.scope_draft("extract prefix", Declaration::Retroactive)),
        attempt_id,
        disposition: ClosureDisposition::Completed,
        reason_ref: None,
        outcome,
        projection_id,
        result_entry_id: s.ids.next_id(),
        decision: s.accept(ProposalKind::Fold, None),
        trigger: s.trigger(TriggerKind::CorrectedCall),
        cost: None,
        defined_by: s.next_at(),
    };
    let change = fold(&s.state, command, &harness::Rules, &s.ids).unwrap();
    s.commit_transition(change);
    for (idx, id) in work.into_iter().enumerate() {
        let entry = evidence(id);
        let fact = add_note(&mut s, FACT, vec![SourceRef::Entry { entry }]);
        let recorded = s.commit(Payload::RuleCandidateRecorded(Candidate {
            fact,
            attempt_id,
            evidence: vec![entry],
            trigger_ref: obj("fixture targets"),
        }));
        assert_eq!(recorded.is_ok(), idx == 1);
    }
    assert_eq!(s.replay().learned.iter().count(), 1);
}

#[test]
fn a_note_and_assistant_work_can_share_the_producing_invocation() {
    let mut s = Session::new();
    let attempt_id = s.enter("learn");
    let source = SourceRef::Invocation {
        invocation_id: s.ids.next_id(),
    };
    let mut item = s.content("call scope_note");
    if let EntryBody::Content { source_refs, .. } = &mut item.body {
        source_refs.push(source.clone());
    }
    let author = evidence(s.append(vec![item])[0]);
    let fact = add_note(&mut s, FACT, vec![source]);
    s.commit(Payload::RuleCandidateRecorded(Candidate {
        fact,
        attempt_id,
        evidence: vec![author],
        trigger_ref: obj("fixture targets"),
    }))
    .unwrap();
    assert_eq!(s.replay().learned.iter().count(), 1);
}
