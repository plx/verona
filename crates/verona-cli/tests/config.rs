//! Layer precedence, value inspection and offline validation through the CLI (#193).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary as a child process, with the parent's PATH, and join the thread that reads its output"
)]

use serde_json::{Value, json};
use std::{fs, path::PathBuf, process::Command};
use verona_testkit::checkout::config_root;
#[cfg(unix)]
use verona_testkit::executable::write_executable;

#[path = "config/escapes.rs"]
mod escapes;
#[path = "fixtures/hostile.rs"]
mod hostile;
#[path = "fixtures/permission_rules.rs"]
mod permission_rules;
#[path = "config/sections.rs"]
mod sections;

/// A temporary directory for one test, removed on drop.
struct Project {
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("work/.verona")).expect("create project");
        // A temporary directory may itself be inside a checkout.
        fs::create_dir(root.join("work").join(verona_types::layout::GIT_MARKER))
            .expect("isolate project discovery");
        fs::create_dir_all(root.join("home/config")).expect("create user config");
        Self { root, _dir: dir }
    }

    fn run(&self, args: &[&str]) -> Command {
        let mut cmd = self.command("config");
        cmd.args(args);
        cmd
    }

    fn command(&self, name: &str) -> Command {
        let mut cmd = Command::new(verona_testkit::binary_path!("verona"));
        cmd.env_clear()
            .env("HOME", &self.root)
            .env("VERONA_HOME", self.root.join("home"))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .arg(name)
            .arg("-C")
            .arg(self.root.join("work"));
        cmd
    }

    fn write(&self, file: &str, text: &str) {
        fs::write(self.root.join(file), text).expect("write fixture");
    }

    /// Replaces a file that a running `verona config watch` reads. A plain
    /// write empties the file first, and the watcher reports an empty file
    /// that lasts for two of its samples (#1524).
    fn replace(&self, file: &str, text: &str) {
        let new = format!("{file}.new");
        self.write(&new, text);
        fs::rename(self.root.join(new), self.root.join(file)).expect("replace fixture");
    }

    fn trust(&self) {
        verona_permissions::trust::WorkspaceTrust::new(
            &verona_config::paths::StorageLayout::under_home(self.root.join("home")),
            &config_root(&self.root.join("work")),
        )
        .unwrap()
        .decide(true)
        .unwrap();
    }

    #[cfg(unix)]
    fn marker_program(&self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        write_executable(&path, "#!/bin/sh\n: > \"$0.ran\"\nexit 1\n").unwrap();
        path
    }

    fn validate_mcp(&self, expected_error: Option<&str>) {
        for json in [true, false] {
            let mut cmd = self.run(&["validate"]);
            if json {
                cmd.arg("--json");
            }
            let result = cmd.output().unwrap();
            let stdout = String::from_utf8(result.stdout).unwrap();
            let stderr = String::from_utf8(result.stderr).unwrap();
            assert!(!stdout.contains("private-sentinel") && !stderr.contains("private-sentinel"));
            assert_eq!(
                result.status.code(),
                Some(i32::from(expected_error.is_some())),
                "{stdout} {stderr}"
            );
            if json {
                let value: Value = serde_json::from_str(&stdout).unwrap();
                assert_eq!(value["valid"], expected_error.is_none());
            }
            if let Some(label) = expected_error {
                assert!(
                    stdout.contains(label) || stderr.contains(label),
                    "{stdout} {stderr}"
                );
            }
        }
    }
}

#[test]
fn validate_mcp_checks_active_native_declarations_without_running_helpers() {
    let project = Project::new();
    let marker = project.root.join("executed");
    let config = |server: &str| {
        project.write(
            "home/config/config.toml",
            &format!(
                "[credentials.anthropic]\nenv=['PRIVATE_ALIAS']\nhelper=['touch', '{0}']\n\
             [mcp.servers.notes]\n{server}\n",
                marker.display()
            ),
        );
    };
    config("command='private-sentinel'\nenabled='no'");
    project.validate_mcp(Some("notes"));
    config("enabled=true\nargs=['private-sentinel']");
    project.validate_mcp(Some("notes"));
    // Without a part of a transport, it can belong to a server of another project.
    config("enabled=true");
    project.validate_mcp(None);
    config("url='https://example.org'\ncommand='private-sentinel'");
    project.validate_mcp(Some("notes"));
    config(&format!("command='touch'\nargs=['{}']", marker.display()));
    project.validate_mcp(None);
    assert!(!marker.exists());
}

#[test]
fn validate_mcp_obeys_trust_import_order_overrides_and_compatibility_switches() {
    let project = Project::new();
    let manifest = "work/.mcp.json";
    let host = "home/config/config.toml";
    let local = "work/.verona/config.toml";
    project.validate_mcp(None);
    project.write(manifest, "private-sentinel");
    project.write(
        local,
        "[mcp.servers.checkout]\ncommand='private-sentinel'\nenabled='no'",
    );
    project.validate_mcp(None);
    project.trust();
    project.validate_mcp(Some(".mcp.json"));
    project.write(manifest, r#"{"mcpServers":{}}"#);
    project.validate_mcp(Some("checkout"));
    project.write(local, "");
    project.write(manifest, r#"{"private-sentinel":{}}"#);
    project.validate_mcp(Some(".mcp.json"));
    project.write(
        manifest,
        r#"{"mcpServers":{"imported":{"url":"private-sentinel"}}}"#,
    );
    project.validate_mcp(Some("imported"));
    project.write(host, "[mcp.servers.imported]\nenabled=false");
    project.validate_mcp(None);
    project.write(".claude.json", "private-sentinel");
    project.validate_mcp(Some(".claude.json"));
    project.write(host, "[instructions.sources]\nclaude=false");
    project.write(local, "[instructions.sources]\nclaude=true");
    project.validate_mcp(None);
}

fn output(cmd: &mut Command, status: i32) -> String {
    let out = cmd.output().expect("execute CLI");
    assert_eq!(out.status.code(), Some(status), "{out:?}");
    String::from_utf8(out.stdout).expect("UTF-8")
}

fn report(cmd: &mut Command, status: i32) -> Value {
    serde_json::from_str(&output(cmd.arg("--json"), status)).expect("one JSON result")
}

#[test]
fn rejected_credentials_keep_the_key_and_location_without_the_value() {
    for key in ["credentials", "credentials.lab", "credentials.lab.helper"] {
        check_rejected_value(key, "private-sentinel");
    }
}

#[test]
fn rejected_urls_keep_the_key_and_location_without_the_override_value() {
    for key in [
        r#"chat_completions."local.dev".base_url"#,
        "web_search.searxng_url",
        "decision.local.endpoint",
    ] {
        check_rejected_value(key, "https://fixture:private-sentinel@example.invalid/v1");
    }
}

#[test]
fn validation_names_an_unknown_override_without_its_value() {
    let project = Project::new();
    let invalid = |key: &str| format!("command-line overrides (flags layer): key `{key}`: ");
    let unknown = "command-line overrides (flags layer): unknown configuration key `mystery`";
    for (setting, status, expected) in [
        ("mystery=private-sentinel", 0, unknown.to_owned()),
        ("mystery.inner=private-sentinel", 0, unknown.to_owned()),
        (
            "profiles.lab.mystery=private-sentinel",
            0,
            unknown.to_owned(),
        ),
        (
            "providers.anthropic.mystery=private-sentinel",
            1,
            invalid("providers.anthropic.mystery"),
        ),
        // The key names the list for a key inside it.
        (
            "decision.rules=[{mystery='private-sentinel'}]",
            1,
            invalid("decision.rules") + "unknown field `mystery`",
        ),
        // The key above it is known, but takes no table.
        (
            "lsp.tools.mystery=private-sentinel",
            1,
            invalid("lsp.tools"),
        ),
        (
            "providers.priority.global=[{mystery='private-sentinel'}]",
            1,
            invalid("providers.priority.global"),
        ),
        // Another key in the same argument has the wrong value.
        (
            "lsp.servers.x={command=['a'], mystery='private-sentinel'}",
            1,
            invalid("lsp.servers.x.command"),
        ),
        (
            "profiles={lab={mystery='private-sentinel'}, other=1}",
            1,
            invalid("profiles.other"),
        ),
        ("profile.mystery=private-sentinel", 1, invalid("profile")),
        (
            "permissions.rules.mystery=private-sentinel",
            1,
            "reading permissions.rules from command-line overrides (flags layer): ".to_owned(),
        ),
        (
            "profiles.lab.profiles.mystery=private-sentinel",
            1,
            invalid("profiles.lab.profiles"),
        ),
    ] {
        check_override(&project, setting, status, &expected);
    }
}

/// These sections accepted an unknown key, or a value in place of a table,
/// without a message (#1228).
#[test]
fn validation_names_an_unknown_override_in_a_section_read_key_by_key() {
    let project = Project::new();
    let invalid = |key: &str| format!("command-line overrides (flags layer): key `{key}`: ");
    let unknown = |key: &str| {
        format!("command-line overrides (flags layer): unknown configuration key `{key}`")
    };
    for (setting, status, expected) in [
        (
            "checks.mystery=private-sentinel",
            0,
            unknown("checks.mystery"),
        ),
        (
            "prompt_cache={anthropic_ttl='1h', mystery='private-sentinel'}",
            0,
            unknown("prompt_cache.mystery"),
        ),
        (
            "mcp={servers={}, mystery='private-sentinel'}",
            0,
            unknown("mcp.mystery"),
        ),
        (
            "permissions.denny=['private-sentinel']",
            1,
            invalid("permissions.denny") + "unknown key, expected one of `rules`, `deny`, ",
        ),
        (
            "permissions.default_mode=private-sentinel",
            1,
            invalid("permissions.default_mode") + "expected one of `plan`, ",
        ),
        (
            "decision.subq.mystery=private-sentinel",
            1,
            invalid("decision.subq.mystery") + "unknown field `mystery`",
        ),
        (
            "decision.jev.mystery=private-sentinel",
            1,
            invalid("decision.jev.mystery") + "unknown field `mystery`",
        ),
        (
            "decision.subq=private-sentinel",
            1,
            invalid("decision.subq") + "invalid value, expected a table",
        ),
        (
            "decision.jev=private-sentinel",
            1,
            invalid("decision.jev") + "invalid value, expected a table",
        ),
    ] {
        check_override(&project, setting, status, &expected);
    }
}

/// These sections have a table that takes any value, which can be a token
/// (#1253, #1267).
#[test]
fn validation_leaves_out_every_value_of_a_section_with_a_free_form_table() {
    let project = Project::new();
    let params = "params={token='private-sentinel'}";
    let table = "invalid value, expected a table";
    for (key, value, at_fault, problem) in [
        ("roles.x", format!("{{{params}"), "roles.x", table),
        (
            "roles.x",
            format!("{{kind='private-sentinel', {params}}}"),
            "roles.x.kind",
            "invalid value, expected `llm` or `decision`",
        ),
        (
            "roles.x",
            format!("{{fallback='y', {params}}}"),
            "roles.x.fallback",
            "role `x` falls back to a role that is not defined",
        ),
        (
            "providers.x.default",
            format!("{{model=1, {params}}}"),
            "providers.x.default.model",
            "invalid value, expected a string",
        ),
        (
            "providers.x",
            format!("{{default={{{params}}}}}"),
            "providers.x.default",
            "missing field `model`",
        ),
        (
            "lsp.servers.x",
            "{settings={token='private-sentinel'}}".to_owned(),
            "lsp.servers.x",
            "missing field `command`",
        ),
    ] {
        check_free_form(&project, key, &value, at_fault, problem);
    }
    check_override(
        &project,
        "profiles.lab={lsp={servers={x={settings={token='private-sentinel'}}}}",
        1,
        "command-line overrides (flags layer): key `profiles.lab`: expected a profile table",
    );
}

/// `chat_template_kwargs` takes any value, and each table has its own reader
/// (#1267).
#[test]
fn validation_leaves_out_every_value_of_the_decision_section() {
    let project = Project::new();
    let local =
        "endpoint='https://h/v1', model='m', chat_template_kwargs={token='private-sentinel'}";
    let point = "policy_id='pol_a@1', backend='b', prompt_version='1', timeout_ms=1";
    let table = "invalid value, expected a table";
    for (key, value, at_fault, problem) in [
        (
            "decision.points.a",
            format!("{{{point}, policy={{mode='private-sentinel', threshold=1}}}}"),
            "decision.points.a.policy.mode",
            "invalid value, expected one of `replace`, `cascade`, `assist`, `guard`, `trigger`",
        ),
        (
            "decision.points.a",
            format!("{{{point}, policy={{mode='assist', threshold=7}}}}"),
            "decision.points.a.policy.threshold",
            "invalid value, expected a number from 0 to 1",
        ),
        (
            "decision.shadow",
            "{revision=['private-sentinel']}".to_owned(),
            "decision.shadow.revision",
            "invalid value, expected a string",
        ),
        (
            "decision.rules",
            "[{question='(private-sentinel'}]".to_owned(),
            "decision.rules",
            "invalid value, expected a valid regular expression (unclosed group)",
        ),
        (
            "decision.local",
            format!("{{{local}"),
            "decision.local",
            table,
        ),
        (
            "decision.local",
            format!("{{{local}, calibration_temperature='private-sentinel'}}"),
            "decision.local.calibration_temperature",
            "invalid value, expected f64",
        ),
        (
            "decision.subq",
            "{max_attempts='private-sentinel'}".to_owned(),
            "decision.subq.max_attempts",
            "invalid value, expected u32",
        ),
        (
            "decision.jev",
            "{timeout_ms='private-sentinel'}".to_owned(),
            "decision.jev.timeout_ms",
            "invalid value, expected a whole number of milliseconds from 1 to 60000",
        ),
    ] {
        check_free_form(&project, key, &value, at_fault, problem);
    }
}

/// Validates with `key` set to `value` in a `-c` argument, a variable and a
/// file. Each error names its source, `at_fault` and `problem`, without the
/// value.
fn check_free_form(project: &Project, key: &str, value: &str, at_fault: &str, problem: &str) {
    let check = |command: &mut Command, source: &str| {
        let out = command.output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{key}={value}: {out:?}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        let expected = format!("{source} layer): key `{at_fault}`: {problem}");
        assert!(stderr.trim_end().ends_with(&expected), "{stderr}");
        assert!(out.stdout.is_empty(), "{key}={value}: {stderr}");
        assert!(!stderr.contains("private-sentinel"), "{stderr}");
    };
    check(
        project
            .run(&["validate", "-c"])
            .arg(format!("{key}={value}")),
        "command-line overrides (flags",
    );
    let variable = format!("VERONA_{}", key.replace('.', "__").to_uppercase());
    check(
        project.run(&["validate"]).env(&variable, value),
        &format!("environment variable {variable} (env"),
    );
    // Without its closing brace, a `-c` argument or a variable is one string
    // that holds the table. A file without it does not load at all.
    if value.matches('{').count() == value.matches('}').count() {
        let file = "home/config/config.toml";
        project.write(file, &format!("{key} = {value}\n"));
        check(&mut project.run(&["validate"]), "(user");
        project.write(file, "");
    }
}

/// Validates with `setting` as text and JSON. `expected` appears once, and
/// the value on neither stream.
fn check_override(project: &Project, setting: &str, status: i32, expected: &str) {
    for json in [false, true] {
        let mut cmd = project.run(&["validate"]);
        if setting.starts_with("profiles") {
            cmd.args(["-c", "profile=lab"]);
        }
        cmd.args(["-c", setting]);
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(status), "{setting}: {out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        if json {
            let report: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(report["valid"], status == 0, "{setting}: {report}");
        }
        let printed = format!("{stdout}{stderr}");
        assert_eq!(printed.matches(expected).count(), 1, "{printed}");
        assert!(!printed.contains("private-sentinel"), "{printed}");
    }
}

/// A misspelled `deny` or `ask` list would leave a session with fewer
/// restrictions than its settings hold (#1228).
#[test]
fn an_unknown_permission_key_stops_a_run_from_every_source() {
    let table = "[permissions]\ndenny=['private-sentinel']\n";
    let profile = "[profiles.lab.permissions]\ndenny=['private-sentinel']\n";
    let setting = "permissions.denny=['private-sentinel']";
    for (file, text, layer) in [
        ("home/config/config.toml", table, "user"),
        ("home/config/config.toml", profile, "user"),
        ("work/.verona/config.toml", table, "project"),
        ("work/.verona/config.local.toml", table, "local"),
        ("", setting, "flags"),
        ("", setting, "env"),
    ] {
        let project = Project::new();
        if !file.is_empty() {
            project.write(file, text);
        }
        let prepare = |command: &mut Command| {
            match layer {
                "flags" => command.args(["-c", text]),
                "env" => command.env("VERONA_PERMISSIONS__DENNY", "['private-sentinel']"),
                _ if text == profile => command.args(["-c", "profile=lab"]),
                _ => command,
            };
        };
        let source = match layer {
            "flags" => "command-line overrides".to_owned(),
            "env" => "environment variable VERONA_PERMISSIONS__DENNY".to_owned(),
            // The start of the path depends on how the platform resolves
            // a temporary directory.
            _ => format!("{file}:2:1"),
        };
        let expected = format!(
            "{source} ({layer} layer): key `permissions.denny`: unknown key, expected one of \
             `rules`, `deny`, `ask`, `allow`, `default_mode`, `approval_timeout_ms`, `skill_grants`"
        );
        let mut validate = project.run(&["validate"]);
        prepare(&mut validate);
        let mut run = project.command("run");
        prepare(&mut run);
        // The run stops before it can send a request to this address.
        run.env("ANTHROPIC_API_KEY", "fixture")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")
            .arg("Hello");
        for mut command in [validate, run] {
            let out = command.output().unwrap();
            assert_eq!(out.status.code(), Some(1), "{layer}: {out:?}");
            assert!(out.stdout.is_empty(), "{layer}: {out:?}");
            let stderr = String::from_utf8(out.stderr).unwrap();
            assert!(stderr.trim_end().ends_with(&expected), "{layer}: {stderr}");
            assert!(!stderr.contains("private-sentinel"), "{stderr}");
        }
        // The person can still inspect the setting to correct it.
        let mut explain = project.run(&["explain", "permissions.denny"]);
        prepare(&mut explain);
        output(&mut explain, 0);
    }
}

fn check_rejected_value(key: &str, value: &str) {
    let project = Project::new();
    project.write(
        "home/config/config.toml",
        &format!("# host\n{key}='{value}'\n"),
    );
    let setting = format!("{key}={value}");
    for (args, location) in [
        (&["validate"][..], "config.toml:2:"),
        (&["validate", "-c", setting.as_str()][..], "command-line"),
    ] {
        for json in [false, true] {
            let mut cmd = project.run(args);
            if json {
                cmd.arg("--json");
            }
            let out = cmd.output().unwrap();
            assert_eq!(out.status.code(), Some(1), "expected rejection of {key}");
            let stdout = String::from_utf8(out.stdout).unwrap();
            let stderr = String::from_utf8(out.stderr).unwrap();
            assert!(!stdout.contains("private-sentinel") && !stderr.contains("private-sentinel"));
            let message = if json {
                let failure = serde_json::from_str::<Value>(&stdout).unwrap();
                failure["error"].as_str().unwrap().to_owned()
            } else {
                stderr
            };
            assert!(message.contains(key), "{message}");
            assert!(message.contains(location), "{message}");
        }
    }
}

#[test]
fn validation_rejects_an_enabled_host_sandbox_without_a_worker() {
    let p = Project::new();
    p.write(
        "home/config/config.toml",
        "# host\nsandbox.enabled = true\n",
    );
    p.write("work/.verona/config.toml", "sandbox.enabled = false\n");
    let failure = report(&mut p.run(&["validate"]), 1);
    assert_eq!(failure["valid"], false);
    let error = failure["error"].as_str().unwrap();
    assert!(error.contains("sandbox.worker"), "{error}");
    assert!(error.contains("config.toml:2:"), "{error}");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn validation_locates_the_sandbox_path_even_when_an_override_enables_it() {
    let p = Project::new();
    let missing = p.root.join("missing");
    for field in ["worker", "retry_write_root"] {
        let worker = if field == "worker" {
            &missing
        } else {
            &p.marker_program("worker")
        };
        p.write(
            "home/config/config.toml",
            &format!(
                "sandbox.worker = {}\nsandbox.retry_write_root = {}\n",
                json!(worker),
                json!(missing),
            ),
        );
        let failure = report(&mut p.run(&["validate", "-c", "sandbox.enabled=true"]), 1);
        let message = failure["error"].as_str().unwrap();
        let line = if field == "worker" { 1 } else { 2 };
        assert!(message.contains(&format!("sandbox.{field}")), "{message}");
        assert!(
            message.contains(&format!("config.toml:{line}:")),
            "{message}"
        );
    }
}

#[test]
fn validation_checks_unsandboxed_login_timeouts_only_on_unix() {
    let p = Project::new();
    for enabled in [true, false] {
        // On Unix startup parses this section before deciding whether to capture.
        p.write(
            "home/config/config.toml",
            &format!("login_environment.enabled = {enabled}\nlogin_environment.timeout_ms = 0\n"),
        );
        if cfg!(unix) {
            let failure = report(&mut p.run(&["validate"]), 1);
            assert_eq!(failure["valid"], false);
            let error = failure["error"].as_str().unwrap();
            assert!(error.contains("login_environment.timeout_ms"), "{error}");
            assert!(error.contains("config.toml:2:"), "{error}");
        } else {
            assert_eq!(report(&mut p.run(&["validate"]), 0)["valid"], true);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn validation_locates_the_bad_network_entry_in_a_merged_sandbox() {
    let p = Project::new();
    let worker = p.marker_program("worker");
    p.write(
        "home/config/config.toml",
        &format!(
            "sandbox.enabled = true\nsandbox.worker = {}\nsandbox.network.'BAD.example' = 'deny'\n",
            json!(worker)
        ),
    );
    let failure = report(
        &mut p.run(&["validate", "-c", r#"sandbox.network."ok.example"=deny"#]),
        1,
    );
    let message = failure["error"].as_str().unwrap();
    assert!(message.contains("sandbox.network"), "{message}");
    assert!(message.contains("config.toml:3:"), "{message}");
    assert!(!message.contains("BAD.example"), "{message}");
    assert!(!p.root.join("worker.ran").exists());
}

#[test]
fn validation_keeps_rejected_shell_and_search_values_out_of_diagnostics() {
    #[cfg(unix)]
    check_rejected_value("login_environment.timeout_ms", "private-sentinel");
    check_rejected_value("sandbox.enabled", "private-sentinel");
    check_rejected_value("web_search.hosted", "private-sentinel");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn validation_skips_login_settings_and_worker_probes_inside_the_sandbox() {
    let p = Project::new();
    let worker = p.marker_program("worker");
    p.write(
        "home/config/config.toml",
        &format!(
            "sandbox.enabled = true\nsandbox.worker = {}\nlogin_environment.timeout_ms = 0\n",
            toml::Value::String(worker.display().to_string())
        ),
    );
    assert_eq!(report(&mut p.run(&["validate"]), 0)["valid"], true);
    assert!(!p.root.join("worker.ran").exists());
}

#[tokio::test]
async fn validation_keeps_search_providers_and_host_programs_offline() {
    let p = Project::new();
    assert_eq!(report(&mut p.run(&["validate"]), 0)["valid"], true);
    p.trust();
    p.write(
        "work/.verona/config.toml",
        "sandbox.enabled = true\nlogin_environment.timeout_ms = 0\nweb_search.searxng_url = 'file:///private-sentinel'\n",
    );
    let server = wiremock::MockServer::start().await;
    let url = server.uri();
    let host = format!("login_environment.enabled = true\nmcp.servers.notes.url = '{url}/mcp'\n");
    #[cfg(unix)]
    let host = format!(
        "{host}credentials.openai.helper = [{}]\n",
        toml::Value::String(p.marker_program("helper").display().to_string())
    );
    #[cfg(unix)]
    let shell = p.marker_program("bash");
    for search in [
        "hosted = false",
        "hosted = true",
        &format!("searxng_url = '{url}/search'"),
    ] {
        p.write(
            "home/config/config.toml",
            &format!("{host}web_search.{search}\n"),
        );
        let mut cmd = p.run(&["validate"]);
        cmd.env("ANTHROPIC_API_KEY", "private-sentinel")
            .env("ANTHROPIC_BASE_URL", &url)
            .env("OPENAI_BASE_URL", &url)
            .env("GEMINI_BASE_URL", &url);
        #[cfg(unix)]
        cmd.env("SHELL", &shell);
        let valid = report(&mut cmd, 0);
        assert_eq!(valid["valid"], true);
        let warnings = valid["warnings"].to_string();
        for section in ["sandbox", "login_environment", "web_search"] {
            assert!(warnings.contains(&format!("host-only section [{section}] is ignored")));
        }
        assert!(!valid.to_string().contains("private-sentinel"));
    }
    assert!(!p.root.join("helper.ran").exists());
    assert!(!p.root.join("bash.ran").exists());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[test]
fn approval_assessments_validate_offline_without_an_execution_or_self_review_mode() {
    const HOST: &str = "home/config/config.toml";
    let project = Project::new();
    let point = r#"
[decision.points.approval_assessment]
policy_id = "pol_drawing.assessment@1"
policy = { mode = "assist", threshold = 0.95 }
backend = "rules"
prompt_version = "review-v1"
timeout_ms = 500
shadow = true
"#;
    let custom = point.replace(
        "points.approval_assessment]",
        "points.drawing]\npurpose = \"approval_assessment\"",
    );
    let role = custom.replace("backend = \"rules\"", "role = \"observer\"")
        + "\n[roles.observer]\nkind = \"decision\"\n";
    for valid in [point, &custom, &role] {
        project.write(HOST, valid);
        assert_eq!(report(&mut project.run(&["validate"]), 0)["valid"], true);
    }
    for invalid in [
        point.replace("shadow = true", "purpose = \"ordinary\""),
        point.replace("shadow = true", "shadow = false"),
        point.replace("assist", "guard"),
        custom.replace("assist", "replace"),
        custom.replace("shadow = true", "approve = true"),
        custom.replace(
            "threshold = 0.95",
            "threshold = 0.95, fallback = \"proposer\"",
        ),
        role.replace("assist", "cascade"),
        role + "fallback = \"proposer\"\n[roles.proposer]\nkind = \"llm\"\n",
    ] {
        project.write(HOST, &invalid);
        let result = report(&mut project.run(&["validate"]), 1);
        assert_eq!(result["valid"], false);
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty())
        );
    }
}

#[test]
fn explain_a_key_or_subtree_across_files_env_and_flags() {
    let p = Project::new();
    p.write("home/config/config.toml", "[sample]\nvalue = 1\n");
    p.write(
        "work/.verona/config.toml",
        "[sample]\nvalue = 2\n'with.dot' = false\n",
    );
    p.write("work/.verona/config.local.toml", "[sample]\nvalue = 3\n");
    let data = report(
        p.run(&["explain", "sample", "-c", "sample.value=5"])
            .env("VERONA_SAMPLE__VALUE", "4"),
        0,
    );
    let leaves = data["values"].as_array().unwrap();
    assert_eq!(leaves.len(), 2);
    let v = &leaves[0];
    assert_eq!(v["key"], "sample.value");
    assert_eq!(v["value"], 5);
    assert_eq!(v["effective"]["layer"], "flags");
    let history = v["overridden"].as_array().unwrap();
    assert_eq!(
        history
            .iter()
            .map(|v| v["layer"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["user", "project", "local", "env"]
    );
    assert_eq!(history[3]["variable"], "VERONA_SAMPLE__VALUE");
    assert!(
        history[1]["file"]
            .as_str()
            .unwrap()
            .ends_with(".verona/config.toml")
    );
    assert_eq!(history[1]["line"], 2);
    assert_eq!(history[1]["column"], 1);
    let explained = output(&mut p.run(&["explain", "sample.'with.dot'"]), 0);
    assert!(explained.contains("false"));
    assert!(explained.contains("config.toml:3:"));
    assert!(explained.contains("project layer"));
    let missing = report(&mut p.run(&["explain", "sample.missing"]), 1);
    assert!(missing["error"].as_str().unwrap().contains("unset"));
}

#[test]
fn variables_that_are_not_settings_stay_out_of_every_view() {
    let p = Project::new();
    p.write(
        "home/config/config.toml",
        "[credentials.lab]\nenv = ['VERONA_LAB_KEY']\n",
    );
    let run = |args: &[&str]| {
        let mut command = p.run(args);
        // What the sandbox worker sets for a command, and a provider key.
        command
            .env("VERONA_PROXY", "/run/egress-sentinel.sock")
            .env("VERONA_LAB_KEY", "key-sentinel");
        command
    };
    assert_eq!(report(&mut run(&["validate"]), 0)["warnings"], json!([]));
    assert_eq!(
        output(&mut run(&["validate"]), 0),
        "Configuration is valid.\n"
    );
    for key in ["proxy", "lab_key"] {
        let missing = report(&mut run(&["explain", key]), 1);
        assert_eq!(
            missing["error"],
            format!("configuration key {key} is unset")
        );
    }
    for args in [
        &["show"][..],
        &["show", "--json"],
        &["explain", "credentials"],
    ] {
        let shown = output(&mut run(args), 0);
        assert!(shown.contains("VERONA_LAB_KEY"), "{args:?}: {shown}");
        assert!(!shown.contains("sentinel"), "{args:?}: {shown}");
    }
}

#[test]
fn overrides_and_explain_accept_quoted_key_segments() {
    let p = Project::new();
    p.write(
        "work/.verona/config.toml",
        "[roles.\"my role\"]\nmodel = \"file\"\n",
    );
    let key = r#"roles."my role".model"#;
    let data = report(
        &mut p.run(&["explain", key, "-c", r#"roles."my role".model=x"#]),
        0,
    );
    assert_eq!(data["key"], key);
    let leaves = data["values"].as_array().unwrap();
    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0]["key"], key);
    assert_eq!(leaves[0]["value"], "x");
    assert_eq!(leaves[0]["effective"]["layer"], "flags");
    assert_eq!(leaves[0]["overridden"][0]["layer"], "project");
    assert_eq!(leaves[0]["overridden"][0]["line"], 2);

    // A diagnostic names the override with the key as the user wrote it,
    // trimmed, rather than as the key path displays it.
    p.write(
        "work/.verona/config.toml",
        "[roles.\"my role\"]\ndescription = \"d\"\n",
    );
    let flag = "editing.families.'gpt'=extreme";
    let spaced = flag.replace("'=", "' =");
    let invalid = report(&mut p.run(&["validate", "-c", &format!(" {spaced}")]), 1);
    let error = invalid["error"].as_str().unwrap();
    assert!(
        error.contains(&format!("command-line override `{flag}`")),
        "{error}"
    );

    for args in [&["explain", "a b"][..], &["explain", "a..b"]] {
        let out = p.run(args).output().expect("execute CLI");
        assert_eq!(out.status.code(), Some(2), "{args:?} {out:?}");
        assert_eq!(out.stdout, b"", "{args:?}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains("invalid key `"), "{args:?} {stderr}");
    }
}

#[test]
fn overrides_accept_equals_in_quoted_key_segments() {
    let p = Project::new();
    p.write(
        "work/.verona/config.toml",
        "[roles.\"a=b\"]\nmodel = \"file\"\n",
    );
    let key = r#"roles."a=b".model"#;
    let flag = r#"roles."a=b".model=x"#;
    let data = report(&mut p.run(&["explain", key, "-c", flag]), 0);
    assert_eq!(data["key"], key);
    let leaves = data["values"].as_array().unwrap();
    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0]["key"], key);
    assert_eq!(leaves[0]["value"], "x");
    assert_eq!(leaves[0]["effective"]["layer"], "flags");
    assert_eq!(leaves[0]["overridden"][0]["layer"], "project");

    // The value is everything after the `=` that ends the key.
    let shown = report(&mut p.run(&["show", "-c", "a.b=c=d", "-c", flag]), 0);
    assert_eq!(shown["a"]["b"], "c=d");
    assert_eq!(shown["roles"]["a=b"]["model"], "x");

    // `config explain` names the key of an override that it rejects.
    let rejected = report(&mut p.run(&["explain", key, "-c", "profiles.'a=b'=1"]), 1);
    assert_eq!(
        rejected["error"],
        "command-line overrides (flags layer): key `profiles.\"a=b\"`: expected a profile table"
    );

    // A quoted `=` with no `=` after the key is still a usage error.
    let out = p
        .run(&["show", "-c", r#""a=b""#])
        .output()
        .expect("execute CLI");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert_eq!(out.stdout, b"");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("expected KEY=VALUE: the text before `=` is not a TOML dotted key"),
        "{stderr}"
    );
}

#[test]
fn merged_toml_and_json_preserve_arrays_dates_special_floats_and_empty_tables() {
    let p = Project::new();
    p.write(
        "home/config/config.toml",
        "[sample]\nvalues=[1,2]\nkeep=true\n",
    );
    p.write(
        "work/.verona/config.toml",
        "[sample]\nvalues=[3]\nday=2026-01-19\nlimit=inf\n[sample.empty]\n",
    );
    let value = report(&mut p.run(&["show"]), 0);
    assert_eq!(
        value["sample"],
        json!({"values":[3],"keep":true,"day":"2026-01-19","limit":"inf","empty":{}})
    );
    let printed = output(&mut p.run(&["show"]), 0)
        .parse::<toml::Table>()
        .unwrap();
    assert!(printed["sample"]["day"].is_datetime());
    assert_eq!(printed["sample"]["values"].as_array().unwrap().len(), 1);
    assert_eq!(
        report(&mut p.run(&["explain", "sample.empty"]), 0)["values"][0]["value"],
        json!({})
    );
}

#[test]
fn offline_validation_reports_warnings_and_rejects_runtime_configuration_errors() {
    let p = Project::new();
    p.write("home/config/config.toml",
        "[credentials.anthropic]\nhelper=['this-program-does-not-exist']\n[custom-section]\nvalue=1\n");
    let valid = report(&mut p.run(&["validate"]), 0);
    assert_eq!(valid["valid"], true);
    assert_eq!(valid["warnings"].as_array().unwrap().len(), 1);
    assert!(
        valid["warnings"][0]
            .as_str()
            .unwrap()
            .contains("custom-section")
    );
    for setting in [
        "permissions.default_mode=garbage",
        "checks.after_edit=0",
        "credentials.anthropic.env=4",
        "permissions.rules=42",
        "permissions.approval_timeout_ms=0",
    ] {
        let bad = report(&mut p.run(&["validate", "-c", setting]), 1);
        assert!(bad["error"].is_string(), "{setting}");
        assert_eq!(bad["valid"], false);
    }
    p.write("work/.verona/config.toml", "[broken");
    let invalid = report(&mut p.run(&["validate"]), 1);
    assert!(
        invalid["error"]
            .as_str()
            .unwrap()
            .contains("config.toml:1:")
    );
}

#[test]
fn host_only_sections_validate_without_unknown_key_warnings() {
    const HOST: &str = "home/config/config.toml";
    let p = Project::new();
    let sections =
        "[sandbox]\nenabled = false\n\n[credentials.anthropic]\nenv = ['WORK_ANTHROPIC_KEY']\n";
    p.write(HOST, sections);
    assert_eq!(report(&mut p.run(&["validate"]), 0)["warnings"], json!([]));
    let text = output(&mut p.run(&["validate"]), 0);
    assert!(!text.contains("Warning"), "{text}");

    // A misspelled section still warns, in both formats.
    p.write(HOST, &format!("{sections}\n[sandboxx]\nenabled = true\n"));
    let warnings = report(&mut p.run(&["validate"]), 0)["warnings"].clone();
    let warnings = warnings.as_array().expect("warnings");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .as_str()
            .expect("text")
            .ends_with("unknown configuration key `sandboxx`"),
        "{warnings:?}"
    );
    let text = output(&mut p.run(&["validate"]), 0);
    assert_eq!(text.matches("Warning:").count(), 1, "{text}");
    assert!(text.contains("`sandboxx`"), "{text}");
}

#[test]
fn validation_checks_effective_host_controls_without_opening_a_session() {
    const HOST: &str = "home/config/config.toml";
    let p = Project::new();
    assert_eq!(report(&mut p.run(&["validate"]), 0)["valid"], true);
    for (text, key, replacement) in [
        ("[ask_user]\ntimeout_ms = 0", "ask_user.timeout_ms", 30_000),
        ("[ask_user]\ntimeout_ms = '30s'", "ask_user.timeout_ms", 1),
        (
            "[ask_user]\ndefault_option = 5",
            "ask_user.default_option",
            4,
        ),
        (
            "[budgets.session]\ntokens = 'lots'",
            "budgets.session.tokens",
            100,
        ),
    ] {
        p.write(HOST, text);
        let plain = p.run(&["validate"]).output().unwrap();
        assert_eq!(plain.status.code(), Some(1), "{key}: {plain:?}");
        let stderr = String::from_utf8(plain.stderr).unwrap();
        let failure = report(&mut p.run(&["validate"]), 1);
        assert_eq!(failure["valid"], false);
        for message in [stderr.as_str(), failure["error"].as_str().unwrap()] {
            assert!(message.contains("config.toml:2:1"), "{message}");
            assert!(message.contains(&format!("key `{key}`")), "{message}");
        }
        let setting = format!("{key}={replacement}");
        let valid = report(&mut p.run(&["validate", "-c", &setting]), 0);
        assert_eq!(valid["valid"], true);
    }
    p.write(HOST, "[ask_user]\n[budgets]");
    p.write(
        "work/.verona/config.local.toml",
        "[ask_user]\ntimeout_ms = 0\n[budgets.session]\ntokens = 'lots'",
    );
    let ignored = report(&mut p.run(&["validate"]), 0);
    let text = output(&mut p.run(&["validate"]), 0);
    for section in ["ask_user", "budgets"] {
        let warning = format!("host-only section [{section}] is ignored");
        assert!(
            ignored["warnings"].to_string().contains(&warning),
            "{ignored}"
        );
        assert!(text.contains(&warning), "{text}");
    }
    assert!(!p.root.join("home/data").exists());
}

#[test]
fn validation_warns_when_a_checkout_file_sets_a_host_only_section() {
    let p = Project::new();
    p.write("home/config/config.toml", "[sandbox]\nenabled = false\n");
    p.write(
        "work/.verona/config.toml",
        "[roles]\n\n[sandbox]\nenabled = true\n\n[budgets.session]\ntokens = 5\n",
    );
    p.write(
        "work/.verona/config.local.toml",
        "web_search.hosted = true\n",
    );
    let warnings = report(&mut p.run(&["validate"]), 0)["warnings"].clone();
    let warnings: Vec<&str> = warnings
        .as_array()
        .expect("warnings")
        .iter()
        .map(|w| w.as_str().expect("text"))
        .collect();
    // Each file warns in section name order.
    let expected = [
        "/.verona/config.toml:6:2 (project layer): host-only section [budgets] is ignored \
         in the project file; set it in the user or personal configuration file",
        "/.verona/config.toml:3:2 (project layer): host-only section [sandbox] is ignored \
         in the project file; set it in the user or personal configuration file",
        "/.verona/config.local.toml:1:1 (local layer): host-only section [web_search] is \
         ignored in the checkout-local file; set it in the user or personal configuration file",
    ];
    assert_eq!(warnings.len(), expected.len(), "{warnings:?}");
    for (warning, expected) in warnings.iter().zip(expected) {
        assert!(warning.ends_with(expected), "{warning}");
    }

    let text = output(&mut p.run(&["validate"]), 0);
    assert_eq!(text.matches("Warning: ").count(), 3, "{text}");
    assert!(
        text.contains("host-only section [sandbox] is ignored in the project file"),
        "{text}"
    );
    assert!(text.ends_with("Configuration is valid.\n"), "{text}");

    // The user file's [sandbox] alone does not warn.
    fs::remove_file(p.root.join("work/.verona/config.toml")).expect("remove project file");
    fs::remove_file(p.root.join("work/.verona/config.local.toml")).expect("remove local file");
    assert_eq!(report(&mut p.run(&["validate"]), 0)["warnings"], json!([]));
}

#[test]
fn home_anchored_permission_validation_uses_the_headless_runtime_home() {
    let project = Project::new();
    project.write("home/config/config.toml", "[[permissions.rules]]\neffect='deny'\ntool={name='read'}\nargs=[{path={anchor='home',glob='private/**'}}]\n");
    // A relative HOME gives no home directory, so the rule cannot be checked.
    let relative = report(project.run(&["validate"]).env("HOME", "relative/home"), 1);
    assert_eq!(relative["valid"], false);
    assert!(
        relative["error"]
            .as_str()
            .unwrap()
            .contains("home directory")
    );
    // Without HOME, validation and runs both fall back to the account's home
    // directory, as the storage roots do.
    let unset = report(project.run(&["validate"]).env_remove("HOME"), 0);
    assert_eq!(unset["valid"], true);
    let present = report(&mut project.run(&["validate"]), 0);
    assert_eq!(present["valid"], true);
}

#[test]
fn validation_compiles_offline_decision_rules_and_reports_the_source_file() {
    let project = Project::new();
    let rule =
        "[[decision.rules]]\nquestion='route'\nstate='^ready$'\noption='review'\nconfidence=0.75\n";
    project.write("work/.verona/config.toml", rule);
    let valid = report(&mut project.run(&["validate"]), 0);
    assert_eq!(valid["warnings"], json!([]));
    project.write("work/.verona/config.toml", &rule.replace("^ready$", "["));
    let invalid = report(&mut project.run(&["validate"]), 1);
    let message = invalid["error"].as_str().unwrap();
    assert!(message.contains("config.toml"));
    assert!(
        message.ends_with("expected a valid regular expression (unclosed character class)"),
        "{message}"
    );
}

#[test]
fn permission_validation_reads_the_selected_array_once_per_authority() {
    let p = Project::new();
    p.write(
        "home/config/config.toml",
        "[permissions]\nrules='wrong type'\n[profiles.minimal.permissions]\nrules=[]\n",
    );
    assert_eq!(
        report(&mut p.run(&["validate", "-c", "profile=minimal"]), 0)["valid"],
        true
    );
    assert_eq!(report(&mut p.run(&["validate"]), 1)["valid"], false);
}

#[test]
fn watch_reports_one_profile_update_then_recovers_from_a_malformed_file() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    struct Watch(Child);
    impl Drop for Watch {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the command may have ended already"
        )]
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let p = Project::new();
    let file = "work/.verona/config.toml";
    p.write(file, "[profiles.fast.sample]\nvalue=1\n");
    let report = report(
        &mut p.run(&["explain", "sample.value", "-c", "profile=fast"]),
        0,
    );
    assert_eq!(report["values"][0]["value"], 1);
    assert_eq!(report["values"][0]["effective"]["line"], 2);
    let mut child = Watch(
        p.run(&["watch", "--json"])
            .env("VERONA_PROFILE", "fast")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let output = child.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            let line = line.unwrap();
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let next = || {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("watch event");
        serde_json::from_str::<Value>(&line).unwrap()
    };
    assert_eq!(next(), json!({"event":"ready"}));
    p.replace(file, "[profiles.fast.sample]\nvalue=2\nlimit=10\n");
    assert_eq!(
        next(),
        json!({"event":"changed","keys":["sample.limit","sample.value"],"effective_keys":["sample.limit","sample.value"]})
    );
    p.replace(file, "[broken");
    let diagnostic = next();
    assert_eq!(diagnostic["event"], "error");
    assert!(
        diagnostic["error"]
            .as_str()
            .unwrap()
            .contains("unclosed table")
    );
    p.replace(file, "[profiles.fast.sample]\nvalue=2\nlimit=20\n");
    assert_eq!(
        next(),
        json!({"event":"changed","keys":["sample.limit"],"effective_keys":["sample.limit"]})
    );
    drop(child);
    reader.join().unwrap();
}

#[test]
fn offline_validation_compiles_the_local_decision_backend_from_host_settings() {
    let project = Project::new();
    let host = "[decision.local]\nendpoint='http://127.0.0.1:1/v1/chat/completions'\nmodel='private-model'\n";
    project.write("home/config/config.toml", host);
    project.write(
        "work/.verona/config.toml",
        "[decision.local]\nendpoint='file:///project-choice'\n",
    );
    assert_eq!(
        report(&mut project.run(&["validate"]), 0)["warnings"],
        json!([])
    );
    project.write(
        "home/config/config.toml",
        &format!("{host}calibration_temperature=0.0\n"),
    );
    assert!(
        report(&mut project.run(&["validate"]), 1)["error"]
            .as_str()
            .unwrap()
            .contains("temperature")
    );
    project.write(
        "home/config/config.toml",
        &format!("{host}user_template='{{{{'\n"),
    );
    assert!(
        report(&mut project.run(&["validate"]), 1)["error"]
            .as_str()
            .unwrap()
            .contains("template")
    );
}

#[test]
fn project_local_decision_settings_do_not_require_a_host_backend() {
    let project = Project::new();
    for settings in [
        "endpoint='http://localhost:1/v1/chat/completions'",
        "model=[1,2]",
    ] {
        project.write(
            "work/.verona/config.toml",
            &format!("[decision.local]\n{settings}\n"),
        );
        let result = report(&mut project.run(&["validate"]), 0);
        assert_eq!(result["warnings"], json!([]));
    }
}

#[test]
fn offline_permission_rules_explain_matcher_failures() {
    for (user, checkout, error) in permission_rules::CASES {
        let project = Project::new();
        project.write("home/config/config.toml", user);
        project.write("work/.verona/config.toml", checkout);
        let mut command = project.run(&["validate"]);
        command.env("HOME", project.root.canonicalize().unwrap());
        let text = command.output().unwrap();
        let expected = i32::from(error.is_some());
        assert_eq!(text.status.code(), Some(expected), "{text:?}");
        let data = report(&mut command, expected);
        assert_eq!(data["valid"], error.is_none());
        if let Some(detail) = error {
            assert!(
                String::from_utf8_lossy(&text.stderr).contains(detail),
                "{text:?}"
            );
            assert!(data["error"].as_str().unwrap().contains(detail), "{data}");
        }
    }
}

/// A misspelled `args` would leave an allow rule that covers every command.
#[test]
fn an_unknown_field_in_a_rule_is_an_error_from_every_source() {
    const RULES: &str = "[{effect='ask',tool={name='edit'}},\
        {effect='allow',tool={name='shell'},arg=[{command='git status'}]}]";
    let table = format!("[permissions]\nrules={RULES}\n");
    let profile = format!("[profiles.lab.permissions]\nrules={RULES}\n");
    let setting = format!("permissions.rules={RULES}");
    for (file, text, layer) in [
        ("home/config/config.toml", &table, "user"),
        ("home/config/config.toml", &profile, "user"),
        ("work/.verona/config.toml", &table, "project"),
        ("work/.verona/config.local.toml", &table, "local"),
        ("", &setting, "flags"),
        ("", &setting, "env"),
    ] {
        let project = Project::new();
        let prepare = |command: &mut Command| {
            if text == &profile {
                command.args(["-c", "profile=lab"]);
            }
            match layer {
                "flags" => command.args(["-c", text]),
                "env" => command.env("VERONA_PERMISSIONS__RULES", RULES),
                _ => command,
            };
        };
        if !file.is_empty() {
            project.write(file, text);
        }
        // Rules from the environment and from `-c` share one rule layer.
        let rules = if layer == "env" { "flags" } else { layer };
        let expected = format!("rule 1 of the {rules} rules: unknown field `arg`");
        let mut validate = project.run(&["validate"]);
        prepare(&mut validate);
        let result = report(&mut validate, 1);
        let error = result["error"].as_str().unwrap();
        assert!(error.contains(&expected), "{layer}: {error}");
        assert!(error.contains(&format!("({layer} layer)")), "{error}");

        // A run stops on the same error before it can use the rule.
        let mut run = project.command("run");
        prepare(&mut run);
        let out = run
            .env("ANTHROPIC_API_KEY", "fixture")
            .arg("Hello")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{layer}: {out:?}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains(&expected), "{layer}: {stderr}");
    }
}

#[test]
fn validate_claude_rule_lists_in_their_source_layer() {
    let p = Project::new();
    p.write(
        "home/config/config.toml",
        "[permissions]\nallow=['Bash(git:*)','Read(~/notes/**)']\n",
    );
    p.write(
        "work/.verona/config.toml",
        "[permissions]\nask=['Edit(/drafts/**)']\n",
    );
    assert_eq!(report(&mut p.run(&["validate"]), 0)["valid"], true);
    p.write("work/.verona/config.toml", "[permissions]\ndeny=['Bash(git status)', 'Read(!draft)', 'WebFetch(domain:example.test)']\n");
    let result = report(&mut p.run(&["validate"]), 1);
    let error = result["error"].as_str().unwrap();
    for expected in [
        "project layer",
        "permissions.deny[1]",
        "Read(!draft)",
        "permissions.deny[2]",
        "WebFetch(domain:example.test)",
    ] {
        assert!(error.contains(expected), "{error}");
    }
}

// The CLI accepts these handlers but cannot end a session to run them (#795).
#[test]
fn validation_warns_about_session_end_hooks_the_cli_never_runs() {
    let p = Project::new();
    let handler = |name: &str, point: &str| {
        format!(
            "[[hooks.handlers]]\nname='{name}'\npoint='{point}'\ntype='command'\n\
             command='/bin/true'\ntimeout_secs=5\n"
        )
    };
    p.write(
        "home/config/config.toml",
        &handler("prompt-log", "user_message"),
    );
    assert_eq!(report(&mut p.run(&["validate"]), 0)["warnings"], json!([]));
    let text = output(&mut p.run(&["validate"]), 0);
    assert!(!text.contains("Warning"), "{text}");

    p.write(
        "home/config/config.toml",
        &format!(
            "{}{}",
            handler("prompt-log", "user_message"),
            handler("cleanup", "session_end")
        ),
    );
    let result = report(&mut p.run(&["validate"]), 0);
    assert_eq!(result["valid"], true);
    let warnings = result["warnings"].as_array().expect("warnings");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let warning = warnings[0].as_str().expect("warning text");
    for expected in ["session_end", "`cleanup`", "verona CLI", "issues/399"] {
        assert!(warning.contains(expected), "{warning}");
    }
    assert!(!warning.contains("prompt-log"), "{warning}");
    let text = output(&mut p.run(&["validate"]), 0);
    assert!(text.contains(&format!("Warning: {warning}\n")), "{text}");
    assert!(text.ends_with("Configuration is valid.\n"), "{text}");

    p.write("home/config/config.toml", "");
    fs::create_dir_all(p.root.join(".claude")).expect("create Claude home");
    let claude = json!({"hooks":{
        "SessionEnd":[{"hooks":[{"type":"command","command":"echo done"}]}],
        "Stop":[{"hooks":[{"type":"command","command":"echo stopped"}]}]
    }});
    p.write(".claude/settings.json", &claude.to_string());
    let warnings = report(&mut p.run(&["validate"]), 0)["warnings"].clone();
    assert_eq!(warnings.as_array().map(Vec::len), Some(1), "{warnings}");
    let warning = warnings[0].as_str().expect("warning text");
    assert!(warning.contains("session_end"), "{warning}");
    assert!(
        warning.contains("`claude.user.SessionEnd.0.0`"),
        "{warning}"
    );
    assert!(
        !warning.contains("Stop") && !warning.contains("echo"),
        "{warning}"
    );
}
