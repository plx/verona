//! Reopen an atomic epoch rebuild and lower actual provider-bound content (#241).
use super::tests::env;
use super::*;
use crate::prepare::{ModelConfig, NoHooks, PrepareInput, prepare};
use crate::scope_tools::materialize::StoreMaterializer;
use verona_content::{
    block::{ContentBlock, ProviderBinding, ReasoningBlock},
    item::Role,
};
use verona_model::{
    entry::{EntryBody, Retention},
    epoch::EpochReason,
    policy::TransitionCost,
    rebuild::{Method, Rebuild, Style, rebuild},
    refs::EntryRef,
    revision::{Trigger, TriggerKind},
    transition::{Append, NewEntry, append},
};
use verona_provider::request::SystemBlock;
use verona_provider_anthropic::client::AnthropicClient;

fn wire(s: &Session, preamble: &RequestPreamble) -> String {
    let state = s.state();
    let control = s.event_ref(s.next_id());
    let input = PrepareInput {
        session_id: s.id(),
        invocation_id: s.next_id(),
        context_revision_id: state.head_revision_id.expect("revision"),
        observed_through_seq: s.head(),
        control_revision_ref: &control,
        epoch: s.epoch().expect("epoch"),
        preamble,
        path: state.context.head().expect("live path"),
        config: &ModelConfig::new("claude-opus-4-5"),
    };
    let mat = StoreMaterializer::new(s.store()).with_state(state);
    let request = prepare(
        &input,
        &mat,
        &NoHooks,
        &AnthropicClient::new().expect("local adapter"),
        s.store(),
    )
    .expect("prepare");
    String::from_utf8(request.lowered.body.to_vec()).expect("wire JSON")
}

fn add_thought(s: &mut Session) -> EntryRef {
    let thought = Item::assistant(vec![
        ReasoningBlock {
            text: "private fixture thought".into(),
            signature: Some("frozen-signature".into()),
            binding: Some(ProviderBinding::provider("anthropic")),
            ..Default::default()
        }
        .into(),
        ContentBlock::text("An observable answer."),
    ]);
    let at = s.event_ref(s.next_id());
    let original = NewEntry::new(
        s.next_id(),
        EntryBody::Content {
            content_ref: s.put_json(&thought).expect("record fixture thought"),
            source_refs: vec![verona_model::refs::SourceRef::Event { event: at }],
            origin_attempt_id: None,
            protocol_group_id: None,
        },
    );
    let id = original.id;
    let t = append(
        s.state(),
        Append {
            expected_head: s.state().head_revision_id,
            revision_id: s.next_id(),
            added: vec![original],
            defined_by: at,
        },
    )
    .expect("record fixture thought");
    s.commit(vec![EventDraft::new(
        at.event_id,
        ActorRef::Harness,
        Payload::ContextTransitionCommitted(Box::new(t)),
    )])
    .expect("record fixture thought");
    EntryRef {
        session_id: s.id(),
        entry_id: id,
    }
}

pub(crate) fn copy_layout(s: &mut Session, preamble: &RequestPreamble, dropped: Vec<EntryRef>) {
    let at = s.event_ref(s.next_id());
    let layout = s
        .state()
        .context
        .head()
        .expect("copy fixture layout")
        .entries()
        .iter()
        .map(|source| {
            (
                NewEntry {
                    id: s.next_id(),
                    retention: source.base.retention,
                    body: source.body.clone(),
                    derived_from: vec![EntryRef {
                        session_id: s.id(),
                        entry_id: source.id(),
                    }],
                },
                Method::Copy,
            )
        })
        .collect();
    let c = Rebuild {
        from_revision: s.state().head_revision_id.expect("copy fixture layout"),
        to_epoch: s.next_id(),
        revision_id: s.next_id(),
        preamble_ref: s.put_json(preamble).expect("copy fixture layout"),
        reason: EpochReason::PreambleChange,
        style: Style::Selective,
        layout,
        dropped: vec![],
        opened: vec![],
        closed: vec![],
        decision: None,
        trigger: Trigger {
            kind: TriggerKind::Manual,
            evidence: vec![],
        },
        focus_ref: None,
        cost: TransitionCost {
            tokens_billed_again: 12,
            bound_content_dropped: dropped,
        },
        defined_by: at,
    };
    let t = rebuild(
        s.state(),
        c,
        &StoreMaterializer::new(s.store())
            .with_state(s.state())
            .cut_rules(),
    )
    .expect("copy fixture layout");
    s.commit(vec![EventDraft::new(
        at.event_id,
        ActorRef::Harness,
        Payload::ContextTransitionCommitted(Box::new(t)),
    )])
    .expect("copy fixture layout");
}

#[test]
fn the_writer_cannot_replace_an_epoch_with_a_standalone_start_event() {
    let mut s = Session::create(env()).unwrap();
    let prior = s.start_epoch(&RequestPreamble::default()).unwrap();
    let mut replacement = prior.clone();
    replacement.id = s.next_id();
    replacement.defined_by = s.event_ref(s.next_id());
    replacement.reason = EpochReason::Rebuild;
    let error = s
        .commit(vec![EventDraft::new(
            replacement.defined_by.event_id,
            ActorRef::Harness,
            Payload::EpochStarted(replacement),
        )])
        .unwrap_err();
    assert!(matches!(error, SessionError::EpochStarted(id) if id == prior.id));
    assert_eq!(s.epoch(), Some(&prior));
}

#[test]
fn a_reopened_rebuild_uses_its_new_preamble_and_omits_the_original_signature() {
    let env = env();
    let mut s = Session::create(env.clone()).unwrap();
    let initial = RequestPreamble::default();
    s.start_epoch(&initial).unwrap();
    s.receive_user_message(&Item::text(Role::User, "Use a scope."))
        .unwrap();
    let original = add_thought(&mut s);
    let old = wire(&s, &initial);
    assert!(old.contains("frozen-signature"));
    let mut preamble = RequestPreamble::default();
    preamble
        .base
        .system
        .push(SystemBlock::new("new-system", "Rebuilt instructions."));
    copy_layout(&mut s, &preamble, vec![original]);
    let reopened = Session::open(env, s.id()).unwrap();
    assert_eq!(reopened.epoch(), s.epoch());
    assert_eq!(reopened.state(), s.state());
    let preview = reopened
        .reader()
        .preview(
            &ModelConfig::new("claude-opus-4-5"),
            &AnthropicClient::new().unwrap(),
        )
        .unwrap();
    assert_eq!(preview.preamble_ref, preamble.object_ref().unwrap());
    let body = std::str::from_utf8(&preview.lowered.body).unwrap();
    assert!(body.contains("Rebuilt instructions.") && body.contains("An observable answer."));
    assert!(!body.contains("frozen-signature") && !body.contains("private fixture thought"));
    let new = wire(&reopened, &preamble);
    assert!(new.contains("Rebuilt instructions.") && new.contains("An observable answer."));
    assert!(!new.contains("frozen-signature") && !new.contains("private fixture thought"));
    assert!(
        reopened
            .state()
            .context
            .head()
            .unwrap()
            .entries()
            .iter()
            .any(|e| matches!(e.base.retention, Retention::Anchored { .. }))
    );
}
