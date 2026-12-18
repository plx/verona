//! Exercise focus selection during a real pressure rebuild after restart (#666).
use super::*;
use crate::{
    controls::read_object,
    inputs::Incoming,
    r#loop::{LoopConfig, LoopSetup, LoopStop},
    prepare::{ModelConfig, RequestPreamble},
    roles::RoleProviders,
    session::SessionEnv,
};
use serde_json::json;
use std::sync::Arc;
use verona_catalog::snapshot::from_models_dev_value;
use verona_config::{
    layer::{Layer, LayerData},
    load::Config,
    schema::Schema,
};
use verona_model::{id::Seq, transition::ContextTransition};
use verona_prompt::notices::Notice;
use verona_provider::adapter::{AdapterInfo, Credentials};
use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
use verona_tools::registry::ToolRegistry;

fn fixture() -> (AgentLoop, Arc<ScriptedProvider>) {
    let limits =
        |input| json!({"tool_call":true,"limit":{"context":240_000,"input":input,"output":4096}});
    let catalog = from_models_dev_value(
        json!({"local":{"models":{"main":limits(4096),"compact":limits(200_000)}}}),
        None,
    )
    .unwrap();
    let settings = r#"
[roles.main]
[roles.compaction]
[providers.priority]
global = ["local"]
[providers.local.roles.main]
model = "main"
[providers.local.roles.compaction]
model = "compact"
"#;
    let config = Config::from_layers(
        Schema::builtin(),
        vec![LayerData::from_toml(Layer::User, "user.toml", settings).unwrap()],
    )
    .unwrap();
    let provider = Arc::new(ScriptedProvider::new(
        Script::new()
            .adapter_info(AdapterInfo::new("local", "test"))
            .turn(Turn::new().text("test results ".repeat(12_000)))
            .turn(Turn::new().text("Historical checks complete."))
            .turn(Turn::new().text("Done.")),
    ));
    let setup = LoopSetup {
        adapter: provider.clone(),
        credentials: Credentials::None,
        preamble: RequestPreamble::default(),
        tools: Arc::new(ToolRegistry::new()),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("main")),
    };
    let s = Session::create(SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    ))
    .unwrap();
    let agent =
        AgentLoop::start_with_providers(s, setup, Some(&config), RoleProviders::new(catalog))
            .unwrap();
    (agent, provider)
}

#[derive(Clone, Copy, Debug)]
enum Input {
    User,
    Peer,
    Reminder,
}

#[expect(
    clippy::unwrap_in_result,
    reason = "setup failures panic; None means the input did not enter the context"
)]
fn queue(s: &mut Session, input: Input, n: usize) -> Option<(EntryId, ObjectRef, String)> {
    match input {
        Input::User => {
            let text = format!("Report only regressions from build {n}.");
            let id = s
                .receive_user_message(&Item::text(Role::User, &text))
                .unwrap();
            let state = s.state();
            return Some((
                state.context.head().unwrap().head_id().unwrap(),
                state.inbox.get(id).unwrap().received.content_ref,
                text,
            ));
        }
        Input::Peer => {
            let origin = EventRef {
                session_id: s.next_id(),
                event_id: s.next_id(),
            };
            let mut input = Incoming::plain(Item::text(Role::User, format!("Peer result {n}.")));
            input.actor = ActorRef::Session {
                session_id: origin.session_id,
            };
            let (mut message, draft) = s.receipt(&input).unwrap();
            message.origin = Some(origin);
            s.commit(vec![
                EventDraft::new(draft.id, input.actor, Payload::MessageReceived(message))
                    .caused_by(origin),
            ])
            .unwrap();
        }
        Input::Reminder => {
            s.queue_input(
                &Incoming::notice(Notice::Reminder {
                    text: format!("Remember time limit {n}."),
                })
                .unwrap(),
            )
            .unwrap();
        }
    }
    None
}

async fn check_focus(first: Input, rest: &[Input]) {
    let (mut agent, p) = fixture();
    let mut expected = queue(agent.session_mut(), first, 0);
    assert_eq!(Box::pin(agent.run()).await.unwrap().stop, LoopStop::EndTurn);
    for (i, step) in rest.iter().enumerate() {
        if let Some(request) = queue(agent.session_mut(), *step, i + 1) {
            expected = Some(request);
        }
    }
    let env = agent.session().env().clone();
    let id = agent.session().id();
    let setup = agent.setup.clone();
    drop(agent);

    let mut agent = AgentLoop::start(Session::open(env.clone(), id).unwrap(), setup).unwrap();
    let run = Box::pin(agent.run()).await.unwrap();
    assert_eq!(run.stop, LoopStop::EndTurn);
    let [summary, resumed] = run.invocations.as_slice() else {
        panic!("expected compaction then continuation")
    };
    p.assert_finished();
    let requests = p.requests();
    assert_eq!(requests[1].model.as_str(), "compact");
    let compact: CanonicalRequest = serde_json::from_slice(&requests[1].body).unwrap();
    let continued: CanonicalRequest = serde_json::from_slice(&requests[2].body).unwrap();
    let s = Session::open(env.clone(), id).unwrap();
    assert_eq!(s.state(), agent.session().state());
    let input = &s.state().invocations.get(*summary).unwrap().input;
    let focus: Vec<_> = compact
        .items
        .iter()
        .filter(|item| visible(&item.item.content).starts_with("Current focus: "))
        .collect();
    let events = env.journal.read_events(&id, Seq::ZERO).unwrap();
    let event = events
        .into_iter()
        .find(|e| e.data.get("rebuild").is_some())
        .unwrap();
    let transition: ContextTransition = serde_json::from_value(event.data).unwrap();
    let object = transition.rebuild.unwrap().focus_ref.unwrap();
    if let Some((entry_id, expected_object, text)) = expected {
        assert_eq!(focus.len(), 1);
        assert_eq!(
            visible(&focus[0].item.content),
            format!("Current focus: {text}")
        );
        assert_eq!(focus[0].source, entry_source(entry_id));
        assert!(input.included_source_refs.contains(&SourceRef::Entry {
            entry: EntryRef {
                session_id: id,
                entry_id
            }
        }));
        assert_eq!(object, expected_object);
        // The same receipt is still available at its new position after a carry.
        let state = s.state();
        let carried = state
            .context
            .head()
            .unwrap()
            .iter_rev()
            .find(|entry| crate::inputs::user_message_content(&state.inbox, &entry.body).is_some())
            .unwrap();
        assert_ne!(carried.id(), entry_id);
        assert_eq!(
            crate::inputs::user_message_content(&state.inbox, &carried.body),
            Some(expected_object)
        );
    } else {
        assert_eq!(focus, Vec::<&RequestItem>::new());
        assert_eq!(
            read_object::<String>(&s, object).unwrap(),
            "continue the active task"
        );
    }
    for message in s.state().inbox.messages() {
        let item: Item = read_object(&s, message.received.content_ref).unwrap();
        assert!(message.presented_in.contains(resumed));
        assert!(continued.items.iter().any(|i| i.item == item));
    }
}

#[test]
fn a_derived_note_citing_a_user_receipt_is_not_the_users_request() {
    use crate::inputs::user_message_content;
    use verona_model::entry::EntryBody;
    let (mut agent, _) = fixture();
    let s = agent.session_mut();
    let (_, original, _) = queue(s, Input::User, 1).unwrap();
    let note = s
        .put_json(&Item::text(Role::User, "Remember the time limit."))
        .unwrap();
    let state = s.state();
    let mut body = state
        .context
        .head()
        .unwrap()
        .iter_rev()
        .next()
        .unwrap()
        .body
        .clone();
    assert_eq!(user_message_content(&state.inbox, &body), Some(original));
    let EntryBody::Content { content_ref, .. } = &mut body else {
        panic!("expected a message")
    };
    *content_ref = note;
    assert_eq!(user_message_content(&state.inbox, &body), None);
}

#[tokio::test]
async fn non_user_receipts_preserve_the_latest_user_input_or_the_neutral_fallback() {
    use Input::{Peer, Reminder, User};
    check_focus(User, &[Peer, User, Peer, Reminder]).await;
    check_focus(User, &[Reminder, Peer]).await;
    check_focus(Peer, &[Peer, Reminder]).await;
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(16))]
    #[test]
    fn the_rebuild_and_request_agree_on_the_last_user_across_restart(
        inputs in proptest::collection::vec(
            proptest::sample::select(vec![Input::User, Input::Peer, Input::Reminder]), 2..9
        )
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(check_focus(inputs[0], &inputs[1..]));
    }
}
