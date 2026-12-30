//! Turn observations through the real loop and journal (#281).

use super::*;
use crate::{
    decisions::turn::{Config, Limits, Losses, ROUTING, Routes, STOP_CHECK},
    r#loop::{AgentLoop, LoopConfig, LoopSetup, LoopStop},
    prepare::ModelConfig,
};
use verona_config::{
    layer::{Layer, LayerData},
    load::Config as Host,
    schema::Schema,
};
use verona_decision::rules::RulesBackend;
use verona_provider::{adapter::Credentials, event::StopReason};
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
use verona_tools::registry::ToolRegistry;
use verona_types::secret::Secret;

const LIMITS: Limits = Limits {
    concurrency: 1,
    max_requests: 8,
};

const ROUTE: &str = r#"
[decision.points.routing]
policy_id = "pol_route.next@1"
policy = {mode="cascade",threshold=0.9}
role = "judge"
prompt_version = "route-v1"
timeout_ms = 5000
shadow = true

[roles.lite]
kind = "llm"
[roles.expert]
kind = "llm"
[roles.judge]
kind = "decision"

[providers.priority]
global = ["rules"]
[providers.rules.roles.judge]
model = "rules"

[[decision.rules]]
question = "^Route the next model step"
state = "Compare the two drawings"
option = "hard"
confidence = 1.0
"#;

const STOP: &str = r#"
[decision.points.stop_check]
policy_id = "pol_stop.check@1"
policy = {mode="guard",threshold=0.9}
backend = "rules"
prompt_version = "stop-v1"
timeout_ms = 5000
shadow = true

[[decision.rules]]
question = "^Does the target invocation"
state = "still working"
section = "Target invocation"
option = "no"
confidence = 1.0
"#;

fn host(text: &str, project: &str) -> Host {
    Host::from_layers(
        Schema::builtin(),
        vec![
            LayerData::from_toml(Layer::User, "user.toml", text).unwrap(),
            LayerData::from_toml(Layer::Project, "project.toml", project).unwrap(),
        ],
    )
    .unwrap()
}

fn routes() -> Routes {
    Routes {
        routine: "lite".into(),
        hard: "expert".into(),
    }
}

fn local(settings: &str, limits: Limits) -> Config {
    let host = host(settings, "");
    let backend = RulesBackend::from_config(&host.host_settings().unwrap()).unwrap();
    Config::from_config(
        &host,
        [Backend::Portable(Arc::new(backend))],
        Some(routes()),
        limits,
    )
    .unwrap()
    .unwrap()
}

fn agent(session: Session, script: Script) -> (AgentLoop, Arc<ScriptedProvider>) {
    configured(
        session,
        script,
        LoopConfig::new(ModelConfig::new("scripted")),
    )
}

fn configured(
    session: Session,
    script: Script,
    config: LoopConfig,
) -> (AgentLoop, Arc<ScriptedProvider>) {
    let provider = Arc::new(ScriptedProvider::new(script));
    let agent = AgentLoop::start(
        session,
        LoopSetup {
            adapter: Arc::<ScriptedProvider>::clone(&provider),
            credentials: Credentials::None,
            preamble: RequestPreamble::default(),
            tools: Arc::new(ToolRegistry::new()),
            environment: None,
            config,
        },
    )
    .unwrap();
    (agent, provider)
}

fn pairs(session: &Session) -> Vec<(Request, ResultRecord)> {
    let entries = records(session).unwrap();
    let mut pairs = Vec::new();
    for (id, record) in &entries {
        if let Record::Prepared { request } = record {
            let result = entries
                .iter()
                .find_map(|(_, record)| match record {
                    Record::Completed { result } if result.prepared == *id => Some(result),
                    _ => None,
                })
                .expect("completion");
            assert!(request.capture.is_none());
            assert!(request.config.shadow);
            assert_eq!(result.answer(), None);
            pairs.push(((**request).clone(), (**result).clone()));
        }
    }
    assert_eq!(entries.len(), pairs.len() * 2);
    pairs
}

#[tokio::test]
async fn real_rules_observe_both_boundaries_without_switching_model_or_extending_turn() {
    let deterministic = || {
        SessionEnv::new(
            Arc::new(SqliteJournal::open_in_memory().unwrap()),
            Arc::new(MemoryObjectStore::new()),
        )
        .with_ids(Arc::new(verona_model::id::SequentialIdGen::new()))
    };
    let env = deterministic();
    let script = Script::new().turn(Turn::new().text("I am still working."));
    let (mut plain, baseline) = agent(start(deterministic()), script.clone());
    assert_eq!(plain.run().await.unwrap().stop, LoopStop::EndTurn);
    assert_eq!(plain.finish_turn_shadow().await, Losses::default());
    assert_eq!(records(plain.session()).unwrap(), []);

    let (observed, provider) = agent(start(env.clone()), script);
    let mut observed = observed.with_turn_shadow(local(&format!("{ROUTE}{STOP}"), LIMITS));
    let outcome = observed.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(outcome.invocations.len(), 1);
    assert_eq!(observed.finish_turn_shadow().await, Losses::default());
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(provider.requests()[0].body, baseline.requests()[0].body);

    let id = observed.session().id();
    let live = pairs(observed.session());
    drop(observed);
    let reopened = Session::open(env, id).unwrap();
    assert_eq!(shadow::export(&reopened).unwrap().len(), 0);
    let replay = pairs(&reopened);
    assert_eq!(replay, live);
    assert_eq!(replay.len(), 2);
    let (route, advice) = &replay[0];
    assert_eq!(route.point, ROUTING);
    assert_eq!(route.subject, Subject::Session);
    assert!(
        matches!(&route.resolution, Some(RoleResolution::Selected { backend, language: None, .. }) if backend == "rules")
    );
    assert!(
        route
            .context
            .state
            .render()
            .contains("Compare the two drawings")
    );
    assert!(!route.context.state.render().contains("still working"));
    assert_eq!(route.question.labels(), ["routine", "hard"]);
    let choice = serde_json::to_string(&route.question).unwrap();
    assert!(choice.contains("Role lite") && choice.contains("Role expert"));
    let (stop, check) = &replay[1];
    assert_eq!(stop.point, STOP_CHECK);
    assert_eq!(
        stop.subject,
        Subject::Invocation {
            invocation_id: outcome.invocations[0]
        }
    );
    assert!(stop.question.is_yes_no());
    assert!(
        stop.context.state.sections()[0]
            .body
            .contains("still working")
    );
    assert_eq!(
        advice.observation.response.as_ref().unwrap().answers[0].top(),
        "hard"
    );
    assert_eq!(
        check.observation.response.as_ref().unwrap().answers[0].top(),
        "no"
    );
    assert_eq!(advice.disposition, Disposition::Stale);
    assert_eq!(check.disposition, Disposition::Shadow);
    assert_eq!(provider.requests().len(), 1);
}

#[test]
fn only_host_shadow_settings_and_distinct_language_destinations_are_valid() {
    let settings = format!("{ROUTE}{STOP}");
    assert!(
        Config::from_config(&host("", &settings), [], None, LIMITS)
            .unwrap()
            .is_none()
    );
    let try_config = |text: &str, candidates, limits| {
        let backend = Backend::Portable(Arc::new(RulesBackend::default()));
        Config::from_config(&host(text, ""), [backend], candidates, limits)
    };
    for invalid in [
        ROUTE.replace("shadow = true", "shadow = false"),
        STOP.replace("shadow = true", ""),
        STOP.replace("guard", "assist").replace(
            "shadow = true",
            "shadow = true\npurpose = \"approval_assessment\"",
        ),
        ROUTE.replace(
            "kind = \"decision\"",
            "kind = \"decision\"\nfallback = \"expert\"",
        ),
    ] {
        assert!(validate_config(&host(&invalid, "")).is_err());
    }
    for role in ["expert", "judge", "absent"] {
        let candidates = Routes {
            routine: role.into(),
            ..routes()
        };
        assert!(try_config(ROUTE, Some(candidates), LIMITS).is_err());
    }
    assert!(try_config(ROUTE, None, LIMITS).is_err());
    assert!(try_config(STOP, None, LIMITS).unwrap().is_some());
    for limits in [
        Limits {
            max_requests: 0,
            ..LIMITS
        },
        Limits {
            concurrency: 0,
            ..LIMITS
        },
        Limits {
            concurrency: 17,
            ..LIMITS
        },
    ] {
        assert!(try_config(STOP, None, limits).is_err());
    }
    let direct = ROUTE.replace("role = \"judge\"", "backend = \"rules\"");
    assert!(
        try_config(&direct, Some(routes()), LIMITS)
            .unwrap()
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn full_queues_timeouts_and_cancellation_never_block_either_step() {
    for status in [Status::Timeout, Status::Cancelled] {
        let settings = format!("{ROUTE}{STOP}")
            .replace("role = \"judge\"", "backend = \"test-v1\"")
            .replace("backend = \"rules\"", "backend = \"test-v1\"");
        let cfg = Config::from_config(
            &host(&settings, ""),
            [Backend::Portable(Arc::new(Delayed))],
            Some(routes()),
            LIMITS,
        )
        .unwrap()
        .unwrap();
        let script = Script::new()
            .turn(Turn::new().text("Interim answer").stop(StopReason::Pause))
            .turn(Turn::new().text("I am still working."));
        let (plain, provider) = agent(fixture(), script);
        let mut observed = plain.with_turn_shadow(cfg);
        let outcome = tokio::time::timeout(Duration::from_secs(2), observed.run())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.stop, LoopStop::EndTurn);
        assert_eq!(provider.requests().len(), 2);
        if status == Status::Cancelled {
            observed.cancel_turn_shadow();
        }
        assert_eq!(observed.finish_turn_shadow().await, Losses::default());
        let rows = pairs(observed.session());
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].1.observation.status, status);
        assert_eq!(rows[1].1.observation.status, Status::Skipped);
        assert!(rows[1].0.context.state.render().contains("Interim answer"));
        assert_eq!(
            rows[2].0.subject,
            Subject::Invocation {
                invocation_id: outcome.invocations[1]
            }
        );
        assert_eq!(rows[2].1.observation.status, status);
    }
}

#[tokio::test]
async fn registered_credentials_are_suppressed_before_capping_or_persistence() {
    let secret = "test-only-\\\"quoted-credential";
    let mut session = fixture();
    session
        .receive_user_message(&Item::text(Role::User, secret))
        .unwrap();
    let script = Script::new().turn(Turn::new().text("I am still working."));
    let (plain, _) = agent(session, script);
    assert!(plain.scheduler.secrets.add_credential(&Secret::new(secret)));
    let settings =
        format!("{ROUTE}{STOP}").replace("shadow = true", "shadow = true\nmax_chars = 20");
    let mut agent = plain.with_turn_shadow(local(&settings, LIMITS));
    assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
    assert_eq!(agent.finish_turn_shadow().await, Losses::default());
    let rows = pairs(agent.session());
    assert_eq!(rows.len(), 2);
    for (request, result) in rows {
        assert!(request.context.unavailable);
        assert_eq!(request.context.state.sections(), []);
        assert_eq!(result.observation.status, Status::Skipped);
        assert!(
            !serde_json::to_string(&request)
                .unwrap()
                .contains("credential")
        );
    }
}

#[tokio::test]
async fn exhausted_budget_and_unsupported_rules_do_not_create_a_completion_claim() {
    let limits = Limits {
        max_requests: 1,
        ..LIMITS
    };
    let script = Script::new()
        .turn(Turn::new().text("Interim").stop(StopReason::Pause))
        .turn(
            Turn::new()
                .text("More required")
                .stop(StopReason::MaxOutputTokens),
        );
    let settings = format!("{ROUTE}{STOP}").replace("Compare the two drawings", "Never matches");
    let (plain, _) = agent(fixture(), script);
    let mut observed = plain.with_turn_shadow(local(&settings, limits));
    assert_eq!(
        observed.run().await.unwrap().stop,
        LoopStop::Stopped(StopReason::MaxOutputTokens)
    );
    assert_eq!(observed.finish_turn_shadow().await, Losses::default());
    let rows = pairs(observed.session());
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(request, _)| request.point == ROUTING));
    assert_eq!(rows[0].1.observation.status, Status::Unsupported);
    assert_eq!(rows[1].1.observation.status, Status::Skipped);
}

proptest! {
    #[test]
    fn no_mode_or_threshold_can_activate_a_turn_shadow(
        stop in any::<bool>(),
        mode in prop::sample::select(vec!["cascade", "guard", "replace", "assist", "trigger"]),
        threshold in 0u8..=100,
    ) {
        let key = if stop { STOP_CHECK } else { ROUTING };
        let mut point = point();
        point.policy = serde_json::from_value(json!({"mode":mode,"threshold":f64::from(threshold)/100.0})).unwrap();
        let try_registry = |p| {
            Registry::new(
                BTreeMap::from([(key.clone(), p)]),
                [Backend::Portable(scripted())],
            )
        };
        prop_assert!(try_registry(point.clone()).is_err());
        point.shadow = true;
        prop_assert!(try_registry(point).is_ok());
    }
}

#[tokio::test]
async fn stop_only_observes_the_final_accepted_output_after_correction() {
    let contract =
        crate::structured::OutputContract::new(json!({"type": "integer", "minimum": 10}));
    let config = LoopConfig::new(ModelConfig::new("scripted")).with_output_contract(contract);
    let script = Script::new()
        .turn(Turn::new().text("9"))
        .turn(Turn::new().text("10"));
    let (plain, _) = configured(fixture(), script, config);
    let settings = STOP.replace("still working", "10");
    let mut observed = plain.with_turn_shadow(local(&settings, LIMITS));
    let outcome = observed.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(outcome.invocations.len(), 2);
    assert_eq!(outcome.structured_output, Some(json!(10)));
    assert_eq!(observed.finish_turn_shadow().await, Losses::default());
    let rows = pairs(observed.session());
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].0.subject,
        Subject::Invocation {
            invocation_id: outcome.invocations[1]
        }
    );
    assert_eq!(rows[0].1.disposition, Disposition::Shadow);
}

fn pressure_fixture() -> (AgentLoop, Arc<ScriptedProvider>, Arc<ScriptedProvider>) {
    use verona_catalog::snapshot::from_models_dev_value;
    use verona_provider::{
        adapter::AdapterInfo,
        error::{ErrorDetail, ProviderError},
    };
    let model =
        |input| json!({"tool_call":true, "limit":{"context":240_000,"input":input,"output":4096}});
    let catalog = from_models_dev_value(
        json!({
            "one":{"models":{"alpha":model(4096),"summary":model(200_000)}},
            "two":{"models":{"beta":model(4096)}}
        }),
        None,
    )
    .unwrap();
    let busy = || {
        Turn::error(ProviderError::Overloaded {
            detail: ErrorDetail::new("busy"),
            retry_after: Some(Duration::from_millis(500)),
            should_retry: None,
        })
    };
    let first = Arc::new(ScriptedProvider::new(
        Script::new()
            .adapter_info(AdapterInfo::new("one", "test"))
            .turn(Turn::new().text("LARGE_HISTORY ".repeat(12_000)))
            .turn(Turn::new().text("REDUCED_HISTORY"))
            .turns([busy(), busy(), busy()]),
    ));
    let next = Arc::new(ScriptedProvider::new(
        Script::new()
            .adapter_info(AdapterInfo::new("two", "test"))
            .turn(Turn::new().text("Finished the revised task.")),
    ));
    let mut providers = RoleProviders::new(catalog);
    providers.register(
        "one",
        Arc::<ScriptedProvider>::clone(&first),
        Credentials::None,
    );
    providers.register(
        "two",
        Arc::<ScriptedProvider>::clone(&next),
        Credentials::None,
    );
    let config = host(
        r#"
[roles.main]
[roles.compaction]
[providers.priority]
global = ["one", "two"]
[providers.one.roles.main]
model = "alpha"
[providers.one.roles.compaction]
model = "summary"
[providers.two.roles.main]
model = "beta"
"#,
        "",
    );
    let session = Session::create(SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    ))
    .unwrap();
    let loop_setup = LoopSetup {
        adapter: Arc::<ScriptedProvider>::clone(&first),
        credentials: Credentials::None,
        preamble: RequestPreamble::default(),
        tools: Arc::new(ToolRegistry::new()),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("legacy")),
    };
    let agent =
        AgentLoop::start_with_providers(session, loop_setup, Some(&config), providers).unwrap();
    (agent, first, next)
}

#[tokio::test(start_paused = true)]
async fn routing_tracks_the_compacted_request_and_newly_queued_fallback_input() {
    let (mut agent, first, next) = pressure_fixture();
    agent
        .submit(&Item::text(Role::User, "Collect evidence."))
        .unwrap();
    assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
    agent
        .submit(&Item::text(Role::User, "Summarize the work."))
        .unwrap();
    let settings = ROUTE.replace("Compare the two drawings", "REDUCED_HISTORY");
    let mut observed = agent.with_turn_shadow(local(&settings, LIMITS));
    let steering = observed.steering();
    let revision = "Also include the timeline.";
    let (run, sent) = tokio::join!(observed.run(), async {
        for _ in 0..100 {
            if first.requests().len() >= 3 {
                return Some(steering.send(Item::text(Role::User, revision), None).await);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        None
    });
    let outcome = run.unwrap();
    sent.expect("primary dispatched").unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(outcome.invocations.len(), 3);
    assert_eq!(first.requests().len(), 5);
    assert_eq!(first.requests()[1].model.as_str(), "summary");
    let primary = String::from_utf8_lossy(&first.requests()[2].body).into_owned();
    let fallback = String::from_utf8_lossy(&next.requests()[0].body).into_owned();
    assert!(primary.contains("REDUCED_HISTORY") && !primary.contains(revision));
    assert!(fallback.contains("REDUCED_HISTORY") && fallback.contains(revision));
    assert_eq!(observed.finish_turn_shadow().await, Losses::default());
    let rows = pairs(observed.session());
    // No observation of a discarded, over-budget request, a compaction
    // invocation, or a retransmission of the same frozen input.
    assert_eq!(rows.len(), 2);
    for (index, (request, _)) in rows.iter().enumerate() {
        let evidence = request.context.state.render();
        assert!(evidence.contains("REDUCED_HISTORY") && !evidence.contains("LARGE_HISTORY"));
        assert_eq!(evidence.contains(revision), index == 1);
    }
}
