//! Exercise the model inspection CLI with isolated configuration (#198).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary as a child process, with the parent's PATH"
)]

use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};
use verona_model::id::{IdGen, SessionId, SystemIdGen};

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "verona-models-test-{}",
            SystemIdGen.next_id::<SessionId>()
        ));
        fs::create_dir_all(root.join("project/.verona")).expect("project directory");
        fs::create_dir_all(root.join("home/config")).expect("user directory");
        Self(root)
    }

    fn models(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verona"));
        cmd.env_clear()
            .env("HOME", &self.0)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("VERONA_HOME", self.0.join("home"))
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")
            .arg("models")
            .arg("-C")
            .arg(self.0.join("project"))
            .args(args);
        cmd
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn output(command: &mut Command, code: i32) -> Output {
    let out = command.output().expect("run models");
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    out
}

fn json(command: &mut Command, code: i32) -> Value {
    serde_json::from_slice(&output(command.arg("--json"), code).stdout).expect("single JSON result")
}

#[test]
fn bundled_catalog_is_sorted_and_independent_of_configuration_or_credentials() {
    let project = Project::new();
    let results = json(
        project
            .models(&["list"])
            .env("VERONA_HOME", "invalid-relative-home"),
        0,
    );
    let models = results["models"].as_array().expect("models");
    assert_eq!(
        models.len(),
        verona_catalog::snapshot::bundled()
            .expect("bundled catalog")
            .len()
    );
    let ids: Vec<_> = models
        .iter()
        .map(|m| (m["provider"].as_str().unwrap(), m["id"].as_str().unwrap()))
        .collect();
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(ids.contains(&("anthropic", "claude-opus-5-5")));
    let human = output(&mut project.models(&["list"]), 0).stdout;
    assert!(
        String::from_utf8(human)
            .expect("list text")
            .contains("anthropic/claude-opus-5-5")
    );
}

#[test]
fn explains_every_skipped_provider_fallback_and_field_layer_in_both_formats() {
    let p = Project::new();
    fs::write(
        p.0.join("home/config/config.toml"),
        "[providers.anthropic.roles.main.params]\nmax_output_tokens = 1024\n",
    )
    .expect("user config");
    fs::write(p.0.join("project/.verona/config.toml"),"[roles.\"review.ops\"]\nfallback = 'main'\n[providers.anthropic.roles.main]\neffort = 'medium'\n").expect("project config");
    let args = [
        "resolve",
        "review.ops",
        "--explain",
        "-c",
        "providers.priority.global=['openai','anthropic']",
    ];
    let report = json(
        p.models(&args).env("ANTHROPIC_API_KEY", "fixture-secret"),
        0,
    );
    assert_eq!(report["served_by"], "main");
    assert_eq!(report["provider"], "anthropic");
    assert_eq!(report["settings"]["effort"], "medium");
    assert_eq!(report["settings"]["params"]["max_output_tokens"], 1024);
    let trace = report["trace"].as_array().expect("trace");
    assert!(trace.iter().any(|s| {
        s["step"] == "skip"
            && s["provider"] == "openai"
            && s["reason"]["detail"]
                .as_str()
                .unwrap()
                .contains("OPENAI_API_KEY")
    }));
    assert!(trace.iter().any(|s| s["step"] == "skip"
        && s["provider"] == "anthropic"
        && s["reason"]["reason"] == "no_preference"));
    assert!(
        trace
            .iter()
            .any(|s| s["step"] == "fallback" && s["from"] == "review.ops" && s["to"] == "main")
    );
    let sources = &report["sources"];
    for (key, layer) in [
        ("providers.priority.global", "flags"),
        ("providers.anthropic.roles.main.model", "default"),
        ("providers.anthropic.roles.main.effort", "project"),
        (
            "providers.anthropic.roles.main.params.max_output_tokens",
            "user",
        ),
    ] {
        assert_eq!(sources[key]["layer"], layer);
    }
    assert!(!report.to_string().contains("fixture-secret"));
    let text =
        String::from_utf8(output(p.models(&args).env("ANTHROPIC_API_KEY", "fixture"), 0).stdout)
            .expect("text");
    assert!(
        text.contains("skip openai: unavailable")
            && text.contains("fall back from review.ops to main")
    );
    assert!(text.contains("providers.anthropic.roles.main.effort = \"medium\" [project]"));
}

#[test]
fn missing_key_and_unknown_role_produce_an_explanation_and_exit_one() {
    let p = Project::new();
    fs::write(
        p.0.join("home/config/config.toml"),
        "[credentials.anthropic]\nenv = ['WORK_KEY']\n",
    )
    .expect("host config");
    let report = json(&mut p.models(&["resolve", "main", "--explain"]), 1);
    assert!(
        report["error"]
            .as_str()
            .expect("resolution error")
            .contains("main")
    );
    assert!(report["trace"].as_array().expect("trace").iter().any(|s| {
        s["provider"] == "anthropic"
            && s["reason"]["detail"]
                .as_str()
                .unwrap_or("")
                .contains("WORK_KEY")
    }));
    let roles = json(&mut p.models(&["roles"]), 0);
    assert!(roles["roles"]["main"]["resolution"]["error"].is_string());
    assert!(roles["roles"]["title"]["definition"]["description"].is_string());
    let unknown = json(&mut p.models(&["resolve", "unknown-role", "--explain"]), 1);
    assert!(unknown["error"].as_str().unwrap().contains("unknown-role"));
    assert_eq!(unknown["trace"], serde_json::json!([]));
    assert!(
        !p.0.join("home/data").exists(),
        "model inspection must not create a session"
    );
}

#[test]
fn project_credential_helpers_do_not_run_and_invalid_role_settings_are_json_errors() {
    let p = Project::new();
    let marker = p.0.join("helper-ran");
    let file = p.0.join("project/.verona/config.toml");
    fs::write(
        &file,
        format!(
            "[credentials.anthropic]\nhelper = ['touch', '{}']\n",
            marker.display()
        ),
    )
    .expect("project helpers");
    let _ = json(&mut p.models(&["resolve", "main", "--explain"]), 1);
    assert!(!marker.exists());
    fs::write(file, "[roles.missing]\nfallback = 'other-role'\n").expect("invalid fallback");
    let failure = json(&mut p.models(&["roles"]), 1);
    assert!(failure["error"].as_str().unwrap().contains("other-role"));
}

#[test]
fn both_available_transports_follow_priority_and_skip_an_invalid_endpoint() {
    let project = Project::new();
    let args = [
        "resolve",
        "main",
        "--explain",
        "-c",
        "providers.priority.global=['openai','anthropic']",
    ];
    let report = json(
        project
            .models(&args)
            .env("OPENAI_API_KEY", "fixture-o")
            .env("ANTHROPIC_API_KEY", "fixture-a"),
        0,
    );
    assert_eq!(report["provider"], "openai");
    let fallback = json(
        project
            .models(&args)
            .env("OPENAI_API_KEY", "fixture-o")
            .env("ANTHROPIC_API_KEY", "fixture-a")
            .env("OPENAI_BASE_URL", "file:///fixture"),
        0,
    );
    assert_eq!(fallback["provider"], "anthropic");
    assert!(fallback["trace"].as_array().unwrap().iter().any(|step| {
        step["provider"] == "openai"
            && step["reason"]["detail"]
                .as_str()
                .is_some_and(|reason| reason.contains("transport settings"))
    }));
}

#[test]
fn malformed_host_credentials_keep_their_values_out_of_diagnostics() {
    let p = Project::new();
    let sensitive = "fixture-value-that-must-stay-private";
    fs::write(
        p.0.join("home/config/config.toml"),
        format!("[credentials.anthropic]\nenv = '{sensitive}'\n"),
    )
    .unwrap();
    for format in [&["--json"][..], &[]] {
        let out = output(p.models(&["resolve", "main"]).args(format), 1);
        let diagnostic = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(diagnostic.contains("invalid host credential configuration"));
        assert!(!diagnostic.contains(sensitive));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_changes_offline_listing_and_keeps_the_previous_version_after_failure() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let project = Project::new();
    let server = MockServer::start().await;
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "demo":{"models":{"new-offline-model":{"limit":{"context":9000,"output":500},"cost":{"input":3,"output":7}}}}
    }))).expect(1).mount(&server).await;
    let address = server.uri();
    let refresh = json(&mut project.models(&["refresh", "--source", &address]), 0);
    assert_eq!(refresh["source"], "fetched");
    assert_eq!(refresh["models"], 1);
    let fresh = json(
        &mut project.models(&["refresh", "--source", &address, "--if-older-than", "3600"]),
        0,
    );
    assert_eq!(fresh["source"], "cached");
    assert_eq!(fresh["version"], refresh["version"]);
    server.verify().await;
    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    output(&mut project.models(&["refresh", "--source", &address]), 1);
    let list = json(&mut project.models(&["list"]), 0);
    assert_eq!(list["models"][0]["id"], "new-offline-model");
}
