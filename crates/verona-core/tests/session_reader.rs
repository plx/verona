//! Integration tests for independent read handles, command correlation, and
//! gap-free live or replayed transcripts (#396).

#![cfg(test)]

#[path = "session_reader/history.rs"]
mod history;
#[path = "session_reader/invocation.rs"]
mod invocation;
#[path = "session_reader/preview.rs"]
mod preview;
#[path = "session_reader/settings.rs"]
mod settings;

use std::sync::Arc;

use futures::{StreamExt, TryStreamExt};
use serde_json::json;
use verona_content::item::{Item, Role};
use verona_core::{
    api::SessionReader,
    r#loop::{AgentLoop, LoopConfig, LoopSetup},
    prepare::{ModelConfig, RequestPreamble},
    session::{Session, SessionEnv},
};
use verona_model::id::{Seq, SequentialIdGen};
use verona_protocol::{
    command::{ClientCommandId, Control, PermissionMode},
    event::{ClientEvent, Durable, ToolCallStatus},
};
use verona_provider::adapter::Credentials;
use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};
use verona_testkit::scripted::{Chunking, Script, ScriptedProvider, Turn};
use verona_tools::registry::ToolRegistry;

fn session(script: Script) -> (SessionEnv, AgentLoop) {
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().expect("in-memory journal")),
        Arc::new(MemoryObjectStore::new()),
    )
    .with_ids(Arc::new(SequentialIdGen::new()));
    let agent = AgentLoop::start(
        Session::create(env.clone()).expect("create the session"),
        LoopSetup {
            adapter: Arc::new(ScriptedProvider::new(script)),
            credentials: Credentials::None,
            tools: Arc::new(ToolRegistry::new()),
            preamble: RequestPreamble::default(),
            environment: None,
            config: LoopConfig::new(ModelConfig::new("demo")),
        },
    )
    .expect("start scripted loop");
    (env, agent)
}

/// Runs the async steps of a test that also replays a session, because a
/// replay may not run on an async worker.
fn block_on<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(future)
}

#[test]
fn live_and_every_reconnect_cursor_agree_with_cold_replay() {
    let script = Script::new()
        .turn(Turn::new().tool_call("call-1", "missing", json!({})))
        .turn(Turn::new().text("Finished."));
    let (env, mut agent) = session(script);
    let reader = agent.session().reader();
    let live = block_on(reader.subscribe(Seq::ZERO)).unwrap();
    let command = ClientCommandId::from("editor/α:7");
    agent.session_mut().with_command(&command, |s| {
        s.receive_user_message(&Item::text(Role::User, "Please help."))
            .unwrap();
    });
    let cursor = reader.head().unwrap();
    let second = block_on(reader.subscribe(cursor)).unwrap();
    block_on(agent.run()).unwrap();
    let state = reader.state().unwrap();
    assert_eq!(&state, agent.session().state());
    let input = &state.invocations.records().next().unwrap().input;
    let request = reader.object(input.request_ref).unwrap();
    assert!(
        String::from_utf8(request.bytes)
            .unwrap()
            .contains("Please help.")
    );
    assert!(state.context.revision(input.context_revision_id).is_some());
    drop(agent);
    let seen: Vec<_> = block_on(live.try_collect()).unwrap();
    let resumed: Vec<_> = block_on(second.try_collect()).unwrap();
    let final_pos = seen
        .iter()
        .rposition(|e| e.kind() == "invocation_finished")
        .unwrap();
    assert!(seen[..final_pos].iter().any(|e| e.kind() == "text_delta"));
    let mut active = false;
    for event in &seen {
        match event.kind() {
            "invocation_started" => {
                assert!(!active);
                active = true;
            }
            "invocation_finished" => {
                assert!(active);
                active = false;
            }
            _ if matches!(event, ClientEvent::Ephemeral(_)) => assert!(active),
            _ => {}
        }
    }
    assert!(!active);
    let durable: Vec<_> = seen.into_iter().filter(ClientEvent::is_durable).collect();
    check_transcript_pages(&reader, &durable);
    let kinds: Vec<_> = durable.iter().map(ClientEvent::kind).collect();
    assert_eq!(
        kinds,
        [
            "session_started",
            "message_received",
            "invocation_started",
            "invocation_finished",
            "tool_call_started",
            "tool_call_finished",
            "invocation_started",
            "invocation_finished"
        ]
    );
    let ClientEvent::Durable(received) = &durable[1] else {
        panic!("the event is durable")
    };
    assert_eq!(received.command, Some(command));
    assert!(matches!(&durable[5], ClientEvent::Durable(row)
        if matches!(&row.event, Durable::ToolCallFinished {status: ToolCallStatus::Failed | ToolCallStatus::Denied, result, ..} if !result.content.is_empty())));
    for pair in durable.windows(2) {
        assert!(pair[0].seq() < pair[1].seq());
    }
    assert_eq!(
        resumed
            .into_iter()
            .filter(ClientEvent::is_durable)
            .collect::<Vec<_>>(),
        durable
            .iter()
            .filter(|e| e.seq().unwrap() > cursor)
            .cloned()
            .collect::<Vec<_>>()
    );

    let cold = SessionReader::open(&env, reader.id()).unwrap();
    assert_eq!(cold.state().unwrap(), state);
    for frontier in 0..=reader.head().unwrap().get() + 1 {
        let after = Seq::new(frontier);
        let replay: Vec<_> =
            block_on(async { cold.subscribe(after).await?.try_collect().await }).unwrap();
        assert_eq!(
            replay,
            durable
                .iter()
                .filter(|e| e.seq().unwrap() > after)
                .cloned()
                .collect::<Vec<_>>()
        );
    }
}

// Include a one-event page for each tool settlement so that replay must
// find the corresponding request before the lower cursor (#672).
fn check_transcript_pages(reader: &SessionReader, durable: &[ClientEvent]) {
    let head = reader.head().expect("final journal position");
    assert_eq!(
        reader
            .transcript(Seq::ZERO, head)
            .expect("complete transcript"),
        durable
    );
    for event in durable {
        let through = event.seq().expect("durable event position");
        let after = Seq::new(through.get() - 1);
        assert_eq!(
            reader
                .transcript(after, through)
                .expect("single-event transcript"),
            std::slice::from_ref(event)
        );
    }
}

#[tokio::test]
async fn lag_recovers_durable_output_and_subsequent_commits() {
    let script = Script::new().turn(
        Turn::new()
            .text("x".repeat(1000))
            .chunking(Chunking::chars(1)),
    );
    let (env, mut agent) = session(script);
    agent.submit(&Item::text(Role::User, "Go")).unwrap();
    let reader = agent.session().reader();
    let after = reader.head().unwrap();
    let mut slow = reader.subscribe(after).await.unwrap();
    agent.run().await.unwrap();
    let first = slow.next().await.unwrap().unwrap();
    assert_eq!(first.kind(), "invocation_started");
    agent
        .session_mut()
        .set_control(Control::PermissionMode {
            mode: PermissionMode::Plan,
        })
        .unwrap();
    drop(agent);
    let mut seen = vec![first];
    seen.extend(slow.try_collect::<Vec<_>>().await.unwrap());
    assert_eq!(
        seen.iter().map(ClientEvent::kind).collect::<Vec<_>>(),
        [
            "invocation_started",
            "invocation_finished",
            "control_changed"
        ]
    );
    let cold = SessionReader::open(&env, reader.id()).unwrap();
    assert_eq!(
        seen,
        cold.subscribe(after)
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
    );
}

#[test]
fn nested_and_panicking_commands_restore_the_enclosing_attribution() {
    let (env, mut agent) = session(Script::new());
    let s = agent.session_mut();
    let outer = ClientCommandId::from("outer");
    let inner = ClientCommandId::from("inner");
    s.with_command(&outer, |s| {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            s.with_command(&inner, |s| {
                s.set_control(Control::Role {
                    role: "inner".into(),
                })
                .unwrap();
                panic!("simulated command failure");
            });
        }));
        assert!(panic.is_err());
        s.set_control(Control::Role {
            role: "outer".into(),
        })
        .unwrap();
    });
    s.set_control(Control::Role {
        role: "later".into(),
    })
    .unwrap();
    let rows = env.journal.read_events(&s.id(), Seq::ZERO).unwrap();
    let last = &rows[rows.len() - 3..];
    assert_eq!(
        last[0].unknown_fields.get("client_command_id"),
        Some(&json!("inner"))
    );
    assert_eq!(
        last[1].unknown_fields.get("client_command_id"),
        Some(&json!("outer"))
    );
    assert!(last[2].unknown_fields.get("client_command_id").is_none());
    assert!(last[0].command_id.is_some());
    assert_ne!(last[0].command_id, last[1].command_id);
    assert!(last[2].command_id.is_none());
}
