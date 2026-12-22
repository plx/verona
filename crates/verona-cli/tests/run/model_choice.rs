//! What `verona run` says when no provider can serve the role, with `--model`
//! (#1208) and without it (#1218).

use super::*;
use verona_catalog::snapshot::SNAPSHOT_CHANGED;

const UNKNOWN: &str = "no-such-model";
/// A model that the bundled catalog lists under OpenAI only.
const OPENAI_MODEL: &str = "gpt-6.2-astra";
/// The environment variable and id of each built-in provider.
const KEYS: [(&str, &str); 3] = [
    ("ANTHROPIC_API_KEY", "anthropic"),
    ("OPENAI_API_KEY", "openai"),
    ("GEMINI_API_KEY", "google"),
];

/// A run with `--model`. Only the Anthropic key is set.
fn run(fixture: &Fixture, model: &str) -> Command {
    let mut command = fixture.command("http://127.0.0.1:1");
    command.args(["--model", model, "Read the greeting."]);
    command
}

/// A run without `--model`. Only the Anthropic key is set.
fn run_configured(fixture: &Fixture, config: &[&str]) -> Command {
    let mut command = fixture.command("http://127.0.0.1:1");
    for value in config {
        command.args(["-c", value]);
    }
    command.arg("Read the greeting.");
    command
}

/// The error that a refused run prints.
async fn refusal(command: &mut Command) -> String {
    let output = command.output().await.expect("start verona");
    let error = String::from_utf8(output.stderr).expect("UTF-8 error");
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert_eq!(output.stdout, b"", "{error}");
    error
}

#[tokio::test]
async fn an_unknown_model_is_named_and_missing_keys_of_other_providers_are_not() {
    let fixture = Fixture::new();
    assert_eq!(
        refusal(&mut run(&fixture, UNKNOWN)).await,
        "verona run: the model catalog does not know `no-such-model`; \
         `verona models refresh` may add it\n"
    );
}

#[tokio::test]
async fn an_unknown_model_without_any_key_also_gives_every_missing_key() {
    let fixture = Fixture::new();
    let error = refusal(run(&fixture, UNKNOWN).env_remove("ANTHROPIC_API_KEY")).await;
    assert!(
        error.starts_with(
            "verona run: the model catalog does not know `no-such-model`; \
             `verona models refresh` may add it: "
        ),
        "{error}"
    );
    for (variable, provider) in KEYS {
        assert_eq!(error.matches(variable).count(), 1, "{error}");
        assert!(
            error.contains(&format!("{provider}: unavailable")),
            "{error}"
        );
    }
}

#[tokio::test]
async fn an_id_with_its_provider_is_answered_with_the_id_alone() {
    let fixture = Fixture::new();
    let qualified = format!("openai/{OPENAI_MODEL}");
    let error = "verona run: `--model` takes the id alone: pass `gpt-6.2-astra` \
                 instead of `openai/gpt-6.2-astra`\n";
    assert_eq!(refusal(&mut run(&fixture, &qualified)).await, error);
    assert_eq!(
        refusal(run(&fixture, &qualified).env_remove("ANTHROPIC_API_KEY")).await,
        error
    );
    // The catalog must have the id under that very provider.
    for unknown in [
        format!("openai/{UNKNOWN}"),
        format!("anthropic/{OPENAI_MODEL}"),
        format!("openai{OPENAI_MODEL}"),
    ] {
        assert_eq!(
            refusal(&mut run(&fixture, &unknown)).await,
            format!(
                "verona run: the model catalog does not know `{unknown}`; \
                 `verona models refresh` may add it\n"
            )
        );
    }
    // A refreshed catalog also lists gateways that Verona has no transport
    // for, whose own ids have this form.
    refresh_with(&fixture, &qualified).await;
    assert_eq!(refusal(&mut run(&fixture, &qualified)).await, error);
}

#[tokio::test]
async fn an_id_that_a_configured_provider_offers_with_a_slash_is_not_taken_for_a_provider() {
    let fixture = Fixture::new();
    let qualified = format!("openai/{OPENAI_MODEL}");
    lab(&fixture, &qualified, r#"["anthropic"]"#);
    assert_eq!(
        refusal(&mut run(&fixture, &qualified)).await,
        "verona run: no provider in the priority order of role `main` offers \
         `openai/gpt-6.2-astra`; the model catalog lists it under lab\n"
    );
}

#[tokio::test]
async fn a_known_model_without_its_provider_key_gives_only_that_provider() {
    let fixture = Fixture::new();
    let error = refusal(&mut run(&fixture, OPENAI_MODEL)).await;
    assert!(
        error.starts_with(
            "verona run: no provider can serve `gpt-6.2-astra` for role `main`: \
             openai: unavailable (no credentials for provider `openai`"
        ),
        "{error}"
    );
    assert_eq!(error.matches("OPENAI_API_KEY").count(), 1, "{error}");
    for absent in ["anthropic", "google", "GEMINI_API_KEY", "models refresh"] {
        assert!(!error.contains(absent), "{absent}: {error}");
    }
}

/// Register `lab`, which needs no key and offers `model` without tool calls,
/// which `main` requires. `priority` is the provider order.
fn lab(fixture: &Fixture, model: &str, priority: &str) {
    let config = fixture.root.join("home/config");
    std::fs::create_dir_all(&config).expect("create host directory");
    std::fs::write(
        config.join("config.toml"),
        format!(
            r#"
[chat_completions.lab]
base_url = "http://127.0.0.1:1/v1"
auth = "none"

[chat_completions.lab.models."{model}"]
context_window = 256000
output_limit = 4096

[providers.priority]
global = {priority}
"#
        ),
    )
    .expect("write host settings");
}

#[tokio::test]
async fn each_provider_that_has_the_model_gives_its_own_reason_in_priority_order() {
    let fixture = Fixture::new();
    // Role resolution ignores a repeated provider, and so does the error.
    lab(
        &fixture,
        OPENAI_MODEL,
        r#"["anthropic", "openai", "google", "lab", "openai"]"#,
    );
    let error = refusal(&mut run(&fixture, OPENAI_MODEL)).await;
    let openai = error.find("openai: unavailable (no credentials");
    let lab = error.find("lab: gpt-6.2-astra has no tool calls");
    assert!(openai.is_some() && openai < lab, "{error}");
    assert_eq!(error.matches("openai: ").count(), 1, "{error}");
    for absent in ["anthropic", "google"] {
        assert!(!error.contains(absent), "{absent}: {error}");
    }
}

#[tokio::test]
async fn a_model_known_only_outside_the_priority_order_gives_the_providers_that_have_it() {
    let fixture = Fixture::new();
    lab(&fixture, OPENAI_MODEL, r#"["anthropic"]"#);
    let error = "verona run: no provider in the priority order of role `main` offers \
                 `gpt-6.2-astra`; the model catalog lists it under lab, openai";
    assert_eq!(
        refusal(&mut run(&fixture, OPENAI_MODEL)).await,
        format!("{error}\n")
    );
    let without_key = refusal(run(&fixture, OPENAI_MODEL).env_remove("ANTHROPIC_API_KEY")).await;
    assert!(
        without_key.starts_with(&format!("{error}: ")) && without_key.contains("ANTHROPIC_API_KEY"),
        "{without_key}"
    );
}

/// Refresh the catalog from a feed that also has `model` under a provider
/// that Verona has no transport for.
async fn refresh_with(fixture: &Fixture, model: &str) {
    let mut feed: Value = serde_json::from_str(verona_catalog::snapshot::SNAPSHOT_JSON).unwrap();
    let mut entry = feed["openai"]["models"][OPENAI_MODEL].clone();
    entry["id"] = json!(model);
    feed["elsewhere"] = json!({"id": "elsewhere", "models": {model: entry}});
    serve::catalog_resume::refresh(
        fixture.subcommand("http://127.0.0.1:1", "models"),
        &MockServer::start().await,
        feed,
    )
    .await;
}

#[tokio::test]
async fn a_model_listed_only_under_providers_without_a_transport_is_not_blamed_on_the_priority_order()
 {
    let fixture = Fixture::new();
    refresh_with(&fixture, UNKNOWN).await;
    let error = "verona run: the model catalog lists `no-such-model` only under providers that \
                 Verona has no transport for; `verona models refresh` may add it under another";
    assert_eq!(
        refusal(&mut run(&fixture, UNKNOWN)).await,
        format!("{error}\n")
    );
    let without_key = refusal(run(&fixture, UNKNOWN).env_remove("ANTHROPIC_API_KEY")).await;
    assert!(
        without_key.starts_with(&format!("{error}: ")) && without_key.contains("ANTHROPIC_API_KEY"),
        "{without_key}"
    );
}

#[tokio::test]
async fn an_undefined_role_or_an_empty_priority_order_is_not_blamed_on_the_model() {
    let fixture = Fixture::new();
    assert_eq!(
        refusal(run(&fixture, OPENAI_MODEL).args(["--role", "typo"])).await,
        "verona run: role `typo` is not defined\n"
    );
    lab(&fixture, OPENAI_MODEL, "[]");
    assert_eq!(
        refusal(&mut run(&fixture, OPENAI_MODEL)).await,
        "verona run: no provider in priority order for role main\n"
    );
}

#[tokio::test]
async fn an_unknown_configured_model_is_named_beside_the_keys_that_other_providers_lack() {
    let fixture = Fixture::new();
    let model = r#"providers.anthropic.roles.main.model="no-such-model""#;
    let error = refusal(&mut run_configured(&fixture, &[model])).await;
    let unknown = "verona run: no provider can serve role `main` or its fallbacks: \
                   anthropic: no-such-model is not in the catalog, so requirements \
                   cannot be checked";
    let openai = "; openai: unavailable (no credentials for provider `openai`";
    assert!(error.starts_with(&format!("{unknown}{openai}")), "{error}");
    let keys = KEYS.map(|(variable, _)| error.matches(variable).count());
    assert_eq!(keys, [0, 1, 1], "{error}");

    // Only the providers in the priority order were tried.
    let order = r#"providers.priority.global=["anthropic"]"#;
    assert_eq!(
        refusal(&mut run_configured(&fixture, &[model, order])).await,
        format!("{unknown}\n")
    );
}

#[tokio::test]
async fn a_missing_key_is_left_out_when_the_provider_could_not_serve_the_role_with_one() {
    let fixture = Fixture::new();
    let error = refusal(
        run_configured(
            &fixture,
            &[
                "roles.reviewer.requirements={tools=true}",
                r#"providers.anthropic.roles.reviewer.model="claude-opus-5-5""#,
                r#"providers.google.roles.reviewer.model="no-such-model""#,
            ],
        )
        .args(["--role", "reviewer"])
        .env_remove("ANTHROPIC_API_KEY"),
    )
    .await;
    // A key for OpenAI or Google would not help.
    let keys = KEYS.map(|(variable, _)| error.matches(variable).count());
    assert_eq!(keys, [1, 0, 0], "{error}");
    assert!(
        error.ends_with(
            "; openai: no preference for this role; google: no-such-model is not \
             in the catalog, so requirements cannot be checked\n"
        ),
        "{error}"
    );
}

#[tokio::test]
async fn a_role_with_a_fallback_gives_each_reason_once_and_names_the_fallback() {
    let fixture = Fixture::new();
    let error = refusal(
        run_configured(
            &fixture,
            &[
                r#"providers.anthropic.roles.child.model="no-such-model""#,
                r#"providers.anthropic.roles.main.model="nor-this-one""#,
            ],
        )
        .args(["--role", "child"]),
    )
    .await;
    let child = error.find("fallbacks: anthropic: no-such-model is not in the catalog");
    let main = error.find("; anthropic for role `main`: nor-this-one is not in the catalog");
    assert!(child.is_some() && child < main, "{error}");
    // Both roles need the same two keys.
    let keys = KEYS.map(|(variable, _)| error.matches(variable).count());
    assert_eq!(keys, [0, 1, 1], "{error}");
}

#[tokio::test]
async fn without_a_model_an_undefined_role_or_an_empty_priority_order_is_the_only_error() {
    let fixture = Fixture::new();
    let undefined = "verona run: role `typo` is not defined\n";
    let typo = || {
        let mut command = run_configured(&fixture, &[]);
        command.args(["--role", "typo"]);
        command
    };
    assert_eq!(refusal(&mut typo()).await, undefined);
    assert_eq!(
        refusal(typo().env_remove("ANTHROPIC_API_KEY")).await,
        undefined
    );
    assert_eq!(
        refusal(&mut run_configured(
            &fixture,
            &["providers.priority.global=[]"]
        ))
        .await,
        "verona run: no provider in priority order for role main\n"
    );
}

const NEW_MODEL: &str = "claude-opus-5-6";
const NEW_MAIN: &str = r#"providers.anthropic.roles.main.model="claude-opus-5-6""#;

#[tokio::test]
async fn a_catalog_saved_before_an_upgrade_does_not_hide_a_model_that_the_upgrade_brought() {
    let fixture = Fixture::new();
    saved_catalog::save(
        &fixture.root.join("home"),
        &saved_catalog::feed_without("anthropic", NEW_MODEL).to_string(),
        saved_catalog::OLDER,
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let output = fixture
        .command(&server.uri())
        .args(["-c", NEW_MAIN, "Read the greeting."])
        .output()
        .await
        .expect("start verona");
    assert!(output.status.success(), "{output:?}");
    let requests = server.received_requests().await.expect("requests");
    let body: Value = requests[0].body_json().expect("JSON request");
    assert_eq!(body["model"], NEW_MODEL);
}

#[tokio::test]
async fn a_model_missing_beside_a_saved_catalog_comes_with_the_advice_to_refresh() {
    let fixture = Fixture::new();
    let home = fixture.root.join("home");
    let order = r#"providers.priority.global=["anthropic"]"#;
    let error = |model: &str| {
        format!(
            "verona run: no provider can serve role `main` or its fallbacks: \
             anthropic: {model} is not in the catalog, so requirements cannot be \
             checked; `verona models refresh` may add a model that the catalog lacks\n"
        )
    };
    // The saved catalog is in use and lacks a model that the bundled one has.
    let feed = saved_catalog::feed_without("anthropic", NEW_MODEL).to_string();
    saved_catalog::save(&home, &feed, SNAPSHOT_CHANGED);
    assert_eq!(
        refusal(&mut run_configured(&fixture, &[NEW_MAIN, order])).await,
        error(NEW_MODEL)
    );
    // A refresh would not supply a missing key for a model that the catalog has.
    let listed = r#"providers.anthropic.roles.main.model="claude-opus-5-5""#;
    let without_key =
        refusal(run_configured(&fixture, &[listed, order]).env_remove("ANTHROPIC_API_KEY")).await;
    assert!(
        without_key.contains("ANTHROPIC_API_KEY") && !without_key.contains("models refresh"),
        "{without_key}"
    );
    // Only a saved catalog that was passed over has the model.
    let feed = feed.replace("claude-opus-5-5", UNKNOWN);
    saved_catalog::save(&home, &feed, saved_catalog::OLDER);
    let model = r#"providers.anthropic.roles.main.model="no-such-model""#;
    assert_eq!(
        refusal(&mut run_configured(&fixture, &[model, order])).await,
        error(UNKNOWN)
    );
}

#[tokio::test]
async fn a_resumed_session_gets_no_advice_to_refresh_since_it_keeps_its_catalog() {
    let fixture = Fixture::new();
    saved_catalog::save(
        &fixture.root.join("home"),
        verona_catalog::snapshot::SNAPSHOT_JSON,
        SNAPSHOT_CHANGED,
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let start = || {
        let mut command = fixture.command(&server.uri());
        command.args(["-c", r#"providers.priority.global=["anthropic","openai"]"#]);
        command.args(["-c", r#"providers.openai.roles.main.model="no-such-model""#]);
        command.args(["Read the greeting.", "--output-format", "json"]);
        command
    };
    let output = start().output().await.expect("start verona");
    assert!(output.status.success(), "{output:?}");
    let run: Value = serde_json::from_slice(&output.stdout).expect("JSON result");
    let session = run["session"].as_str().expect("session id");
    let mut resume = fixture.subcommand(&server.uri(), "sessions");
    resume.args(["resume", session, "--prompt", "Again."]);

    // Without a key for Anthropic, only the unknown model is left.
    let unknown =
        "; openai: no-such-model is not in the catalog, so requirements cannot be checked";
    let fresh = refusal(start().env_remove("ANTHROPIC_API_KEY")).await;
    assert!(
        fresh.ends_with(&format!(
            "{unknown}; `verona models refresh` may add a model that the catalog lacks\n"
        )),
        "{fresh}"
    );
    let resumed = refusal(resume.env_remove("ANTHROPIC_API_KEY")).await;
    assert!(resumed.ends_with(&format!("{unknown}\n")), "{resumed}");
}
