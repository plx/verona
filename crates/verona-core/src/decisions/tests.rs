//! Ordinary library consultations, independent writers and durable evidence (#255).

mod authority;
mod roles;
mod turn;

use super::*;
use crate::{
    prepare::RequestPreamble,
    session::{EventDraft, SessionEnv},
};
use proptest::prelude::*;
use serde_json::json;
use std::time::Duration;
use verona_content::{
    block::{ContentBlock, ReasoningBlock, ToolCallBlock},
    item::{Item, Role},
};
use verona_decision::backend::{DecisionError, DecisionResponse, DecisionUsage, ScriptedBackend};
use verona_model::{
    apply::Payload,
    control::{ControlChange, Grant, GrantScope},
    refs::{ActorRef, ExportRef},
};
use verona_store::{
    catalog::ModelIndexer,
    journal::{Journal, SqliteJournal},
    layout::ProjectStore,
    objects::{FsObjectStore, MemoryObjectStore},
    search::ArchiveQuery,
};

/// The ordinary point these tests configure.
const ROUTE: DecisionPointKey = DecisionPointKey::from_static("route");

#[test]
fn every_reserved_point_is_the_key_configuration_names() {
    use crate::decisions::turn::{ROUTING, STOP_CHECK, observes};
    for (reserved, text) in [
        (APPROVAL_ASSESSMENT, "approval_assessment"),
        (ROUTING, "routing"),
        (STOP_CHECK, "stop_check"),
    ] {
        assert_eq!(reserved, DecisionPointKey::new(text).unwrap());
        assert_eq!(reserved.as_str(), text);
        let configured: BTreeMap<DecisionPointKey, u8> =
            serde_json::from_value(json!({ text: 1 })).unwrap();
        assert_eq!(configured.get(&reserved), Some(&1));
    }
    assert!(observes(&ROUTING) && observes(&STOP_CHECK));
    assert!(!observes(&APPROVAL_ASSESSMENT) && !observes(&ROUTE));
}

fn start(env: SessionEnv) -> Session {
    let mut session = Session::create(env).unwrap();
    session.start_epoch(&RequestPreamble::default()).unwrap();
    session
        .receive_user_message(&Item::text(Role::User, "Compare the two drawings."))
        .unwrap();
    session
}

fn fixture() -> Session {
    start(SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    ))
}

fn point() -> Point {
    serde_json::from_value(json!({
        "policy_id":"pol_route.suggest@2",
        "policy":{"mode":"cascade", "threshold":0.8},
        "backend":"test-v1",
        "prompt_version":"compare-v1",
        "timeout_ms":4000
    }))
    .unwrap()
}

fn registry(point: Point, backend: Arc<ScriptedBackend>) -> Registry {
    Registry::new(
        BTreeMap::from([(ROUTE, point)]),
        [Backend::Portable(backend)],
    )
    .unwrap()
}

fn question() -> DecisionQuestion {
    DecisionQuestion::yes_no("Is the first drawing complete?").unwrap()
}

fn yes(confidence: f64) -> DecisionAnswer {
    DecisionAnswer::yes_no(0.96)
        .unwrap()
        .with_confidence(confidence)
        .unwrap()
}

fn scripted() -> Arc<ScriptedBackend> {
    Arc::new(ScriptedBackend::new("test-v1").then_answer(vec![yes(0.92)]))
}

async fn consult(s: &mut Session, registry: &Registry, question: DecisionQuestion) -> ResultRecord {
    registry
        .consult(
            s,
            &ROUTE,
            &Subject::Session,
            question,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn each_invocation_identifies_its_selected_output_and_absent_output_is_incomplete() {
    use crate::{
        r#loop::{AgentLoop, LoopConfig, LoopSetup},
        prepare::ModelConfig,
    };
    use verona_provider::adapter::Credentials;
    use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
    use verona_tools::registry::ToolRegistry;

    let script = Script::new()
        .turn(Turn::new().text("Blue circle"))
        .turn(Turn::new().text("Green triangle"))
        .turn(Turn::new());
    let mut agent = AgentLoop::start(
        fixture(),
        LoopSetup {
            adapter: Arc::new(ScriptedProvider::new(script)),
            credentials: Credentials::None,
            preamble: RequestPreamble::default(),
            tools: Arc::new(ToolRegistry::new()),
            environment: None,
            config: LoopConfig::new(ModelConfig::new("scripted")),
        },
    )
    .unwrap();
    let first = agent.run().await.unwrap().invocations[0];
    agent
        .submit(&Item::text(Role::User, "Describe the second sketch."))
        .unwrap();
    let second = agent.run().await.unwrap().invocations[0];
    agent
        .submit(&Item::text(Role::User, "Anything else?"))
        .unwrap();
    let empty = agent.run().await.unwrap().invocations[0];
    let backend = Arc::new(
        ScriptedBackend::new("test-v1")
            .then_answer(vec![yes(0.96)])
            .then_answer(vec![yes(0.96)]),
    );
    let registry = registry(point(), Arc::clone(&backend));
    for (id, text) in [(first, "Blue circle"), (second, "Green triangle")] {
        let subject = Subject::Invocation { invocation_id: id };
        let result = registry
            .consult(
                agent.session_mut(),
                &ROUTE,
                &subject,
                question(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.disposition, Disposition::Used);
        let calls = backend.calls();
        let target = &calls.last().unwrap().state.sections()[0];
        assert_eq!(target.title, "Target invocation");
        assert!(target.body.contains(&id.to_string()));
        assert!(target.body.contains(text));
        assert_eq!(
            calls.last().unwrap().state.render().matches(text).count(),
            1
        );
        let capped = Context::capture(agent.session(), &subject, 12, None).unwrap();
        assert!(capped.unavailable && capped.state.is_truncated());
    }
    let absent = registry
        .consult(
            agent.session_mut(),
            &ROUTE,
            &Subject::Invocation {
                invocation_id: empty,
            },
            question(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(absent.disposition, Disposition::Incomplete);
    assert_eq!(absent.observation.status, Status::Skipped);
    assert_eq!(backend.calls().len(), 2);
    assert_eq!(records(agent.session()).unwrap().len(), 6);
}

#[tokio::test]
async fn only_admitted_answers_are_used_and_bundle_replay_needs_no_provider() {
    let dir = tempfile::tempdir().unwrap();
    let open = |name: &str| {
        Arc::new(ProjectStore::open(dir.path().join(name), Arc::new(ModelIndexer)).unwrap())
    };
    let env = |db: &Arc<ProjectStore>| {
        SessionEnv::new(
            Arc::<ProjectStore>::clone(db),
            Arc::<FsObjectStore>::clone(db.objects()),
        )
    };
    let db = open("source");
    let mut s = start(env(&db));
    let id = s.id();
    let usage = DecisionUsage {
        cost_usd: verona_types::Usd::new(0.0003),
        latency: Duration::from_millis(42),
    };
    let backend = Arc::new(
        ScriptedBackend::new("test-v1")
            .then_respond(DecisionResponse {
                answers: vec![yes(0.8)],
                usage,
            })
            .then_answer(vec![yes(0.79)]),
    );
    let registry = registry(point(), Arc::clone(&backend));
    let initial = s.head();
    let original_revision = s.state().head_revision_id;
    let q = DecisionQuestion::yes_no("Should we mention the sketchmarker?").unwrap();
    let result = consult(&mut s, &registry, q.clone()).await;
    assert_eq!(result.answer(), Some(&yes(0.8)));
    assert_eq!(result.observation.response.as_ref().unwrap().usage, usage);
    let low = registry
        .consult(
            &mut s,
            &ROUTE,
            &Subject::Session,
            question(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(low.disposition, Disposition::BelowThreshold);
    assert_eq!(low.answer(), None);
    assert_eq!(
        low.observation.response.as_ref().unwrap().answers,
        [yes(0.79)]
    );
    assert_eq!(s.state().head_revision_id, original_revision);
    let evidence = records(&s).unwrap();
    assert_eq!(evidence.len(), 4);
    let Record::Prepared { request } = &evidence[0].1 else {
        panic!("expected input")
    };
    assert_eq!(request.through_seq, initial);
    assert_eq!(request.boundary.session_id, s.id());
    assert_eq!(request.config, point());
    assert_eq!(request.model, Some("test-v1".into()));
    assert_eq!(request.question, q);
    assert_eq!(request.questions_hash, hash(&[&q]).unwrap());
    assert_eq!(request.context.state, backend.calls()[0].state);
    assert_eq!(request.context.state, backend.calls()[1].state);
    let text = request.context.state.render();
    assert!(text.contains("Compare the two drawings."));
    assert_eq!(request.state_hash, Blake3Digest::of(text.as_bytes()));
    assert_eq!(evidence[0].0, result.prepared);
    assert_eq!(
        evidence[1].1,
        Record::Completed {
            result: Box::new(result)
        }
    );
    let rows = db.read_events(&id, initial).unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[1].caused_by, [evidence[0].0]);
    assert_eq!(
        rows[1].attribution.as_ref().unwrap().policy_id,
        Some(point().policy_id)
    );
    assert_eq!(
        db.search(&ArchiveQuery::new("sketchmarker")).unwrap().hits,
        Vec::new()
    );
    assert_eq!(
        db.search(&ArchiveQuery::new("drawings"))
            .unwrap()
            .hits
            .len(),
        1
    );
    let mut bundle = Vec::new();
    db.export_session(id, &mut bundle).unwrap();
    let destination = open("restored");
    destination.import_session(&bundle[..]).unwrap();
    let reopened = Session::open(env(&destination), id).unwrap();
    assert_eq!(records(&reopened).unwrap(), evidence);
    assert_eq!(reopened.state(), s.state());
    assert_eq!(backend.calls().len(), 2);
}

#[tokio::test]
async fn malformed_and_unavailable_backends_cannot_change_authority_or_leak_error_bodies() {
    let mut s = fixture();
    let registry = registry(
        point(),
        Arc::new(
            ScriptedBackend::new("test-v1")
                .then_fail(DecisionError::Unavailable {
                    message: "private provider body".into(),
                })
                .then_answer(vec![])
                .then_answer(vec![yes(0.99), yes(0.99)])
                .then_answer(vec![yes(0.92)]),
        ),
    );
    let before = s.state().clone();
    for status in [
        Status::Unavailable,
        Status::Invalid,
        Status::Invalid,
        Status::Answered,
    ] {
        let result = registry
            .consult(
                &mut s,
                &ROUTE,
                &Subject::Session,
                question(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.observation.status, status);
        assert_eq!(result.answer().is_some(), status == Status::Answered);
    }
    let evidence = records(&s).unwrap();
    assert_eq!(evidence.len(), 8);
    assert!(
        !serde_json::to_string(&evidence)
            .unwrap()
            .contains("private provider body")
    );
    assert_eq!(s.state().grants, before.grants);
    assert_eq!(s.state().controls, before.controls);
    assert_eq!(s.state().operations, before.operations);
    assert_eq!(s.state().context, before.context);
}

#[tokio::test]
async fn shadow_action_is_frozen_before_approval_and_never_used() {
    let mut s = fixture();
    let mut subject = Subject::Tool {
        invocation_id: None,
        operation_id: s.next_id(),
        cwd: "/project".into(),
        call: ToolCallBlock::new("opaque-id", "read", json!({"path":"sketch.txt"})),
    };
    let original = subject.clone();
    let backend = Arc::new(
        ScriptedBackend::new("test-v1")
            .then_answer(vec![yes(0.99)])
            .then_answer(vec![yes(0.99)]),
    );
    let registry = registry(point(), Arc::clone(&backend));
    let work = registry
        .prepare(&mut s, &ROUTE, &subject, question())
        .unwrap();
    assert_eq!(backend.calls().len(), 0);
    let prepared = records(&s).unwrap();
    assert_eq!(prepared.len(), 1);
    assert_eq!(prepared[0].0, work.id());
    let Record::Prepared { request } = &prepared[0].1 else {
        panic!("missing input")
    };
    assert_eq!(request.subject, original);
    let completed = work.run(&CancellationToken::new()).await.unwrap();
    let Subject::Tool { call, .. } = &mut subject else {
        panic!("the subject is a tool call")
    };
    call.arguments["path"] = json!("changed.txt");
    let result = completed.commit(&mut s, &subject).unwrap();
    assert_eq!(result.disposition, Disposition::Stale);
    assert_eq!(result.answer(), None);
    assert!(backend.calls()[0].state.render().contains("sketch.txt"));
    let result = registry
        .consult(
            &mut s,
            &ROUTE,
            &original,
            question(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(result.disposition, Disposition::Shadow);
    assert_eq!(result.answer(), None);
    assert_eq!(s.state().operations.records().count(), 0);
    assert_eq!(s.state().grants.active().count(), 0);
}

#[tokio::test]
async fn concurrent_writer_changes_to_controls_grants_and_inbox_invalidate_a_result() {
    for change in ["budget", "grant", "user", "unrelated"] {
        let mut s = fixture();
        let registry = registry(point(), scripted());
        let work = registry
            .prepare(&mut s, &ROUTE, &Subject::Session, question())
            .unwrap();
        let mut other = Session::open(s.env().clone(), s.id()).unwrap();
        let event = other.next_id();
        let payload = match change {
            "budget" => Payload::ControlChanged(ControlChange::BudgetSpent {
                budget: "tokens".into(),
                amount: 10,
            }),
            "grant" => Payload::GrantGiven(Grant {
                id: other.next_id(),
                permits_ref: other.put_json(&"fixture").unwrap(),
                scope: GrantScope::Session,
                granted_by: ActorRef::User,
                defined_by: other.event_ref(event),
            }),
            "user" => {
                other
                    .receive_user_message(&Item::text(Role::User, "Change the task."))
                    .unwrap();
                Payload::ExportRecorded(ExportRef {
                    id: other.next_id(),
                    kind: "dataset".into(),
                    descriptor_ref: other.put_json(&"unrelated").unwrap(),
                })
            }
            _ => Payload::ExportRecorded(ExportRef {
                id: other.next_id(),
                kind: "dataset".into(),
                descriptor_ref: other.put_json(&"unrelated").unwrap(),
            }),
        };
        other
            .commit(vec![EventDraft::new(event, ActorRef::Harness, payload)])
            .unwrap();
        let completed = work.run(&CancellationToken::new()).await.unwrap();
        let result = completed.commit(&mut s, &Subject::Session).unwrap();
        assert_eq!(result.answer().is_some(), change == "unrelated", "{change}");
        assert_eq!(
            result.disposition == Disposition::Stale,
            change != "unrelated",
            "{change}"
        );
        assert_eq!(result.observation.status, Status::Answered);
        assert_eq!(records(&s).unwrap().len(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn deadline_cancellation_and_incomplete_work_never_return_an_answer() {
    let mut s = fixture();
    let backend = scripted();
    let registry = registry(point(), Arc::clone(&backend));
    let prepare = |s: &mut Session| {
        registry
            .prepare(s, &ROUTE, &Subject::Session, question())
            .unwrap()
    };
    let late = prepare(&mut s);
    tokio::time::advance(Duration::from_secs(5)).await;
    let result = late
        .run(&CancellationToken::new())
        .await
        .unwrap()
        .commit(&mut s, &Subject::Session)
        .unwrap();
    assert_eq!(result.observation.status, Status::Timeout);
    let token = CancellationToken::new();
    token.cancel();
    let result = prepare(&mut s)
        .run(&token)
        .await
        .unwrap()
        .commit(&mut s, &Subject::Session)
        .unwrap();
    assert_eq!(result.observation.status, Status::Cancelled);
    assert_eq!(backend.calls().len(), 0);
    let token = CancellationToken::new();
    let completed = prepare(&mut s).run(&token).await.unwrap();
    token.cancel();
    let result = completed.commit(&mut s, &Subject::Session).unwrap();
    assert_eq!(result.disposition, Disposition::Stale);
    assert_eq!(result.answer(), None);
    let unfinished = prepare(&mut s);
    let id = unfinished.id();
    drop(unfinished);
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    let evidence = records(&reopened).unwrap();
    assert_eq!(evidence.len(), 7);
    assert_eq!(evidence.last().unwrap().0, id);
    assert_eq!(backend.calls().len(), 1);
}

#[tokio::test]
async fn input_cap_and_ineligible_blocks_are_explicit() {
    let mut s = fixture();
    let mut config = point();
    config.max_chars = 10;
    let backend = scripted();
    let result = registry(config, Arc::clone(&backend))
        .consult(
            &mut s,
            &ROUTE,
            &Subject::Session,
            question(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(result.disposition, Disposition::Incomplete);
    let submitted = &backend.calls()[0].state;
    assert_eq!(submitted.body_chars(), 10);
    assert!(submitted.is_truncated());
    let records_before = records(&s).unwrap();
    let Record::Prepared { request } = &records_before[0].1 else {
        panic!("expected preparation")
    };
    assert_eq!(&request.context.state, submitted);
    s.receive_user_message(&Item::user(vec![
        ContentBlock::text("report"),
        ContentBlock::Reasoning(ReasoningBlock {
            text: "omit this completely".into(),
            ..Default::default()
        }),
    ]))
    .unwrap();
    let backend = scripted();
    let result = registry(point(), Arc::clone(&backend))
        .consult(
            &mut s,
            &ROUTE,
            &Subject::Session,
            question(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(result.disposition, Disposition::Incomplete);
    let state = backend.calls()[0].state.render();
    assert!(state.contains("report"));
    assert!(!state.contains("omit this completely"));
    let all = records(&s).unwrap();
    let Record::Prepared { request } = &all[2].1 else {
        panic!("expected preparation")
    };
    assert_eq!(request.context.omitted_blocks, 1);
}

#[test]
fn bad_configuration_and_model_authored_exports_cannot_impersonate_an_observation() {
    let mut s = fixture();
    let config = |p: Point| BTreeMap::from([(ROUTE, p)]);
    assert!(Registry::new(config(point()), []).is_err());
    let mut p = serde_json::to_value(point()).unwrap();
    p["timeout_ms"] = json!(0);
    let error = serde_json::from_value::<Point>(p).unwrap_err().to_string();
    assert!(
        error.contains("expected a whole number of milliseconds from 1 to 4294967295"),
        "{error}"
    );
    let mut p = point();
    p.max_chars = 0;
    assert!(Registry::new(config(p), [Backend::Portable(scripted())]).is_err());
    let fake = Payload::ExportRecorded(ExportRef {
        id: s.next_id(),
        kind: ExportRef::DECISION_DATASET.into(),
        descriptor_ref: s.put_json(&"not a question").unwrap(),
    });
    s.commit(vec![EventDraft::new(
        s.next_id(),
        ActorRef::Model {
            invocation_id: None,
        },
        fake,
    )])
    .unwrap();
    assert_eq!(records(&s).unwrap(), Vec::new());
}

#[test]
fn a_stored_point_decodes_and_encodes_to_the_same_bytes() {
    // The form every decision request has journaled as its `config`.
    let stored = r#"{"policy_id":"pol_route.suggest@2","policy":{"mode":"cascade","threshold":0.8},"backend":"test-v1","prompt_version":"compare-v1","max_chars":12000,"timeout_ms":4000,"shadow":false}"#;
    let decoded: Point = serde_json::from_str(stored).unwrap();
    assert_eq!(decoded, point());
    assert_eq!(decoded.timeout_ms.get(), 4000);
    assert_eq!(serde_json::to_string(&decoded).unwrap(), stored);
    for (count, accepted) in [(1, true), (u64::from(u32::MAX), true), (1 << 32, false)] {
        let text = stored.replace("4000", &count.to_string());
        let decoded = serde_json::from_str::<Point>(&text);
        assert_eq!(decoded.is_ok(), accepted, "{count}");
        if let Ok(decoded) = decoded {
            assert_eq!(serde_json::to_string(&decoded).unwrap(), text);
        }
    }
}

/// The engine reads `points` and `shadow` next to a backend's free-form
/// `chat_template_kwargs` (#1267).
#[test]
fn a_rejected_setting_is_reported_without_its_value() {
    use verona_config::load::{Config, Loader};
    type Read = fn(&Config) -> Result<(), ConsultationError>;
    let points: Read = validate_config;
    let observer: Read = |config| shadow::Config::local_rules(config).map(|_| ());
    let local = "local={chat_template_kwargs={token='sentinel'}}";
    let modes = "one of `replace`, `cascade`, `assist`, `guard`, `trigger`";
    for (read, setting, key, expected) in [
        (
            points,
            format!("points={{a={{policy_id='sentinel'}}}}, {local}"),
            "points.a.policy_id",
            "a policy id such as `pol_route.suggest@1`",
        ),
        (
            points,
            format!("points={{a={{policy={{mode='sentinel'}}}}}}, {local}"),
            "points.a.policy.mode",
            modes,
        ),
        (
            points,
            format!("points={{'a sentinel'=1}}, {local}"),
            "points.\"a sentinel\"",
            "a nonempty key without whitespace",
        ),
        (
            observer,
            format!("shadow='sentinel', {local}"),
            "shadow",
            "a table",
        ),
    ] {
        let config = Loader::new()
            .flag(format!("decision={{{setting}}}"))
            .load()
            .unwrap();
        let error = read(&config).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "command-line overrides (flags layer): key `decision.{key}`: \
                 invalid value, expected {expected}"
            )
        );
        assert!(!format!("{error:?}").contains("token"), "{error:?}");
    }
}

#[tokio::test]
async fn host_registry_uses_real_rules_and_ignores_project_overrides() {
    use verona_config::{
        layer::{Layer, LayerData},
        load::Config,
        schema::Schema,
    };
    use verona_decision::rules::RulesBackend;
    let user = r#"
[decision.points.route]
policy_id = "pol_route.suggest@2"
policy = {mode="cascade",threshold=0.8}
backend = "rules"
prompt_version = "compare-v1"
timeout_ms = 4000

[[decision.rules]]
question = "drawing complete"
section = "Recent context"
state = "Compare the two drawings"
option = "yes"
confidence = 0.75
"#;
    let project = r#"
[decision.points.route]
backend = "another-backend"
policy = {mode="replace",threshold=0.1}
"#;
    let config = Config::from_layers(
        Schema::builtin(),
        vec![
            LayerData::from_toml(Layer::User, "user.toml", user).unwrap(),
            LayerData::from_toml(Layer::Project, "project.toml", project).unwrap(),
        ],
    )
    .unwrap();
    let backend = RulesBackend::from_config(&config.host_settings().unwrap()).unwrap();
    let registry = Registry::from_config(&config, [Backend::Portable(Arc::new(backend))]).unwrap();
    let mut session = fixture();
    let record = consult(&mut session, &registry, question()).await;
    assert_eq!(record.disposition, Disposition::BelowThreshold);
    assert_eq!(
        record.observation.response.unwrap().answers[0].confidence(),
        0.75
    );
}

#[derive(Debug)]
struct Delayed;

#[async_trait::async_trait]
impl DecisionBackend for Delayed {
    fn name(&self) -> &'static str {
        "test-v1"
    }

    async fn answer(
        &self,
        _: &verona_decision::question::DecisionState,
        _: &[DecisionQuestion],
    ) -> Result<DecisionResponse, DecisionError> {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(DecisionResponse::free(vec![yes(1.0)]))
    }
}

#[tokio::test(start_paused = true)]
async fn caller_can_cancel_in_flight_and_hung_backends_are_bounded() {
    let mut s = fixture();
    let registry = Registry::new(
        BTreeMap::from([(ROUTE, point())]),
        [Backend::Portable(Arc::new(Delayed))],
    )
    .unwrap();
    let token = CancellationToken::new();
    let start = Instant::now();
    let route = ROUTE;
    let (record, ()) = tokio::join!(
        registry.consult(&mut s, &route, &Subject::Session, question(), &token),
        async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token.cancel();
        }
    );
    let cancelled = record.unwrap();
    assert_eq!(cancelled.observation.status, Status::Cancelled);
    assert_eq!(cancelled.answer(), None);
    let timed_out = consult(&mut s, &registry, question()).await;
    assert_eq!(timed_out.observation.status, Status::Timeout);
    assert_eq!(timed_out.answer(), None);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(records(&s).unwrap().len(), 4);
}

#[tokio::test]
async fn outcome_cannot_enter_frozen_evidence_or_reopen_an_operation() {
    let mut s = fixture();
    let id = s.next_id();
    let action = Subject::Tool {
        invocation_id: None,
        operation_id: id,
        call: ToolCallBlock::new("read-id", "read", json!({"path":"drawing.md"})),
        cwd: "/project".into(),
    };
    let backend = scripted();
    let registry = registry(point(), Arc::clone(&backend));
    let work = registry
        .prepare(&mut s, &ROUTE, &action, question())
        .unwrap();
    let request_ref = s
        .put_json(&json!({"authorization":"later human response"}))
        .unwrap();
    let operation =
        verona_model::operation::OperationRecord::requested(id, s.id(), None, None, request_ref);
    s.commit(vec![EventDraft::new(
        s.next_id(),
        ActorRef::Harness,
        Payload::OperationRequested(operation),
    )])
    .unwrap();
    let result = work
        .run(&CancellationToken::new())
        .await
        .unwrap()
        .commit(&mut s, &action)
        .unwrap();
    assert_eq!(result.disposition, Disposition::Stale);
    assert_eq!(result.answer(), None);
    assert!(
        !backend.calls()[0]
            .state
            .render()
            .contains("later human response")
    );
    assert!(matches!(
        registry.prepare(&mut s, &ROUTE, &action, question()),
        Err(ConsultationError::AlreadyRequested)
    ));
    assert_eq!(
        s.state().operations.get(id).unwrap().request_ref,
        request_ref
    );
    assert_eq!(records(&s).unwrap().len(), 2);
}

proptest! {
    #[test]
    fn use_requires_an_admitted_confidence_and_non_shadow_point(
        confidence in 0_u8..=100, threshold in 0_u8..=100, shadow in any::<bool>()
    ) {
        let mut s = fixture();
        let mut p = point();
        p.policy.threshold = verona_decision::mode::Threshold::new(f64::from(threshold)/100.0).unwrap();
        p.shadow = shadow;
        let backend = Arc::new(ScriptedBackend::new("test-v1").then_answer(vec![yes(f64::from(confidence)/100.0)]));
        let registry = registry(p, backend);
        let result = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap()
            .block_on(registry.consult(&mut s, &ROUTE, &Subject::Session, question(), &CancellationToken::new())).unwrap();
        prop_assert_eq!(result.answer().is_some(), !shadow && confidence >= threshold);
        prop_assert_eq!(records(&s).unwrap().len(), 2);
    }
}
