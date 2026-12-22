//! What `verona run --model` says when no provider can serve the model (#1208).

use super::*;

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

/// Register `lab`, which needs no key and offers [`OPENAI_MODEL`] without
/// tool calls, which `main` requires. `priority` is the provider order.
fn lab(fixture: &Fixture, priority: &str) {
    let config = fixture.root.join("home/config");
    std::fs::create_dir_all(&config).expect("create host directory");
    std::fs::write(
        config.join("config.toml"),
        format!(
            r#"
[chat_completions.lab]
base_url = "http://127.0.0.1:1/v1"
auth = "none"

[chat_completions.lab.models."{OPENAI_MODEL}"]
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
    lab(&fixture, r#"["anthropic"]"#);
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

#[tokio::test]
async fn a_model_listed_only_under_providers_without_a_transport_is_not_blamed_on_the_priority_order()
 {
    let fixture = Fixture::new();
    // A refreshed catalog lists every provider in the feed.
    let mut feed: Value = serde_json::from_str(verona_catalog::snapshot::SNAPSHOT_JSON).unwrap();
    let mut model = feed["openai"]["models"][OPENAI_MODEL].clone();
    model["id"] = json!(UNKNOWN);
    feed["elsewhere"] = json!({"id": "elsewhere", "models": {UNKNOWN: model}});
    serve::catalog_resume::refresh(
        fixture.subcommand("http://127.0.0.1:1", "models"),
        &MockServer::start().await,
        feed,
    )
    .await;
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
    lab(&fixture, "[]");
    assert_eq!(
        refusal(&mut run(&fixture, OPENAI_MODEL)).await,
        "verona run: no provider in priority order for role main\n"
    );
}
