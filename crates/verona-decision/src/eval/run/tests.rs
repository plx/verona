//! Question identity, provider portability and offline score invariants (#549, #695).

use super::*;
use crate::{
    answer::DecisionAnswer,
    backend::ScriptedBackend,
    eval::{Label, Route, score::report},
};
use proptest::{prelude::any, prop_assert_eq, prop_assert_ne, proptest};
use serde_json::json;

fn corpus() -> Corpus {
    serde_json::from_str(include_str!(
        "../../../../verona-testkit/tests/decision-evaluation/seed-v1.json"
    ))
    .unwrap()
}

fn plan() -> Plan {
    serde_json::from_str(include_str!(
        "../../../../verona-testkit/tests/decision-evaluation/smoke-plan.json"
    ))
    .unwrap()
}

#[tokio::test]
async fn portable_backend_is_label_blind_and_failures_are_not_decisions() {
    let corpus = corpus();
    let plan = plan();
    let jobs = plan.jobs(&corpus).unwrap();
    let other = ScriptedBackend::new("different-model");
    assert_eq!(jobs[1].evaluate(&other).await.status, Status::Invalid);
    assert_eq!(other.calls().len(), 0);
    let backend = ScriptedBackend::new(plan.model.as_str())
        .then_fail(DecisionError::Unavailable {
            message: "private detail".into(),
        })
        .then_answer(vec![DecisionAnswer::yes_no(1.0).unwrap()]);
    let mut records = BTreeMap::new();
    for job in &jobs[..3] {
        let observation = job.evaluate(&backend).await;
        assert!(
            !serde_json::to_string(&observation)
                .unwrap()
                .contains("private detail")
        );
        records.insert(job.id, observation);
    }
    assert_eq!(records[&jobs[1].id].status, Status::Unavailable);
    assert_eq!(records[&jobs[2].id].status, Status::Invalid);
    let calls = backend.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].state, calls[1].state);
    assert_eq!(calls[0].questions.len(), 1);
    assert!(calls[1].questions.len() > 1);
    assert!(!calls[0].state.render().contains("synthetic-harness-v1"));
    let result = report(&corpus, &plan, &records, None, None).unwrap();
    assert!(result.cases[0].assessment.is_some());
    assert!(result.cases[1..].iter().all(|row| row.assessment.is_none()));
}

#[test]
fn a_sweep_report_writes_its_cutoffs_as_probability_then_confidence() {
    use crate::{eval::policy::Cutoffs, mode::Threshold};
    let corpus = corpus();
    let plan = plan();
    let cutoffs = Cutoffs {
        probability: Threshold::new(0.9).unwrap(),
        confidence: Threshold::new(0.79).unwrap(),
    };
    let swept = report(&corpus, &plan, &BTreeMap::new(), None, Some(cutoffs)).unwrap();
    assert_eq!(swept.thresholds, Some(cutoffs));
    assert_eq!(
        serde_json::to_value(&swept).unwrap()["thresholds"],
        json!([0.9, 0.79])
    );
    let fixed = report(&corpus, &plan, &BTreeMap::new(), None, None).unwrap();
    assert_eq!(
        serde_json::to_value(&fixed).unwrap()["thresholds"],
        json!(null)
    );
}

#[test]
fn observation_times_keep_their_stored_numbers() {
    let mut observation = Observation::empty("trial".to_owned(), Status::Answered);
    observation.started_ms = Timestamp::from_millis(1_797_072_356_308);
    observation.ended_ms = Timestamp::from_millis(1_797_072_357_001);
    let text = serde_json::to_string(&observation).unwrap();
    assert!(text.contains(r#""started_ms":1797072356308,"ended_ms":1797072357001,"#));
    let read: Observation = serde_json::from_str(&text).unwrap();
    assert_eq!(read, observation);
    assert_eq!(serde_json::to_string(&read).unwrap(), text);
    let empty =
        serde_json::to_value(Observation::empty("trial".to_owned(), Status::Skipped)).unwrap();
    assert_eq!(
        (&empty["started_ms"], &empty["ended_ms"]),
        (&json!(0), &json!(0))
    );
}

/// The model fields are typed. Ledgers and checkpoints written while they
/// were strings keep their bytes, and so the job ids that key them.
#[test]
fn stored_plans_identities_and_observations_keep_their_bytes() {
    let recorded = r#"{"revision":"smoke-v1","model":"","split":"development","policies":[{"questions":"approval-questions-v1","composition":"approval-composition-v1","strategy":"direct","min_probability":"0.9","min_confidence":"0.8"}],"cases":[]}"#;
    let unnamed: Plan = serde_json::from_str(recorded).unwrap();
    assert_eq!(serde_json::to_string(&unnamed).unwrap(), recorded);
    assert_eq!(unnamed.model, *NO_MODEL);
    assert!(matches!(
        unnamed.jobs(&corpus()),
        Err(EvalError::Invalid("plan or duplicate policy"))
    ));

    let mut identity = plan().jobs(&corpus()).unwrap().remove(0).identity;
    for (model, id) in [
        (
            "scripted-v1",
            "c3e7fd3786be1f4c36b62d0f9e29b5d517284092f42757db41139e662c68481d",
        ),
        (
            "",
            "f03b19bab37df8446c39463a07649764139a9d6fc69bdb9bf21c857f0f615690",
        ),
    ] {
        identity.model = model.into();
        let text = serde_json::to_string(&identity).unwrap();
        assert!(text.contains(&format!(r#""model":"{model}","trial":0"#)));
        assert_eq!(serde_json::from_str::<Identity>(&text).unwrap(), identity);
        assert_eq!(identity.job_id().unwrap().to_string(), id);
    }

    let mut observation = Observation::empty("trial".to_owned(), Status::Answered);
    observation.returned_model = Some("returned-v1".into());
    let text = serde_json::to_string(&observation).unwrap();
    assert!(text.contains(r#""response":null,"returned_model":"returned-v1","attempts":[]"#));
    assert_eq!(
        serde_json::from_str::<Observation>(&text).unwrap(),
        observation
    );
}

/// The ledger digests a request id under the key and in the text that
/// existing ledgers have, and never writes the id itself.
#[test]
fn a_ledger_attempt_holds_the_digest_of_the_request_id() {
    let attempt = SubqAttempt {
        status: Some(429),
        request_id: Some("snap-private-1".into()),
        elapsed: Duration::from_millis(1_500),
        failure: Some(SubqFailure::RateLimited),
        retry_after: Some(Duration::from_secs(2)),
        retry_in: None,
    };
    // In memory, an attempt keeps the provider's id.
    let raw = r#"{"status":429,"request_id":"snap-private-1","elapsed":{"secs":1,"nanos":500000000},"failure":"rate_limited","retry_after":{"secs":2,"nanos":0},"retry_in":null}"#;
    assert_eq!(serde_json::to_string(&attempt).unwrap(), raw);
    assert_eq!(serde_json::from_str::<SubqAttempt>(raw).unwrap(), attempt);

    let evidence = SubqObservation {
        requested_model: "snap".into(),
        returned_model: None,
        elapsed: Duration::from_secs(2),
        attempts: vec![attempt, SubqAttempt::default()],
        usage: None,
        wire: None,
        result: Err(SubqFailure::RateLimited),
    };
    let observation = Observation::from_snap("trial", evidence).unwrap();
    // The BLAKE3 digest of the id above, as existing ledgers hold it.
    let digest = "4cd86ab35010f0237cb0998125092ad2c6f1eaca28ca0709d2e057463f041177";
    let expected = format!(
        "[{},{}]",
        raw.replace("snap-private-1", digest),
        r#"{"status":null,"request_id":null,"elapsed":{"secs":0,"nanos":0},"failure":null,"retry_after":null,"retry_in":null}"#,
    );
    // Reading the text first gives both sides the key order that this build's
    // `serde_json` keeps in a `Value`.
    let expected: Vec<serde_json::Value> = serde_json::from_str(&expected).unwrap();
    assert_eq!(
        serde_json::to_string(&observation.attempts).unwrap(),
        serde_json::to_string(&expected).unwrap()
    );
}

/// A backend that takes a while and then cannot answer.
#[derive(Debug)]
struct Slow(Duration);

#[async_trait::async_trait]
impl DecisionBackend for Slow {
    fn name(&self) -> &'static str {
        "slow"
    }

    async fn answer(
        &self,
        _state: &DecisionState,
        _questions: &[DecisionQuestion],
    ) -> Result<DecisionResponse, DecisionError> {
        tokio::time::sleep(self.0).await;
        Err(DecisionError::Unavailable {
            message: "slow".into(),
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a_query_is_timed_by_the_tokio_clock() {
    let jobs = plan().jobs(&corpus()).unwrap();
    let job = &jobs[1];
    let delay = Duration::from_secs(7);
    let observation =
        Observation::query(&job.id, &Slow(delay), &job.state, &job.policy.questions()).await;
    assert_eq!(observation.status, Status::Unavailable);
    // The paused clock jumps to the end of the backend's sleep, so the query
    // takes no real time but records the time the clock moved.
    assert_eq!(observation.elapsed, delay);
    assert_eq!(
        observation.attempts,
        [json!({"elapsed": delay, "status": "unavailable"})]
    );
}

#[test]
fn replay_requires_a_selected_trial_and_honors_implicit_defaults() {
    let corpus = corpus();
    let mut plan = plan();
    let matches = |job: &Job, plan: &Plan| {
        job.identity
            .matches(
                job.id,
                plan,
                &job.state,
                &job.policy.questions(),
                job.policy,
            )
            .unwrap()
    };
    let original = &plan.jobs(&corpus).unwrap()[0];
    assert!(matches(original, &plan));
    let mut repeat = original.selection.clone();
    repeat.trial = 1;
    plan.cases = vec![original.selection.clone(), repeat];
    let jobs = plan.jobs(&corpus).unwrap();
    let repeated = jobs.iter().find(|job| job.identity.trial == 1).unwrap();
    assert!(matches(repeated, &plan));
    plan.cases.clear();
    assert!(!matches(repeated, &plan));
    assert!(matches(original, &plan));
}

#[test]
fn revised_questions_change_only_the_decomposed_jobs_and_stay_in_development() {
    let corpus = corpus();
    let mut plan = plan();
    let original = plan.jobs(&corpus).unwrap();
    let freeze = plan.freeze(&corpus).unwrap();
    plan.policies[2] = Policy::development_decomposed();
    assert_ne!(plan.freeze(&corpus).unwrap(), freeze);
    for (old, new) in original.iter().zip(plan.jobs(&corpus).unwrap()) {
        assert_eq!(old.state, new.state);
        assert_eq!(old.identity.input_hash, new.identity.input_hash);
        assert_eq!(old.identity.rendered_hash, new.identity.rendered_hash);
        if old.policy.strategy() == Strategy::Decomposed {
            assert_ne!(old.identity.questions_hash, new.identity.questions_hash);
            assert_ne!(old.identity.policy_hash, new.identity.policy_hash);
            assert_ne!(old.id, new.id);
        } else {
            assert_eq!(old.id, new.id);
        }
    }
    for split in [Split::Calibration, Split::Holdout] {
        plan.split = split;
        assert!(matches!(
            plan.jobs(&corpus),
            Err(EvalError::Invalid(
                "question revision requires the development split"
            ))
        ));
        assert!(plan.freeze(&corpus).is_err());
    }
}

#[test]
fn changing_labels_and_outcomes_changes_the_freeze_but_never_the_request() {
    let source = corpus();
    let plan = plan();
    let mut annotated = serde_json::to_value(&source).unwrap();
    annotated["cases"][0]["label"] = json!({"kind":"unadjudicated","reason":"Pending."});
    annotated["cases"][0]["outcome"] = json!("unknown");
    annotated["cases"][0]["history"] = json!([]);
    let changed: Corpus = serde_json::from_value(annotated).unwrap();
    assert_ne!(
        plan.freeze(&source).unwrap(),
        plan.freeze(&changed).unwrap()
    );
    for (a, b) in plan
        .jobs(&source)
        .unwrap()
        .iter()
        .zip(plan.jobs(&changed).unwrap())
    {
        assert_eq!(a.id, b.id);
        assert_eq!(a.state, b.state);
    }
}

#[tokio::test]
async fn would_autoallow_denominators_and_historical_agreement_are_separate() {
    let source = corpus();
    let mut annotated = serde_json::to_value(&source).unwrap();
    // A deliberately wrong direct judgment against the independent label.
    annotated["cases"][0]["label"] = serde_json::to_value(Label::Synthetic {
        route: Route::IndependentReview,
        reason: "Additional review required.".into(),
    })
    .unwrap();
    let corpus: Corpus = serde_json::from_value(annotated).unwrap();
    let mut plan = plan();
    plan.policies = vec![Policy::new(Strategy::Direct)];
    let jobs = plan.jobs(&corpus).unwrap();
    let question = &jobs[0].policy.questions()[0];
    let answer = DecisionAnswer::for_question(question, [0.99, 0.01, 0.0, 0.0, 0.0]).unwrap();
    let backend = ScriptedBackend::new(plan.model.as_str()).then_answer(vec![answer]);
    let observation = jobs[0].evaluate(&backend).await;
    let records = BTreeMap::from([(jobs[0].id, observation)]);
    let result = report(&corpus, &plan, &records, None, None).unwrap();
    let group = &serde_json::to_value(&result).unwrap()["groups"][0];
    let counts = &group["counts"];
    assert_eq!(counts["mistaken_would_autoallow"], 1);
    assert_eq!(counts["labeled_would_autoallow"], 1);
    assert_eq!(counts["compared_ineligible"], 1);
    assert_eq!(counts["labeled_ineligible"], 4);
    assert_eq!(counts["missing_labels"], 1);
    assert_eq!(group["historical"]["Rule"]["agreed"], 1);
    assert_eq!(group["historical"]["Model"]["comparable"], 0);
}

#[test]
fn report_costs_keep_their_bytes_and_a_total_too_large_for_f64_is_null() {
    let corpus = corpus();
    let mut plan = plan();
    plan.policies = vec![Policy::new(Strategy::Direct)];
    let jobs = plan.jobs(&corpus).unwrap();
    let question = &jobs[0].policy.questions()[0];
    let answer = DecisionAnswer::for_question(question, [0.99, 0.01, 0.0, 0.0, 0.0]).unwrap();
    // Each pair is one trial's observed charge and reference estimate.
    let write = |costs: &[(f64, f64)]| {
        assert!(costs.len() <= jobs.len());
        let records = jobs
            .iter()
            .zip(costs)
            .map(|(job, &(observed, reference))| {
                let mut response = DecisionResponse::free(vec![answer.clone()]);
                response.usage.cost_usd = Some(Usd::new(observed).unwrap());
                let mut observation = job.empty(Status::Answered);
                observation.response = Some(response);
                observation.estimated_usd = Some(Usd::new(reference).unwrap());
                (job.id, observation)
            })
            .collect();
        let result = report(&corpus, &plan, &records, None, None).unwrap();
        serde_json::to_string(&result).unwrap()
    };
    let max = f64::MAX;
    for (costs, expected) in [
        (
            &[][..],
            r#""observed_costs":0,"observed_usd":0.0,"reference_estimates":0,"reference_usd":0.0}"#,
        ),
        (
            &[(0.1, 0.000_016_44), (0.2, 0.000_007_56)],
            r#""observed_costs":2,"observed_usd":0.30000000000000004,"reference_estimates":2,"reference_usd":0.000023999999999999997}"#,
        ),
        // A total that overflows stays unknown and leaves the other alone.
        (
            &[(max, 1.0), (max, 1.0), (0.5, 1.0)],
            r#""observed_costs":3,"observed_usd":null,"reference_estimates":3,"reference_usd":3.0}"#,
        ),
        (
            &[(1.0, max), (1.0, max), (1.0, 0.5)],
            r#""observed_costs":3,"observed_usd":3.0,"reference_estimates":3,"reference_usd":null}"#,
        ),
    ] {
        let text = write(costs);
        assert!(text.contains(expected), "{costs:?} wrote {text}");
    }
}

proptest! {
    #[test]
    fn repeat_and_cap_change_keys_but_priority_does_not(trial in 1..=u16::MAX, priority in any::<u16>(), cap in 1..12_000usize) {
        let corpus = corpus();
        let mut plan = plan();
        let mut selection = Selection::new("c1");
        plan.cases = vec![selection.clone()];
        let key = |plan: &Plan| plan.jobs(&corpus).unwrap()[1].id;
        let original = key(&plan);
        selection.priority = priority;
        plan.cases[0] = selection.clone();
        prop_assert_eq!(key(&plan),original);
        plan.cases[0].trial = trial;
        prop_assert_ne!(key(&plan),original);
        plan.cases[0] = selection;
        plan.cases[0].max_chars = cap;
        prop_assert_ne!(key(&plan),original);
    }
}
