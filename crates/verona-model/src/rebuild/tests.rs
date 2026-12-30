//! Spec 15.6 and rejection/replay properties for complete replacement epochs.
use super::*;
use crate::{
    entry::{Anchor, CapabilityAction},
    fold::harness::{Rules, Session, obj, reference, ses},
    id::{AttemptId, IdGen, ProjectionId},
    outcome::Rung,
    proposal::ProposalKind,
    transition::{Finish, finish},
};
use proptest::prelude::*;

fn finish_with_headline(s: &mut Session, attempt: AttemptId) -> ProjectionId {
    let detailed = s.projection(Rung::RESULT);
    let headline = s.projection(Rung::HEADLINE);
    let projection_id = detailed.id;
    let headline_id = headline.id;
    let command = Finish {
        expected_head: s.head(),
        revision_id: s.ids.next_id(),
        disposition: ClosureDisposition::Completed,
        reason_ref: None,
        outcome: s.outcome_with(attempt, vec![detailed, headline]),
        projection_id,
        result_entry_id: s.ids.next_id(),
        operations: vec![],
        decision: s.accept(ProposalKind::Finish, Some(attempt)),
        trigger: None,
        defined_by: s.next_at(),
    };
    s.commit_transition(finish(&s.state, command, &Rules, &s.ids).unwrap());
    headline_id
}

fn user(s: &Session, text: &str) -> NewEntry {
    s.content(text).with_retention(Retention::Anchored {
        anchor: Anchor::Session,
    })
}

#[test]
fn example_15_6_coarsens_an_outcome_hoists_rules_and_finishes_at_the_new_resume_point() {
    let mut s = Session::new();
    s.append(vec![user(&s, "u1")]);
    let x = s.enter("X");
    let rule = crate::capability::entry(
        s.ids.next_id(),
        obj("rules"),
        CapabilityAction::Add,
        Retention::Rederivable {
            trigger_ref: obj("rules trigger"),
        },
    );
    let rule_x = s.append(vec![rule.clone()])[0];
    let headline = finish_with_headline(&mut s, x);
    s.append(vec![user(&s, "u2")]);
    s.enter("Y");
    let rule_y = s.append(vec![NewEntry {
        id: s.ids.next_id(),
        ..rule.clone()
    }])[0];
    s.finish(ClosureDisposition::Completed);
    let a3 = s.enter("A3");
    s.append(vec![s.content("a")]);
    s.enter("B");
    s.finish(ClosureDisposition::Completed);
    s.append(vec![s.content("b")]);
    let prior = s.state.context.head().unwrap().clone();
    let mut c = s.copying_rebuild();
    let entry = &mut c.layout[1];
    let EntryBody::ScopeResult { projection_id, .. } = &mut entry.0.body else {
        panic!("missing X outcome")
    };
    *projection_id = headline;
    entry.1 = Method::CoarserRung;
    let hoisted = NewEntry {
        id: s.ids.next_id(),
        derived_from: vec![reference(rule_x), reference(rule_y)],
        ..rule
    };
    let resume = hoisted.id;
    c.layout.insert(4, (hoisted, Method::Hoisted));
    let epoch = c.to_epoch;
    let t = rebuild(&s.state, c, &Rules).unwrap();
    let retained: Vec<_> = t.revision.added[..5].to_vec();
    assert!(
        t.entries
            .iter()
            .all(|e| e.base.is_copy() && e.base.epoch_id == epoch)
    );
    assert_eq!(t.revision.basis, None);
    assert_eq!(t.revision.previous_head, s.head());
    s.commit_transition(t);
    assert!(crate::carry::rederivable_present(
        s.state.context.head().unwrap(),
        &obj("rules trigger")
    ));
    assert_eq!(s.stack(), vec![a3]);
    assert_eq!(
        s.state.context.stack().unwrap().top().unwrap().resume_point,
        Some(resume)
    );
    assert!(
        s.state
            .context
            .epoch_tree(prior.epoch_id())
            .unwrap()
            .holds(&prior)
    );
    s.finish(ClosureDisposition::Completed);
    assert_eq!(&s.live()[..5], retained);
    assert_eq!(s.live().len(), 6);
    assert_eq!(s.replay(), s.state);
}

#[test]
fn hoist_preserves_the_lifetime_and_trigger_of_every_source() {
    let mut s = Session::new();
    let trigger = Retention::Rederivable {
        trigger_ref: obj("entered crate"),
    };
    let other = Retention::Rederivable {
        trigger_ref: obj("reading Rust"),
    };
    for (second, replacement, accepted) in [
        (trigger, trigger, true),
        (trigger, Retention::Region, false),
        (trigger, other, false),
        (other, trigger, false),
    ] {
        let mut originals = Vec::new();
        for retention in [trigger, second] {
            s.enter("read local rules");
            let rule = crate::capability::entry(
                s.ids.next_id(),
                obj("rules"),
                CapabilityAction::Add,
                retention,
            );
            originals.push(reference(s.append(vec![rule])[0]));
            s.finish(ClosureDisposition::Completed);
        }
        let mut c = s.copying_rebuild();
        let mut rule = crate::capability::entry(
            s.ids.next_id(),
            obj("rules"),
            CapabilityAction::Add,
            replacement,
        );
        rule.derived_from = originals;
        c.layout.push((rule, Method::Hoisted));
        assert_eq!(rebuild(&s.state, c, &Rules).is_ok(), accepted);
    }
}

#[test]
fn same_session_handoff_replaces_each_attempt_and_preserves_the_parent_chain() {
    let mut s = Session::new();
    s.append(vec![user(&s, "u1")]);
    let outer = s.enter("outer");
    let inner = s.enter("inner");
    let c = s.handoff_rebuild();
    let new = c.opened.iter().map(|a| a.id).collect::<Vec<_>>();
    let good = rebuild(&s.state, c, &Rules).unwrap();
    let mut changed = good.clone();
    changed.opened[1].continues = Some(outer);
    s.refuse(changed);
    let mut missing = good.clone();
    missing.closed.pop();
    s.refuse(missing);
    s.commit_transition(good);
    assert_eq!(s.stack(), new);
    for (predecessor, successor) in [outer, inner].into_iter().zip(new) {
        assert_eq!(
            s.state.context.closure(predecessor).unwrap().disposition,
            ClosureDisposition::Continued
        );
        assert_eq!(
            s.state.attempts.get(successor).unwrap().continues,
            Some(predecessor)
        );
    }
    assert_eq!(s.replay(), s.state);
}

#[test]
fn only_the_handled_message_may_leave_an_open_session_anchor() {
    use crate::{
        apply::Payload,
        message::{MessageDisposition, MessageHandled, MessageReceived},
        refs::{ActorRef, SourceRef},
    };
    let mut s = Session::new();
    let message_id = s.ids.next_id();
    s.commit(Payload::MessageReceived(MessageReceived {
        message_id,
        from: ActorRef::User,
        target_session_id: ses(),
        target_attempt_id: None,
        origin: None,
        in_reply_to: None,
        content_ref: obj("handled"),
    }))
    .unwrap();
    let anchored = |text: &str| {
        let mut entry = user(&s, text);
        if let EntryBody::Content { source_refs, .. } = &mut entry.body {
            *source_refs = vec![SourceRef::Message { message_id }];
        }
        entry
    };
    let ids = s.append(vec![anchored("handled"), anchored("different content")]);
    let drop_at = |s: &Session, i: usize| {
        let mut c = s.copying_rebuild();
        c.layout.remove(i);
        c.dropped.push(Dropped {
            entry: reference(ids[i]),
            disposition: Disposition::Archived,
        });
        c
    };
    assert!(rebuild(&s.state, drop_at(&s, 0), &Rules).is_err());
    let LifecycleDecision::Embedded { proposal, verdict } =
        s.accept(ProposalKind::Disposition, None)
    else {
        panic!("the decision is embedded")
    };
    let proposal_id = proposal.id;
    s.commit(Payload::ProposalRecorded(*proposal)).unwrap();
    s.commit(Payload::VerdictRecorded(*verdict)).unwrap();
    s.commit(Payload::MessageDispositionRecorded(MessageHandled {
        message_id,
        disposition: MessageDisposition::Answered,
        proposal_id,
    }))
    .unwrap();
    assert!(rebuild(&s.state, drop_at(&s, 1), &Rules).is_err());
    let accepted = rebuild(&s.state, drop_at(&s, 0), &Rules).unwrap();
    s.commit_transition(accepted);
    assert_eq!(s.replay(), s.state);
}

#[test]
fn an_older_recorded_epoch_boundary_keeps_its_empty_layout_and_prior_history() {
    let mut s = Session::new();
    s.append(vec![s.content("archived")]);
    let prior = s.state.context.head().unwrap().clone();
    let epoch = Epoch {
        id: s.ids.next_id(),
        session_id: ses(),
        reason: EpochReason::Rebuild,
        preamble_ref: obj("older saved preamble"),
        rebuilt_from: s.head(),
        defined_by: s.next_at(),
    };
    s.commit(crate::apply::Payload::EpochStarted(epoch))
        .unwrap();
    assert_eq!(s.live(), []);
    assert!(
        s.state
            .context
            .epoch_tree(prior.epoch_id())
            .unwrap()
            .holds(&prior)
    );
    s.append(vec![s.content("fresh")]);
    assert_eq!(s.replay(), s.state);
}

#[test]
fn grouped_copies_require_native_protocol_completeness_and_anchors_require_exact_carry() {
    let mut s = Session::new();
    let group = s.ids.next_id();
    let ids = s.append(vec![
        user(&s, "retain me"),
        s.grouped("call", group),
        s.grouped("result", group),
    ]);
    let mut partial = s.copying_rebuild();
    partial.layout.pop();
    partial.dropped.push(Dropped {
        entry: reference(ids[2]),
        disposition: Disposition::Archived,
    });
    assert!(matches!(
        rebuild(&s.state, partial, &Rules),
        Err(TransitionError::Cut(CutError::CopyInOpenGroup { .. }))
    ));
    let mut lost = s.copying_rebuild();
    lost.layout.remove(0);
    lost.dropped.push(Dropped {
        entry: reference(ids[0]),
        disposition: Disposition::Superseded,
    });
    assert!(rebuild(&s.state, lost, &Rules).is_err());
    let mut forged = s.copying_rebuild();
    let mut replacement = s.content("a substitute");
    replacement.derived_from.push(reference(ids[0]));
    forged.layout[0] = (replacement, Method::Authored);
    assert!(rebuild(&s.state, forged, &Rules).is_err());
}

proptest! {
    #[test]
    fn repeated_rebuilds_keep_every_prior_tree_and_enforce_derivations(depth in 0usize..5, n in 1usize..9, rounds in 1usize..5, pick in any::<usize>()) {
        let mut s=Session::new();
        for i in 0..depth { s.enter(&format!("level {i}")); }
        s.append((0..n).map(|i| s.content(&format!("item {i}"))).collect());
        let stack=s.stack();
        let mut paths=Vec::new();
        for _ in 0..rounds {
            paths.push(s.state.context.head().unwrap().clone());
            let t=rebuild(&s.state, s.copying_rebuild(), &Rules).unwrap();
            let i=pick%t.entries.len();
            let mut bad=t.clone();
            bad.entries[i].base.derived_from.clear();
            s.refuse(bad);
            s.commit_transition(t);
            prop_assert_eq!(s.stack(), stack.clone());
        }
        for path in paths { prop_assert!(s.state.context.epoch_tree(path.epoch_id()).unwrap().holds(&path)); }
        prop_assert_eq!(s.replay(),s.state);
    }
}
