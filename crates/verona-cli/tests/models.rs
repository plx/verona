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

#[path = "fixtures/hostile.rs"]
mod hostile;
#[path = "fixtures/saved_catalog.rs"]
mod saved_catalog;

/// A temporary directory for one test, removed on drop.
struct Project {
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("project/.verona")).expect("project directory");
        fs::create_dir_all(root.join("home/config")).expect("user directory");
        Self { root, _dir: dir }
    }

    fn models(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(verona_testkit::binary_path!("verona"));
        cmd.env_clear()
            .env("HOME", &self.root)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("VERONA_HOME", self.root.join("home"))
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")
            .arg("models")
            .arg("-C")
            .arg(self.root.join("project"))
            .args(args);
        cmd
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
fn without_a_home_directory_the_bundled_catalog_is_listed_in_order() {
    let project = Project::new();
    // A relative HOME gives no home directory.
    let results = json(
        project
            .models(&["list"])
            .env_remove("VERONA_HOME")
            .env("HOME", "relative/home"),
        0,
    );
    assert_eq!(results["catalog"]["source"], "bundled");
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
fn a_relative_verona_home_is_an_error_in_each_view_that_reads_the_settings() {
    const ERROR: &str = "VERONA_HOME must be an absolute path, got \"relative/home\"";
    let p = Project::new();
    for args in [&["list"][..], &["roles"], &["resolve", "main"]] {
        let command = || {
            let mut command = p.models(args);
            command.env("VERONA_HOME", "relative/home");
            command
        };
        let text = output(&mut command(), 1);
        assert_eq!(text.stdout, b"", "{args:?}");
        assert_eq!(
            String::from_utf8(text.stderr).expect("error text"),
            format!("verona models: {ERROR}\n"),
            "{args:?}"
        );
        let report = output(command().arg("--json"), 1);
        assert_eq!(report.stderr, b"", "{args:?}");
        let report: Value = serde_json::from_slice(&report.stdout).expect("single JSON result");
        assert_eq!(report, serde_json::json!({"error": ERROR}), "{args:?}");
    }
}

#[test]
fn explains_every_skipped_provider_fallback_and_field_layer_in_both_formats() {
    let p = Project::new();
    fs::write(
        p.root.join("home/config/config.toml"),
        "[providers.anthropic.roles.main.params]\nmax_output_tokens = 1024\n",
    )
    .expect("user config");
    fs::write(p.root.join("project/.verona/config.toml"),"[roles.\"review.ops\"]\nfallback = 'main'\n[providers.anthropic.roles.main]\neffort = 'medium'\n").expect("project config");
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
fn explain_shows_the_model_that_a_data_policy_rules_out_and_who_set_the_policy() {
    let p = Project::new();
    fs::write(
        p.root.join("home/config/config.toml"),
        "[providers.anthropic.data_policy]\nretention = 'zero'\n",
    )
    .expect("user config");
    let args = ["resolve", "main", "--explain"];
    let resolve = || {
        let mut command = p.models(&args);
        command.env("ANTHROPIC_API_KEY", "fixture");
        command
    };
    let report = json(&mut resolve(), 0);
    assert_eq!(report["provider"], "anthropic");
    assert_eq!(report["model"], "claude-opus-5-5");
    assert_eq!(report["settings"]["effort"], "high");
    let trace = report["trace"].as_array().expect("trace");
    let step = trace
        .iter()
        .find(|step| step["step"] == "substitute")
        .expect("a substitute step");
    assert_eq!(step["model"], "claude-opus-5-5");
    assert_eq!(step["reason"]["reason"], "data_retention");
    assert_eq!(step["reason"]["model"], "claude-opus-5-6");
    assert_eq!(step["reason"]["needs"]["secs"], 30 * 24 * 60 * 60);
    let key = "providers.anthropic.data_policy.retention";
    assert_eq!(report["sources"][key]["value"], "zero");
    assert_eq!(report["sources"][key]["layer"], "user");

    let text = String::from_utf8(output(&mut resolve(), 0).stdout).expect("text");
    assert!(
        text.contains(
            "try anthropic/claude-opus-5-5 instead: claude-opus-5-6 needs 30-day data retention"
        ),
        "{text}"
    );
    assert!(text.contains(&format!("{key} = \"zero\" [user]")), "{text}");
}

#[test]
fn missing_key_and_unknown_role_produce_an_explanation_and_exit_one() {
    let p = Project::new();
    fs::write(
        p.root.join("home/config/config.toml"),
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
        !p.root.join("home/data").exists(),
        "model inspection must not create a session"
    );
}

#[test]
fn project_credential_helpers_do_not_run_and_invalid_role_settings_are_json_errors() {
    let p = Project::new();
    let marker = p.root.join("helper-ran");
    let file = p.root.join("project/.verona/config.toml");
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
    let error = failure["error"].as_str().unwrap();
    let expected = "config.toml:2:1 (project layer): key `roles.missing.fallback`: \
                    role `missing` falls back to a role that is not defined";
    assert!(error.ends_with(expected), "{error}");
}

#[test]
fn discovery_rejects_invalid_roots_during_argument_parsing_without_echo() {
    let p = Project::new();
    for root in [
        "https://private@localhost/v1",
        "http://localhost/v1?token=private",
        "http://remote.invalid/private",
        "http://127.0.0.1/private",
        "--private",
    ] {
        let out = output(
            &mut p.models(&["discover", "--server", "ollama", "--base-url", root]),
            2,
        );
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains("--base-url"), "{stderr}");
        assert!(!stderr.contains("private"), "{stderr}");
        assert_eq!(out.stdout, b"");
    }
}

#[test]
fn invalid_chat_roots_name_the_host_key_and_keep_values_private() {
    let p = Project::new();
    for (profile, root) in [
        ("", "https://user:private@example.org"),
        ("", "http://localhost/v1?private"),
        ("profile='ollama'", "https://remote.invalid/private"),
        ("profile='llama-cpp'", "http://localhost/private"),
    ] {
        fs::write(
            p.root.join("home/config/config.toml"),
            format!("[chat_completions.lab]\nbase_url='{root}'\n{profile}\n"),
        )
        .unwrap();
        let failure = json(&mut p.models(&["resolve", "main"]), 1);
        let reason = failure["error"].as_str().unwrap();
        assert!(reason.contains("chat_completions.lab.base_url"), "{reason}");
        assert!(!reason.contains("private"), "{reason}");
    }
}

/// A value with the right type that breaks another rule is named like one with
/// the wrong type: by its key and its place (#791).
#[test]
fn an_unusable_chat_entry_is_named_with_its_location() {
    let p = Project::new();
    let file = p.root.join("home/config/config.toml");
    let good = "[chat_completions.good]\nbase_url='http://localhost/v1'\n";
    for (entry, line, key, reason) in [
        (
            "[chat_completions.openai]\nbase_url='http://localhost/v1'\n",
            3,
            "chat_completions.openai",
            "reserved provider name",
        ),
        (
            "[chat_completions.'my lab']\nbase_url='http://localhost/v1'\n",
            3,
            "chat_completions.\"my lab\"",
            "invalid Chat Completions provider name",
        ),
        (
            "[chat_completions.lab]\nbase_url='http://localhost/v1'\n\
             headers={cookie='private'}\n",
            5,
            "chat_completions.lab.headers",
            "invalid or reserved Chat Completions header",
        ),
        (
            "[chat_completions.lab]\nbase_url='http://localhost/v1'\n\
             [chat_completions.lab.models.'a:b']\ncontext_window=4096\n",
            5,
            "chat_completions.lab.models.\"a:b\"",
            "missing output_limit",
        ),
        (
            "[chat_completions.lab]\nbase_url='http://localhost/v1'\n\
             [chat_completions.lab.models.small]\ncontext_window=8\noutput_limit=9\n",
            5,
            "chat_completions.lab.models.small",
            "invalid model id or token limits",
        ),
    ] {
        fs::write(&file, format!("{good}{entry}")).unwrap();
        let failure = json(&mut p.models(&["resolve", "main"]), 1);
        let error = failure["error"].as_str().unwrap();
        assert!(
            error.starts_with(&format!("{}:{line}:", file.display())),
            "{error}"
        );
        assert!(
            error.ends_with(&format!(" (user layer): key `{key}`: {reason}")),
            "{error}"
        );
        assert!(!error.contains("private"), "{error}");
    }
    // A `-c` argument holds the whole entry, so its text stays out.
    fs::remove_file(&file).unwrap();
    let entry = "chat_completions.lab={base_url='http://localhost/v1',headers={cookie='private'}}";
    let failure = json(&mut p.models(&["resolve", "main", "-c", entry]), 1);
    assert_eq!(
        failure["error"],
        "command-line overrides (flags layer): key `chat_completions.lab.headers`: \
         invalid or reserved Chat Completions header"
    );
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
            .env("OPENAI_BASE_URL", "https://user:private@example.org/v1"),
        0,
    );
    assert_eq!(fallback["provider"], "anthropic");
    assert!(fallback["trace"].as_array().unwrap().iter().any(|step| {
        step["provider"] == "openai"
            && step["reason"]["detail"].as_str().is_some_and(|reason| {
                reason.contains("OPENAI_BASE_URL")
                    && reason.contains("must not include a user name or password")
            })
    }));
    assert!(!fallback.to_string().contains("private"));
}

#[test]
fn malformed_host_credentials_keep_their_values_out_of_diagnostics() {
    let p = Project::new();
    let sensitive = "fixture-value-that-must-stay-private";
    fs::write(
        p.root.join("home/config/config.toml"),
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
        assert!(
            diagnostic.contains(
                "config.toml:2:1 (user layer): key `credentials.anthropic.env`: \
                 invalid credential source settings"
            ),
            "{diagnostic}"
        );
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

#[tokio::test(flavor = "multi_thread")]
async fn a_name_in_a_refused_feed_cannot_add_a_line_to_the_error_of_refresh() {
    use hostile::{NAME, SHOWN, printed};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let project = Project::new();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({NAME:{"models":{NAME:{"kind":NAME}}}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let out = output(
        &mut project.models(&["refresh", "--source", &server.uri()]),
        1,
    );
    assert_eq!(printed(out.stdout), "");
    let shown = printed(out.stderr);
    let expected = format!("model {SHOWN}/{SHOWN} is invalid: unknown variant `{SHOWN}`");
    assert!(shown.contains(&expected), "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_body_of_a_failed_refresh_cannot_add_a_line_to_the_error() {
    use hostile::{NAME, SHOWN, printed};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let project = Project::new();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404).set_body_string(NAME))
        .expect(1)
        .mount(&server)
        .await;
    let out = output(
        &mut project.models(&["refresh", "--source", &server.uri()]),
        1,
    );
    assert_eq!(printed(out.stdout), "");
    assert_eq!(
        printed(out.stderr),
        format!("verona models: HTTP 404 Not Found: {SHOWN}\n")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_follows_a_mirror_that_redirects() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let project = Project::new();
    let mirror = MockServer::start().await;
    let storage = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", storage.uri()))
        .expect(1)
        .mount(&mirror)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "demo":{"models":{"moved-model":{"limit":{"context":9000,"output":500}}}}
        })))
        .expect(1)
        .mount(&storage)
        .await;
    let refresh = json(
        &mut project.models(&["refresh", "--source", &mirror.uri()]),
        0,
    );
    assert_eq!(refresh["source"], "fetched");
    assert_eq!(refresh["models"], 1);
}

#[test]
fn each_view_says_which_catalog_it_uses_and_why_it_passed_over_a_saved_one() {
    let project = Project::new();
    let home = project.root.join("home");
    // No role names this model by default, so every role still resolves.
    let feed = saved_catalog::feed_without("anthropic", "claude-fable-5-2").to_string();
    let bundled = format!(
        "verona models: using the bundled model catalog of {}",
        verona_catalog::snapshot::SNAPSHOT_DATE
    );
    let check = |source: &str, passed_over: Option<&str>, note: &str| {
        for view in [&["list"][..], &["roles"], &["resolve", "main"]] {
            let mut command = project.models(view);
            command.env("ANTHROPIC_API_KEY", "fixture");
            let human = output(&mut command, 0);
            assert_eq!(
                String::from_utf8(human.stderr).unwrap(),
                format!("{note}\n")
            );
            let out = output(command.arg("--json"), 0);
            assert!(out.stderr.is_empty(), "{out:?}");
            let report: Value = serde_json::from_slice(&out.stdout).expect("single JSON result");
            assert_eq!(
                report["catalog"],
                serde_json::json!({"source": source, "passed_over": passed_over, "overrides": null}),
                "{view:?}"
            );
        }
    };
    check("bundled", None, &bundled);
    saved_catalog::save(&home, &feed, verona_catalog::snapshot::SNAPSHOT_CHANGED);
    check(
        "cached",
        None,
        "verona models: using the saved model catalog",
    );
    for (text, at, reason) in [
        (&*feed, saved_catalog::OLDER, "older than the bundled one"),
        (
            "{",
            verona_catalog::snapshot::SNAPSHOT_CHANGED,
            "catalog JSON is invalid: EOF while parsing an object at line 1 column 1",
        ),
    ] {
        saved_catalog::save(&home, text, at);
        let note = format!("{bundled}. Passed over the saved one: {reason}");
        check("bundled", Some(reason), &note);
    }
}

#[test]
fn a_role_whose_model_the_saved_catalog_lacks_comes_with_the_advice_to_refresh() {
    let project = Project::new();
    let feed = saved_catalog::feed_without("anthropic", "claude-opus-5-6").to_string();
    saved_catalog::save(
        &project.root.join("home"),
        &feed,
        verona_catalog::snapshot::SNAPSHOT_CHANGED,
    );
    let mut resolve = project.models(&[
        "resolve",
        "main",
        "-c",
        "providers.anthropic.roles.main.model=claude-opus-5-6",
    ]);
    let report = json(resolve.env("ANTHROPIC_API_KEY", "fixture"), 1);
    assert_eq!(
        report["error"],
        "no provider can serve role `main` or its fallbacks; \
         `verona models refresh` may add a model that the catalog lacks"
    );
}

#[test]
fn a_name_in_a_checkout_or_a_saved_catalog_cannot_control_the_terminal() {
    use hostile::{NAME, SHOWN, printed};
    use verona_types::escape::Escaped;

    let project = Project::new();
    let settings = "[roles.NAME]\ndescription = NAME\n[roles.other]\nfallback = NAME\n\
                    [providers.anthropic.roles.NAME]\nmodel = NAME\nparams = { NAME = NAME }\n\
                    [providers.priority]\nglobal = [NAME, 'anthropic']\n"
        .replace("NAME", &serde_json::json!(NAME).to_string());
    fs::write(project.root.join("project/.verona/config.toml"), settings).unwrap();
    let mut feed = saved_catalog::feed_without("anthropic", "claude-fable-5-2");
    feed["anthropic"]["models"]["claude-opus-5-5"]["name"] = NAME.into();
    let save = |feed: &Value| {
        saved_catalog::save(
            &project.root.join("home"),
            &feed.to_string(),
            verona_catalog::snapshot::SNAPSHOT_CHANGED,
        );
    };
    save(&feed);
    let text = |args: &[&str], code| {
        let out = output(
            project.models(args).env("ANTHROPIC_API_KEY", "fixture"),
            code,
        );
        printed(out.stderr);
        printed(out.stdout)
    };
    let json = |args: &[&str], code| -> Value {
        serde_json::from_str(&text(&[args, &["--json"]].concat(), code)).expect("one JSON result")
    };

    let list = text(&["list"], 0);
    let row = format!("anthropic/claude-opus-5-5  {SHOWN}  (");
    assert!(list.contains(&row), "{list}");
    let list = json(&["list"], 0);
    let mut models = list["models"].as_array().unwrap().iter();
    assert!(models.any(|model| model["name"] == NAME));

    let roles = text(&["roles"], 0);
    let resolved = format!("\n{SHOWN}: anthropic/{SHOWN}\n  {SHOWN}\n");
    let fallback = format!("\nother: anthropic/{SHOWN} (via {SHOWN})\n");
    // The key is TOML and the value is JSON.
    let value = Escaped::line(serde_json::json!(NAME));
    let source = format!("\n  providers.anthropic.roles.\"{SHOWN}\".model = {value} [project]\n");
    for row in [&resolved, &fallback, &source] {
        assert!(roles.contains(row), "{row}{roles}");
    }
    let roles = json(&["roles"], 0);
    let role = &roles["roles"][NAME];
    assert_eq!(role["definition"]["description"], NAME);
    assert_eq!(role["resolution"]["served_by"], NAME);
    assert_eq!(role["resolution"]["model"], NAME);
    assert_eq!(role["resolution"]["settings"]["params"][NAME], NAME);

    let explained = text(&["resolve", NAME, "--explain"], 0);
    for row in [
        format!("{SHOWN}: anthropic/{SHOWN}\n"),
        format!("\nrole {SHOWN} (llm, requires "),
        format!("try [{SHOWN}, anthropic]"),
        format!("\n  skip {SHOWN}: "),
        format!("\n  select anthropic/{SHOWN} for {SHOWN} ("),
        source,
    ] {
        assert!(explained.contains(&row), "{row}\n{explained}");
    }
    let explained = json(&["resolve", NAME, "--explain"], 0);
    assert_eq!(explained["role"], NAME);
    assert_eq!(explained["trace"][0]["providers"][0], NAME);

    let unserved = ["resolve", NAME, "-c", "providers.priority.global=['none']"];
    let error = format!("no provider can serve role `{SHOWN}` or its fallbacks");
    assert!(text(&unserved, 1).starts_with(&format!("{SHOWN}: {error}")));
    let report = json(&unserved, 1);
    assert!(report["error"].as_str().unwrap().starts_with(&error));

    // The reason for passing over a saved catalog can name one of its models.
    feed["anthropic"]["models"][NAME] = 1.into();
    save(&feed);
    let out = output(&mut project.models(&["list"]), 0);
    let reason = format!("model anthropic/{SHOWN} is invalid: ");
    let shown = printed(out.stderr);
    assert!(shown.contains(&reason), "{shown}");
}
