//! The host builds a new child's preamble for the model that the child starts on (#1294).
use super::*;
use std::sync::Mutex;
use verona_commands::agent::Agent;
use verona_core::{
    api::{ChildRole, ChildStatus, NewChild},
    controls::ModelOverride,
    roles::RoleProviders,
};
use verona_model::id::ObjectRef;
use verona_protocol::event::ErrorInfo;
use verona_provider::request::SystemBlock;

/// What the host was asked to build a preamble for, in order.
type Built = Arc<Mutex<Vec<(String, bool)>>>;

/// An engine whose `child` role is on another provider than `main`. The
/// preamble that it builds for a child names the child's model.
fn builder(f: &Fixture, main: &ScriptedProvider, child: &ScriptedProvider) -> EngineBuilder {
    let mut roles = RoleProviders::new(verona_catalog::model::Catalog::default());
    roles.register("other", Arc::new(child.clone()), Credentials::None);
    let config = verona_config::load::Loader::new()
        .defaults(toml::toml! {
            [permissions]
            default_mode = "bypass"
            [roles.main]
            [roles.child]
            [roles.reviewer]
            [providers.priority]
            global = ["scripted"]
            roles = { child = ["other"] }
            [providers.scripted.roles]
            main = { model = "main-model" }
            reviewer = { model = "main-model" }
            [providers.other.roles]
            child = { model = "child-model" }
        })
        .load()
        .expect("configure two providers");
    f.builder_with_provider(main.clone())
        .roles(roles)
        .config(config)
}

fn recording(builder: EngineBuilder) -> (EngineBuilder, Built) {
    let built = Built::default();
    let log = built.clone();
    let builder = builder.child_preambles(move |child: NewChild<'_>| {
        let model = child.model.model.to_string();
        log.lock()
            .expect("build log")
            .push((model.clone(), child.loads_deferred_tools));
        let mut preamble = RequestPreamble::default();
        preamble.push_system(SystemBlock::new("family", model));
        Ok(preamble)
    });
    (builder, built)
}

fn answers(count: usize) -> ScriptedProvider {
    let turns = std::iter::repeat_with(|| Turn::new().text("Done.")).take(count);
    ScriptedProvider::new(turns.fold(Script::new(), Script::turn))
}

/// The preamble of each request that a session sent.
async fn preambles(handle: &SessionHandle) -> Vec<ObjectRef> {
    let state = replayed(handle).await;
    let records = state.invocations.records();
    records.map(|record| record.input.preamble_ref).collect()
}

async fn resume(engine: &Engine, session: SessionId) -> SessionHandle {
    let command = Command::ResumeSession { session };
    let command = ClientCommand::new(format!("resume/{session}"), command);
    engine.open(command).await.expect("resume the session")
}

#[tokio::test]
async fn a_child_gets_the_preamble_for_the_model_it_starts_on_and_keeps_it() {
    let f = Fixture::new();
    let (main, other) = (answers(4), answers(4));
    let (engine, built) = recording(builder(&f, &main, &other));
    let engine = engine.build();
    let parent = engine.open(start()).await.unwrap();
    parent.submit(message(&parent)).await.unwrap();
    parent.wait_idle().await.unwrap();

    let reviewer = ChildRole {
        role: "reviewer".into(),
        ..ChildRole::default()
    };
    let pinned = ChildRole {
        model: Some(ModelOverride {
            provider: "scripted".into(),
            model: "agent-model".into(),
            effort: None,
        }),
        ..ChildRole::default()
    };
    let mut children = Vec::new();
    for selection in [ChildRole::default(), ChildRole::default(), reviewer, pinned] {
        let child = engine
            .spawn_child_with_role(&parent, SystemIdGen.next_id(), "task", selection)
            .await
            .unwrap();
        child.join().await.unwrap();
        children.push(child);
    }
    let nested = engine
        .spawn_child(children[2].handle(), SystemIdGen.next_id(), "task")
        .await
        .unwrap();
    nested.join().await.unwrap();
    pin_child_model(&parent, "child", "parent-model").await;
    let inherited = engine
        .spawn_child(&parent, SystemIdGen.next_id(), "task")
        .await
        .unwrap();
    inherited.join().await.unwrap();

    let models = [
        "child-model",
        "child-model",
        "main-model",
        "agent-model",
        "child-model",
        "parent-model",
    ];
    let expected = models.map(|model| (model.to_owned(), true));
    assert_eq!(*built.lock().unwrap(), expected);
    let mut requests = main.canonical_requests();
    let root = requests.remove(0);
    assert_eq!(root.preamble.system, []);
    requests.extend(other.canonical_requests());
    assert_eq!(requests.len(), models.len());
    for request in requests {
        let [system] = &request.preamble.system[..] else {
            panic!("one system block");
        };
        assert_eq!(system.text, request.model.as_str());
    }
    let first = preambles(children[0].handle()).await;
    assert_eq!(preambles(children[1].handle()).await, first);

    let id = children[0].handle().id();
    drop((inherited, nested, children, parent, engine));
    let engine = builder(&f, &main, &other).child_preambles(|_| panic!("not a new child"));
    let engine = engine.build();
    let child = resume(&engine, id).await;
    child.submit(message(&child)).await.unwrap();
    child.wait_idle().await.unwrap();
    assert_eq!(preambles(&child).await, [first[0]; 2]);
    main.assert_finished();
    other.assert_finished();
}

#[tokio::test]
async fn a_child_without_a_usable_model_starts_and_a_failed_build_stops_it() {
    let f = Fixture::new();
    let (main, other) = (answers(0), answers(0));
    let engine = builder(&f, &main, &other).child_preambles(|_| {
        let kind = ErrorKind::Internal;
        Err(ErrorInfo::new(kind, "the prompt has no template"))
    });
    let engine = engine.build();
    let parent = engine.open(start()).await.unwrap();
    let unknown = ChildRole {
        role: "unknown".into(),
        ..ChildRole::default()
    };
    let child = engine
        .spawn_child_with_role(&parent, SystemIdGen.next_id(), "task", unknown)
        .await
        .unwrap();
    let result = child.join().await.unwrap();
    assert_eq!(result.status, ChildStatus::Failed);
    let reason = result.reason.unwrap();
    assert!(reason.contains("unknown"), "{reason}");

    let error = engine
        .spawn_child(&parent, SystemIdGen.next_id(), "task")
        .await
        .unwrap_err();
    assert_eq!(error.message, "the prompt has no template");
}

#[tokio::test]
async fn the_host_learns_whether_a_child_can_load_deferred_tools() {
    let f = Fixture::new();
    let profiles = [
        ("any", ""),
        ("reader", "tools: [change]"),
        ("searcher", "tools: [change, tool_search]"),
        ("loader", "tools: [change, tool_search, call_tool]"),
    ];
    let agents = profiles.map(|(name, tools)| {
        let text = format!("---\ndescription: Works.\n{tools}\n---\nWork.");
        let file = format!("{name}.md");
        Agent::parse(std::path::Path::new(&file), &text).expect("agent profile")
    });
    let calls = profiles.iter().fold(Turn::new(), |turn, (name, _)| {
        turn.tool_call(*name, "child_spawn", json!({"task":"Work.","agent":name}))
    });
    let main = ScriptedProvider::new(Script::new().turn(calls).turn(Turn::new().text("Done.")));
    let other = answers(profiles.len());
    let (engine, built) = recording(builder(&f, &main, &other));
    let engine = engine.with_child_tools(agents).build();
    let parent = engine.open(start()).await.unwrap();
    parent.submit(message(&parent)).await.unwrap();
    parent.wait_idle().await.unwrap();
    let loads: Vec<_> = built.lock().unwrap().iter().map(|(_, l)| *l).collect();
    assert_eq!(loads, [true, false, false, true]);
}
