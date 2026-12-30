//! Offline contract tests and opt-in synthetic Snap capture (#547).

use super::*;
use crate::question::{DecisionOption, Keep};
use verona_credentials::resolve::{CredentialsConfig, ProcessEnv};
use verona_provider::http::ProxyConfig;
use verona_testkit::cassette::{Cassette, CassetteConfig, Mode, RecordingServer, ReplayServer};

fn fixture_backend(origin: &str, key: Secret) -> SubqBackend {
    // Only tests may override the pinned origin. Do not proxy loopback traffic.
    let mut backend = SubqBackend::new(SubqConfig::default(), key).unwrap();
    backend.http = HttpClient::single_request(HttpConfig {
        proxy: ProxyConfig::Disabled,
        max_error_body_bytes: 0,
        ..HttpConfig::default()
    })
    .unwrap();
    backend.endpoint = format!("{origin}/v1/systemone");
    backend
}

#[tokio::test]
async fn reserves_input_without_output() {
    crate::admission::check(
        &QuotaScope::new("subq"),
        Some("fixture-only"),
        0,
        async |server, http, body| {
            let mut client = fixture_backend(&server.uri(), "fixture-only".into());
            client.http = http;
            drop(client.send(&body, &mut SubqAttempt::default()).await);
        },
    )
    .await;
}

fn cases() -> Vec<(DecisionState, Vec<DecisionQuestion>)> {
    let yes = DecisionQuestion::yes_no("Did every test pass?").unwrap();
    let choice = DecisionQuestion::choice(
        "Which stage failed?",
        [
            DecisionOption::new("test", "A test failed"),
            DecisionOption::new("build", "Compilation failed"),
            DecisionOption::new("none", "No stage failed"),
        ],
    )
    .unwrap();
    let retry =
        DecisionQuestion::yes_no("Is the failure explicitly described as transient?").unwrap();
    let state = |log| DecisionState::builder().section("Build log", log).build();
    let pass = state("Build succeeded. All 8 tests passed.");
    let fail = state("Build succeeded. 7 tests passed, 1 failed: transient timeout.");
    let build = state("Compilation failed. No tests ran.");
    let short = DecisionState::builder()
        .capped_section(
            "Build log",
            "Fetching... café ✓. Build succeeded. All 8 tests passed.",
            36,
            Keep::Tail,
        )
        .build();
    vec![
        (pass.clone(), vec![yes.clone()]),
        (fail.clone(), vec![yes.clone()]),
        (build.clone(), vec![choice.clone()]),
        (fail.clone(), vec![choice.clone()]),
        (pass.clone(), vec![choice.clone()]),
        (
            fail.clone(),
            vec![yes.clone(), choice.clone(), retry.clone()],
        ),
        (build, vec![choice.clone(), retry.clone(), yes.clone()]),
        (pass, vec![retry.clone(), yes.clone(), choice.clone()]),
        (short, vec![yes.clone(), choice]),
        (fail, vec![yes, retry]),
    ]
}

// Explicit, bounded capture to a new scratch directory. It cannot update the
// checked-in cassette or run as a side effect of a normal test or replay.
#[tokio::test]
#[ignore = "requires explicit live Snap authorization, a stop time and a new output directory"]
#[expect(
    clippy::disallowed_methods,
    reason = "a live capture reads its stop time and output directory from the environment"
)]
async fn capture_snap_contract() {
    use verona_types::time::{Clock, SystemClock, Timestamp};
    assert_eq!(
        Mode::from_env().expect("recording prohibited in CI"),
        Mode::Record
    );
    let stop = Timestamp::from_unix_secs(
        std::env::var("VERONA_SUBQ_STOP_UNIX")
            .expect("explicit UTC deadline")
            .parse()
            .unwrap(),
    );
    // The stop time is a real deadline, so the guard reads the system clock.
    let clock: &dyn Clock = &SystemClock;
    let dir = std::path::PathBuf::from(
        std::env::var_os("VERONA_SUBQ_CAPTURE").expect("scratch directory"),
    );
    let key = CredentialResolver::with_env(CredentialsConfig::default(), ProcessEnv, None)
        .resolve(&"subq".into())
        .expect("set a SubQ credential")
        .key;
    let server = RecordingServer::start(
        "https://api.subq.ai",
        HttpClient::single_request(HttpConfig::default()).unwrap(),
        &CassetteConfig::default(),
    )
    .await
    .unwrap();
    let backend = fixture_backend(server.uri(), key);
    std::fs::create_dir(&dir).expect("new scratch directory");
    let mut reserved = 0;
    let mut used = 0;
    for (i, (state, questions)) in cases().into_iter().enumerate() {
        let now = clock.now();
        let body = SubqBackend::request_body(&state, &questions).unwrap();
        // Reserve one token per byte plus a framing allowance per exchange.
        reserved += body.len() + 512;
        assert!(i < 10 && reserved <= 16_384 && now.saturating_add(Duration::from_secs(16)) < stop);
        let obs = backend
            .evaluate(&state, &questions, &CancellationToken::new())
            .await;
        let mut cassette = server.cassette();
        for (index, item) in cassette.interactions.iter_mut().enumerate() {
            item.request.headers.retain(|(k, _)| k == "content-type");
            item.response.headers.retain(|(k, _)| {
                matches!(k.as_str(), "content-type" | "request-id" | "x-request-id")
            });
            for (header, value) in &mut item.response.headers {
                if matches!(header.as_str(), "request-id" | "x-request-id") {
                    *value = format!("snap-fixture-{index}");
                }
            }
            let response = item.response.body();
            assert!(!String::from_utf8_lossy(&response).contains(backend.key.expose_secret()));
        }
        assert!(
            !cassette
                .to_json()
                .unwrap()
                .contains(backend.key.expose_secret())
        );
        cassette.save(dir.join("snap.json")).unwrap();
        std::fs::write(
            dir.join(format!("observation-{i}.json")),
            serde_json::to_vec_pretty(&obs).unwrap(),
        )
        .unwrap();
        println!(
            "case {i}: status {:?}, usage {:?}, latency {:?}, result {:?}",
            obs.attempts.first().and_then(|a| a.status),
            obs.usage,
            obs.elapsed,
            obs.result.as_ref().err()
        );
        assert!(obs.result.is_ok());
        used += obs.usage.unwrap().input_tokens;
        assert!(used <= 16_384);
    }
}

#[tokio::test]
async fn replay_snap_contract() {
    let path = verona_testkit::package_path!("tests/cassettes/subq/snap.json");
    let cassette = Cassette::load(path).expect("reviewed Snap cassette");
    let server = ReplayServer::start(cassette, &CassetteConfig::default())
        .await
        .unwrap();
    let backend = fixture_backend(server.uri(), "fixture-only".into());
    for (i, (state, questions)) in cases().into_iter().enumerate() {
        let obs = backend
            .evaluate(&state, &questions, &CancellationToken::new())
            .await;
        let answers = obs.result.unwrap().answers;
        assert_eq!(answers.len(), questions.len());
        assert_eq!(obs.returned_model.as_deref(), Some(MODEL));
        assert_eq!(obs.attempts.len(), 1);
        assert_eq!(obs.attempts[0].status, Some(200));
        let request_id = format!("snap-fixture-{i}");
        assert_eq!(obs.attempts[0].request_id, Some(request_id.into()));
        let usage = obs.usage.unwrap();
        assert!(usage.input_tokens > 0 && usage.output_tokens == 0);
        let wire = obs.wire.unwrap();
        for (j, (answer, question)) in answers.iter().zip(&questions).enumerate() {
            answer.check_fits(question).unwrap();
            let original = &wire["answers"][format!("q{j}")];
            if question.is_yes_no() {
                let p = original["noul"].as_f64().unwrap();
                assert!((answer.probability("yes").unwrap() - p).abs() < 1e-12);
                assert!((answer.probability("no").unwrap() - (1.0 - p)).abs() < 1e-12);
            } else {
                assert!(
                    (answer.confidence() - original["confidence"].as_f64().unwrap()).abs() < 1e-12
                );
                for p in answer.probabilities() {
                    assert!(
                        (p.probability - original["probabilities"][&p.option].as_f64().unwrap())
                            .abs()
                            < 1e-5
                    );
                }
            }
        }
        if i < 2 {
            assert_eq!(answers[0].is_yes(), i == 0);
        }
    }
    server.finish().unwrap();
}

use proptest::prelude::*;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

fn response(answers: Value) -> Value {
    let mut data = json!({"model":MODEL,"usage":{"input_tokens":25,"output_tokens":0}});
    data["answers"] = answers;
    data
}

fn choice_answer() -> Value {
    json!({"type":"choice","choice":"build","confidence":0.58,
           "probabilities":{"none":0.1,"build":0.7,"test":0.2}})
}

fn valid() -> Value {
    response(json!({"q0":{"type":"noul","noul":0.20}}))
}

// A cancelled client can leave a delayed reply in flight. Give each test
// its own listener so later tests cannot inherit work from a pooled server.
async fn mock_server() -> MockServer {
    MockServer::builder().start().await
}

fn post() -> wiremock::MockBuilder {
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .and(header("content-type", "application/json"))
        .and(header("authorization", "Bearer local-only"))
}

#[tokio::test]
async fn trait_restores_order_and_keeps_separate_confidence() {
    let server = mock_server().await;
    let backend = fixture_backend(&server.uri(), "local-only".into());
    let (state, questions) = cases().remove(5);
    let answers =
        json!({"q2":{"type":"noul","noul":1},"q1":choice_answer(),"q0":{"type":"noul","noul":0}});
    post()
        .respond_with(ResponseTemplate::new(200).set_body_json(response(answers)))
        .expect(1)
        .mount(&server)
        .await;
    let response = backend.answer(&state, &questions).await.unwrap();
    assert_eq!(backend.name(), format!("subq/{MODEL}"));
    assert_eq!(response.usage.cost_usd, None);
    let [one, two, three] = response.answers.as_slice() else {
        panic!("expected the complete batch")
    };
    assert!(!one.is_yes() && three.is_yes());
    assert_eq!(two.top(), "build");
    assert!((two.confidence() - 0.58).abs() < 1e-9);
    assert!((two.probability("build").unwrap() - 0.7).abs() < 1e-9);
    two.check_fits(&questions[1]).unwrap();
    let requests = server.received_requests().await.unwrap();
    let actual: Value = requests[0].body_json().unwrap();
    assert_eq!(actual["state"], state.render());
    assert_eq!(actual["model"], MODEL);
    assert_eq!(
        actual["questions"]["q1"]["criteria"]["test"],
        "A test failed"
    );
    assert_eq!(actual["questions"]["q2"]["type"], "noul");
    assert_eq!(
        requests[0].body,
        SubqBackend::request_body(&state, &questions).unwrap()
    );
}

#[tokio::test]
async fn rejects_partial_and_ambiguous_batches_without_guessing() {
    let server = mock_server().await;
    let backend = fixture_backend(&server.uri(), "local-only".into());
    let (state, questions) = cases().remove(5);
    let binary = json!({"type":"noul","noul":0.6});
    let complete = response(json!({"q0":binary,"q1":choice_answer(),"q2":binary}));
    let mut wrong_model = complete.clone();
    wrong_model["model"] = json!("other");
    let mut invalid = vec![
        wrong_model,
        response(json!({})),
        response(json!({"q0":binary,"q1":choice_answer()})),
        response(json!({"q0":binary,"q1":choice_answer(),"bad":binary})),
        response(json!({"q0":binary,"q1":choice_answer(),"q2":binary,"q3":binary})),
        response(json!({"q0":binary,"q1":binary,"q2":binary})),
    ];
    for (pointer, value) in [
        ("/answers/q0/noul", json!(1.2)),
        ("/answers/q2/noul", json!(-0.1)),
        ("/answers/q2/noul", json!(true)),
        ("/answers/q1/choice", json!("missing")),
        ("/answers/q1/choice", json!("none")),
        ("/answers/q1/confidence", json!(1.1)),
        ("/answers/q1/confidence", Value::Null),
        ("/answers/q1/probabilities", json!({"none":0.1,"build":0.9})),
        (
            "/answers/q1/probabilities",
            json!({"none":0.1,"build":0.7,"other":0.2}),
        ),
        (
            "/answers/q1/probabilities",
            json!({"none":0.1,"build":0.7,"test":0.2,"extra":0.0}),
        ),
        (
            "/answers/q1/probabilities",
            json!({"none":0.0,"build":0.0,"test":0.0}),
        ),
        ("/answers/q1/probabilities/test", json!(0.19)),
        ("/answers/q1/probabilities/test", json!(0.3)),
        (
            "/answers/q1/probabilities",
            json!({"none":-0.1,"build":1.1,"test":0}),
        ),
        ("/usage/input_tokens", json!(-1)),
    ] {
        let mut v = complete.clone();
        *v.pointer_mut(pointer).unwrap() = value;
        invalid.push(v);
    }
    let raw = complete.to_string();
    let more = [
        raw.replace("\"q0\":", r#""q0":{"type":"noul","noul":0.5},"q0":"#),
        raw.replace("\"test\":", r#""test":0.8,"test":"#),
        raw.replace("0.6", "1e999"),
        raw.replace("0.6", "NaN"),
        "{".to_owned(),
    ];
    for body in invalid.iter().map(Value::to_string).chain(more) {
        let _mock = post()
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let err = backend.answer(&state, &questions).await.unwrap_err();
        assert!(matches!(err, DecisionError::InvalidResponse { .. }));
    }
}

#[tokio::test]
async fn bounded_failures_do_not_disclose_key_or_error_text() {
    let server = mock_server().await;
    let mut backend = fixture_backend(&server.uri(), "local-only".into());
    let (state, questions) = cases().remove(0);
    for (status, failure) in [
        (401, SubqFailure::Unauthorized),
        (402, SubqFailure::InsufficientCredits),
        (403, SubqFailure::Forbidden),
        (429, SubqFailure::RateLimited),
        (503, SubqFailure::Overloaded),
        (529, SubqFailure::Overloaded),
        (422, SubqFailure::Http),
        (307, SubqFailure::Http),
    ] {
        backend.config.max_attempts = if matches!(status, 401..=403) { 3 } else { 1 };
        let _mock = post()
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("x-request-id", "local-only")
                    .insert_header("x-should-retry", "true")
                    .insert_header("location", format!("{}/elsewhere", server.uri()))
                    .set_body_string("private account details"),
            )
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let obs = backend
            .evaluate(&state, &questions, &CancellationToken::new())
            .await;
        assert_eq!(obs.result, Err(failure));
        assert_eq!(obs.attempts.len(), 1);
        assert_eq!(obs.attempts[0].status, Some(status));
        assert!(obs.wire.is_none() && obs.attempts[0].request_id.is_none());
        let serialized = serde_json::to_string(&obs).unwrap();
        assert!(!serialized.contains("local-only"));
        assert!(!serialized.contains("private account"));
    }
    assert!(!format!("{backend:?}").contains("local-only"));
}

#[tokio::test]
async fn retries_transient_errors_only_within_the_call_budget() {
    let server = mock_server().await;
    let mut backend = fixture_backend(&server.uri(), "local-only".into());
    backend.config.max_attempts = 2;
    let (state, questions) = cases().remove(0);
    post()
        .respond_with(
            ResponseTemplate::new(529)
                .insert_header("retry-after-ms", "5")
                .insert_header("request-id", "try-1"),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    post()
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(valid())
                .insert_header("x-request-id", "try-2"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let obs = backend
        .evaluate(&state, &questions, &CancellationToken::new())
        .await;
    let [first, last] = obs.attempts.as_slice() else {
        panic!("expected two attempts")
    };
    assert_eq!(first.failure, Some(SubqFailure::Overloaded));
    assert_eq!(first.retry_in, Some(Duration::from_millis(5)));
    assert_eq!(first.request_id, Some("try-1".into()));
    assert_eq!(last.request_id, Some("try-2".into()));
    assert!(obs.result.is_ok());
    assert!(obs.elapsed >= Duration::from_millis(5));
    assert!((obs.usage.unwrap().estimated_normal_usd().get() - 0.000_001).abs() < 1e-12);

    let other = mock_server().await;
    backend.endpoint = format!("{}/v1/systemone", other.uri());
    post()
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "120"))
        .expect(1)
        .mount(&other)
        .await;
    let obs = backend
        .evaluate(&state, &questions, &CancellationToken::new())
        .await;
    assert_eq!(obs.result, Err(SubqFailure::RateLimited));
    assert_eq!(obs.attempts[0].retry_after, Some(Duration::from_secs(120)));
    assert_eq!(obs.attempts[0].retry_in, None);
}

#[tokio::test]
async fn cancellation_and_deadline_never_produce_an_answer() {
    let server = mock_server().await;
    let mut backend = fixture_backend(&server.uri(), "local-only".into());
    let (state, questions) = cases().remove(0);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let obs = backend.evaluate(&state, &questions, &cancel).await;
    assert_eq!(obs.result, Err(SubqFailure::Cancelled));
    assert_eq!(obs.attempts, []);

    let arrived = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = std::sync::Arc::clone(&arrived);
    post()
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            ResponseTemplate::new(200)
                .set_body_json(valid())
                .set_delay(Duration::from_secs(20))
        })
        .mount(&server)
        .await;
    let cancel = CancellationToken::new();
    let (obs, ()) = tokio::join!(backend.evaluate(&state, &questions, &cancel), async {
        tokio::time::timeout(Duration::from_secs(5), arrived.notified())
            .await
            .unwrap();
        cancel.cancel();
    });
    assert_eq!(obs.result, Err(SubqFailure::Cancelled));
    assert_eq!(obs.attempts[0].failure, Some(SubqFailure::Cancelled));
    backend.config.timeout_ms = SubqTimeout::new(50).unwrap();
    assert!(matches!(
        backend.answer(&state, &questions).await,
        Err(DecisionError::Timeout { .. })
    ));
}

#[test]
fn the_host_deadline_is_checked_where_the_settings_are_read() {
    use verona_config::{
        layer::{Layer, LayerData},
        schema::Schema,
    };
    let resolver = CredentialResolver::with_env(
        CredentialsConfig::default(),
        std::collections::BTreeMap::new(),
        None,
    )
    .with_override("subq", "fixture".into());
    for timeout_ms in [0, 60_001] {
        let user = LayerData::from_toml(
            Layer::User,
            "user.toml",
            &format!("[decision.subq]\ntimeout_ms={timeout_ms}"),
        )
        .unwrap();
        let config = Config::from_layers(Schema::builtin(), vec![user]).unwrap();
        let error = SubqBackend::from_config(&config, &resolver).unwrap_err();
        assert!(matches!(error, SubqError::Config(_)), "{error}");
        assert!(
            error
                .to_string()
                .contains("expected a whole number of milliseconds from 1 to 60000"),
            "{error}"
        );
    }
    for max_attempts in [0, 4] {
        let config = SubqConfig {
            max_attempts,
            ..SubqConfig::default()
        };
        let error = SubqBackend::new(config, "fixture".into()).unwrap_err();
        assert_eq!(error.to_string(), "expected 1–3 SubQ attempts");
    }
}

#[test]
fn host_only_config_preserves_rules_and_local_backends() {
    use crate::{local::LocalBackend, rules::RulesBackend};
    use verona_config::{
        layer::{Layer, LayerData},
        schema::Schema,
    };
    let user = LayerData::from_toml(
        Layer::User,
        "user.toml",
        r#"
        [decision]
        rules=[]
        [decision.subq]
        max_attempts=2
        [decision.local]
        model="fixture"
        endpoint="http://localhost:5000"
    "#,
    )
    .unwrap();
    let project = LayerData::from_toml(
        Layer::Project,
        "project.toml",
        r#"
        [decision.subq]
        timeout_ms=0
        endpoint="http://invalid.invalid/"
    "#,
    )
    .unwrap();
    let mut config = Config::from_layers(Schema::builtin(), vec![project.clone()]).unwrap();
    config.set_workspace_trusted(true);
    let resolver = CredentialResolver::with_env(
        CredentialsConfig::default(),
        std::collections::BTreeMap::new(),
        None,
    );
    assert!(
        SubqBackend::from_config(&config, &resolver)
            .unwrap()
            .is_none()
    );
    let config = Config::from_layers(Schema::builtin(), vec![user, project]).unwrap();
    let missing = SubqBackend::from_config(&config, &resolver).unwrap_err();
    assert!(matches!(missing, SubqError::Credential(_)), "{missing:?}");
    let cause = std::error::Error::source(&missing).expect("the cause of the missing key");
    assert!(cause.to_string().contains("`subq`"), "{cause}");
    assert!(matches!(
        SubqBackend::new(SubqConfig::default(), " ".into()),
        Err(SubqError::BlankCredential)
    ));
    let resolver = resolver.with_override("subq", "fixture".into());
    let backend = SubqBackend::from_config(&config, &resolver)
        .unwrap()
        .unwrap();
    assert_eq!(backend.config.max_attempts, 2);
    assert_eq!(backend.endpoint, ENDPOINT);
    assert!(RulesBackend::from_config(&config).is_ok());
    assert!(LocalBackend::from_config(&config).unwrap().is_some());
}

proptest! {
    #[test]
    fn every_noul_has_affirmative_polarity(value in 0.0f64..=1.0) {
        let mut obs = SubqObservation {
            requested_model:MODEL.into(), returned_model:None, elapsed: Duration::ZERO, attempts:vec![],
            usage:None, wire:None, result:Err(SubqFailure::Unsupported),
        };
        let body = serde_json::to_vec(&response(json!({"q0":{"type":"noul","noul":value}}))).unwrap();
        let question = DecisionQuestion::yes_no("Ready?").unwrap();
        let answer = wire::decode(&body, &[question], &mut obs, "local-only").unwrap().answers.remove(0);
        prop_assert!((answer.probability("yes").unwrap() - value).abs() < 1e-12);
        prop_assert!((answer.probability("no").unwrap() + value - 1.0).abs() < 1e-12);
    }

    // Evaluation ledgers store this estimate, so it keeps the arithmetic,
    // and therefore the bits, it had as a bare `f64`.
    #[test]
    fn the_reference_estimate_keeps_its_bits(input_tokens in any::<u32>()) {
        let usage = SubqUsage { input_tokens, output_tokens: 0 };
        let before = f64::from(input_tokens) * 0.04 / 1_000_000.0;
        prop_assert_eq!(usage.estimated_normal_usd().get().to_bits(), before.to_bits());
    }
}

#[tokio::test]
async fn enforces_request_bounds_before_attempting_and_caps_responses() {
    let (state, questions) = cases().remove(0);
    let server = mock_server().await;
    let backend = fixture_backend(&server.uri(), "local-only".into());
    let cancel = CancellationToken::new();
    let empty = backend.answer(&state, &[]).await.unwrap();
    assert_eq!(empty.answers, []);
    let many = vec![questions[0].clone(); 256];
    assert!(SubqBackend::request_body(&state, &many).is_ok());
    let too_many = vec![questions[0].clone(); 257];
    let too_wide = vec![
        DecisionQuestion::choice(
            "Select",
            (0..2501).map(|i| DecisionOption::new(i.to_string(), "")),
        )
        .unwrap(),
    ];
    for rejected in [too_many, too_wide] {
        let obs = backend.evaluate(&state, &rejected, &cancel).await;
        assert_eq!(obs.attempts, []);
        assert_eq!(obs.result, Err(SubqFailure::Unsupported));
    }
    let body = format!("{}{}", valid(), " ".repeat(RESPONSE_LIMIT));
    post()
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .expect(1)
        .mount(&server)
        .await;
    let obs = backend.evaluate(&state, &questions, &cancel).await;
    assert_eq!(obs.result, Err(SubqFailure::InvalidResponse));
    assert_eq!(obs.attempts.len(), 1);
}

#[tokio::test]
async fn missing_retry_headers_use_bounded_backoff() {
    let server = mock_server().await;
    let mut backend = fixture_backend(&server.uri(), "local-only".into());
    backend.config.max_attempts = 2;
    let (state, questions) = cases().remove(0);
    post()
        .respond_with(ResponseTemplate::new(429))
        .expect(2)
        .mount(&server)
        .await;
    let obs = backend
        .evaluate(&state, &questions, &CancellationToken::new())
        .await;
    assert_eq!(obs.result, Err(SubqFailure::RateLimited));
    assert_eq!(obs.attempts.len(), 2);
    assert!(obs.attempts[0].retry_in.is_some());
    assert_eq!(obs.attempts[1].retry_in, None);
}
