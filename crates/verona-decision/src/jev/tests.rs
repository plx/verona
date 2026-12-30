//! Loopback contract tests for Jev through OpenRouter (#162).

use super::*;
use crate::{
    mode::{DecisionMode, DecisionPolicy, Escalation, Threshold, consult},
    question::DecisionOption,
};
use proptest::prelude::*;
use serde_json::{Value, json};
use verona_provider::http::ProxyConfig;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

fn fixture(server: &MockServer) -> JevBackend {
    // Only the test harness can change the origin. Keep loopback unproxied.
    let mut client =
        JevBackend::new(JevConfig::default(), "fixture-only".into()).expect("build fixture client");
    client.http = HttpClient::single_request(HttpConfig {
        proxy: ProxyConfig::Disabled,
        max_error_body_bytes: 0,
        ..HttpConfig::default()
    })
    .expect("isolated fixture transport");
    client.endpoint = format!("{}/api/alpha/decisions", server.uri());
    client
}

fn post() -> wiremock::MockBuilder {
    Mock::given(method("POST"))
        .and(path("/api/alpha/decisions"))
        .and(header("content-type", "application/json"))
        .and(header("authorization", "Bearer fixture-only"))
}

#[tokio::test]
async fn reserves_the_uncapped_output_allowance() {
    crate::admission::check(
        &QuotaScope::new("openrouter"),
        Some("fixture-only"),
        1024,
        async |server, http, body| {
            let mut client = fixture(server);
            client.http = http;
            drop(client.send(body).await);
        },
    )
    .await;
}

fn inputs() -> (DecisionState, [DecisionQuestion; 2]) {
    let state = DecisionState::builder()
        .max_chars(15)
        .section("Task", "Check the build")
        .section("Notes", "More context")
        .build();
    let question = DecisionQuestion::choice(
        "Next step?",
        [
            DecisionOption::new("test", "Run tests"),
            DecisionOption::new("build", "Build the package"),
        ],
    )
    .expect("choice question");
    (
        state,
        [
            question,
            DecisionQuestion::yes_no("Did it pass?").expect("yes/no"),
        ],
    )
}

fn response(answers: Value) -> Value {
    let mut batch = json!({
        "id":"gen-dec-fixture",
        "model": MODEL,
        "provider":"TypeSafe",
        "usage":{"input_tokens":180,"output_tokens":35,"cost":7.56e-6,"is_byok":false}
    });
    batch["answers"] = answers;
    batch
}

#[tokio::test]
async fn sends_one_ordered_batch_and_reports_elapsed_time_and_charge_once() {
    let server = MockServer::builder().start().await;
    let client = fixture(&server);
    let (state, questions) = inputs();
    let mut batch = response(json!({
        "q1":{"type":"noul","noul":0.1},
        "q0":{"type":"choice","choice":"test","probabilities":{"build":0.25,"test":0.75},"confidence":0.41}
    }));
    batch["model"] = json!("typesafe/jev-1.14-20261014");
    let delay = Duration::from_millis(12);
    post()
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(batch)
                .set_delay(delay),
        )
        .expect(1)
        .mount(&server)
        .await;
    let backend: &dyn DecisionBackend = &client;
    assert_eq!(backend.name(), format!("openrouter/{MODEL}"));
    let result = backend.answer(&state, &questions).await.unwrap();
    assert_eq!(result.usage.cost_usd.map(Usd::get), Some(7.56e-6));
    assert!(result.usage.latency >= delay);
    let [choice, binary] = result.answers.as_slice() else {
        panic!("incomplete batch")
    };
    choice.check_fits(&questions[0]).unwrap();
    binary.check_fits(&questions[1]).unwrap();
    assert_eq!(choice.top(), "test");
    assert_eq!(choice.probability("test"), Some(0.75));
    assert!((choice.confidence() - 0.41).abs() < 1e-9);
    assert_eq!(binary.top(), "no");
    assert_eq!(binary.probability("yes"), Some(0.1));
    assert_eq!(binary.probability("no"), Some(0.9));
    assert!((binary.confidence() - 0.9).abs() < 1e-9);
    let requests = server.received_requests().await.unwrap();
    assert!(state.is_truncated());
    assert_eq!(
        requests[0].body_json::<Value>().unwrap(),
        json!({
            "model":"typesafe/jev-1.14","state":state.render(),
            "questions":{
                "q0":{"type":"choice","instructions":"Next step?","criteria":{"test":"Run tests","build":"Build the package"}},
                "q1":{"type":"noul","instructions":"Did it pass?"}
            }
        })
    );
    let wire = std::str::from_utf8(&requests[0].body).unwrap();
    assert!(wire.find("\"test\":").unwrap() < wire.find("\"build\":").unwrap());
}

#[tokio::test]
async fn a_timeout_escalates_through_the_normal_consultation_path() {
    let server = MockServer::builder().start().await;
    let mut client = fixture(&server);
    client.timeout = Duration::from_millis(250);
    post()
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(3))
                .set_body_json(response(json!({"q0":{"type":"noul","noul":1}}))),
        )
        // The timeout also covers building and sending the request. On a
        // loaded machine it can pass before the server reads the request, so
        // none may arrive. A second one would be a retry.
        .expect(..=1)
        .mount(&server)
        .await;
    let (state, questions) = inputs();
    let policy = DecisionPolicy::new(DecisionMode::Replace, Threshold::new(0.0).unwrap());
    let result = consult(&client, &policy, &state, &questions[1]).await;
    assert_eq!(result.usage, None);
    assert_eq!(
        result.resolution.escalation(),
        Some(&Escalation::BackendFailed {
            error: DecisionError::Timeout {
                after: client.timeout
            }
        })
    );
}

#[tokio::test]
async fn refuses_partial_replies_redirects_and_unbounded_or_private_error_bodies() {
    let server = MockServer::builder().start().await;
    let client = fixture(&server);
    assert!(!format!("{client:?}").contains("fixture-only"));
    let (state, questions) = inputs();
    let mut oversized = serde_json::to_vec(&response(json!({
        "q0": {"type":"choice", "choice":"test", "probabilities":{"test":0.75,"build":0.25}},
        "q1": {"type":"noul", "noul":0.9}
    })))
    .unwrap();
    oversized.resize(MAX_RESPONSE_BYTES + 1, b' ');
    // This is valid JSON even with the trailing whitespace. The size
    // limit alone should prevent the response being used.
    assert!(decode(&oversized, &questions).is_some());
    for (template, invalid_reply) in [
        (
            ResponseTemplate::new(200).set_body_json(response(json!({"q0":{"type":"refusal"}}))),
            true,
        ),
        (ResponseTemplate::new(200).set_body_bytes(oversized), true),
        (
            ResponseTemplate::new(307)
                .insert_header("Location", format!("{}/elsewhere", server.uri())),
            false,
        ),
        (
            ResponseTemplate::new(429).set_body_string("fixture-only private text"),
            false,
        ),
        (
            ResponseTemplate::new(503).set_body_string("private text"),
            false,
        ),
    ] {
        let guard = post()
            .respond_with(template)
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let failure = client.answer(&state, &questions).await.unwrap_err();
        if invalid_reply {
            assert!(matches!(failure, DecisionError::InvalidResponse { .. }));
        } else {
            assert!(matches!(failure, DecisionError::Unavailable { .. }));
        }
        assert!(!format!("{failure:?}").contains("fixture-only"));
        assert!(!failure.to_string().contains("private text"));
        drop(guard);
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 5);
}

#[test]
fn invalid_mixed_or_ambiguous_batches_never_produce_a_partial_answer() {
    let (_, questions) = inputs();
    let batch = response(json!({
        "q0":{"type":"choice","choice":"test","probabilities":{"test":0.75,"build":0.25}},
        "q1":{"type":"noul","noul":0.99,"confidence":0.6}
    }));
    let bytes = serde_json::to_vec(&batch).unwrap();
    let valid = decode(&bytes, &questions).unwrap();
    assert!((valid.answers[0].confidence() - 0.75).abs() < 1e-9);
    assert!((valid.answers[1].confidence() - 0.6).abs() < 1e-9);
    for (field, value) in [
        ("/model", json!("typesafe/jev-1.13")),
        ("/usage/cost", json!(-1)),
        ("/usage", json!({"input_tokens":10})),
        ("/answers/q1", json!({"type":"refusal"})),
        ("/answers/q1/noul", json!(1.1)),
        ("/answers/q1/confidence", Value::Null),
        ("/answers/q1/confidence", json!(-0.2)),
        ("/answers/q0", json!({"type":"noul","noul":0.1})),
        (
            "/answers/q0",
            json!({"type":"choice","choice":"test","confidence":0.8}),
        ),
        ("/answers/q0/choice", json!("build")),
        ("/answers/q0/choice", json!("unknown")),
        ("/answers/q0/probabilities", json!({"test":1})),
        (
            "/answers/q0/probabilities",
            json!({"test":0.75,"other":0.25}),
        ),
        (
            "/answers/q0/probabilities",
            json!({"test":0.65,"build":0.65}),
        ),
        (
            "/answers/q0/probabilities",
            json!({"test":1.1,"build":-0.1}),
        ),
    ] {
        let mut bad = batch.clone();
        *bad.pointer_mut(field).unwrap() = value;
        assert!(
            decode(&serde_json::to_vec(&bad).unwrap(), &questions).is_none(),
            "{field}"
        );
    }
    let json = std::str::from_utf8(&bytes).unwrap();
    for (name, substitution) in [
        (r#""q1":"#, r#""q1":{"type":"noul","noul":0.3},"q1":"#),
        (r#""test":"#, r#""test":0.5,"test":"#),
        (r#""q1":"#, r#""other":"#),
        (r#""q1":"#, r#""extra":{"type":"noul","noul":0.3},"q1":"#),
    ] {
        let bad = json.replace(name, substitution);
        assert!(
            decode(bad.as_bytes(), &questions).is_none(),
            "{substitution}"
        );
    }
}

#[tokio::test]
async fn request_limits_are_checked_before_sending() {
    let server = MockServer::builder().start().await;
    let client = fixture(&server);
    let (state, _) = inputs();
    assert_eq!(
        client.answer(&state, &[]).await.unwrap(),
        DecisionResponse::free(vec![])
    );
    let question = |n: usize| {
        DecisionQuestion::choice(
            "Select",
            (0..n).map(|i| DecisionOption::new(i.to_string(), "Option")),
        )
        .unwrap()
    };
    assert!(matches!(
        client.answer(&state, &[question(256)]).await,
        Err(DecisionError::Unsupported { .. })
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
    post()
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        client.answer(&state, &[question(255)]).await,
        Err(DecisionError::Unavailable { .. })
    ));
}

#[test]
fn only_the_host_can_enable_jev_or_supply_its_credentials() {
    use crate::{local::LocalBackend, rules::RulesBackend, subq::SubqBackend};
    use verona_config::{
        layer::{Layer, LayerData},
        schema::Schema,
    };
    use verona_credentials::resolve::CredentialsConfig;
    let project = LayerData::from_toml(
        Layer::Project,
        "project.toml",
        "[decision.jev]\ntimeout_ms=0\nendpoint=\"https://example.invalid\"",
    )
    .unwrap();
    let mut config = Config::from_layers(Schema::builtin(), vec![project.clone()]).unwrap();
    config.set_workspace_trusted(true);
    let resolver =
        CredentialResolver::with_env(CredentialsConfig::default(), BTreeMap::new(), None);
    assert!(
        JevBackend::from_config(&config, &resolver)
            .unwrap()
            .is_none()
    );
    let host = LayerData::from_toml(
        Layer::User,
        "user.toml",
        r#"
        [decision]
        rules=[]
        [decision.jev]
        timeout_ms=1024
        [decision.local]
        model="fixture"
        endpoint="http://localhost:5000"
    "#,
    )
    .unwrap();
    let config = Config::from_layers(Schema::builtin(), vec![host, project]).unwrap();
    let missing = JevBackend::from_config(&config, &resolver).unwrap_err();
    assert!(matches!(missing, JevError::Credential(_)), "{missing:?}");
    let shown = ErrorChain::new(&missing).to_string();
    assert!(
        shown.starts_with("OpenRouter credential unavailable: ")
            && shown.contains("OPENROUTER_API_KEY"),
        "{shown}"
    );
    let env = BTreeMap::from([("OPENROUTER_API_KEY".to_owned(), "fixture-only".to_owned())]);
    let resolver = CredentialResolver::with_env(CredentialsConfig::default(), env, None);
    let client = JevBackend::from_config(&config, &resolver)
        .unwrap()
        .unwrap();
    assert_eq!(client.endpoint, "https://openrouter.ai/api/alpha/decisions");
    assert_eq!(client.timeout, Duration::from_millis(1024));
    assert!(RulesBackend::from_config(&config).is_ok());
    assert!(LocalBackend::from_config(&config).unwrap().is_some());
    assert!(
        SubqBackend::from_config(&config, &resolver)
            .unwrap()
            .is_none()
    );
    for timeout_ms in [0, 60_001] {
        let host = LayerData::from_toml(
            Layer::User,
            "user.toml",
            &format!("[decision.jev]\ntimeout_ms={timeout_ms}"),
        )
        .unwrap();
        let config = Config::from_layers(Schema::builtin(), vec![host]).unwrap();
        let error = JevBackend::from_config(&config, &resolver).unwrap_err();
        assert!(matches!(error, JevError::Config(_)), "{error}");
        assert!(
            error
                .to_string()
                .contains("expected a whole number of milliseconds from 1 to 60000"),
            "{error}"
        );
    }
    assert!(matches!(
        JevBackend::new(JevConfig::default(), "  ".into()),
        Err(JevError::BlankCredential)
    ));
}

#[tokio::test]
async fn a_key_that_cannot_be_a_header_is_named_without_its_text() {
    let mut client =
        JevBackend::new(JevConfig::default(), "first\nsecond".into()).expect("build client");
    client.endpoint = "http://127.0.0.1:1/unused".into();
    let (state, questions) = inputs();
    let error = client.answer(&state, &questions).await.unwrap_err();
    assert_eq!(
        error,
        DecisionError::Unavailable {
            message: "could not build Jev request: builder error: failed to parse header value"
                .into()
        }
    );
}

proptest! {
    #[test]
    fn choice_probabilities_keep_question_order_and_reported_confidence(
        p in 0.0f64..=1.0, confidence in 0.0f64..=1.0
    ) {
        let (_, questions) = inputs();
        let selected = if p >= 0.5 { "test" } else { "build" };
        let raw = response(json!({"q0": {
            "type": "choice", "choice": selected,
            "probabilities": {"build": 1.0-p, "test": p}, "confidence": confidence
        }}));
        let result = decode(&serde_json::to_vec(&raw).unwrap(), &questions[..1]).unwrap();
        let answer = &result.answers[0];
        prop_assert!(answer.check_fits(&questions[0]).is_ok());
        prop_assert_eq!(answer.confidence().to_bits(), confidence.to_bits());
        prop_assert!((answer.probability("test").unwrap() - p).abs() < 1e-9);
    }
}
