//! Scripted transport retry, provider selection, steering, and replay. Owned by #112.

mod omitted;
mod removed;

use std::sync::Arc;

use futures::{StreamExt, TryStreamExt};
use verona_catalog::model::Catalog;
use verona_config::load::Loader;
use verona_content::item::{Item, Role};
use verona_model::id::Seq;
use verona_model::invocation::DispatchStatus;
use verona_model::refs::Timestamp;
use verona_protocol::command::Control;
use verona_provider::adapter::{
    Capabilities, Credentials, ProviderAdapter, ProviderStream, WireDialect,
};
use verona_provider::error::{ErrorDetail, LowerError};
use verona_provider::event::{Delta, ProviderEvent};
use verona_store::journal::SqliteJournal;
use verona_store::objects::MemoryObjectStore;
use verona_testkit::golden::FIXTURE_EPOCH_MILLIS;
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
use verona_tools::registry::ToolRegistry;
use verona_types::time::{Clock, ManualClock};
use verona_types::{BlockIndex, ModelId};

use super::*;
use crate::controls::read_object;
use crate::diagnostics::tests::{not_retryable, observe_retries};
use crate::r#loop::{LoopConfig, LoopSetup, LoopStop};
use crate::prepare::{FrozenModelConfig, ModelConfig, RequestPreamble};
use crate::roles::{RecordedResolution, RoleProviders};
use crate::session::{Session, SessionEnv};

struct Harness {
    agent: AgentLoop,
    first: Arc<ScriptedProvider>,
    next: Arc<ScriptedProvider>,
}

/// The time a [`harness`] session's clock reads: the testkit fixture epoch,
/// 2026-01-01T00:00:00Z.
fn fixture_now() -> Timestamp {
    Timestamp::from_millis(i64::try_from(FIXTURE_EPOCH_MILLIS).unwrap())
}

/// A harness whose session clock stays at [`fixture_now`], so a provider
/// cooldown lasts however long the test runs. A test that needs the clock to
/// move passes its own to [`harness_with_clock`].
fn harness(first: Vec<Turn>, next: Vec<Turn>) -> Harness {
    harness_with_clock(first, next, Arc::new(ManualClock::new(fixture_now())))
}

fn harness_with_clock(first: Vec<Turn>, next: Vec<Turn>, clock: Arc<dyn Clock>) -> Harness {
    let provider = |name, turns| {
        Arc::new(ScriptedProvider::new(
            Script::new()
                .adapter_info(AdapterInfo::new(name, "test"))
                .turns(turns),
        ))
    };
    let first = provider("adapter-one", first);
    let next = provider("adapter-two", next);
    let mut providers = RoleProviders::new(Catalog::default());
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
    let config = Loader::new()
        .defaults(toml::toml! {
            [roles.main]
            [providers.priority]
            global = ["one", "two"]
            [providers.one.roles.main]
            model = "alpha"
            [providers.two.roles.main]
            model = "beta"
        })
        .load()
        .unwrap();
    let session = Session::create(
        SessionEnv::new(
            Arc::new(SqliteJournal::open_in_memory().unwrap()),
            Arc::new(MemoryObjectStore::new()),
        )
        .with_clock(clock),
    )
    .unwrap();
    let mut agent = AgentLoop::start_with_providers(
        session,
        LoopSetup {
            adapter: Arc::<ScriptedProvider>::clone(&first),
            credentials: Credentials::None,
            tools: Arc::new(ToolRegistry::new()),
            preamble: RequestPreamble::default(),
            environment: None,
            config: LoopConfig::new(ModelConfig::new("legacy")),
        },
        Some(&config),
        providers,
    )
    .unwrap();
    agent.submit(&Item::text(Role::User, "go")).unwrap();
    Harness { agent, first, next }
}

fn overload(delay: Duration) -> ProviderError {
    ProviderError::Overloaded {
        detail: ErrorDetail::new("busy"),
        retry_after: Some(delay),
        should_retry: None,
    }
}

fn attempts(session: &Session, invocation: InvocationId) -> Vec<TransportAttempt> {
    session
        .state()
        .invocations
        .get(invocation)
        .unwrap()
        .transport_attempts
        .iter()
        .map(|r| read_object(session, *r).unwrap())
        .collect()
}

// Written by the pre-#1003 serializer, including the flattened prediction.
const ORDINARY: &[u8] = br#"{"number":1,"max_attempts":2,"elapsed":{"secs":0,"nanos":13000000},"input_reconciliation":{"provider":"one","model":"alpha","family":"heuristic","baseline":16,"estimated":16,"reported":100,"absolute_error":84,"margin":16,"outside_margin":true},"outcome":{"type":"succeeded","output_ref":"blake3:211ae55feb69ca7643337c821df25bce92b52d32d59c1dceadbfbe484b957ecb"}}"#;
const AUXILIARY: &[u8] = br#"{"number":1,"max_attempts":2,"elapsed":{"secs":0,"nanos":13000000},"input_reconciliation":{"provider":"one","model":"alpha","family":"heuristic","preamble_override":"blake3:b4cd7db558b3aa614548482baad94fe6db833d355d706550cf2e2829736ae0fb","baseline":16,"estimated":16,"reported":100,"absolute_error":84,"margin":16,"outside_margin":true},"outcome":{"type":"succeeded","output_ref":"blake3:211ae55feb69ca7643337c821df25bce92b52d32d59c1dceadbfbe484b957ecb"}}"#;

#[test]
fn attempts_keep_their_omitted_and_prefixed_preamble_digests() {
    let h = harness(vec![], vec![]);
    let mut request = CanonicalRequest::new("alpha");
    request
        .preamble
        .system
        .push(verona_provider::request::SystemBlock::new(
            "summary",
            "Summarize the session.",
        ));
    for (auxiliary, original) in [(false, ORDINARY), (true, AUXILIARY)] {
        let prediction = h
            .agent
            .input_estimate(
                &request,
                &OmittedBlocks::default(),
                &"one".into(),
                &AdapterInfo::new("adapter-one", "test"),
                h.agent.session().epoch().unwrap().preamble_ref,
                auxiliary,
            )
            .unwrap();
        let attempt = TransportAttempt {
            number: 1,
            max_attempts: 2,
            elapsed: Duration::from_millis(13),
            input_reconciliation: Some(
                prediction.reconcile(BilledTokens::new(100), BilledTokens::new(16)),
            ),
            provider_health: None,
            outcome: TransportOutcome::Succeeded {
                output_ref: ObjectRef::of(b"done"),
            },
        };
        assert_eq!(serde_json::to_vec(&attempt).unwrap(), original);
        assert_eq!(
            serde_json::from_slice::<TransportAttempt>(original).unwrap(),
            attempt
        );
        assert_eq!(
            TransportAttempt::reconciliation_from(original),
            attempt.input_reconciliation
        );
    }
}

#[test]
fn malformed_preamble_evidence_is_ineligible_for_calibration() {
    use serde_json::{Value, json};
    let mut attempt: Value = serde_json::from_slice(AUXILIARY).unwrap();
    let prefixed = attempt["input_reconciliation"]["preamble_override"]
        .as_str()
        .unwrap()
        .to_owned();
    for bad in [
        json!(prefixed.strip_prefix("blake3:").unwrap()),
        json!(prefixed.to_uppercase()),
        json!("blake3:short"),
        json!("alternate-system-and-tools"),
        Value::Null,
        json!(42),
    ] {
        attempt["input_reconciliation"]["preamble_override"] = bad;
        let bytes = serde_json::to_vec(&attempt).unwrap();
        assert_eq!(TransportAttempt::reconciliation_from(&bytes), None);
    }
}

#[test]
fn an_invalid_override_cannot_train_the_main_request_after_reopen() {
    use verona_provider::event::Usage;

    let mut h = harness(vec![], vec![]);
    let agent = &mut h.agent;
    let settings = agent.session().settings().unwrap();
    let choice = agent
        .providers
        .candidates_at(&settings, &settings.role, agent.session().env().clock.now())
        .unwrap()
        .primary;
    let turn = agent.prepare(&choice, &settings, None).unwrap();
    let dispatch = agent
        .record_prepared(&turn.prepared, &choice, None, None, false)
        .unwrap();

    // Only omission means the epoch's preamble. A malformed field must
    // never turn an auxiliary observation into a main-request sample.
    let mut attempt: serde_json::Value = serde_json::from_slice(AUXILIARY).unwrap();
    attempt["input_reconciliation"]["preamble_override"] = serde_json::Value::Null;
    let response = DecodedResponse {
        usage: Usage {
            input_tokens: Some(BilledTokens::new(100)),
            output_tokens: Some(BilledTokens::new(3)),
            ..Usage::default()
        },
        ..DecodedResponse::default()
    };
    attempt["outcome"]["output_ref"] =
        serde_json::json!(agent.session().put_json(&response).unwrap());
    let reference = agent.session().put_json(&attempt).unwrap();
    agent
        .progress(
            dispatch,
            dispatch.intent,
            InvocationProgress::DispatchAttempted {
                attempt_ref: Some(reference),
            },
        )
        .unwrap();

    let session = agent.session();
    let mut reopened = Session::open(session.env().clone(), session.id()).unwrap();
    // The dispatch was observed before the terminal fact could be recorded.
    let reader = reopened.reader();
    let usage = reader.usage().unwrap();
    assert_eq!(
        usage.invocations[&dispatch.invocation].usage,
        response.usage
    );
    crate::recovery::reconcile(&mut reopened).unwrap();
    assert_eq!(reader.usage().unwrap(), usage);
    let resumed = AgentLoop::start_with_providers(
        reopened,
        agent.setup.clone(),
        None,
        agent.providers.clone(),
    )
    .unwrap();
    let estimate = resumed
        .input_estimate(
            &turn.prepared.request,
            &turn.prepared.lowered.omitted_blocks(),
            &choice.provider,
            &turn.provider.adapter.info(),
            turn.prepared.input.preamble_ref,
            false,
        )
        .unwrap();
    assert_eq!(estimate, turn.estimate);
}

#[tokio::test]
async fn overload_then_success_reuses_exact_bytes_and_journals_the_server_delay() {
    let delay = Duration::from_millis(12);
    let mut h = harness(
        vec![Turn::error(overload(delay)), Turn::new().text("done")],
        vec![],
    );
    let start = Instant::now();
    let outcome = h.agent.run().await.unwrap();
    assert!(start.elapsed() >= delay);
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let [id] = outcome.invocations[..] else {
        panic!("expected one invocation")
    };
    assert_eq!(outcome.operations, []);
    let requests = h.first.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    assert_eq!(h.next.requests(), []);

    let live = h.agent.session();
    let replay = Session::open(live.env().clone(), live.id()).unwrap();
    assert_eq!(live.state(), replay.state());
    let record = replay.state().invocations.get(id).unwrap();
    let history = attempts(&replay, id);
    assert_eq!(history.len(), 2);
    assert_eq!(
        (
            history[0].number,
            history[1].number,
            history[0].max_attempts
        ),
        (1, 2, 3)
    );
    let TransportOutcome::RetryScheduled {
        error_ref,
        delay: actual,
        source: DelaySource::RetryAfter,
    } = history[0].outcome
    else {
        panic!("expected retry-after")
    };
    let failure: FailureRecord = read_object(&replay, error_ref).unwrap();
    assert!(failure.message.contains("busy"));
    assert_eq!(actual, delay);
    assert_eq!(
        history[1].outcome,
        TransportOutcome::Succeeded {
            output_ref: record.output_ref.unwrap()
        }
    );
    let rows = live
        .env()
        .journal
        .read_events(&live.id(), Seq::ZERO)
        .unwrap();
    let invocation: Vec<_> = rows
        .iter()
        .filter(|row| row.kind.as_str().starts_with("invocation."))
        .collect();
    assert_eq!(invocation.len(), 6); // prepared, intent, observed, intent, observed, output
    for pair in invocation.windows(2) {
        assert!(pair[1].caused_by.contains(&live.event_ref(pair[0].id)));
    }
}

#[tokio::test(start_paused = true)]
async fn a_transport_attempt_is_timed_by_the_tokio_clock() {
    let delay = Duration::from_secs(5);
    let mut h = harness(vec![Turn::new().delay(delay).text("done")], vec![]);
    let outcome = h.agent.run().await.unwrap();
    let [id] = outcome.invocations[..] else {
        panic!("expected one invocation")
    };
    // The paused clock jumps to the end of the provider's delay, so the
    // attempt takes no real time but records the time the clock moved.
    let elapsed: Vec<_> = attempts(h.agent.session(), id)
        .iter()
        .map(|attempt| attempt.elapsed)
        .collect();
    assert_eq!(elapsed, [delay]);
}

#[tokio::test]
async fn persistent_overload_changes_provider_and_records_two_linked_frozen_inputs() {
    let mut h = harness(
        (0..3)
            .map(|_| Turn::error(overload(Duration::ZERO)))
            .collect(),
        vec![Turn::new().text("fallback")],
    );
    let outcome = h.agent.run().await.unwrap();
    let [primary, fallback] = outcome.invocations[..] else {
        panic!("two providers")
    };
    assert_eq!(h.first.requests().len(), 3);
    assert_eq!(h.next.requests().len(), 1);
    assert_eq!(h.next.requests()[0].model.as_str(), "beta");
    let session = h.agent.session();
    let first = session.state().invocations.get(primary).unwrap();
    let second = session.state().invocations.get(fallback).unwrap();
    assert_eq!(first.status, DispatchStatus::Failed);
    assert_eq!(second.status, DispatchStatus::Responded);
    assert_eq!(
        first.input.context_revision_id,
        second.input.context_revision_id
    );
    assert_ne!(first.input.request_ref, second.input.request_ref);
    let cfg: FrozenModelConfig = read_object(session, second.input.model_config_ref).unwrap();
    let choice: RecordedResolution =
        read_object(session, cfg.role_resolution_ref.unwrap()).unwrap();
    assert_eq!(choice.provider.as_str(), "two");
    assert_eq!(
        attempts(session, primary)[2].outcome,
        TransportOutcome::GaveUp {
            reason: GiveUpReason::AttemptsExhausted,
            error_ref: first.error_ref.unwrap()
        }
    );
    assert_eq!(attempts(session, fallback)[0].number, 1);
    let rows = session
        .env()
        .journal
        .read_events(&session.id(), Seq::ZERO)
        .unwrap();
    let failed = rows
        .iter()
        .find(|r| r.kind.as_str() == "invocation.failed")
        .unwrap();
    let second = rows
        .iter()
        .rfind(|r| r.kind.as_str() == "invocation.prepared")
        .unwrap();
    assert_eq!(second.caused_by, [session.event_ref(failed.id)]);
    assert!(rows.iter().all(|r| !r.kind.as_str().starts_with("scope.")));
}

#[tokio::test]
async fn a_hard_pin_does_not_fall_back_and_partial_output_is_never_replayed() {
    let mut pinned = harness(vec![Turn::error(overload(Duration::from_secs(61)))], vec![]);
    pinned
        .agent
        .session_mut()
        .set_control(Control::ModelOverride {
            role: "main".into(),
            provider: "one".into(),
            model: "pinned".into(),
            effort: None,
        })
        .unwrap();
    let err = pinned.agent.run().await.unwrap_err();
    let LoopError::Invocation { invocation, .. } = err else {
        panic!("pinned request failed")
    };
    let history = attempts(pinned.agent.session(), invocation);
    assert!(matches!(
        history[0].outcome,
        TransportOutcome::GaveUp {
            reason: GiveUpReason::RetryAfterTooLong { .. },
            ..
        }
    ));
    // The cooldown runs from the harness's fixed time, not the wall clock.
    let health = history[0].provider_health.as_ref().unwrap();
    assert_eq!(
        health.evidence().retry_at,
        fixture_now().saturating_add(Duration::from_secs(61))
    );
    assert_eq!(pinned.next.requests(), []);

    let mut h = harness(
        vec![
            Turn::new()
                .text("already shown")
                .fail(overload(Duration::ZERO)),
        ],
        vec![],
    );
    let err = h.agent.run().await.unwrap_err();
    let LoopError::Invocation { invocation, .. } = err else {
        panic!("interrupted stream")
    };
    let history = attempts(h.agent.session(), invocation);
    assert_eq!(history.len(), 1);
    assert!(matches!(
        history[0].outcome,
        TransportOutcome::GaveUp {
            reason: GiveUpReason::OutputDelivered,
            ..
        }
    ));
    assert_eq!(h.next.requests(), []);
}

#[tokio::test]
async fn user_interrupt_during_retry_after_leaves_one_observed_send() {
    let mut h = harness(vec![Turn::error(overload(Duration::from_secs(25)))], vec![]);
    let steering = h.agent.steering();
    let reader = h.agent.session().reader();
    let (run, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(h.agent.run(), async {
            while !reader
                .offload(crate::api::SessionReader::state)
                .await
                .unwrap()
                .invocations
                .records()
                .any(|r| !r.transport_attempts.is_empty())
            {
                tokio::task::yield_now().await;
            }
            steering.interrupt(None).await.unwrap();
        })
    })
    .await
    .unwrap();
    let outcome = run.unwrap();
    assert_eq!(outcome.stop, LoopStop::Interrupted);
    let session = h.agent.session();
    let record = session
        .state()
        .invocations
        .get(outcome.invocations[0])
        .unwrap();
    assert_eq!(record.transport_attempts.len(), 1);
    let failure: FailureRecord = read_object(session, record.error_ref.unwrap()).unwrap();
    assert!(failure.interrupted);
    assert_eq!(h.first.requests().len(), 1);
    assert_eq!(h.next.requests(), []);
}

#[tokio::test]
async fn reports_input_error_once_and_uses_previous_overhead_on_resume() {
    use verona_provider::event::Usage;
    let mut h = harness(
        vec![
            Turn::error(overload(Duration::ZERO)),
            Turn::new().text("first").usage(Usage {
                input_tokens: Some(BilledTokens::new(150)),
                cache_read_tokens: Some(BilledTokens::new(40)),
                cache_write_tokens: Some(BilledTokens::new(10)),
                cache_write_default_ttl_tokens: Some(BilledTokens::new(10)),
                ..Usage::default()
            }),
            Turn::new().text("second").tokens(260, 5),
        ],
        vec![],
    );
    let first_id = h.agent.run().await.unwrap().invocations[0];
    let setup = h.agent.setup.clone();
    let providers = h.agent.providers.clone();
    let session = h.agent.into_session();
    let reopened = Session::open(session.env().clone(), session.id()).unwrap();
    let first = attempts(&reopened, first_id);
    assert!(first[0].input_reconciliation.is_none());
    let sample = first[1].input_reconciliation.as_ref().unwrap();
    assert_eq!(sample.reported.get(), 200);
    assert_eq!(sample.margin.get(), 16);
    assert!(sample.outside_margin);
    assert_eq!(
        sample.prediction.baseline.as_uncalibrated_billed(),
        sample.prediction.estimated,
        "nothing calibrates the first request"
    );
    let mut agent = AgentLoop::start_with_providers(reopened, setup, None, providers).unwrap();
    agent.submit(&Item::text(Role::User, "continue")).unwrap();
    let id = agent.run().await.unwrap().invocations[0];
    let next = attempts(agent.session(), id)[0]
        .input_reconciliation
        .clone()
        .unwrap();
    assert_eq!(next.prediction.provider.as_str(), "one");
    assert_eq!(next.prediction.model.as_str(), "alpha");
    assert_eq!(next.reported.get(), 260);
    assert_eq!(
        next.prediction.estimated.get(),
        next.prediction.baseline.get() + 200 - sample.prediction.baseline.get()
    );
}

#[tokio::test]
async fn returning_to_a_model_uses_its_latest_known_observation() {
    let mut h = harness(
        vec![
            Turn::new().text("a1").tokens(210, 2),
            Turn::new().text("a2").tokens(310, 2),
            Turn::new().text("b").tokens(2000, 2),
            Turn::new().text("a without counters"),
            Turn::new().text("a again").tokens(410, 2),
        ],
        vec![],
    );
    h.agent.run().await.unwrap();
    let mut samples = Vec::new();
    for change in [
        None,
        Some(Control::ModelOverride {
            role: "main".into(),
            provider: "one".into(),
            model: "other".into(),
            effort: None,
        }),
        Some(Control::ClearModelOverride {
            role: "main".into(),
        }),
        None,
    ] {
        if let Some(control) = change {
            h.agent.session_mut().set_control(control).unwrap();
        }
        h.agent.submit(&Item::text(Role::User, "continue")).unwrap();
        let id = h.agent.run().await.unwrap().invocations[0];
        samples.push(
            attempts(h.agent.session(), id)[0]
                .input_reconciliation
                .clone(),
        );
    }
    let previous = samples[0].as_ref().unwrap();
    assert_eq!(previous.reported.get(), 310);
    assert_eq!(
        samples[1].as_ref().unwrap().prediction.model.as_str(),
        "other"
    );
    assert!(samples[2].is_none());
    let actual = &samples[3].as_ref().unwrap().prediction;
    assert_eq!(actual.model.as_str(), "alpha");
    assert_eq!(
        actual.estimated.get(),
        actual.baseline.get() + previous.reported.get() - previous.prediction.baseline.get()
    );
}

#[tokio::test]
async fn partial_responses_record_known_input_and_preserve_missing_counts() {
    for input in [None, Some(0), Some(70)] {
        let turn = Turn::new()
            .usage(verona_provider::event::Usage {
                input_tokens: input.map(BilledTokens::new),
                output_tokens: Some(BilledTokens::new(8)),
                ..Default::default()
            })
            .fail(ProviderError::Network {
                detail: ErrorDetail::new("closed"),
                should_retry: None,
            });
        let mut h = harness(vec![turn], vec![]);
        h.agent.run().await.unwrap_err();
        let record = h
            .agent
            .session()
            .state()
            .invocations
            .records()
            .next()
            .unwrap();
        let history = attempts(h.agent.session(), record.invocation_id());
        assert_eq!(
            history[0]
                .input_reconciliation
                .as_ref()
                .map(|r| r.reported.get()),
            input
        );
    }
}

#[tokio::test]
async fn outage_skips_unhealthy_preference_across_resume_and_returns_at_deadline() {
    use verona_roles::resolve::Trace;
    let clock = Arc::new(ManualClock::default());
    clock.set(Timestamp::from_millis(1000));
    let mut h = harness_with_clock(
        vec![
            Turn::error(overload(Duration::from_secs(95))),
            Turn::new().text("preferred again"),
            Turn::new().text("ordinary"),
        ],
        vec![
            Turn::new().text("first fallback"),
            Turn::new().text("still cooling down"),
        ],
        Arc::<ManualClock>::clone(&clock),
    );
    let outcome = h.agent.run().await.unwrap();
    let [failed, fallback] = outcome.invocations[..] else {
        panic!("failed primary, then fallback")
    };
    let observed = attempts(h.agent.session(), failed)
        .pop()
        .unwrap()
        .provider_health
        .unwrap();
    let HealthChange::CoolingDown(outage) = observed else {
        panic!("cooldown expected")
    };
    assert_eq!(outage.retry_at.as_millis(), 96000);
    assert_eq!(outage.invocation, failed);
    let config: FrozenModelConfig = read_object(
        h.agent.session(),
        h.agent
            .session()
            .state()
            .invocations
            .get(fallback)
            .unwrap()
            .input
            .model_config_ref,
    )
    .unwrap();
    let resolution: RecordedResolution =
        read_object(h.agent.session(), config.role_resolution_ref.unwrap()).unwrap();
    let trace: Trace = read_object(h.agent.session(), resolution.trace_ref).unwrap();
    assert_eq!(resolution.provider.as_str(), "two");
    let reason = trace
        .skipped()
        .find(|(_, provider, _)| provider.as_str() == "one")
        .unwrap()
        .2
        .to_string();
    assert!(
        reason.contains("overloaded")
            && reason.contains(&failed.to_string())
            && reason.contains("until 1970-01-01T00:01:36Z"),
        "{reason}"
    );

    // Start with fresh registrations, as a new CLI process would.
    let setup = h.agent.setup.clone();
    let old = h.agent.into_session();
    let session = Session::open(old.env().clone(), old.id()).unwrap();
    let mut providers = RoleProviders::new(Catalog::default());
    providers.register(
        "one",
        Arc::<ScriptedProvider>::clone(&h.first),
        Credentials::None,
    );
    providers.register(
        "two",
        Arc::<ScriptedProvider>::clone(&h.next),
        Credentials::None,
    );
    let mut agent = AgentLoop::start_with_providers(session, setup, None, providers).unwrap();
    clock.set(Timestamp::from_millis(95999));
    agent.submit(&Item::text(Role::User, "during")).unwrap();
    assert_eq!(agent.run().await.unwrap().invocations.len(), 1);
    assert_eq!(h.first.requests().len(), 1);
    assert_eq!(h.next.requests().len(), 2);

    clock.set(Timestamp::from_millis(96000));
    agent
        .submit(&Item::text(Role::User, "at deadline"))
        .unwrap();
    let recovered = agent.run().await.unwrap().invocations[0];
    let replay = Session::open(agent.session().env().clone(), agent.session().id()).unwrap();
    assert_eq!(
        attempts(&replay, recovered)[0].provider_health,
        Some(HealthChange::Recovered(outage))
    );
    assert_eq!(h.first.requests().len(), 2);
    agent
        .submit(&Item::text(Role::User, "after successful probe"))
        .unwrap();
    let ordinary = agent.run().await.unwrap().invocations[0];
    assert!(
        attempts(agent.session(), ordinary)[0]
            .provider_health
            .is_none()
    );
    assert_eq!(h.first.requests().len(), 3);
}

#[tokio::test]
async fn exhausted_quota_falls_back_but_an_oversized_local_request_does_not_disable_the_provider() {
    use verona_provider::ratelimit::RateLimitError;
    let mut limited = harness(
        vec![Turn::error(
            RateLimitError::WaitExpired(Duration::from_secs(30)).into(),
        )],
        vec![Turn::new().text("backup")],
    );
    let outcome = limited.agent.run().await.unwrap();
    assert_eq!(outcome.invocations.len(), 2);
    let change = attempts(limited.agent.session(), outcome.invocations[0])[0]
        .provider_health
        .clone()
        .unwrap();
    assert_eq!(
        change.evidence().cause,
        crate::roles::HealthFailure::RateLimited
    );

    let specific = RateLimitError::ExceedsCapacity {
        dimension: "tokens",
        capacity: 2,
        requested: 10,
    };
    let mut h = harness(
        vec![Turn::error(specific.into()), Turn::new().text("smaller")],
        vec![],
    );
    h.agent.run().await.unwrap_err();
    let id = h
        .agent
        .session()
        .state()
        .invocations
        .records()
        .next()
        .unwrap()
        .invocation_id();
    assert!(attempts(h.agent.session(), id)[0].provider_health.is_none());
    h.agent.submit(&Item::text(Role::User, "again")).unwrap();
    h.agent.run().await.unwrap();
    assert_eq!(h.first.requests().len(), 2);
    assert_eq!(h.next.requests(), []);
}

#[tokio::test]
async fn a_user_pin_to_a_cooling_provider_is_explained_without_a_fallback_dispatch() {
    let mut h = harness(
        vec![Turn::error(overload(Duration::from_secs(85)))],
        vec![Turn::new().text("backup")],
    );
    let initial = h.agent.run().await.unwrap().invocations;
    h.agent
        .session_mut()
        .set_control(Control::ModelOverride {
            role: "main".into(),
            provider: "one".into(),
            model: "pinned".into(),
            effort: None,
        })
        .unwrap();
    h.agent
        .submit(&Item::text(Role::User, "use my pin"))
        .unwrap();
    let error = h.agent.run().await.unwrap_err();
    assert!(
        matches!(
            error,
            LoopError::Role(RoleError::Resolve(ResolveError::OverrideRejected { .. }))
        ),
        "{error}"
    );
    assert!(error.to_string().contains(&initial[0].to_string()));
    assert_eq!(h.first.requests().len(), 1);
    assert_eq!(h.next.requests().len(), 1);
}

#[tokio::test]
async fn concurrent_sessions_share_health_only_for_the_same_transport_registration() {
    let clock = Arc::new(ManualClock::default());
    let mut h = harness_with_clock(
        vec![Turn::error(overload(Duration::from_secs(80)))],
        vec![Turn::new().text("backup")],
        clock,
    );
    let shared = h.agent.providers.clone();
    let mut replacement = shared.clone();
    replacement.register(
        "one",
        Arc::<ScriptedProvider>::clone(&h.first),
        Credentials::None,
    );
    h.agent.run().await.unwrap();
    let settings = h.agent.session().settings().unwrap();
    let now = h.agent.session().env().clock.now();
    assert_eq!(
        shared
            .candidates_at(&settings, &"main".into(), now)
            .unwrap()
            .primary
            .provider
            .as_str(),
        "two"
    );
    assert_eq!(
        replacement
            .candidates_at(&settings, &"main".into(), now)
            .unwrap()
            .primary
            .provider
            .as_str(),
        "one"
    );
}

#[tokio::test]
async fn an_answer_that_breaks_off_or_breaks_the_contract_logs_why_the_engine_gives_up() {
    let unknown = ProviderEvent::BlockDelta {
        index: BlockIndex::new(7),
        delta: Delta::Text {
            text: "synthetic-private".into(),
        },
    };
    for (turn, shown) in [
        (
            Turn::new().text("synthetic-private").without_stop(),
            "the response ended before it was complete",
        ),
        (
            Turn::new().event(unknown),
            "the response stream broke its contract",
        ),
    ] {
        let mut h = harness(vec![turn], vec![]);
        let check = observe_retries();
        let error = h.agent.run().await.unwrap_err();
        check(&[not_retryable(1)], &["synthetic-private"]);
        let LoopError::Invocation { reason, .. } = &error else {
            panic!("{error:?}")
        };
        assert_eq!(reason.to_string(), shown);
        assert_eq!(h.first.requests().len(), 1);
    }
}

#[tokio::test]
async fn explicit_account_quota_failures_switch_provider_without_retrying_the_same_account() {
    let detail = |status, code: &str| ErrorDetail {
        status: Some(status),
        code: Some(code.into()),
        ..ErrorDetail::new("limit reached")
    };
    for error in [
        ProviderError::InvalidRequest(detail(429, "insufficient_quota")),
        ProviderError::Auth(detail(402, "enforced_spend_limit_reached")),
        ProviderError::RateLimited {
            detail: detail(429, "credit_balance_exhausted"),
            retry_after: None,
            should_retry: None,
        },
    ] {
        let code = error.detail().unwrap().code.clone().unwrap();
        let mut h = harness(vec![Turn::error(error)], vec![Turn::new().text("backup")]);
        let check = observe_retries();
        let outcome = h.agent.run().await.unwrap();
        check(&[not_retryable(1)], &["limit reached", &code]);
        assert_eq!(outcome.invocations.len(), 2);
        assert_eq!(h.first.requests().len(), 1);
        let attempts = attempts(h.agent.session(), outcome.invocations[0]);
        assert_eq!(attempts.len(), 1);
        assert_eq!(
            attempts[0]
                .provider_health
                .as_ref()
                .unwrap()
                .evidence()
                .cause,
            crate::roles::HealthFailure::AccountQuota
        );
    }
}

/// Runs a turn whose first provider refuses the request for good, and checks
/// that the second one answers after that one send. Returns the refused
/// attempt and its failure.
async fn moves_after_one_send(h: &mut Harness) -> (TransportAttempt, FailureRecord) {
    let outcome = h.agent.run().await.unwrap();
    let [failed, fallback] = outcome.invocations[..] else {
        panic!("the refused invocation, then the fallback")
    };
    assert_eq!(h.first.requests().len(), 1);
    assert_eq!(h.next.requests().len(), 1);

    let session = h.agent.session();
    assert_eq!(attempts(session, fallback).len(), 1);
    let mut sends = attempts(session, failed);
    assert_eq!(sends.len(), 1);
    let attempt = sends.remove(0);
    let TransportOutcome::GaveUp { error_ref, reason } = attempt.outcome else {
        panic!("no retry")
    };
    assert_eq!(serde_json::to_value(reason).unwrap(), "not_retryable");
    let record = read_object(session, error_ref).unwrap();
    (attempt, record)
}

/// A host's adapter that breaks the stream contract: a failure after output
/// arrives as it is, not as [`ProviderError::StreamInterrupted`].
#[derive(Debug)]
struct BareErrors(Arc<ScriptedProvider>);

impl ProviderAdapter for BareErrors {
    fn info(&self) -> AdapterInfo {
        self.0.info()
    }

    fn capabilities(&self, model: &ModelId) -> Capabilities {
        self.0.capabilities(model)
    }

    fn dialect(&self, model: &ModelId) -> WireDialect {
        self.0.dialect(model)
    }

    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        self.0.lower(request)
    }

    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancellationToken,
    ) -> ProviderStream {
        let events = self.0.stream(request, credentials, cancel);
        events
            .map_err(|error| match error {
                ProviderError::StreamInterrupted { cause, .. } => *cause,
                error => error,
            })
            .boxed()
    }
}

/// The detail of a response with `status` and no known error code.
fn status_detail(status: u16) -> ErrorDetail {
    ErrorDetail {
        status: Some(status),
        ..ErrorDetail::new("it failed")
    }
}

#[tokio::test]
async fn a_provider_failure_that_the_server_will_not_retry_starts_a_cooldown_after_one_send() {
    use crate::roles::HealthFailure;
    use verona_protocol::event::ErrorKind;

    let should_retry = Some(false);
    let limited = |retry_after| ProviderError::RateLimited {
        detail: status_detail(429),
        retry_after,
        should_retry,
    };
    let overloaded = |retry_after| ProviderError::Overloaded {
        detail: status_detail(529),
        retry_after,
        should_retry,
    };
    let server = |status| ProviderError::Server {
        detail: status_detail(status),
        should_retry,
    };
    // Gemini's `DEADLINE_EXCEEDED`.
    let deadline = ProviderError::Network {
        detail: status_detail(504),
        should_retry,
    };
    let secs = Duration::from_secs;
    for (error, cause, kind, cooldown) in [
        (
            limited(None),
            HealthFailure::RateLimited,
            ErrorKind::RateLimited,
            secs(30),
        ),
        (
            overloaded(Some(secs(45))),
            HealthFailure::Overloaded,
            ErrorKind::Overloaded,
            secs(45),
        ),
        (
            server(500),
            HealthFailure::Server,
            ErrorKind::Provider,
            secs(30),
        ),
        (
            server(504),
            HealthFailure::Server,
            ErrorKind::Provider,
            secs(30),
        ),
        (
            deadline,
            HealthFailure::Network,
            ErrorKind::Network,
            secs(30),
        ),
    ] {
        let mut h = harness(
            vec![Turn::error(error)],
            vec![Turn::new().text("backup"), Turn::new().text("again")],
        );
        let (attempt, record) = moves_after_one_send(&mut h).await;
        assert_eq!(record.kind, kind);
        let Some(HealthChange::CoolingDown(outage)) = &attempt.provider_health else {
            panic!("a cooldown")
        };
        assert_eq!(outage.cause, cause);
        assert_eq!(outage.retry_at, fixture_now().saturating_add(cooldown));

        // The next turn skips the provider that is cooling down.
        h.agent.submit(&Item::text(Role::User, "more")).unwrap();
        h.agent.run().await.unwrap();
        assert_eq!(h.first.requests().len(), 1);
        assert_eq!(h.next.requests().len(), 2);
    }

    // Output that already arrived is never replayed on another provider.
    for error in [overloaded(None), server(500), server(409)] {
        for bare in [false, true] {
            let shown = Turn::new().text("already shown").fail(error.clone());
            let mut h = harness(vec![shown], vec![]);
            if bare {
                let adapter = Arc::new(BareErrors(Arc::clone(&h.first)));
                h.agent
                    .providers
                    .register("one", adapter, Credentials::None);
            }
            h.agent.run().await.unwrap_err();
            assert_eq!(h.first.requests().len(), 1);
            assert_eq!(h.next.requests(), [], "{error} {bare}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_that_the_server_will_not_retry_changes_provider_without_a_cooldown() {
    use verona_protocol::event::ErrorKind;

    let conflict = ProviderError::Server {
        detail: status_detail(409),
        should_retry: Some(false),
    };
    let late = ProviderError::Network {
        detail: status_detail(408),
        should_retry: Some(false),
    };
    for (error, kind) in [
        (conflict.clone(), ErrorKind::Provider),
        (late, ErrorKind::Network),
    ] {
        let mut h = harness(
            vec![Turn::error(error), Turn::new().text("preferred again")],
            vec![Turn::new().text("backup")],
        );
        let (attempt, record) = moves_after_one_send(&mut h).await;
        assert_eq!(record.kind, kind);
        assert_eq!(attempt.provider_health, None);

        // The next turn goes back to the preferred provider.
        h.agent.submit(&Item::text(Role::User, "more")).unwrap();
        h.agent.run().await.unwrap();
        assert_eq!(h.first.requests().len(), 2);
        assert_eq!(h.next.requests().len(), 1);
    }

    // Each provider gets the request once, and then the turn fails.
    let mut h = harness(
        vec![Turn::error(conflict.clone())],
        vec![Turn::error(conflict)],
    );
    h.agent.run().await.unwrap_err();
    assert_eq!(h.first.requests().len(), 1);
    assert_eq!(h.next.requests().len(), 1);

    // Without the header, the same status that outlasts the retries is taken
    // as the provider's trouble.
    let again = || {
        Turn::error(ProviderError::Server {
            detail: status_detail(409),
            should_retry: None,
        })
    };
    let mut h = harness(
        vec![again(), again(), again()],
        vec![Turn::new().text("backup")],
    );
    let failed = h.agent.run().await.unwrap().invocations[0];
    let history = attempts(h.agent.session(), failed);
    assert_eq!(history.len(), 3);
    assert!(history[2].provider_health.is_some());
}

#[tokio::test]
async fn a_redirect_ends_the_turn_after_one_send() {
    // The header asks for a retry, which a redirect must not get.
    let status = 307_u16.try_into().unwrap();
    let error =
        ProviderError::from_status(status, ErrorDetail::new("redirected"), None, Some(true));
    let mut h = harness(vec![Turn::error(error)], vec![Turn::new().text("backup")]);
    let error = h.agent.run().await.unwrap_err();
    let shown = verona_types::error::ErrorChain::new(&error).to_string();
    assert!(shown.contains("HTTP 307"), "{shown}");
    assert_eq!(h.first.requests().len(), 1);
    assert_eq!(h.next.requests(), []);
}

#[tokio::test]
async fn resuming_checks_both_the_account_and_deployment_before_restoring_an_outage() {
    use verona_types::secret::Secret;
    let clock = Arc::new(ManualClock::default());
    let mut h = harness_with_clock(
        vec![Turn::error(overload(Duration::from_secs(90)))],
        vec![Turn::new().text("backup")],
        clock,
    );
    let key = |value| Credentials::ApiKey(Secret::new(value));
    h.agent.providers.register(
        "one",
        Arc::<ScriptedProvider>::clone(&h.first),
        key("old-fixture-only"),
    );
    let first = h.agent.run().await.unwrap().invocations[0];
    let recorded = attempts(h.agent.session(), first).pop().unwrap();
    let serialized = serde_json::to_string(&recorded).unwrap();
    assert!(!serialized.contains("old-fixture-only"));
    let setup = h.agent.setup.clone();
    let old = h.agent.into_session();
    let replacement = Arc::new(ScriptedProvider::new(
        Script::new().adapter_info(h.first.info()),
    ));
    for (provider, credentials, expected) in [
        (Arc::clone(&h.first), key("old-fixture-only"), "two"),
        (Arc::clone(&h.first), key("replacement-fixture-only"), "one"),
        (replacement, key("old-fixture-only"), "one"),
    ] {
        let mut registry = RoleProviders::new(Catalog::default());
        registry.register("one", provider, credentials);
        registry.register(
            "two",
            Arc::<ScriptedProvider>::clone(&h.next),
            Credentials::None,
        );
        let session = Session::open(old.env().clone(), old.id()).unwrap();
        let agent =
            AgentLoop::start_with_providers(session, setup.clone(), None, registry).unwrap();
        let now = agent.session().env().clock.now();
        let choices = agent
            .providers
            .candidates_at(&agent.session().settings().unwrap(), &"main".into(), now)
            .unwrap();
        assert_eq!(choices.primary.provider.as_str(), expected);
    }
}
