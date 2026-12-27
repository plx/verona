//! Compare plain activation with a skill loaded by an enter proposal (#275).
use super::{
    commands::{approve_lifecycle, input_limit},
    *,
};
use verona_core::scheduler::SchedulerConfig;
use verona_model::{capability, control::GrantEndReason};
use verona_permissions::rule::{Layer, Rule, ToolSelector};
use verona_provider::request::{CanonicalRequest, ToolSpec};
use verona_skills::discover::{Discovery, Root, discover};
use verona_testkit::scripted::Matcher;

const MARKER: &str = "Private guide instructions.";
const EXTRA: &str = "Check each fixture carefully. ";

pub(super) fn install(f: &Fixture, extra: usize) -> Discovery {
    install_skill(f, extra, "")
}

fn install_skill(f: &Fixture, extra: usize, metadata: &str) -> Discovery {
    let directory = f.root.join("skills");
    std::fs::create_dir_all(directory.join("guide")).expect("create package");
    let source = format!(
        "---\nname: guide\ndescription: Test package\n{metadata}---\n{MARKER}\n{}",
        EXTRA.repeat(extra)
    );
    std::fs::write(directory.join("guide/SKILL.md"), source).expect("write guide");
    discover(
        &[Root {
            directory,
            boundary: f.root.clone(),
        }],
        &|_, _| Ok(()),
    )
}

fn permissions() -> SchedulerConfig {
    let mut config = SchedulerConfig::default();
    for name in [
        "scope_enter",
        "scope_finish",
        "scope_retry",
        "scope_succeed",
    ] {
        config
            .rules
            .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
    }
    config
}

/// The host's approval of the `Read` rule that the installed skill asks for.
fn preapproved(f: &Fixture, skills: &Discovery) -> verona_skills::grants::Policy {
    let mut config = verona_config::load::Loader::new()
        .flag(format!(
            "permissions.skill_grants=[{{manifest={},allow='Read'}}]",
            json!(skills.skills[0].path)
        ))
        .load()
        .unwrap();
    config.set_workspace_trusted(true);
    let root = verona_testkit::checkout::config_root(&f.root);
    verona_skills::grants::Policy::from_config(&config, &root).unwrap()
}

fn enter(name: &str) -> Turn {
    Turn::new().tool_call(
        "open",
        "scope_enter",
        json!({"goal":"Inspect the fixture.", "skill":name}),
    )
}

fn finish() -> Turn {
    Turn::new().tool_call("finish", "scope_finish", json!({"narrative":"Verified."}))
}

fn load() -> Turn {
    Turn::new().tool_call("open", "load_skill", json!({"name":"guide"}))
}

fn offered(request: &CanonicalRequest) -> bool {
    request.preamble.tools.iter().any(|tool| {
        matches!(&tool.spec,ToolSpec::Function{name,input_schema,..}
            if name=="scope_enter" && input_schema["properties"].get("skill").is_some())
    })
}

fn results(request: &CanonicalRequest, id: &str) -> Vec<bool> {
    request
        .items
        .iter()
        .flat_map(|item| item.item.tool_results())
        .filter(|result| result.call_id.as_str() == id)
        .map(|result| result.is_error)
        .collect()
}

async fn final_bytes(scoped: bool, extra: usize) -> usize {
    let fixture = Fixture::new();
    let skills = install(&fixture, extra);
    let mut script = Script::new().turn(if scoped { enter("guide") } else { load() });
    if scoped {
        script = script.turn(finish());
    }
    let provider = ScriptedProvider::new(script.turn(Turn::new().text("All done.")));
    let engine = fixture
        .builder_with_catalog(provider.clone(), true, &[], Some(&skills))
        .permissions(permissions())
        .interactive_approvals()
        .build();
    let handle = engine.open(start()).await.expect("open");
    handle.submit(message(&handle)).await.expect("start work");
    if scoped {
        approve_lifecycle(&handle, &["scope_enter", "scope_finish"]).await;
    }
    handle.wait_idle().await.expect("run");
    provider.assert_finished();
    let requests = provider.canonical_requests();
    let has_body = Matcher::contains_text(MARKER);
    assert!(offered(&requests[0]));
    assert!(!has_body.matches(&requests[0]));
    assert!(has_body.matches(&requests[1]));
    assert_eq!(results(&requests[1], "open"), [false]);
    let last = requests.last().expect("final request");
    assert_eq!(has_body.matches(last), !scoped);
    assert_eq!(results(last, "open"), [false]);
    assert_eq!(results(last, "finish"), Vec::<bool>::new());
    let replay = replayed(&handle).await;
    let active = capability::active(replay.context.head().expect("context"));
    assert_eq!(active.len(), usize::from(!scoped));
    assert_eq!(replay.attempts.attempts().count(), usize::from(scoped));
    let items: Vec<_> = last.items.iter().map(|item| &item.item).collect();
    serde_json::to_vec(&items)
        .expect("compact conversation")
        .len()
}

#[tokio::test]
async fn consulting_a_skill_leaves_both_explicit_activations_and_their_grants_available() {
    use verona_content::item::{Item, Role};
    use verona_core::{
        r#loop::AgentLoop,
        session::{EventDraft, Session, SessionEnv},
    };
    use verona_model::{
        apply::Payload,
        control::{ApprovalMode, ControlChange, DecisionKind, GrantScope},
        refs::ActorRef,
    };
    use verona_skills::skill::SkillName;
    use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};

    for scoped in [false, true] {
        let f = Fixture::new();
        let skills = install_skill(&f, 0, "allowed-tools: Read\n");
        let mut policy = permissions();
        policy.skill_grants = preapproved(&f, &skills);
        let provider = ScriptedProvider::new(
            Script::new()
                .turn(if scoped { enter("guide") } else { load() })
                .turn(Turn::new().text("Pause.")),
        );
        let mut session = Session::create(SessionEnv::new(
            Arc::new(SqliteJournal::open_in_memory().unwrap()),
            Arc::new(MemoryObjectStore::new()),
        ))
        .unwrap();
        session
            .commit(vec![EventDraft::new(
                session.next_id(),
                ActorRef::User,
                Payload::ControlChanged(ControlChange::ApprovalMode {
                    decision: DecisionKind::LifecycleProposal,
                    mode: ApprovalMode::AcceptAll,
                }),
            )])
            .unwrap();
        let mut preamble = RequestPreamble::default();
        preamble
            .index_skills(session.store(), &skills, 8192)
            .unwrap();
        let setup = LoopSetup {
            adapter: Arc::new(provider.clone()),
            credentials: Credentials::None,
            preamble,
            tools: Arc::new(ToolRegistry::new()),
            environment: None,
            config: LoopConfig::new(ModelConfig::new("scripted")),
        }
        .with_scope_tools()
        .unwrap();
        let mut agent = AgentLoop::start(session, setup).unwrap();
        agent.set_scheduler(policy);
        agent.submit(&Item::text(Role::User, "Start.")).unwrap();
        let name = SkillName::new("guide").unwrap();
        let consult =
            |session: &mut Session| session.load_imported_manual(&name, ActorRef::User).unwrap();
        assert_eq!(consult(agent.session_mut()).len(), 1);
        assert_eq!(agent.session().state().grants.active().count(), 0);
        agent.run().await.unwrap();
        provider.assert_finished();
        let sent = provider.canonical_requests();
        assert_eq!(results(&sent[1], "open"), [false]);
        for request in sent {
            assert_eq!(
                serde_json::to_string(&request.items)
                    .unwrap()
                    .matches(MARKER)
                    .count(),
                1
            );
        }
        assert_eq!(
            consult(agent.session_mut()),
            Vec::<verona_model::id::EntryId>::new()
        );
        let state = agent.session().state();
        let grants: Vec<_> = state.grants.active().collect();
        assert_eq!(grants.len(), 1);
        let expected = if scoped {
            GrantScope::Attempt {
                attempt_id: state.context.stack().unwrap().top().unwrap().attempt_id,
            }
        } else {
            GrantScope::Session
        };
        assert_eq!(grants[0].scope, expected);
    }
}

#[tokio::test]
async fn retrying_an_omitted_skill_body_keeps_the_original_grant_and_activation() {
    use verona_content::item::{Item, Role};
    use verona_model::entry::{CapabilityAction, EntryBody};

    let f = Fixture::new();
    let skills = install_skill(&f, 0, "allowed-tools: Read\n");
    let mut policy = permissions();
    policy.skill_grants = preapproved(&f, &skills);
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(load())
            .turn(Turn::new().tool_call("again", "load_skill", json!({"name":"guide"})))
            .turn(Turn::new().text("Done.")),
    );
    let guide = Item::text(
        Role::User,
        format!("Capability guide:\n{}", skills.skills[0].source),
    );
    let engine = f
        .builder_with_resources(
            omitting::Omitting::new(provider.clone(), guide.clone()),
            f.fixture_tools(),
            true,
            &[],
            Some(&skills),
            None,
        )
        .permissions(policy)
        .build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    let requests = provider.canonical_requests();
    let count = |index: usize| {
        requests[index]
            .items
            .iter()
            .filter(|item| item.item == guide)
            .count()
    };
    assert_eq!([count(0), count(1), count(2)], [0, 0, 1]);
    assert_eq!(results(&requests[2], "again"), [false]);
    let state = replayed(&handle).await;
    assert_eq!(state.grants.active().count(), 1);
    let references = state
        .context
        .head()
        .unwrap()
        .iter_rev()
        .filter_map(|entry| {
            if let EntryBody::Capability {
                action: CapabilityAction::Add,
                capability_ref,
            } = entry.body
            {
                return Some(capability_ref);
            }
            None
        })
        .collect::<Vec<_>>();
    assert_eq!(references.len(), 2);
    assert_ne!(references[0], references[1]);
}

#[tokio::test]
async fn scoped_skill_body_leaves_context_with_its_attempt() {
    let short = final_bytes(false, 0).await;
    let plain = final_bytes(false, 256).await;
    let small_scope = final_bytes(true, 0).await;
    let scoped = final_bytes(true, 256).await;
    eprintln!(
        "Final conversation JSON bytes. Plain {short} / {plain}. Scoped {small_scope} / {scoped}."
    );
    assert_eq!(plain - short, EXTRA.len() * 256);
    assert_eq!(small_scope, scoped);
    assert!(scoped < plain);
}

#[tokio::test]
async fn a_retried_scope_loads_its_skill_again() {
    let retry = |args| Turn::new().tool_call("again", "scope_retry", args);
    let revise = || Turn::new().tool_call("revise", "scope_succeed", json!({"goal":"Revised."}));
    // The scope opened as `a3`.
    let closed = |placement| retry(json!({"attempt":"a3", "placement":placement}));
    for (calls, turns, shown) in [
        (
            &["scope_retry"][..],
            vec![retry(json!({}))],
            &[false, true, true, false][..],
        ),
        // The revised goal keeps the skill in view. The retry cuts it away.
        (
            &["scope_succeed", "scope_retry"],
            vec![revise(), retry(json!({}))],
            &[false, true, true, true, false],
        ),
        (
            &["scope_finish", "scope_retry"],
            vec![finish(), closed("result")],
            &[false, true, false, true, false],
        ),
        (
            &["scope_finish", "scope_retry"],
            vec![finish(), closed("head")],
            &[false, true, false, true, false],
        ),
    ] {
        let f = Fixture::new();
        let skills = install(&f, 0);
        let script = turns
            .into_iter()
            .fold(Script::new().turn(enter("guide")), Script::turn);
        let provider = ScriptedProvider::new(script.turn(finish()).turn(Turn::new().text("Done.")));
        let engine = f
            .builder_with_catalog(provider.clone(), true, &[], Some(&skills))
            .permissions(permissions())
            .interactive_approvals()
            .build();
        let handle = engine.open(start()).await.unwrap();
        handle.submit(message(&handle)).await.unwrap();
        let calls = [&["scope_enter"], calls, &["scope_finish"]].concat();
        approve_lifecycle(&handle, &calls).await;
        handle.wait_idle().await.unwrap();
        provider.assert_finished();
        let has_body = Matcher::contains_text(MARKER);
        let sent: Vec<_> = provider
            .canonical_requests()
            .iter()
            .map(|request| has_body.matches(request))
            .collect();
        assert_eq!(sent, shown, "{calls:?}");
    }
}

#[tokio::test]
async fn a_retry_at_the_head_does_not_repeat_a_skill_already_in_view() {
    let f = Fixture::new();
    let skills = install(&f, 0);
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(enter("guide"))
            .turn(finish())
            .turn(Turn::new().tool_call("load", "load_skill", json!({"name":"guide"})))
            .turn(Turn::new().tool_call(
                "again",
                "scope_retry",
                json!({"attempt":"a3", "placement":"head"}),
            ))
            .turn(Turn::new().text("Done.")),
    );
    let engine = f
        .builder_with_catalog(provider.clone(), true, &[], Some(&skills))
        .permissions(permissions())
        .interactive_approvals()
        .build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    approve_lifecycle(&handle, &["scope_enter", "scope_finish", "scope_retry"]).await;
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    let requests = provider.canonical_requests();
    let shown = requests.iter().map(|request| {
        let items = serde_json::to_string(&request.items).unwrap();
        items.matches(MARKER).count()
    });
    // The parent loads the skill between the finish and the retry.
    assert_eq!(shown.collect::<Vec<_>>(), [0, 1, 0, 1, 1]);
}

#[tokio::test]
async fn a_retried_scope_shows_its_skill_without_the_allowance() {
    let f = Fixture::new();
    let skills = install_skill(&f, 0, "allowed-tools: Read\n");
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(enter("guide"))
            .turn(Turn::new().text("Pause."))
            .turn(Turn::new().tool_call("again", "scope_retry", json!({})))
            // The skill is active, so this neither loads it nor renews the grant.
            .turn(Turn::new().tool_call("reload", "load_skill", json!({"name":"guide"})))
            .turn(Turn::new().text("Pause.")),
    );
    let mut policy = permissions();
    policy.skill_grants = preapproved(&f, &skills);
    let engine = f
        .builder_with_catalog(provider.clone(), true, &[], Some(&skills))
        .permissions(policy)
        .interactive_approvals()
        .build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    approve_lifecycle(&handle, &["scope_enter"]).await;
    handle.wait_idle().await.unwrap();
    let state = replayed(&handle).await;
    let [attempt_id] = state.context.stack().unwrap().attempt_ids()[..] else {
        panic!("the scope is the one open attempt");
    };
    let grant = state.grants.active().next().unwrap().id;

    let again = Command::SendMessage {
        session: handle.id(),
        content: vec![InputPart::text("Start over.")],
    };
    handle
        .submit(ClientCommand::new("msg/2", again))
        .await
        .unwrap();
    approve_lifecycle(&handle, &["scope_retry"]).await;
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    let requests = provider.canonical_requests();
    let last = requests.last().unwrap();
    assert_eq!(results(last, "reload"), [false]);
    let items = serde_json::to_string(&last.items).unwrap();
    assert_eq!(items.matches(MARKER).count(), 1);
    let state = replayed(&handle).await;
    assert_eq!(state.context.stack().unwrap().len(), 1);
    assert_eq!(
        state.grants.ended(grant).unwrap().ended.reason,
        GrantEndReason::AttemptClosed { attempt_id }
    );
    assert_eq!(state.grants.active().count(), 0);
}

#[tokio::test]
async fn a_scope_shows_its_skill_after_a_compaction_without_the_allowance() {
    let f = Fixture::new();
    let skills = install_skill(&f, 0, "allowed-tools: Read\n");
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(enter("guide"))
            .turn(Turn::new().text("finding ".repeat(60_000)))
            .turn(Turn::new().text("Summary of the work so far."))
            // The skill is active, so this neither loads it nor renews the grant.
            .turn(Turn::new().tool_call("reload", "load_skill", json!({"name":"guide"})))
            .turn(finish())
            .turn(Turn::new().text("Done.")),
    );
    let mut roles = verona_core::roles::RoleProviders::new(
        verona_catalog::snapshot::from_models_dev_value(
            json!({"local":{"models":{"main":input_limit(20_000),"compact":input_limit(200_000)}}}),
            None,
        )
        .unwrap(),
    );
    roles.register("local", Arc::new(provider.clone()), Credentials::None);
    let config = verona_config::load::Loader::new()
        .defaults(toml::toml! {
            [roles.main]
            [roles.compaction]
            [providers.priority]
            global = ["local"]
            [providers.local.roles.main]
            model = "main"
            [providers.local.roles.compaction]
            model = "compact"
        })
        .load()
        .unwrap();
    let mut policy = permissions();
    policy.skill_grants = preapproved(&f, &skills);
    let engine = f
        .builder_with_catalog(provider.clone(), true, &[], Some(&skills))
        .permissions(policy)
        .roles(roles)
        .config(config)
        .interactive_approvals()
        .build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    approve_lifecycle(&handle, &["scope_enter"]).await;
    handle.wait_idle().await.unwrap();
    let state = replayed(&handle).await;
    let [attempt_id] = state.context.stack().unwrap().attempt_ids()[..] else {
        panic!("the scope is the one open attempt");
    };
    let grant = state.grants.active().next().unwrap().id;

    let again = Command::SendMessage {
        session: handle.id(),
        content: vec![InputPart::text("Go on.")],
    };
    handle
        .submit(ClientCommand::new("msg/2", again))
        .await
        .unwrap();
    approve_lifecycle(&handle, &["scope_finish"]).await;
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    let requests = provider.canonical_requests();
    let [.., compacted, reloaded, finished] = &requests[..] else {
        panic!("three requests follow the summary");
    };
    let shown = |request: &CanonicalRequest| {
        let items = serde_json::to_string(&request.items).unwrap();
        items.matches(MARKER).count()
    };
    assert!(Matcher::contains_text("Summary of the work so far.").matches(compacted));
    assert_eq!(results(reloaded, "reload"), [false]);
    assert_eq!([compacted, reloaded, finished].map(shown), [1, 1, 0]);
    let state = replayed(&handle).await;
    assert_eq!(
        state.grants.ended(grant).unwrap().ended.reason,
        GrantEndReason::AttemptClosed { attempt_id }
    );
    assert_eq!(state.grants.active().count(), 0);
}

#[tokio::test]
async fn a_denied_missing_or_already_loaded_skill_never_opens_an_attempt() {
    for case in [
        "unknown",
        "load_skill",
        "scope_enter",
        "active",
        "manual",
        "unavailable",
    ] {
        let f = Fixture::new();
        let skills = install(&f, 0);
        let mut config = permissions();
        if matches!(case, "load_skill" | "scope_enter") {
            config
                .rules
                .push(Layer::User, Rule::deny(ToolSelector::name(case)));
        }
        let mut script = Script::new();
        if case == "active" {
            script =
                script.turn(Turn::new().tool_call("first", "load_skill", json!({"name":"guide"})));
        }
        let provider = ScriptedProvider::new(
            script
                .turn(enter(if case == "unknown" { "other" } else { "guide" }))
                .turn(Turn::new().text("Finished.")),
        );
        let builder = f
            .builder_with_catalog(
                provider.clone(),
                true,
                &[],
                (case != "unavailable").then_some(&skills),
            )
            .permissions(config);
        let engine = if case == "manual" {
            builder.build()
        } else {
            builder.interactive_approvals().build()
        };
        let handle = engine.open(start()).await.unwrap();
        handle.submit(message(&handle)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), handle.wait_idle())
            .await
            .expect("a rejected scope must not wait for approval")
            .unwrap();
        provider.assert_finished();
        let requests = provider.canonical_requests();
        let last = requests.last().unwrap();
        assert_eq!(offered(last), case != "unavailable");
        assert_eq!(results(last, "open"), [true], "{case}");
        assert_eq!(
            Matcher::contains_text(MARKER).matches(last),
            case == "active"
        );
        assert_eq!(replayed(&handle).await.attempts.attempts().count(), 0);
    }
}

/// `guide` in full-width compatibility characters, which NFKC maps to ASCII.
const WIDE_GUIDE: &str = "\u{ff47}\u{ff55}\u{ff49}\u{ff44}\u{ff45}";

#[tokio::test]
async fn an_equivalent_skill_name_loads_the_installed_skill_and_an_invalid_one_is_refused() {
    for (case, tool, name) in [
        ("plain", "load_skill", WIDE_GUIDE),
        ("scoped", "scope_enter", WIDE_GUIDE),
        ("plain invalid", "load_skill", "Guide"),
        ("scoped invalid", "scope_enter", "Guide"),
    ] {
        let f = Fixture::new();
        let skills = install(&f, 0);
        let call = if tool == "load_skill" {
            Turn::new().tool_call("open", "load_skill", json!({ "name": name }))
        } else {
            enter(name)
        };
        let valid = name == WIDE_GUIDE;
        let scoped = valid && tool == "scope_enter";
        let mut script = Script::new().turn(call);
        if scoped {
            script = script.turn(finish());
        }
        let provider = ScriptedProvider::new(script.turn(Turn::new().text("Done.")));
        let engine = f
            .builder_with_catalog(provider.clone(), true, &[], Some(&skills))
            .permissions(permissions())
            .interactive_approvals()
            .build();
        let handle = engine.open(start()).await.unwrap();
        handle.submit(message(&handle)).await.unwrap();
        if scoped {
            approve_lifecycle(&handle, &["scope_enter", "scope_finish"]).await;
        }
        tokio::time::timeout(Duration::from_secs(10), handle.wait_idle())
            .await
            .expect("the run settles without another approval")
            .unwrap();
        provider.assert_finished();
        let sent = provider.canonical_requests();
        assert_eq!(results(&sent[1], "open"), [!valid], "{case}");
        assert_eq!(
            Matcher::contains_text(MARKER).matches(&sent[1]),
            valid,
            "{case}"
        );
        assert_eq!(
            Matcher::contains_text("invalid skill name: use lowercase letters").matches(&sent[1]),
            !valid,
            "{case}"
        );
        let state = replayed(&handle).await;
        assert_eq!(
            state.attempts.attempts().count(),
            usize::from(scoped),
            "{case}"
        );
        assert_eq!(
            capability::active(state.context.head().unwrap()).len(),
            usize::from(valid && !scoped),
            "{case}"
        );
    }
}

#[tokio::test]
async fn a_second_opening_in_the_same_response_stays_outside_the_first_scope() {
    let f = Fixture::new();
    let skills = install(&f, 0);
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(enter("guide").tool_call(
                "other",
                "scope_enter",
                json!({"goal":"Try a second entry.", "skill":"guide"}),
            ))
            .turn(finish())
            .turn(Turn::new().text("Done.")),
    );
    let engine = f
        .builder_with_catalog(provider.clone(), true, &[], Some(&skills))
        .permissions(permissions())
        .interactive_approvals()
        .build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    approve_lifecycle(&handle, &["scope_enter", "scope_finish"]).await;
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    let sent = provider.canonical_requests();
    assert!(Matcher::contains_text(MARKER).matches(&sent[1]));
    assert!(!Matcher::contains_text(MARKER).matches(&sent[2]));
    for request in &sent[1..] {
        assert_eq!(results(request, "other"), [true]);
        assert_eq!(results(request, "open"), [false]);
    }
    assert_eq!(replayed(&handle).await.attempts.attempts().count(), 1);
}

#[tokio::test]
async fn resume_preserves_the_opening_and_frozen_body_until_finish() {
    use verona_model::control::GrantScope;
    let f = Fixture::new();
    let mut policy = permissions();
    let id = {
        let skills = install_skill(&f, 1, "allowed-tools: Read\n");
        policy.skill_grants = preapproved(&f, &skills);
        let provider = ScriptedProvider::new(
            Script::new()
                .turn(enter("guide"))
                .turn(Turn::new().text("Pause.")),
        );
        let engine = f
            .builder_with_catalog(provider, true, &[], Some(&skills))
            .permissions(policy.clone())
            .interactive_approvals()
            .build();
        let h = engine.open(start()).await.unwrap();
        h.submit(message(&h)).await.unwrap();
        approve_lifecycle(&h, &["scope_enter"]).await;
        h.wait_idle().await.unwrap();
        let state = replayed(&h).await;
        let attempt_id = state.context.stack().unwrap().top().unwrap().attempt_id;
        let grants = state.grants.active().collect::<Vec<_>>();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].scope, GrantScope::Attempt { attempt_id });
        h.id()
    };
    std::fs::remove_file(f.root.join("skills/guide/SKILL.md")).unwrap();
    let provider =
        ScriptedProvider::new(Script::new().turn(finish()).turn(Turn::new().text("Done.")));
    let engine = f
        .configured_builder(provider.clone(), true)
        .permissions(policy)
        .interactive_approvals()
        .build();
    let h = engine
        .open(ClientCommand::new(
            "resume",
            Command::ResumeSession { session: id },
        ))
        .await
        .unwrap();
    h.submit(ClientCommand::new(
        "msg/2",
        Command::SendMessage {
            session: id,
            content: vec![InputPart::text("Continue.")],
        },
    ))
    .await
    .unwrap();
    approve_lifecycle(&h, &["scope_finish"]).await;
    h.wait_idle().await.unwrap();
    assert_eq!(replayed(&h).await.grants.active().count(), 0);
    provider.assert_finished();
    let requests = provider.canonical_requests();
    assert!(Matcher::contains_text(MARKER).matches(&requests[0]));
    assert!(!Matcher::contains_text(MARKER).matches(&requests[1]));
    assert_eq!(results(&requests[1], "open"), [false]);
}

/// A manual with two names. The exact same fragment references should be
/// used through either name, without activating a skill or a tool (#1586).
#[cfg(unix)]
pub(super) fn native(f: &Fixture) -> verona_core::prepare::packages::FrozenPackages {
    use verona_config::{packages::Candidates, resources::ResourceAlias};
    use verona_core::prepare::packages::PackagePlan;
    use verona_types::resource::ResourceKind;
    let directory = f.root.join("packages");
    let guide = directory.join("reader");
    std::fs::create_dir_all(&guide).unwrap();
    std::fs::write(guide.join("package.yaml"), "version: 1\nassets: [selection.md]\nresources:\n  manual: {kind: manual, source: MANUAL.md, public: true}\n").unwrap();
    std::fs::write(guide.join("MANUAL.md"), "---\nname: reader\ndescription: Native window guide.\nsections:\n  - {key: selection, description: Select lines., source: selection.md}\n---\nLiteral root {{ broken\n").unwrap();
    std::fs::write(guide.join("selection.md"), "Literal selection /review\n").unwrap();
    let aliases = ["reader", "reference"].map(|name| {
        (
            ResourceAlias {
                kind: ResourceKind::Manual,
                name: name.parse().unwrap(),
            },
            "@host//reader:manual".parse().unwrap(),
        )
    });
    PackagePlan {
        hosts: vec![(
            "host".parse().unwrap(),
            directory.try_into().unwrap(),
            Candidates::Immediate,
        )],
        aliases: aliases.into(),
        ..PackagePlan::default()
    }
    .prepare(
        &permissions(),
        &verona_testkit::checkout::config_root(&f.root),
        &verona_exec::env::Roots::new(&f.root).unwrap(),
    )
    .unwrap()
    .freeze([])
    .unwrap()
}

#[cfg(unix)]
fn shown(provider: &ScriptedProvider) -> Vec<[usize; 2]> {
    provider
        .requests()
        .iter()
        .map(|request| {
            let sent = std::str::from_utf8(&request.body).unwrap();
            ["Literal root {{ broken", "Literal selection /review"].map(|s| sent.matches(s).count())
        })
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn both_load_orders_and_aliases_send_each_fragment_once_without_a_grant() {
    for section_first in [true, false] {
        let f = Fixture::new();
        let packages = native(&f);
        let whole = json!({"manual":"reader"});
        let section = json!({"manual":"reference","section":"selection"});
        let (first, second) = if section_first {
            (section, whole)
        } else {
            (whole, section)
        };
        let load = |id, args| Turn::new().tool_call(id, "load_skill", args);
        let provider = ScriptedProvider::new(
            Script::new()
                .turn(load(
                    "invalid",
                    json!({"manual":"reader","section":"missing"}),
                ))
                .turn(load("first", first))
                .turn(load("second", second))
                .turn(load("again", json!({"manual":"reference"})))
                .turn(Turn::new().text("Done.")),
        );
        let engine = f
            .builder_with_resources(
                provider.clone(),
                f.fixture_tools(),
                true,
                &[],
                None,
                Some(&packages),
            )
            .permissions(permissions())
            .build();
        let handle = engine.open(start()).await.unwrap();
        handle.submit(message(&handle)).await.unwrap();
        handle.wait_idle().await.unwrap();
        provider.assert_finished();
        let requests = provider.canonical_requests();
        assert_eq!(results(&requests[1], "invalid"), [true]);
        assert_eq!(results(&requests[2], "first"), [false]);
        assert!(!offered(&requests[0]));
        assert_eq!(
            shown(&provider),
            [
                [0, 0],
                [0, 0],
                [usize::from(!section_first), 1],
                [1, 1],
                [1, 1],
            ]
        );
        assert!(requests.iter().all(|request| request.preamble.tools
            == requests[0].preamble.tools
            && request.items.iter().all(|item| item.tool_load.is_none())));
        let state = replayed(&handle).await;
        assert_eq!(capability::active(state.context.head().unwrap()).len(), 2);
        assert_eq!(state.attempts.attempts().count(), 0);
        assert_eq!(state.grants.active().count(), 0);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn inherited_sections_survive_a_fold_and_a_sibling_can_reload_local_guidance() {
    let f = Fixture::new();
    let packages = native(&f);
    let open = |id| Turn::new().tool_call(id, "scope_enter", json!({"goal":"Read."}));
    let whole = |id| Turn::new().tool_call(id, "load_skill", json!({"manual":"reader"}));
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().tool_call(
                "parent",
                "load_skill",
                json!({"manual":"reference","section":"selection"}),
            ))
            .turn(open("open1"))
            .turn(whole("whole1"))
            .turn(finish())
            .turn(open("open2"))
            .turn(whole("whole2"))
            .turn(Turn::new().tool_call("finish2", "scope_finish", json!({"narrative":"Read."})))
            .turn(Turn::new().text("Done.")),
    );
    let engine = f
        .builder_with_resources(
            provider.clone(),
            f.fixture_tools(),
            true,
            &[],
            None,
            Some(&packages),
        )
        .permissions(permissions())
        .interactive_approvals()
        .build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    approve_lifecycle(
        &handle,
        &["scope_enter", "scope_finish", "scope_enter", "scope_finish"],
    )
    .await;
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    assert_eq!(
        shown(&provider),
        [
            [0, 0],
            [0, 1],
            [0, 1],
            [1, 1],
            [0, 1],
            [0, 1],
            [1, 1],
            [0, 1]
        ]
    );
    let state = replayed(&handle).await;
    assert_eq!(capability::active(state.context.head().unwrap()).len(), 1);
}
