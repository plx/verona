//! Distinguish a final child reply from an internal turn at the iteration limit (#700).
use super::*;
use std::num::NonZeroUsize;
use verona_content::{
    block::ContentBlock,
    item::{Item, Role},
};
use verona_core::{
    api::{ChildRole, ChildStatus},
    controls::ModelOverride,
    r#loop::{LoopStop, RunOutcome},
    roles::RoleProviders,
    structured::OutputContract,
};
use verona_model::{event::EventKind, operation::OperationState, state::SentMessage};
use verona_protocol::event::Ephemeral;
use verona_provider::event::{DecodedResponse, StopReason};
use verona_tools_fs::read::ReadTool;

const HANDOFF: &str = "Internal notes about the test results.";
const NARRATION: &str = "I will check the file.";

fn engine(f: &Fixture, provider: &ScriptedProvider, config: LoopConfig) -> Engine {
    builder(f, provider, config).build()
}

fn builder(f: &Fixture, provider: &ScriptedProvider, config: LoopConfig) -> EngineBuilder {
    let store =
        ProjectStore::open(f.root.join("data"), Arc::new(ModelIndexer)).expect("open project");
    std::fs::write(f.root.join("notes"), "sample").expect("write sample file");
    let mut tools = ToolRegistry::new();
    tools
        .register(ToolOrigin::Builtin, Arc::new(ReadTool::new(Arc::default())))
        .expect("register read");
    let setup = LoopSetup {
        adapter: Arc::new(provider.clone()),
        credentials: Credentials::None,
        preamble: RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &tools),
        tools: Arc::new(tools),
        environment: Some(verona_tools::context::EnvironmentHandle::new::<
            Arc<dyn verona_exec::env::Environment>,
        >(Arc::new(
            verona_exec::local::LocalEnvironment::new(&f.root).expect("open local workspace"),
        ))),
        config,
    };
    let model =
        |input| json!({"tool_call":true,"limit":{"context":240_000,"input":input,"output":4096}});
    let catalog = verona_catalog::snapshot::from_models_dev_value(
        json!({"scripted":{"models":{"normal":model(4096),"compact":model(200_000)}}}),
        None,
    )
    .expect("load fixture models");
    let settings = verona_config::load::Loader::new()
        .defaults(toml::toml! {
            [roles.main]
            [roles.child]
            [roles.compaction]
            [providers.priority]
            global = ["scripted"]
            [providers.scripted.roles.main]
            model = "normal"
            [providers.scripted.roles.child]
            model = "normal"
            [providers.scripted.roles.compaction]
            model = "compact"
        })
        .load()
        .expect("configure scripted roles");
    EngineBuilder::new(
        Arc::new(store),
        SessionProjectAssigned {
            project_id: "demo".into(),
            basis: ProjectBasis::Declared,
            working_directory: serde_json::from_value(json!(f.root)).unwrap(),
            source: None,
        },
        setup,
    )
    .config(settings)
    .roles(RoleProviders::new(catalog))
}

fn limit(count: usize) -> LoopConfig {
    LoopConfig::new(ModelConfig::new("normal"))
        .with_max_iterations(NonZeroUsize::new(count).expect("positive iteration limit"))
}

fn pressure() -> Script {
    Script::new()
        .turn(
            Turn::new()
                .text("test results ".repeat(12_000))
                .stop(StopReason::Pause),
        )
        .turn(Turn::new().text(HANDOFF))
}

fn read_notes(reason: StopReason) -> Turn {
    Turn::new()
        .text(NARRATION)
        .tool_call("read-1", "read", json!({"path":"notes"}))
        .stop(reason)
}

async fn frozen_reply(child: &ChildSession, run: &RunOutcome, internal: &str) -> SentMessage {
    let id = *run.invocations.last().expect("last invocation");
    let reader = child.handle().reader();
    let state = replayed(child.handle()).await;
    let record = state.invocations.get(id).expect("invocation record");
    let object = reader
        .object(record.output_ref.expect("output reference"))
        .expect("read output");
    let output: DecodedResponse =
        serde_json::from_slice(&object.bytes).expect("decode child response");
    assert!(output.blocks.contains(&ContentBlock::text(internal)));
    let events = reader
        .offload(|reader| reader.events(Seq::ZERO, reader.head()?))
        .await
        .expect("child events");
    let completion = events
        .iter()
        .find(|e| {
            e.kind == EventKind::InvocationCompleted
                && e.attribution
                    .as_ref()
                    .is_some_and(|a| a.invocation_id == Some(id))
        })
        .expect("matching completion");
    if run.operations.is_empty() {
        assert_eq!(internal, HANDOFF);
        assert_eq!(
            completion
                .attribution
                .as_ref()
                .expect("completion attribution")
                .policy_id,
            Some(verona_context::compaction::policy())
        );
        assert!(
            events.iter().any(|e| e.data.get("rebuild").is_some()
                && e.caused_by.contains(&completion.event_ref()))
        );
    } else {
        let [op] = run.operations.as_slice() else {
            panic!("expected one file read")
        };
        let read = state.operations.get(*op).expect("read operation");
        assert_eq!(read.origin_invocation_id, Some(id));
        assert_eq!(read.state, OperationState::Completed);
    }
    let sent = state.outbox.messages().next().expect("frozen reply");
    let delivery = events
        .iter()
        .find(|e| e.event_ref() == sent.sent_by)
        .expect("outbox event");
    assert_eq!(delivery.caused_by, [completion.event_ref()]);
    sent.clone()
}

async fn exhausted(script: Script, count: usize, internal: &str) {
    let f = Fixture::new();
    let provider = ScriptedProvider::new(script.turn(Turn::new().text("combined")));
    let engine = engine(&f, &provider, limit(count));
    let parent = engine.open(start()).await.expect("open parent");
    let task = SystemIdGen.next_id();
    let child = engine
        .spawn_child(&parent, task, "first task")
        .await
        .expect("spawn child");
    let run = child
        .handle()
        .wait_idle()
        .await
        .expect("run child")
        .expect("child ran");
    assert_eq!(run.stop, LoopStop::IterationLimit);
    assert_eq!(run.invocations.len(), count);
    let sent = frozen_reply(&child, &run, internal).await;
    let result = child.join().await.expect("join child");
    assert_eq!(result.message, sent.sent.message_id);
    assert_eq!(result.status, ChildStatus::Stopped);
    assert_eq!(result.reason.as_deref(), Some("Iteration limit reached."));
    assert_eq!(result.text, "");
    let inbox = replayed(&parent).await.inbox;
    let receipt = &inbox.get(result.message).expect("received reply").received;
    assert_eq!(receipt.origin, Some(sent.sent_by));
    assert_eq!(receipt.in_reply_to, Some(task));
    assert_eq!(receipt.content_ref, sent.sent.content_ref);
    let bytes = parent
        .reader()
        .object(receipt.content_ref)
        .expect("read reply")
        .bytes;
    let item: Item = serde_json::from_slice(&bytes).expect("decode parent message");
    assert_eq!(
        item,
        Item::text(
            Role::User,
            format!(
                "Child session {} stopped.\nIteration limit reached.",
                result.child
            )
        )
    );
    parent.submit(message(&parent)).await.expect("ask parent");
    parent.wait_idle().await.expect("run parent");
    provider.assert_finished();
    let requests = provider.canonical_requests();
    let request = requests.last().expect("parent invocation");
    assert!(request.items.iter().any(|i| i.item == item));
    assert!(!Matcher::contains_text(internal).matches(request));
    let parent_id = parent.id();
    drop((child, parent, engine));
    check_reopened(&f, parent_id, result.child, task, result, count).await;
}

#[tokio::test]
async fn successful_handoff_on_last_iteration_stays_in_the_child() {
    exhausted(pressure(), 2, HANDOFF).await;
}

#[tokio::test]
async fn local_tool_narration_with_a_final_stop_stays_in_the_child() {
    for reason in [
        StopReason::EndTurn,
        StopReason::StopSequence { sequence: None },
    ] {
        exhausted(Script::new().turn(read_notes(reason)), 1, NARRATION).await;
    }
}

#[tokio::test]
async fn a_rejected_handoff_cannot_promote_the_last_tool_turn_to_an_answer() {
    let f = Fixture::new();
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(read_notes(StopReason::EndTurn).text("notes ".repeat(6000)))
            .turn(Turn::new().text(HANDOFF.repeat(2000))),
    );
    let engine = engine(&f, &provider, limit(2));
    let parent = engine.open(start()).await.unwrap();
    let task = SystemIdGen.next_id();
    let child = engine
        .spawn_child(&parent, task, "check notes")
        .await
        .unwrap();
    let result = child.join().await.unwrap();
    assert_eq!(result.status, ChildStatus::Failed);
    assert!(
        result
            .reason
            .unwrap()
            .contains("summary and retained inputs exceed")
    );
    assert_eq!(result.text, "");
    // The failed run has no RunOutcome. The fallback sees the earlier
    // presentation of the task, even though both outputs were recorded.
    let state = replayed(child.handle()).await;
    assert_eq!(state.inbox.get(task).unwrap().presented_in.len(), 1);
    assert_eq!(
        state
            .invocations
            .records()
            .filter(|r| r.output_ref.is_some())
            .count(),
        2
    );
    provider.assert_finished();
}

#[tokio::test]
async fn a_real_continuation_returns_its_structured_reply() {
    let f = Fixture::new();
    let provider = ScriptedProvider::new(
        pressure().turn(
            Turn::new()
                .expect(Matcher::contains_text(HANDOFF))
                .text("42"),
        ),
    );
    let config = limit(3).with_output_contract(OutputContract::new(json!({"type":"integer"})));
    let engine = engine(&f, &provider, config);
    let parent = engine.open(start()).await.unwrap();
    let child = engine
        .spawn_child(&parent, SystemIdGen.next_id(), "count results")
        .await
        .unwrap();
    let result = child.join().await.unwrap();
    assert_eq!(result.status, ChildStatus::Completed);
    assert_eq!(result.text, "42");
    assert_eq!(result.structured_output, Some(json!(42)));
    provider.assert_finished();
}

#[tokio::test]
async fn a_root_contract_reaches_no_new_child_and_an_old_child_keeps_its_own() {
    let f = Fixture::new();
    let contract = OutputContract::new(json!({"type":"integer"}));
    // Before #1292 the contract was part of the setup, so a child got it.
    let provider = ScriptedProvider::new(Script::new().turn(Turn::new().text("1")));
    let config = limit(3).with_output_contract(contract.clone());
    let engine = engine(&f, &provider, config);
    let parent = engine.open(start()).await.unwrap();
    let old = engine
        .spawn_child(&parent, SystemIdGen.next_id(), "count results")
        .await
        .unwrap();
    assert_eq!(old.join().await.unwrap().structured_output, Some(json!(1)));
    let old_id = old.handle().id();
    drop((old, parent, engine));

    let provider = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().text("plain"))
            .turn(Turn::new().text("2"))
            .turn(Turn::new().text("plain")),
    );
    let engine = builder(&f, &provider, limit(3))
        .output_contract(Some(contract))
        .build();
    let resume = Command::ResumeSession { session: old_id };
    let old = engine
        .open(ClientCommand::new("resume", resume))
        .await
        .unwrap();
    old.submit(message(&old)).await.unwrap();
    let run = old.wait_idle().await.unwrap().unwrap();
    assert_eq!(run.structured_output, Some(json!(2)));

    let parent = engine.open(start()).await.unwrap();
    let new = engine
        .spawn_child(&parent, SystemIdGen.next_id(), "describe results")
        .await
        .unwrap();
    let result = new.join().await.unwrap();
    assert_eq!(result.status, ChildStatus::Completed);
    assert_eq!(result.text, "plain");
    assert_eq!(result.structured_output, None);
    provider.assert_finished();
}

#[tokio::test]
async fn a_child_can_answer_in_a_role_named_compaction() {
    let f = Fixture::new();
    let provider = ScriptedProvider::new(
        Script::new().turn(
            Turn::new()
                .text("Public")
                .text(" answer")
                .stop(StopReason::StopSequence { sequence: None }),
        ),
    );
    let engine = engine(&f, &provider, limit(1));
    let parent = engine.open(start()).await.unwrap();
    let role = ChildRole {
        role: "compaction".into(),
        ..Default::default()
    };
    let child = engine
        .spawn_child_with_role(&parent, SystemIdGen.next_id(), "answer", role)
        .await
        .unwrap();
    let result = child.join().await.unwrap();
    assert_eq!(result.status, ChildStatus::Completed);
    assert_eq!(result.text, "Public answer");
    assert_eq!(provider.canonical_requests()[0].model.as_str(), "compact");
}

/// The advice is for the person who runs the host, and the parent's model could
/// not follow it (#1337).
#[tokio::test]
async fn only_the_client_of_a_child_without_a_key_gets_the_advice_of_the_host() {
    let f = Fixture::new();
    let provider = ScriptedProvider::new(Script::new());
    let mut roles = RoleProviders::new(verona_catalog::model::Catalog::default());
    roles.set_unavailable("other", "checked OTHER_KEY");
    roles.advise_unavailable("restart the host");
    let config = verona_config::load::Loader::new()
        .defaults(toml::toml! {
            [roles.child]
            [providers.priority]
            global = ["other"]
            [providers.other.roles.child]
            model = "child-model"
        })
        .load()
        .expect("configure the role of the child");
    let engine = f.builder_with_provider(provider.clone());
    let engine = engine.roles(roles).config(config).build();
    let parent = engine.open(start()).await.expect("open the parent");
    let pinned = ChildRole {
        model: Some(ModelOverride {
            provider: "other".into(),
            model: "pinned-model".into(),
            effort: None,
        }),
        ..ChildRole::default()
    };
    let unserved = "no provider can serve role `child` or its fallbacks";
    let rejected = "session override for role `child` on other cannot serve it: \
                    unavailable (checked OTHER_KEY)";
    for (selection, to_parent, to_client) in [
        (
            ChildRole::default(),
            unserved,
            format!("{unserved}: other: unavailable (checked OTHER_KEY)"),
        ),
        (pinned, rejected, rejected.to_owned()),
    ] {
        let child = engine
            .spawn_child_with_role(&parent, SystemIdGen.next_id(), "task", selection)
            .await
            .expect("start the child");
        let result = child.join().await.expect("the child's outcome");
        assert_eq!(result.status, ChildStatus::Failed);
        assert_eq!(result.reason.as_deref(), Some(to_parent));

        let handle = child.handle();
        let mut events = handle
            .reader()
            .subscribe(Seq::ZERO)
            .await
            .expect("subscribe to the child");
        handle
            .submit(message(handle))
            .await
            .expect("message the child");
        let error = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = events.try_next().await.expect("event").expect("open feed");
                if let ClientEvent::Ephemeral(frame) = event
                    && let Ephemeral::Error { error } = frame.event
                {
                    break error;
                }
            }
        })
        .await
        .expect("the error of the turn");
        assert_eq!(error.message, format!("{to_client}; restart the host"));
        // Of two callers that wait for the turn, only the one that passes the
        // error on to a client gets the advice (#1458).
        let waited = handle.wait_idle().await.expect_err("failed turn");
        assert_eq!(waited.message, to_client);
        assert_eq!(handle.wait_idle_for_client().await, Err(error));
    }
    provider.assert_finished();
}
