//! The host builds the preamble of a new session for the model that it starts on,
//! for a child (#1294) and for a session that a client starts (#1329).
use super::*;
use std::sync::Mutex;
use verona_commands::agent::Agent;
use verona_core::{
    api::{ChildRole, ChildStatus, NewSession},
    controls::ModelOverride,
    roles::RoleProviders,
};
use verona_model::id::ObjectRef;
use verona_protocol::event::ErrorInfo;
use verona_provider::{
    error::{ErrorDetail, ProviderError},
    request::SystemBlock,
};

/// What the host was asked to build a preamble for, in order.
type Built = Arc<Mutex<Vec<(String, bool)>>>;

/// An engine whose `child` role is on another provider than `main`, which is
/// also the fallback of `main`.
fn builder(f: &Fixture, main: &ScriptedProvider, child: &ScriptedProvider) -> EngineBuilder {
    let mut roles = RoleProviders::new(verona_catalog::model::Catalog::default());
    // Sessions share what they learn about an outage of a provider in here.
    roles.register("scripted", Arc::new(main.clone()), Credentials::None);
    roles.register("other", Arc::new(child.clone()), Credentials::None);
    let config = verona_config::load::Loader::new()
        .defaults(toml::toml! {
            [permissions]
            default_mode = "bypass"
            [roles.main]
            [roles.child]
            [roles.reviewer]
            [providers.priority]
            global = ["scripted", "other"]
            roles = { child = ["other"] }
            [providers.scripted.roles]
            main = { model = "main-model" }
            reviewer = { model = "main-model" }
            [providers.other.roles]
            main = { model = "fallback-model" }
            child = { model = "child-model" }
        })
        .load()
        .expect("configure two providers");
    f.builder_with_provider(main.clone())
        .roles(roles)
        .config(config)
}

/// Has the engine record the preambles that it builds. Each one names the model
/// of its session.
fn recording(builder: EngineBuilder) -> (EngineBuilder, Built) {
    let built = Built::default();
    let log = built.clone();
    let builder = builder.preambles(move |session: NewSession<'_>| {
        let model = session.model.model.to_string();
        log.lock()
            .expect("build log")
            .push((model.clone(), session.loads_deferred_tools));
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
        "main-model",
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
    let engine = builder(&f, &main, &other).preambles(|_| panic!("not a new session"));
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
    let engine = builder(&f, &main, &other).preambles(|session| {
        if session.model.model.as_str() == "main-model" {
            return Ok(RequestPreamble::default());
        }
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
    // The first one is the parent, which has no tool list.
    assert_eq!(loads, [true, true, false, false, true]);
}

fn start_with(controls: Vec<Control>) -> ClientCommand {
    let id = format!("start/{controls:?}");
    let cwd = None;
    ClientCommand::new(id, Command::StartSession { cwd, controls })
}

/// Has `session` answer its message number `count`.
async fn ask(session: &SessionHandle, count: usize) {
    let mut message = message(session);
    message.id = format!("ask/{count}").into();
    session.submit(message).await.expect("send a message");
    session.wait_idle().await.expect("answer the message");
}

#[tokio::test]
async fn a_session_gets_the_preamble_for_the_model_its_client_chose_and_keeps_it() {
    let f = Fixture::new();
    let (main, other) = (answers(1), answers(5));
    let (engine, built) = recording(builder(&f, &main, &other));
    let engine = engine.build();
    let role = |role: &str| Control::Role { role: role.into() };
    let pin = Control::ModelOverride {
        role: "main".into(),
        provider: "other".into(),
        model: "child-model".into(),
        effort: None,
    };
    let mut sessions = Vec::new();
    for controls in [vec![], vec![role("child")], vec![pin.clone()]] {
        let session = engine.open(start_with(controls)).await.unwrap();
        ask(&session, 1).await;
        sessions.push(session);
    }
    let models = ["main-model", "child-model", "child-model"];
    let expected = models.map(|model| (model.to_owned(), true));
    assert_eq!(*built.lock().unwrap(), expected);
    let mut first = Vec::new();
    for session in &sessions {
        first.extend(preambles(session).await);
    }
    assert_ne!(first[0], first[1]);
    assert_eq!(first[1], first[2]);

    // A later control changes the model and not the preamble, whether or not
    // the session has had a turn.
    let unused = engine.open(start_with(vec![role("main")])).await.unwrap();
    for (session, count) in [(&sessions[0], 2), (&unused, 1)] {
        let control = Command::SetControl {
            session: session.id(),
            control: pin.clone(),
        };
        let control = ClientCommand::new("pin", control);
        session.submit(control).await.expect("pin the model");
        ask(session, count).await;
        assert_eq!(preambles(session).await, vec![first[0]; count]);
        let requests = other.canonical_requests();
        let last = requests.last().expect("a request");
        assert_eq!(last.model.as_str(), "child-model");
        assert_eq!(last.preamble.system[0].text, "main-model");
    }

    let id = sessions[1].id();
    drop((unused, sessions, engine));
    let engine = builder(&f, &main, &other).preambles(|_| panic!("not a new session"));
    let session = resume(&engine.build(), id).await;
    ask(&session, 2).await;
    assert_eq!(preambles(&session).await, [first[1]; 2]);
    main.assert_finished();
    other.assert_finished();
}

#[tokio::test]
async fn a_session_that_starts_during_an_outage_gets_the_preamble_for_the_fallback() {
    let f = Fixture::new();
    let down = ProviderError::Server {
        detail: ErrorDetail::new("down"),
        should_retry: Some(false),
    };
    let main = ScriptedProvider::new(Script::new().turn(Turn::error(down)));
    let other = answers(2);
    let (engine, built) = recording(builder(&f, &main, &other));
    let engine = engine.build();
    let first = engine.open(start()).await.unwrap();
    ask(&first, 1).await;
    let second = engine.open(start_with(vec![])).await.unwrap();
    ask(&second, 1).await;

    let models = ["main-model", "fallback-model"];
    let expected = models.map(|model| (model.to_owned(), true));
    assert_eq!(*built.lock().unwrap(), expected);
    // The first session found out about the outage in its turn.
    for (request, preamble) in other.canonical_requests().iter().zip(models) {
        assert_eq!(request.model.as_str(), "fallback-model");
        assert_eq!(request.preamble.system[0].text, preamble);
    }
    main.assert_finished();
    other.assert_finished();
}

#[tokio::test]
async fn a_session_pinned_to_a_provider_that_is_out_gets_the_preamble_for_its_model() {
    let f = Fixture::new();
    let down = ProviderError::Server {
        detail: ErrorDetail::new("down"),
        should_retry: Some(false),
    };
    let main = answers(0);
    let other = ScriptedProvider::new(Script::new().turn(Turn::error(down)));
    let (engine, built) = recording(builder(&f, &main, &other));
    let engine = engine.build();
    let pin = |id: &str| {
        let control = Control::ModelOverride {
            role: "main".into(),
            provider: "other".into(),
            model: "child-model".into(),
            effort: None,
        };
        let (cwd, controls) = (None, vec![control]);
        ClientCommand::new(id, Command::StartSession { cwd, controls })
    };
    // The turn of the first session finds out about the outage. A pin has no
    // fallback, so nothing can serve the second session until it ends.
    for (id, reason) in [("first", "down"), ("second", "cooling down")] {
        let session = engine.open(pin(id)).await.unwrap();
        session.submit(message(&session)).await.unwrap();
        let error = session.wait_idle().await.unwrap_err();
        assert!(error.message.contains(reason), "{error:?}");
    }
    let expected = ("child-model".to_owned(), true);
    assert_eq!(*built.lock().unwrap(), [expected.clone(), expected]);

    let id = engine.open(pin("second")).await.unwrap().id();
    drop(engine);
    // A new registration of the provider has no outage.
    let other = answers(1);
    let session = resume(&builder(&f, &main, &other).build(), id).await;
    ask(&session, 2).await;
    let requests = other.canonical_requests();
    assert_eq!(requests[0].model.as_str(), "child-model");
    assert_eq!(requests[0].preamble.system[0].text, "child-model");
}

#[tokio::test]
async fn a_session_without_a_usable_model_starts_and_a_failed_build_stops_it() {
    let f = Fixture::new();
    let (main, other) = (answers(0), answers(0));
    let engine = builder(&f, &main, &other).preambles(|_| {
        let kind = ErrorKind::Internal;
        Err(ErrorInfo::new(kind, "the prompt has no template"))
    });
    let engine = engine.build();
    let role = "unknown".into();
    let controls = vec![Control::Role { role }];
    let session = engine.open(start_with(controls)).await.unwrap();
    session.submit(message(&session)).await.unwrap();
    let error = session.wait_idle().await.unwrap_err();
    assert!(error.message.contains("unknown"), "{error:?}");

    let rejected = engine.open(start()).await.unwrap_err();
    assert_eq!(rejected.error.message, "the prompt has no template");
}
