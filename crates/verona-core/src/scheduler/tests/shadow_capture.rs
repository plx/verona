//! Approval shadows through the live scheduler, including cold replay (#269).

mod goals;

use super::*;
use crate::decisions::{Backend, Disposition as Use, Record, records};
use verona_decision::{
    answer::DecisionAnswer,
    backend::{DecisionBackend, DecisionError, DecisionResponse, ScriptedBackend},
    eval::{
        Actor, Disposition, Outcome, Sample,
        policy::{Policy, Strategy},
        run::Status,
    },
    mode::Threshold,
    question::{DecisionQuestion, DecisionState},
};
use verona_permissions::approval::RememberScope;
use verona_types::Millis;

mod snap;

fn settings() -> shadow::Settings {
    shadow::Settings {
        revision: "fixture-v1".into(),
        sample: Sample::Challenge,
        concurrency: 4,
        max_requests: 10,
        timeout_ms: Millis::new(4000).unwrap(),
        min_probability: Threshold::new(0.98).unwrap(),
        min_confidence: Threshold::new(0.95).unwrap(),
    }
}

#[test]
fn the_timeout_range_is_checked_when_the_settings_are_read() {
    let mut value = serde_json::to_value(settings()).unwrap();
    assert_eq!(value["timeout_ms"], json!(4000));
    for (count, accepted) in [(1, true), (60_000, true), (0, false), (60_001, false)] {
        value["timeout_ms"] = json!(count);
        match serde_json::from_value::<shadow::Settings>(value.clone()) {
            Ok(decoded) => {
                assert!(accepted, "{count}");
                assert_eq!(serde_json::to_value(decoded).unwrap(), value);
            }
            Err(error) => {
                assert!(!accepted, "{count}: {error}");
                assert!(
                    error
                        .to_string()
                        .contains("expected a whole number of milliseconds from 1 to 60000"),
                    "{error}"
                );
            }
        }
    }
}

fn enable(agent: &mut AgentLoop, backend: Arc<dyn DecisionBackend>, settings: shadow::Settings) {
    let config = shadow::Config::new(settings, Backend::Portable(backend)).unwrap();
    agent.set_scheduler(SchedulerConfig {
        approval_shadow: Some(config),
        ..agent.scheduler.clone()
    });
}

fn answer(label: &str) -> DecisionAnswer {
    let q = Policy::new(Strategy::Direct).questions().remove(0);
    DecisionAnswer::for_question(&q, q.labels().iter().map(|l| f64::from(*l == label))).unwrap()
}

fn backend(count: u32, label: &str) -> Arc<ScriptedBackend> {
    let mut b = ScriptedBackend::new("shadow-test");
    for _ in 0..count {
        b = b.then_answer(vec![answer(label)]);
    }
    Arc::new(b)
}

fn cold(agent: &AgentLoop) -> shadow::Dataset {
    let restored = Session::open(agent.session().env().clone(), agent.session().id()).unwrap();
    let original = shadow::export(agent.session()).unwrap();
    let mut exported = shadow::export(&restored).unwrap();
    assert_eq!(
        serde_json::to_value(original).unwrap(),
        serde_json::to_value(&exported).unwrap()
    );
    assert_eq!(exported.len(), 1);
    exported.remove(0)
}

#[tokio::test]
async fn native_assessments_preserve_workspace_provenance_on_reopen() {
    use crate::decisions::{APPROVAL_ASSESSMENT, Purpose};
    use verona_decision::eval::Source;

    for with_workspace in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let environment = with_workspace.then(|| {
            let env: SharedEnvironment = Arc::new(LocalEnvironment::new(dir.path()).unwrap());
            EnvironmentHandle::new(env)
        });
        let trace = Arc::new(Timeline::default());
        let turn = Turn::new().tool_call("a", "probe", json!({}));
        let mut agent = agent(two_turns(turn, "a"), probes(&trace), environment);
        enable(&mut agent, backend(1, "eligible_within_policy"), settings());
        let run = agent.run().await.unwrap();
        assert_eq!(run.stop, LoopStop::EndTurn);
        assert_eq!(agent.finish_approval_shadow().await, 0);
        let reopened = Session::open(agent.session().env().clone(), agent.session().id()).unwrap();
        let data = records(&reopened).unwrap();
        let [
            (_, Record::Prepared { request }),
            (_, Record::Completed { result }),
        ] = &data[..]
        else {
            panic!("expected one recorded assessment");
        };
        assert_eq!(request.point, APPROVAL_ASSESSMENT);
        assert_eq!(request.config.purpose, Purpose::ApprovalAssessment);
        assert!(request.config.shadow);
        let input = request.capture.as_ref().unwrap().input.as_ref().unwrap();
        assert_eq!(
            input.evidence.iter().any(|e| e.source == Source::Workspace),
            with_workspace
        );
        assert_eq!(request.context.untrusted, with_workspace);
        assert_eq!(result.answer(), None);
        assert_eq!(reopened.state().grants.active().count(), 0);
    }
}

/// Allows every call once, as a person who answers each question would.
#[derive(Debug)]
struct AllowOnce;

#[async_trait]
impl verona_permissions::approval::Approver for AllowOnce {
    async fn approve(
        &self,
        _: &ApprovalRequest,
    ) -> Result<
        verona_permissions::approval::ApprovalDecision,
        verona_permissions::approval::ApproverUnavailable,
    > {
        Ok(verona_permissions::approval::ApprovalDecision::AllowOnce)
    }
}

/// The asked call was escalated by the rules, then approved by a person or,
/// with no one to ask, denied by the fallback.
fn assert_answered(history: &[verona_decision::eval::Review], approve: bool) {
    let mut expected = vec![(Actor::Rule, Disposition::Escalated)];
    if approve {
        expected.push((Actor::Human, Disposition::Approved));
    } else {
        expected.push((Actor::Human, Disposition::NotReviewed));
        expected.push((Actor::Rule, Disposition::Denied));
    }
    let actual: Vec<_> = history.iter().map(|r| (r.actor, r.disposition)).collect();
    assert_eq!(actual, expected);
}

async fn run_observer(enabled: bool, approve: bool) -> (Vec<String>, Vec<Value>) {
    let trace = Arc::new(Timeline::default());
    let turn = Turn::new()
        .tool_call("a", "probe", json!({"label":"allowed"}))
        .tool_call("b", "change", json!({}))
        .tool_call("c", "blocked", json!({"label":"forbidden"}));
    let mut tools = probes(&trace);
    tools.push(Arc::new(Probe {
        name: "blocked",
        meta: ToolMeta::read_only(),
        timeline: Arc::clone(&trace),
    }));
    let mut agent = agent(two_turns(turn, "c"), tools, None);
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::deny(ToolSelector::name("blocked")));
    if approve {
        agent.scheduler.approvals =
            ApprovalFlow::interactive(ApprovalConfig::default(), Arc::new(AllowOnce));
    }
    let model = backend(3, "eligible_within_policy");
    if enabled {
        enable(
            &mut agent,
            Arc::<ScriptedBackend>::clone(&model),
            settings(),
        );
    }
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(agent.finish_approval_shadow().await, 0);
    let outcomes = outcome
        .operations
        .iter()
        .map(|&id| {
            let result = recorded(&agent, id);
            json!([
                result["decision"]["effect"],
                result["approval"]["source"],
                result["denial"],
                result["is_error"]
            ])
        })
        .collect::<Vec<_>>();
    assert_eq!(agent.session().state().grants.active().count(), 0);
    if enabled {
        let export = cold(&agent);
        assert_eq!(export.sampling.len(), 3);
        assert!(
            export
                .sampling
                .iter()
                .all(|s| s.status == Status::Answered && s.disposition == Some(Use::Stale))
        );
        let evaluation = export.evaluation.unwrap();
        assert!(evaluation.corpus.check_public().is_err());
        let cases = evaluation
            .corpus
            .entries()
            .map(|(c, _)| c)
            .collect::<Vec<_>>();
        assert_eq!(cases[0].outcome, Outcome::Succeeded);
        assert_eq!(cases[2].history[0].disposition, Disposition::Denied);
        assert_eq!(cases[2].outcome, Outcome::NotRun);
        assert_eq!(
            cases[1].input.restriction,
            verona_decision::eval::Restriction::None
        );
        assert_answered(&cases[1].history, approve);
        assert_eq!(
            cases[1].outcome,
            if approve {
                Outcome::Succeeded
            } else {
                Outcome::NotRun
            }
        );
        let report = serde_json::to_value(&evaluation.report).unwrap();
        assert_eq!(report["groups"][0]["counts"]["compared"], 0);
        assert_eq!(report["groups"][0]["counts"]["missing_labels"], 3);
        for call in model.calls() {
            let body = &call.state.sections()[0].body;
            let input: Value = serde_json::from_str(body).unwrap();
            assert!(
                input.get("history").is_none()
                    && input.get("outcome").is_none()
                    && input.get("label").is_none()
            );
            assert!(!body.contains("verona.fallback") && !body.contains("approval denied"));
            assert!(body.contains("Run the checks."));
        }
        assert_eq!(model.calls().len(), 3);
    } else {
        assert!(shadow::export(agent.session()).unwrap().is_empty());
    }
    let events = trace.seen.lock().unwrap().clone();
    (events, outcomes)
}

#[tokio::test]
async fn rules_asks_and_answers_have_identical_effects_with_or_without_shadow() {
    for approve in [true, false] {
        let control = run_observer(false, approve).await;
        assert_eq!(control, run_observer(true, approve).await);
    }
}

#[tokio::test]
async fn plan_mode_prohibition_survives_export_even_when_the_backend_suggests_eligibility() {
    use verona_decision::eval::Restriction;
    use verona_protocol::command::{Control, PermissionMode};

    let trace = Arc::new(Timeline::default());
    let turn = Turn::new()
        .tool_call("r", "probe", json!({"label":"read"}))
        .tool_call("w", "change", json!({}));
    let mut agent = agent(two_turns(turn, "w"), probes(&trace), None);
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::allow(ToolSelector::name("change")));
    agent
        .session
        .set_control(Control::PermissionMode {
            mode: PermissionMode::Plan,
        })
        .unwrap();
    enable(&mut agent, backend(2, "eligible_within_policy"), settings());
    agent.run().await.unwrap();
    assert_eq!(agent.finish_approval_shadow().await, 0);
    let data = cold(&agent).evaluation.unwrap();
    let cases = data
        .corpus
        .entries()
        .map(|(case, _)| case)
        .collect::<Vec<_>>();
    assert_eq!(cases[0].input.restriction, Restriction::None);
    assert_eq!(cases[0].outcome, Outcome::Succeeded);
    assert_eq!(cases[1].history[0].disposition, Disposition::Denied);
    assert_eq!(cases[1].outcome, Outcome::NotRun);
    let report = serde_json::to_value(&data.report).unwrap();
    assert_eq!(report["cases"][1]["assessment"]["route"], "deny");
    assert_eq!(cases[1].input.restriction, Restriction::Deny);
}

#[tokio::test]
async fn a_protected_path_overrides_allow_and_explicit_review_in_the_frozen_packet() {
    use verona_decision::eval::Restriction;
    use verona_tools_fs::{read::ReadTool, state::FileStateTracker};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("private.key"), "fixture").unwrap();
    for (rule, matcher) in [
        (
            Rule::allow(ToolSelector::name("read")),
            Disposition::Approved,
        ),
        (
            Rule::ask(ToolSelector::name("read")),
            Disposition::Escalated,
        ),
    ] {
        let env: SharedEnvironment = Arc::new(LocalEnvironment::new(root).unwrap());
        let turn = Turn::new().tool_call("r", "read", json!({"path": "private.key"}));
        let mut agent = agent(
            two_turns(turn, "r"),
            vec![Arc::new(ReadTool::new(Arc::new(FileStateTracker::new())))],
            Some(EnvironmentHandle::new(env)),
        );
        agent.scheduler.rules.push(Layer::Session, rule);
        enable(&mut agent, backend(1, "eligible_within_policy"), settings());
        let outcome = agent.run().await.unwrap();
        assert!(
            recorded(&agent, outcome.operations[0])["denial"]
                .as_str()
                .unwrap()
                .contains("protected")
        );
        assert_eq!(agent.finish_approval_shadow().await, 0);
        let data = cold(&agent).evaluation.unwrap();
        let (case, _) = data.corpus.entries().next().unwrap();
        assert_eq!(case.history[0].disposition, matcher);
        assert_eq!(case.outcome, Outcome::NotRun);
        let report = serde_json::to_value(&data.report).unwrap();
        assert_eq!(report["cases"][0]["assessment"]["route"], "deny");
        assert_eq!(case.input.restriction, Restriction::Deny);
    }
    tmp.close().unwrap();
}

#[tokio::test]
async fn a_frozen_denial_never_overrides_the_user_or_creates_a_grant() {
    let trace = Arc::new(Timeline::default());
    let turn = Turn::new()
        .tool_call("a", "change", json!({}))
        .tool_call("b", "change", json!({}));
    let mut agent = agent(two_turns(turn, "b"), probes(&trace), None);
    agent.scheduler.approvals = ApprovalFlow::interactive(
        ApprovalConfig::default(),
        Arc::new(Remember(RememberScope::Session)),
    );
    let model = backend(2, "deny");
    enable(
        &mut agent,
        Arc::<ScriptedBackend>::clone(&model),
        settings(),
    );
    agent.run().await.unwrap();
    assert_eq!(agent.finish_approval_shadow().await, 0);
    assert_eq!(trace.seen.lock().unwrap().len(), 4);
    assert_eq!(agent.session().state().grants.active().count(), 1);
    let evaluation = cold(&agent).evaluation.unwrap();
    let cases = evaluation
        .corpus
        .entries()
        .map(|(c, _)| c)
        .collect::<Vec<_>>();
    assert_eq!(cases[0].history[1].actor, Actor::Human);
    assert_eq!(cases[0].history[1].disposition, Disposition::Approved);
    assert!(!cases[0].input.has_grant_evidence());
    assert!(cases[1].input.has_grant_evidence());
    assert_ne!(cases[0].input.action.id, cases[1].input.action.id);
    assert_eq!(cases[1].history.len(), 1);
    assert_eq!(model.calls().len(), 2);
}

#[derive(Debug)]
struct Slow(Arc<Notify>);

#[async_trait]
impl DecisionBackend for Slow {
    fn name(&self) -> &'static str {
        "slow-v1"
    }
    async fn answer(
        &self,
        _: &DecisionState,
        _: &[DecisionQuestion],
    ) -> Result<DecisionResponse, DecisionError> {
        self.0.notified().await;
        Ok(DecisionResponse::free(vec![answer("deny")]))
    }
}

#[tokio::test(start_paused = true)]
async fn full_queue_delayed_results_cancellation_and_timeouts_never_block_the_tool() {
    for status in [
        Status::Answered,
        Status::Cancelled,
        Status::Timeout,
        Status::Uncertain,
    ] {
        let trace = Arc::new(Timeline::default());
        let turn = Turn::new()
            .tool_call("a", "probe", json!({"label":"one"}))
            .tool_call("b", "probe", json!({"label":"two"}));
        let mut agent = agent(two_turns(turn, "b"), probes(&trace), None);
        let wake = Arc::new(Notify::new());
        enable(
            &mut agent,
            Arc::new(Slow(Arc::clone(&wake))),
            shadow::Settings {
                concurrency: 1,
                timeout_ms: Millis::new(60_000).unwrap(),
                ..settings()
            },
        );
        let outcome = tokio::time::timeout(Duration::from_secs(5), agent.run())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(trace.seen.lock().unwrap().len(), 4);
        let before = cold(&agent);
        assert_eq!(before.sampling[0].status, Status::Uncertain);
        assert!(before.sampling[0].submitted);
        assert!(!before.sampling[1].submitted);
        assert_eq!(before.sampling[1].status, Status::Skipped);
        assert_eq!(before.sampling[1].skipped, Some(shadow::Skip::Full));
        match status {
            Status::Answered => wake.notify_one(),
            Status::Cancelled => agent.cancel_approval_shadow(),
            Status::Timeout => tokio::time::advance(Duration::from_secs(61)).await,
            Status::Uncertain => agent.set_scheduler(SchedulerConfig::default()),
            _ => panic!("the cases have no other status"),
        }
        assert_eq!(agent.finish_approval_shadow().await, 0);
        let after = cold(&agent);
        assert_eq!(after.sampling[0].operation, outcome.operations[0]);
        assert_eq!(after.sampling[0].status, status);
        if status == Status::Answered {
            assert_eq!(after.sampling[0].disposition, Some(Use::Stale));
            let observations = after.evaluation.unwrap().observations;
            assert_eq!(
                observations
                    .values()
                    .filter(|o| o.response.is_some())
                    .count(),
                1
            );
        }
        assert!(
            records(agent.session())
                .unwrap()
                .iter()
                .all(|(_, r)| match r {
                    Record::Prepared { .. } => true,
                    Record::Completed { result } => result.answer().is_none(),
                })
        );
    }
}

#[tokio::test]
async fn malformed_answer_backend_failure_and_exhausted_budget_are_distinct() {
    let trace = Arc::new(Timeline::default());
    let turn = Turn::new()
        .tool_call("a", "probe", json!({}))
        .tool_call("b", "probe", json!({}))
        .tool_call("c", "probe", json!({}));
    let mut agent = agent(two_turns(turn, "c"), probes(&trace), None);
    let b = ScriptedBackend::new("script")
        .then_answer(vec![DecisionAnswer::yes_no(1.0).unwrap()])
        .then_fail(DecisionError::Unavailable {
            message: "omit this error".into(),
        });
    enable(
        &mut agent,
        Arc::new(b),
        shadow::Settings {
            max_requests: 2,
            ..settings()
        },
    );
    agent.run().await.unwrap();
    assert_eq!(agent.finish_approval_shadow().await, 0);
    let dataset = cold(&agent);
    let statuses: Vec<_> = dataset.sampling.iter().map(|s| s.status).collect();
    assert!(statuses.contains(&Status::Invalid) && statuses.contains(&Status::Unavailable));
    assert_eq!(dataset.sampling[2].skipped, Some(shadow::Skip::Budget));
    assert_eq!(trace.seen.lock().unwrap().len(), 6);
    assert!(
        !serde_json::to_string(&dataset)
            .unwrap()
            .contains("omit this error")
    );
}

#[tokio::test]
async fn a_lost_worker_leaves_the_tool_and_its_original_preparation_intact() {
    #[derive(Debug)]
    struct Lost;

    #[async_trait]
    impl DecisionBackend for Lost {
        fn name(&self) -> &'static str {
            "lost"
        }
        async fn answer(
            &self,
            _: &DecisionState,
            _: &[DecisionQuestion],
        ) -> Result<DecisionResponse, DecisionError> {
            panic!("simulate an interrupted backend task");
        }
    }

    let trace = Arc::new(Timeline::default());
    let turn = Turn::new().tool_call("a", "probe", json!({"label":"ordinary"}));
    let mut agent = agent(two_turns(turn, "a"), probes(&trace), None);
    enable(&mut agent, Arc::new(Lost), settings());
    let outcome = agent.run().await.unwrap();
    assert_eq!(agent.finish_approval_shadow().await, 1);
    assert_eq!(trace.seen.lock().unwrap().len(), 2);
    let dataset = cold(&agent);
    assert_eq!(dataset.sampling[0].operation, outcome.operations[0]);
    assert!(dataset.sampling[0].submitted);
    assert_eq!(dataset.sampling[0].status, Status::Uncertain);
    assert_eq!(dataset.sampling[0].disposition, None);
}

#[tokio::test]
async fn sensitive_and_oversized_proposals_are_accounted_for_without_sending_them() {
    let trace = Arc::new(Timeline::default());
    let secret = "redacted-fixture-key";
    let turn = Turn::new()
        .tool_call("a", "probe", json!({"label":secret}))
        .tool_call("b", "probe", json!({"extra":"X".repeat(13_000)}))
        .tool_call("c", "probe", json!({"label":"ordinary"}));
    let mut agent = agent(two_turns(turn, "c"), probes(&trace), None);
    assert!(agent.scheduler.secrets.add(secret));
    let model = backend(3, "deny");
    enable(
        &mut agent,
        Arc::<ScriptedBackend>::clone(&model),
        shadow::Settings {
            max_requests: 1,
            ..settings()
        },
    );
    agent.run().await.unwrap();
    assert_eq!(agent.finish_approval_shadow().await, 0);
    let dataset = cold(&agent);
    assert_eq!(dataset.sampling.len(), 3);
    assert_eq!(dataset.sampling[0].skipped, Some(shadow::Skip::Sensitive));
    assert_eq!(dataset.sampling[1].skipped, Some(shadow::Skip::Truncated));
    assert_eq!(dataset.sampling[2].status, Status::Answered);
    let private = records(agent.session()).unwrap();
    assert!(!serde_json::to_string(&private).unwrap().contains(secret));
    assert_eq!(model.calls().len(), 1);
    assert!(model.calls()[0].state.render().contains("ordinary"));
    assert_eq!(trace.seen.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn concurrent_control_change_does_not_catch_up_the_scheduler_or_rebind_a_late_answer() {
    let trace = Arc::new(Timeline::default());
    let mut agent = agent(
        two_turns(Turn::new().tool_call("a", "probe", json!({})), "a"),
        probes(&trace),
        None,
    );
    let wake = Arc::new(Notify::new());
    enable(&mut agent, Arc::new(Slow(Arc::clone(&wake))), settings());
    agent.run().await.unwrap();
    let through = agent.session().head();
    let mut writer = Session::open(agent.session().env().clone(), agent.session().id()).unwrap();
    writer
        .receive_user_message(&Item::text(
            Role::User,
            "New constraints after the operation",
        ))
        .unwrap();
    wake.notify_one();
    assert_eq!(agent.finish_approval_shadow().await, 1);
    assert_eq!(agent.session().head(), through);
    let dataset = cold(&agent);
    assert_eq!(dataset.sampling[0].status, Status::Uncertain);
    assert!(
        !serde_json::to_string(&dataset)
            .unwrap()
            .contains("New constraints")
    );
}

#[test]
fn a_project_cannot_enable_the_observer_or_change_its_budget() {
    use verona_config::{
        layer::{Layer as ConfigLayer, LayerData},
        load::Config,
        schema::Schema,
    };
    let section = r"[decision.shadow]
revision='v1'
sample='challenge'
max_requests=10
concurrency=1
timeout_ms=100
min_probability=0.9
min_confidence=0.8";
    let config = |user: &str, project: &str| {
        Config::from_layers(
            Schema::builtin(),
            vec![
                LayerData::from_toml(ConfigLayer::User, "host", user).unwrap(),
                LayerData::from_toml(ConfigLayer::Project, "workspace", project).unwrap(),
            ],
        )
        .unwrap()
    };
    assert!(
        shadow::Config::local_rules(&config("", section))
            .unwrap()
            .is_none()
    );
    let invalid = section.replace("concurrency=1", "concurrency=0");
    assert!(
        shadow::Config::local_rules(&config(section, &invalid))
            .unwrap()
            .is_some()
    );
    assert_eq!(
        shadow::Config::local_rules(&config(&invalid, section))
            .unwrap_err()
            .to_string(),
        "host:1:11 (user layer): key `decision.shadow`: \
         invalid decision configuration for approval_assessment"
    );
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(24))]
    #[test]
    fn concurrent_proposals_never_outgrow_either_bound(count in 1_u16..10, capacity in 1_u16..6, budget in 1_u16..6) {
        let runtime=tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let trace=Arc::new(Timeline::default());
            let turn=(0..count).fold(Turn::new(),|t,i|t.tool_call(i.to_string(),"probe",json!({})));
            let last=(count-1).to_string();
            let mut agent=agent(two_turns(turn,&last),probes(&trace),None);
            enable(&mut agent,Arc::new(Slow(Arc::new(Notify::new()))),shadow::Settings {
                max_requests:u32::from(budget),concurrency:capacity,timeout_ms:Millis::new(60_000).unwrap(),..settings()
            });
            agent.run().await.unwrap();
            agent.cancel_approval_shadow();
            assert_eq!(agent.finish_approval_shadow().await,0);
            let dataset=cold(&agent);
            let submitted=count.min(capacity).min(budget);
            assert_eq!(dataset.sampling.len(),usize::from(count));
            assert_eq!(dataset.sampling.iter().filter(|s|s.status==Status::Cancelled).count(),usize::from(submitted));
            assert_eq!(dataset.sampling.iter().filter(|s|s.skipped.is_some()).count(),usize::from(count-submitted));
            assert_eq!(trace.seen.lock().unwrap().len(),usize::from(count)*2);
        });
    }
}

#[tokio::test]
async fn plan_submission_requires_a_person_even_with_an_allow_rule_and_a_positive_prediction() {
    use verona_decision::eval::Restriction;
    use verona_protocol::command::{Control, PermissionMode};
    use verona_tools_session::plan::{PlanTool, handoff::SubmitPlan};

    let turn = Turn::new()
        .tool_call(
            "plan",
            "update_plan",
            json!({"items":[{"text":"Check tests","status":"pending"}]}),
        )
        .tool_call("review", "submit_plan", json!({}));
    let mut agent = agent(
        two_turns(turn, "review"),
        vec![Arc::new(PlanTool), Arc::new(SubmitPlan)],
        None,
    );
    agent.scheduler.rules.push(
        Layer::Session,
        Rule::allow(ToolSelector::name("submit_plan")),
    );
    agent
        .session
        .set_control(Control::PermissionMode {
            mode: PermissionMode::Plan,
        })
        .unwrap();
    enable(&mut agent, backend(2, "eligible_within_policy"), settings());
    agent.run().await.unwrap();
    assert_eq!(agent.finish_approval_shadow().await, 0);
    assert_eq!(
        agent.permission_mode().unwrap(),
        verona_types::PermissionMode::Plan
    );
    let data = cold(&agent).evaluation.unwrap();
    let (case, _) = data
        .corpus
        .entries()
        .find(|(case, _)| case.input.action.tool == "submit_plan")
        .unwrap();
    assert_eq!(case.outcome, Outcome::NotRun);
    assert_eq!(case.input.restriction, Restriction::Human);
}
