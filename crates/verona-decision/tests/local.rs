//! Keyless HTTP fixtures for private decision model endpoints (#163).

#![cfg(test)]

use serde_json::{Value, json};
use verona_decision::{
    backend::{DecisionBackend, DecisionError},
    local::{LocalBackend, LocalConfig},
    question::{DecisionOption, DecisionQuestion, DecisionState, DecisionStateBuilder},
};
use verona_provider::http::{HttpClient, HttpConfig};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[test]
fn endpoints_are_checked_before_building_a_client() {
    let configured = |endpoint: &str| {
        serde_json::from_value::<LocalConfig>(json!({
            "endpoint": endpoint, "model": "classifier"
        }))
    };
    for url in [
        "http://private.example/chat",
        "https://example.org/proxy/chat",
    ] {
        assert_eq!(configured(url).unwrap().endpoint.as_str(), url);
    }
    for url in [
        "file:///private",
        "https://user:private@example.org/",
        "https://example.org/?private",
        "http://localhost/chat#private",
    ] {
        assert!(!configured(url).unwrap_err().to_string().contains("private"));
    }
}

fn backend(base: &str) -> LocalBackend {
    let config: LocalConfig = serde_json::from_value(json!({
        "endpoint": format!("{base}/private/v1/chat/completions"), "model":"fixture-classifier",
        "user_template":"{{ question }}\n{{ options }}\n{{ state }}", "system_prompt":"Pick one letter.",
        "chat_template_kwargs":{"enable_thinking":false}
    })).expect("fixture configuration");
    LocalBackend::new(
        config,
        HttpClient::new(HttpConfig::default()).expect("HTTP client"),
    )
    .expect("local backend")
}

#[tokio::test]
async fn a_bad_prompt_template_is_named_by_kind_and_line_without_its_text() {
    // The server is never called.
    let templated = |template: &str| {
        let config = json!({
            "endpoint": "http://127.0.0.1:1/unused", "model": "fixture", "user_template": template
        });
        LocalBackend::new(
            serde_json::from_value(config).expect("fixture configuration"),
            HttpClient::new(HttpConfig::default()).expect("HTTP client"),
        )
    };
    let error = templated("{{ question }}\n{{ private private }}").unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid user prompt template: syntax error on line 2"
    );

    let backend = templated("{{ question }}\n\n{{ private }}").expect("a template that parses");
    let question = DecisionQuestion::yes_no("Continue?").unwrap();
    let error = backend
        .answer(&DecisionState::builder().build(), &[question])
        .await
        .unwrap_err();
    assert_eq!(
        error,
        DecisionError::Unsupported {
            message: "could not render the configured decision prompt: undefined value on line 3"
                .into()
        }
    );
}

fn token(t: &str, weight: f64) -> Value {
    json!({"token":t,"logprob":weight.ln()})
}
fn response(position: &Value) -> Value {
    json!({"choices":[{"index":0,"finish_reason":"length","logprobs":{"content":[position]}}]})
}

#[tokio::test]
async fn chat_requests_score_each_question_and_normalize_only_the_offered_options() {
    let server = MockServer::start().await;
    let pos = json!({"token":" A","logprob":0.3_f64.ln(),"top_logprobs":[
        token(" A", 0.3), token("B", 0.1), token("A", 0.1), token("unrelated", 0.5)
    ]});
    Mock::given(method("POST"))
        .and(path("/private/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response(&pos)))
        .expect(2)
        .mount(&server)
        .await;
    let model = backend(&server.uri());
    let questions = [
        DecisionQuestion::yes_no("Is the file present?").unwrap(),
        DecisionQuestion::choice(
            "Which step?",
            vec![
                DecisionOption::new("inspect", "Read the file"),
                DecisionOption::new("wait", "Wait for input"),
            ],
        )
        .unwrap(),
    ];
    let state = DecisionStateBuilder::new()
        .section("Observation", "A fixture file was created.")
        .build();
    let result = model.answer(&state, &questions).await.unwrap();
    assert_eq!(model.name(), "local/fixture-classifier");
    assert!(result.usage.cost_usd.is_none());
    assert_eq!(result.answers.len(), 2);
    assert_eq!(result.answers[0].top(), "yes");
    assert_eq!(result.answers[1].top(), "inspect");
    assert!((result.answers[1].confidence() - 0.8).abs() < 1e-12);
    for (i, req) in server.received_requests().await.unwrap().iter().enumerate() {
        let body: Value = req.body_json().unwrap();
        assert_eq!(body["model"], "fixture-classifier");
        assert_eq!(body["max_tokens"], 1);
        assert_eq!(body["logprobs"], true);
        assert_eq!(body["top_logprobs"], 20);
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(body["messages"][0]["content"], "Pick one letter.");
        let prompt = body["messages"][1]["content"].as_str().unwrap();
        assert!(prompt.contains(questions[i].instructions()));
        assert!(prompt.contains("A fixture file was created."));
        assert!(prompt.contains(if i == 0 {
            "B. no"
        } else {
            "A. inspect -- Read the file"
        }));
        assert!(!req.headers.contains_key("authorization"));
    }
}

#[tokio::test]
async fn missing_scores_and_invalid_responses_escalate_without_a_partial_batch() {
    let server = MockServer::start().await;
    let model = backend(&server.uri());
    let q = DecisionQuestion::yes_no("Continue?").unwrap();
    for body in [
        response(&json!({"token":"A","logprob":-0.3,"top_logprobs":[token("A",0.8)]})),
        response(&json!({"token":"B","logprob":-9999.0,"top_logprobs":[token("A",0.8)]})),
        response(&json!({"token":"B","logprob":1,"top_logprobs":[token("A",0.8)]})),
        json!({"choices":[{"message":{"content":"A"}}]}),
    ] {
        let _guard = Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        assert!(matches!(
            model
                .answer(&DecisionState::builder().build(), std::slice::from_ref(&q))
                .await,
            Err(DecisionError::InvalidResponse { .. })
        ));
    }
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503).set_body_string("sensitive local detail"))
        .expect(1)
        .mount(&server)
        .await;
    let err = model
        .answer(&DecisionState::builder().build(), &[q])
        .await
        .unwrap_err();
    assert!(matches!(err, DecisionError::Unavailable { .. }));
    assert!(!err.to_string().contains("sensitive local detail"));
}

#[tokio::test]
async fn empty_batches_and_too_many_options_do_not_send_a_request() {
    let server = MockServer::start().await;
    let model = backend(&server.uri());
    let state = DecisionState::builder().build();
    assert_eq!(model.answer(&state, &[]).await.unwrap().answers, []);
    let q = DecisionQuestion::choice(
        "Select",
        (0..21).map(|i| DecisionOption::new(i.to_string(), "")),
    )
    .unwrap();
    assert!(matches!(
        model.answer(&state, &[q]).await,
        Err(DecisionError::Unsupported { .. })
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_redirect_never_receives_the_decision_state() {
    let question = [DecisionQuestion::yes_no("Continue?").unwrap()];
    let errors = verona_testkit::redirect::refused(async |base: String| {
        backend(&base)
            .answer(&DecisionState::builder().build(), &question)
            .await
    })
    .await;
    for (status, error) in errors {
        assert!(matches!(error, DecisionError::Unavailable { .. }));
        assert!(error.to_string().contains(status.as_str()), "{error}");
    }
}
