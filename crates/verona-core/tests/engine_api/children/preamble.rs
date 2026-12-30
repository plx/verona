//! The host builds the preamble of a new session for the model that it starts on,
//! for a child (#1294) and for a session that a client starts (#1329). A child
//! that may not load tools starts with all of its tools (#1328).
use super::*;
use std::{collections::BTreeSet, sync::Mutex};
use verona_commands::agent::Agent;
use verona_context::tool_catalog::DeferredTools;
use verona_core::{
    api::{ChildRole, ChildStatus, NewSession},
    controls::ModelOverride,
    roles::RoleProviders,
};
use verona_model::id::ObjectRef;
use verona_protocol::event::ErrorInfo;
use verona_provider::{
    error::{ErrorDetail, ProviderError},
    request::{CanonicalRequest, Preamble, SystemBlock},
};

/// The model and the tools that the host was asked to build each preamble for,
/// in order.
type Built = Arc<Mutex<Vec<(String, Option<BTreeSet<String>>)>>>;

/// An engine whose `child` role is on another provider than `main`, which is
/// also the fallback of `main`.
pub(super) fn builder(
    f: &Fixture,
    main: &ScriptedProvider,
    child: &ScriptedProvider,
) -> EngineBuilder {
    builder_with_roles(main, child, |main| f.builder_with_provider(main))
}

/// The same for an engine from `build`.
fn builder_with_roles(
    main: &ScriptedProvider,
    child: &ScriptedProvider,
    build: impl FnOnce(ScriptedProvider) -> EngineBuilder,
) -> EngineBuilder {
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
    build(main.clone()).roles(roles).config(config)
}

/// Has the engine record the preambles that it builds. Each one names the model
/// of its session.
fn recording(builder: EngineBuilder) -> (EngineBuilder, Built) {
    let built = Built::default();
    let log = Arc::clone(&built);
    let builder = builder.preambles(move |session: NewSession<'_>| {
        let model = session.model.model.to_string();
        log.lock()
            .expect("build log")
            .push((model.clone(), session.tools.cloned()));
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

pub(super) async fn resume(engine: &Engine, session: SessionId) -> SessionHandle {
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
    let expected = models.map(|model| (model.to_owned(), None));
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

fn agent(name: &str, tools: &str) -> Agent {
    let text = format!("---\ndescription: Works.\ntools: {tools}\n---\nWork as {name}.");
    let file = format!("{name}.md");
    Agent::parse(std::path::Path::new(&file), &text).expect("agent profile")
}

/// Has the model delegate a task to each of these agents.
fn delegate(agents: &[&str]) -> Turn {
    agents.iter().fold(Turn::new(), |turn, agent| {
        let task = json!({"task":"Work.","agent":agent});
        turn.tool_call(format!("call-{agent}"), "child_spawn", task)
    })
}

#[tokio::test]
async fn the_host_learns_which_tools_a_child_is_limited_to() {
    let f = Fixture::new();
    let answer = || Turn::new().text("Done.");
    let main = ScriptedProvider::new(Script::new().turn(delegate(&["lead"])).turn(answer()));
    // The lead delegates before it answers.
    let script = Script::new().turn(delegate(&["reader"]));
    let other = ScriptedProvider::new(script.turn(answer()).turn(answer()));
    let (engine, built) = recording(builder(&f, &main, &other));
    let agents = [
        agent("lead", "[change, child_spawn]"),
        agent("reader", "[change, read]"),
    ];
    let engine = engine.with_child_tools(agents).build();
    let parent = engine.open(start()).await.unwrap();
    parent.submit(message(&parent)).await.unwrap();
    parent.wait_idle().await.unwrap();
    let children = replayed(&parent).await.session.children;
    let lead = children.keys().next().expect("a child");
    if let Some(lead) = engine.active(*lead) {
        lead.wait_idle().await.unwrap();
    }

    // The limit names the tools for loading a deferred tool too (#1328).
    let limited = |tools: &[&str]| {
        let tools = tools.iter().chain(&["tool_search", "call_tool"]);
        Some(tools.map(|t| (*t).to_owned()).collect())
    };
    let expected = [
        ("main-model".to_owned(), None),
        (
            "child-model".to_owned(),
            limited(&["change", "child_spawn"]),
        ),
        ("child-model".to_owned(), limited(&["change"])),
    ];
    assert_eq!(*built.lock().unwrap(), expected);
}

/// The host defers `change`. A child whose list has it gets the tools to load
/// it, although the list leaves them out. No other child gets them (#1330).
#[tokio::test]
async fn a_child_gets_a_way_to_load_tools_only_if_one_on_its_list_is_deferred() {
    let f = Fixture::new();
    let names = ["first", "second", "planner", "talker"];
    let main = ScriptedProvider::new(
        Script::new()
            .turn(delegate(&names))
            .turn(Turn::new().text("Done.")),
    );
    let other = answers(names.len());
    let mut tools = ToolRegistry::new();
    let plan = Arc::new(verona_tools_session::plan::PlanTool);
    let change = Arc::new(Change(f.root.clone()));
    tools.register(ToolOrigin::Builtin, plan).unwrap();
    tools.register(ToolOrigin::Builtin, change).unwrap();
    let engine = builder_with_roles(&main, &other, |main| {
        f.builder_with_tools(main, tools.clone(), true, &[], None)
    });
    let engine = engine.preambles(move |_| {
        let prompt = SystemPrompt { blocks: vec![] };
        let mut preamble =
            RequestPreamble::assemble_with_deferred(&prompt, &tools, |t| t.name() == "change");
        preamble.declare_scope_tools();
        Ok(preamble)
    });
    let engine = engine.with_child_tools([
        agent("first", "[change, update_plan]"),
        agent("second", "[change, update_plan]"),
        agent("planner", "[update_plan, scope_note]"),
        agent("talker", "[]"),
    ]);
    let engine = engine.build();
    let parent = engine.open(start()).await.unwrap();
    parent.submit(message(&parent)).await.unwrap();
    parent.wait_idle().await.unwrap();
    let state = replayed(&parent).await;
    for id in state.session.children.keys() {
        if let Some(child) = engine.active(*id) {
            child.wait_idle().await.unwrap();
        }
    }

    let requests = other.canonical_requests();
    let sent = |name: &str| {
        let prompt = format!("Work as {name}.");
        let of = |blocks: &[SystemBlock]| blocks.last().is_some_and(|b| b.text.trim() == prompt);
        let mut sent = requests.iter().filter(|r| of(&r.preamble.system));
        let mut preamble = sent.next().expect("a request").preamble.clone();
        preamble.system.pop();
        preamble
    };
    let names = |preamble: &Preamble| -> Vec<_> {
        let names = preamble.tools.iter().map(|tool| tool.spec.name());
        names.map(str::to_owned).collect()
    };
    let first = sent("first");
    assert_eq!(names(&first), ["update_plan", "tool_search", "call_tool"]);
    let [index] = &first.system[..] else {
        panic!("{:?}", first.system);
    };
    assert_eq!(index.text, DeferredTools::INDEX);
    assert_eq!(sent("second"), first);
    let planner = sent("planner");
    assert_eq!(names(&planner), ["update_plan", "scope_note"]);
    assert_eq!(planner.system, []);
    assert_eq!(sent("talker"), Preamble::default());
}

/// The child's tool list controls both the discovery cue and the call, even
/// if it knows a parent's spelling for the matching reader (#1597).
#[cfg(unix)]
#[tokio::test]
async fn a_matching_reader_needs_the_named_mode_in_the_child_profile() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use verona_content::block::ContentBlock;

    for (list, allowed) in [("[read]", false), ("[read, read.matches]", true)] {
        let fixture = resources::review_fixture();
        let calls = Arc::new(AtomicUsize::new(0));
        let main = ScriptedProvider::new(
            Script::new()
                .turn(delegate(&["examiner"]))
                .turn(Turn::new().text("Done.")),
        );
        let other = ScriptedProvider::new(
            Script::new()
                .turn(Turn::new().tool_call("find", "tool_search", json!({"query":"read.matches"})))
                .turn(Turn::new().tool_call(
                    "inspect",
                    "read_matches",
                    json!({"path":"src/retry.rs","patterns":["retry"]}),
                ))
                .turn(Turn::new().text("Checked.")),
        );
        let engine = builder_with_roles(&main, &other, |parent| {
            resources::with_deferred_reader(&fixture, parent, &calls)
        })
        .with_child_tools([agent("examiner", list)])
        .build();
        let parent = engine.open(start()).await.unwrap();
        parent.submit(message(&parent)).await.unwrap();
        parent.wait_idle().await.unwrap();
        let children = replayed(&parent).await.session.children;
        assert_eq!(children.len(), 1);
        let id = children.keys().next().unwrap();
        if let Some(child) = engine.active(*id) {
            child.wait_idle().await.unwrap();
        }
        main.assert_finished();
        other.assert_finished();
        let sent = other.canonical_requests();
        assert_eq!(sent.len(), 3);
        let initial = &sent[0].preamble;
        let offered = |name| initial.tools.iter().any(|tool| tool.spec.name() == name);
        assert!(offered("read"));
        assert_eq!(offered("tool_search"), allowed);
        assert_eq!(offered("call_tool"), allowed);
        assert!(!offered("read_matches"));
        assert_eq!(
            initial
                .system
                .iter()
                .any(|block| block.text.contains("read.matches")),
            allowed
        );
        let loads: Vec<_> = sent[1]
            .items
            .iter()
            .filter_map(|item| item.tool_load.as_ref().map(|load| load.name.as_str()))
            .collect();
        assert_eq!(loads, if allowed { &["read_matches"][..] } else { &[] });
        let result = sent[2]
            .items
            .iter()
            .flat_map(|item| item.item.tool_results())
            .find(|result| result.call_id.as_str() == "inspect")
            .unwrap();
        assert_eq!(result.is_error, !allowed);
        let shows_match = result.content.iter().any(|block| {
            matches!(block, ContentBlock::Text(text) if text.text.contains("if !retry() { break; }"))
        });
        assert_eq!(shows_match, allowed);
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(allowed));
    }
}

/// A host can use one preamble for all sessions, with its own manuals and
/// installed skills in the same index. Only the latter depend on the child's
/// access to the skill loader (#1403).
#[tokio::test]
async fn a_child_without_the_skill_tool_keeps_the_hosts_other_manuals() {
    let f = Fixture::new();
    let skills = scoped_skills::install(&f, 0);
    #[cfg(unix)]
    let packages = Some(scoped_skills::native(&f));
    #[cfg(not(unix))]
    let packages = None;
    let manual = verona_model::capability::Manual {
        name: "overview".into(),
        description: "Host guide.".into(),
        body: "Read this before making changes.".into(),
    };
    let main = ScriptedProvider::new(
        Script::new()
            .turn(delegate(&["reader"]))
            .turn(Turn::new().text("Done.")),
    );
    let other = answers(1);
    let engine = builder_with_roles(&main, &other, |main| {
        f.builder_with_resources(
            main,
            f.fixture_tools(),
            true,
            &[manual],
            Some(&skills),
            packages.as_ref(),
        )
    })
    .with_child_tools([agent("reader", "[scope_enter, scope_finish]")])
    .build();
    let parent = engine.open(start()).await.unwrap();
    ask(&parent, 1).await;
    let children = replayed(&parent).await.session.children;
    let id = children.keys().next().expect("reader");
    if let Some(reader) = engine.active(*id) {
        reader.wait_idle().await.unwrap();
    }
    let listing = |request: &CanonicalRequest| {
        let blocks = &request.preamble.system;
        let index = blocks
            .iter()
            .find(|block| block.text.starts_with("Available capabilities:"));
        index.expect("capability index").text.clone()
    };
    if packages.is_some() {
        let listed = |request: &CanonicalRequest| {
            request
                .preamble
                .system
                .iter()
                .any(|block| block.text.contains("Native window guide."))
        };
        assert!(listed(&main.canonical_requests()[0]));
        assert!(!listed(&other.canonical_requests()[0]));
        assert!(
            other.canonical_requests()[0]
                .preamble
                .tools
                .iter()
                .all(|tool| tool.spec.name() != "load_skill")
        );
    }
    assert_eq!(
        listing(&main.canonical_requests()[0]),
        "Available capabilities:\nguide: Test package\noverview: Host guide."
    );
    assert_eq!(
        listing(&other.canonical_requests()[0]),
        "Available capabilities:\noverview: Host guide."
    );
}

/// A profile's denial of a tool for loading others holds for its child and for
/// the children of that child. The host then defers nothing, so that each child
/// starts with every tool on its list (#1328).
#[tokio::test]
async fn a_child_that_may_not_load_tools_starts_with_all_of_its_tools() {
    for denied in ["tool_search", "call_tool"] {
        let f = Fixture::new();
        let answer = || Turn::new().text("Done.");
        let main = ScriptedProvider::new(Script::new().turn(delegate(&["lead"])).turn(answer()));
        // The lead delegates to an agent that denies nothing.
        let script = Script::new().turn(delegate(&["reader"]));
        let other = ScriptedProvider::new(script.turn(answer()).turn(answer()));
        let mut tools = ToolRegistry::new();
        let change = Arc::new(Change(f.root.clone()));
        tools.register(ToolOrigin::Builtin, change).unwrap();
        let engine = builder_with_roles(&main, &other, |main| {
            f.builder_with_tools(main, tools.clone(), true, &[], None)
        });
        let engine = engine.preambles(move |session| {
            let defers = session.loads_deferred_tools();
            let prompt = SystemPrompt { blocks: vec![] };
            Ok(RequestPreamble::assemble_with_deferred(
                &prompt,
                &tools,
                |tool| defers && tool.name() == "change",
            ))
        });
        let mut lead = agent("lead", "[change, child_spawn]");
        lead.denied_tools = [denied.to_owned()].into();
        let engine = engine.with_child_tools([lead, agent("reader", "[change]")]);
        let engine = engine.build();
        let parent = engine.open(start()).await.unwrap();
        parent.submit(message(&parent)).await.unwrap();
        parent.wait_idle().await.unwrap();
        let children = replayed(&parent).await.session.children;
        let lead = children.keys().next().expect("a child");
        if let Some(lead) = engine.active(*lead) {
            lead.wait_idle().await.unwrap();
            let children = replayed(&lead).await.session.children;
            let reader = children.keys().next().expect("a child of the child");
            if let Some(reader) = engine.active(*reader) {
                reader.wait_idle().await.unwrap();
            }
        }

        let names = |request: &CanonicalRequest| -> Vec<_> {
            let tools = request.preamble.tools.iter();
            tools.map(|tool| tool.spec.name().to_owned()).collect()
        };
        // The parent has no limit and can load `change`.
        let parent = names(&main.canonical_requests()[0]);
        assert!(!parent.contains(&"change".to_owned()), "{parent:?}");
        assert!(parent.contains(&denied.to_owned()), "{parent:?}");
        for request in other.canonical_requests() {
            let last = request.preamble.system.last().expect("a prompt");
            let expected: &[&str] = if last.text.contains("Work as lead") {
                &["change", "child_spawn"]
            } else {
                &["change"]
            };
            assert_eq!(names(&request), expected, "{denied}");
        }
        assert_eq!(other.canonical_requests().len(), 3, "{denied}");
    }
}

pub(super) fn start_with(controls: Vec<Control>) -> ClientCommand {
    let id = format!("start/{controls:?}");
    let cwd = None;
    ClientCommand::new(id, Command::StartSession { cwd, controls })
}

/// Has `session` answer its message number `count`.
pub(super) async fn ask(session: &SessionHandle, count: usize) {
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
    let expected = models.map(|model| (model.to_owned(), None));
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
    let expected = models.map(|model| (model.to_owned(), None));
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
    let expected = ("child-model".to_owned(), None);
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
