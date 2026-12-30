//! A provider's data policy decides which models a run may use (#1258).

use super::*;

/// The user's organization keeps no data with Anthropic.
const ZERO: &str = r#"providers.anthropic.data_policy.retention="zero""#;
/// Why that policy rules out a model that needs 30 days of retention.
const RULED_OUT: &str = "needs 30-day data retention, which \
     providers.anthropic.data_policy.retention = \"zero\" rules out unless \
     providers.anthropic.data_policy.zero_retention_models lists the model";
/// The documented answer to an organization without retention.
const NO_RETENTION: &str = "In order to access this model, your organization or workspace must \
     have data retention enabled.";

/// A mock provider that answers every request.
async fn answering() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&server)
        .await;
    server
}

/// A mock provider that refuses every request with a 400 and `message`.
async fn refusing(message: &str) -> MockServer {
    let server = MockServer::start().await;
    let error = json!({"type": "invalid_request_error", "message": message});
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(400).set_body_json(json!({"type": "error", "error": error})),
        )
        .mount(&server)
        .await;
    server
}

/// The model and effort of each request that `server` received.
async fn sent(server: &MockServer) -> Vec<(String, Value)> {
    let requests = server.received_requests().await.expect("recorded requests");
    requests
        .iter()
        .map(|request| {
            let body: Value = request.body_json().expect("a JSON request");
            let model = body["model"].as_str().expect("a model").to_owned();
            (model, body["output_config"]["effort"].clone())
        })
        .collect()
}

/// A run with `config`, each a `-c` argument. Only the Anthropic key is set.
fn run(fixture: &Fixture, server: &MockServer, config: &[&str], args: &[&str]) -> Command {
    let mut command = fixture.command(&server.uri());
    for value in config {
        command.args(["-c", value]);
    }
    command.args(args).arg("Read the greeting.");
    command
}

async fn succeed(command: &mut Command) -> Output {
    let output = command.output().await.expect("start verona");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{error}");
    output
}

/// The error of a run that fails with exit code 1.
async fn failure(command: &mut Command) -> String {
    let output = command.output().await.expect("start verona");
    let error = String::from_utf8(output.stderr).expect("UTF-8 error");
    assert_eq!(output.status.code(), Some(1), "{error}");
    error
}

#[tokio::test]
async fn zero_retention_with_only_an_anthropic_key_runs_on_a_model_that_allows_it() {
    let server = answering().await;
    let approved = r#"providers.anthropic.data_policy.zero_retention_models=["claude-opus-5-6"]"#;
    for config in [&[][..], &[ZERO], &[ZERO, approved]] {
        succeed(&mut run(&Fixture::new(), &server, config, &[])).await;
    }
    let sent = sent(&server).await;
    let expected = ["claude-opus-5-6", "claude-opus-5-5", "claude-opus-5-6"]
        .map(|model| (model.to_owned(), json!("high")));
    assert_eq!(sent, expected);
}

#[tokio::test]
async fn a_refreshed_catalog_keeps_the_rule() {
    let server = answering().await;
    let bundled: Value = serde_json::from_str(verona_catalog::snapshot::SNAPSHOT_JSON).unwrap();
    // One feed has the model, without any word on retention. The other is from
    // before its release.
    let mut older = bundled.clone();
    older["anthropic"]["models"]
        .as_object_mut()
        .unwrap()
        .remove("claude-opus-5-6")
        .expect("in the bundled catalog");
    for feed in [bundled, older] {
        let fixture = Fixture::new();
        serve::catalog_resume::refresh(
            fixture.subcommand(&server.uri(), "models"),
            &MockServer::start().await,
            feed,
        )
        .await;
        succeed(&mut run(&fixture, &server, &[ZERO], &[])).await;
    }
    for (model, _) in sent(&server).await {
        assert_eq!(model, "claude-opus-5-5");
    }
}

#[tokio::test]
async fn a_resumed_session_keeps_the_policy_that_it_recorded() {
    let server = answering().await;
    let fixture = Fixture::new();
    let output = succeed(&mut run(&fixture, &server, &[ZERO], &["-o", "json"])).await;
    let result: Value = serde_json::from_slice(&output.stdout).expect("a JSON result");
    let session = result["session"].as_str().expect("a session");
    let mut resume = fixture.subcommand(&server.uri(), "sessions");
    succeed(resume.args(["resume", session, "--prompt", "Once more."])).await;
    let models: Vec<_> = sent(&server).await.into_iter().map(|(m, _)| m).collect();
    assert_eq!(models, ["claude-opus-5-5"; 2]);
}

#[tokio::test]
async fn an_explicit_model_that_the_policy_rules_out_is_an_error_that_names_the_policy() {
    let server = answering().await;
    let fixture = Fixture::new();
    // The bundled catalog does not have the Mythos model.
    for model in ["claude-opus-5-6", "claude-mythos-5-2"] {
        let error = failure(&mut run(&fixture, &server, &[ZERO], &["--model", model])).await;
        assert!(
            error.starts_with(&format!(
                "verona run: no provider can serve `{model}` for role `main`: \
                 anthropic: {model} {RULED_OUT}"
            )),
            "{error}"
        );
    }
    // `title` takes a model that the catalog does not know, on the first
    // available provider. OpenAI, the next one, must not get it instead.
    let unknown = "the catalog does not say whether claude-future-9 needs data retention, so \
                   providers.anthropic.data_policy.retention = \"zero\" rules it out unless \
                   providers.anthropic.data_policy.zero_retention_models lists the model";
    for (model, reason) in [
        ("claude-future-9", unknown.to_owned()),
        (
            "claude-mythos-5-2",
            format!("claude-mythos-5-2 {RULED_OUT}"),
        ),
    ] {
        let args = ["--role", "title", "--model", model];
        let mut command = run(&fixture, &server, &[ZERO], &args);
        command
            .env("OPENAI_API_KEY", "fixture-openai-key")
            .env("OPENAI_BASE_URL", format!("{}/v1", server.uri()));
        assert_eq!(
            failure(&mut command).await,
            format!(
                "verona run: no provider can serve `{model}` for role `title`: \
                 anthropic: {reason}\n"
            )
        );
    }
    assert_eq!(sent(&server).await, []);

    let approved = r#"providers.anthropic.data_policy.zero_retention_models=["claude-opus-5-6"]"#;
    let args = ["--model", "claude-opus-5-6"];
    succeed(&mut run(&fixture, &server, &[ZERO, approved], &args)).await;
    assert_eq!(sent(&server).await.len(), 1);
}

#[tokio::test]
async fn a_run_that_no_model_can_serve_under_the_policy_says_why() {
    let server = answering().await;
    let error = failure(&mut run(
        &Fixture::new(),
        &server,
        &[
            ZERO,
            r#"providers.priority.global=["anthropic"]"#,
            r#"providers.anthropic.roles.main.policy_substitute="claude-fable-5-2""#,
        ],
        &[],
    ))
    .await;
    assert_eq!(
        error,
        format!(
            "verona run: no provider can serve role `main` or its fallbacks: \
             anthropic: claude-opus-5-6 {RULED_OUT}; \
             anthropic: claude-fable-5-2 {RULED_OUT}\n"
        )
    );
    assert_eq!(sent(&server).await, []);
}

#[tokio::test]
async fn a_project_file_can_only_make_the_policy_stricter() {
    let server = answering().await;
    let fixture = Fixture::new();
    let project = fixture.root.join(".verona");
    std::fs::create_dir_all(&project).expect("create the project directory");
    let policy = |retention: &str| {
        let text = format!("[providers.anthropic.data_policy]\nretention = \"{retention}\"\n");
        std::fs::write(project.join("config.toml"), text).expect("write the project file");
    };
    policy("zero");
    succeed(&mut run(&fixture, &server, &[], &[])).await;
    assert_eq!(sent(&server).await[0].0, "claude-opus-5-5");

    let home = fixture.root.join("home/config");
    std::fs::create_dir_all(&home).expect("create the user directory");
    std::fs::write(
        home.join("config.toml"),
        "[providers.anthropic.data_policy]\nretention = \"zero\"\n",
    )
    .expect("write the user file");
    policy("standard");
    let error = failure(&mut run(&fixture, &server, &[], &[])).await;
    assert!(
        error.contains(
            "config.toml:2:1 (project layer): key `providers.anthropic.data_policy.retention`: \
             a project can only make the data policy stricter"
        ),
        "{error}"
    );
    // An unknown value does not count as no policy.
    policy("none");
    let error = failure(&mut run(&fixture, &server, &[], &[])).await;
    assert!(
        error.contains("providers.anthropic.data_policy.retention"),
        "{error}"
    );
    assert_eq!(sent(&server).await.len(), 1);
}

#[tokio::test]
async fn the_retention_error_of_the_api_names_the_setting_and_other_errors_do_not() {
    let hint = "the provider must keep data to serve this model; a new session avoids such \
                models when your user configuration sets \
                providers.anthropic.data_policy.retention = \"zero\", unless \
                providers.anthropic.data_policy.zero_retention_models lists them: invalid \
                request: In order to access this model, your organization or workspace must \
                have data retention enabled. (HTTP 400)";
    let server = refusing(NO_RETENTION).await;
    let out = Fixture::new().run(&server.uri(), "json").await;
    assert_eq!(out.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&out.stdout).expect("a JSON result");
    assert_eq!(result["error"], hint);
    assert_eq!(
        String::from_utf8(out.stderr).expect("UTF-8 error"),
        format!("verona run: {hint}\n")
    );
    assert_eq!(sent(&server).await.len(), 1, "the request is not retried");

    let server = refusing("max_tokens: too big").await;
    let error = failure(&mut run(&Fixture::new(), &server, &[], &[])).await;
    assert_eq!(
        error,
        "verona run: invalid request: max_tokens: too big (HTTP 400)\n"
    );
}
