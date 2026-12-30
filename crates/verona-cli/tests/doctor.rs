//! End-to-end setup diagnostics with isolated keys, config and storage (#293).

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
#[path = "fixtures/permission_rules.rs"]
mod permission_rules;
#[path = "fixtures/saved_catalog.rs"]
mod saved_catalog;

/// A temporary directory for one test, removed on drop.
struct Setup {
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Setup {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("project/.verona")).expect("create test project");
        Self { root, _dir: dir }
    }

    fn doctor(&self) -> Command {
        self.doctor_in(&self.root.join("project"))
    }

    fn doctor_in(&self, dir: &std::path::Path) -> Command {
        let mut command = Command::new(verona_testkit::binary_path!("verona"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.join("home"))
            .env("VERONA_HOME", self.root.join("store"))
            .arg("doctor")
            .arg("-C")
            .arg(dir);
        command
    }

    fn user_file(&self, text: &str) {
        fs::create_dir_all(self.root.join("store/config")).expect("create user config directory");
        fs::write(self.root.join("store/config/config.toml"), text).expect("write user config");
    }

    fn trust(&self) {
        let decision = Command::new(verona_testkit::binary_path!("verona"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.join("home"))
            .env("VERONA_HOME", self.root.join("store"))
            .arg("trust")
            .arg("-C")
            .arg(self.root.join("project"))
            .arg("--yes")
            .output()
            .expect("run trust");
        assert!(decision.status.success(), "{decision:?}");
    }
}

fn report(command: &mut Command, expected: i32) -> Vec<Value> {
    let output = command.arg("--json").output().expect("run doctor");
    assert_eq!(output.status.code(), Some(expected), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).expect("single JSON report");
    value["checks"].as_array().expect("checks").clone()
}

fn check<'a>(checks: &'a [Value], name: &str) -> &'a Value {
    checks
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("missing {name}: {checks:?}"))
}

#[test]
fn missing_key_exits_one_and_prints_an_actionable_fix_in_both_formats() {
    let setup = Setup::new();
    let output = setup.doctor().output().expect("run text doctor");
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).expect("UTF-8 output");
    assert!(
        text.contains("[failed] credentials.anthropic") && text.contains("Set ANTHROPIC_API_KEY")
    );
    let checks = report(&mut setup.doctor(), 1);
    assert_eq!(check(&checks, "credentials.anthropic")["status"], "failed");
    assert!(
        check(&checks, "credentials.anthropic")["fix"]
            .as_str()
            .expect("fix")
            .contains("ANTHROPIC_API_KEY")
    );
    assert_eq!(check(&checks, "role.main")["status"], "failed");
    assert_eq!(check(&checks, "storage.data")["status"], "ok");
    assert!(
        !setup.root.join("store").exists(),
        "diagnosis should leave a fresh installation untouched"
    );
}

#[test]
fn healthy_install_resolves_every_role_offline_and_keeps_secrets_out_of_both_formats() {
    let setup = Setup::new();
    setup.user_file("[credentials.anthropic]\nenv = ['FIXTURE_PROVIDER_TOKEN']\n");
    let mut command = setup.doctor();
    let secret = "example-secret-used-only-by-the-doctor-fixture";
    command
        .env("FIXTURE_PROVIDER_TOKEN", secret)
        .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1");
    let checks = report(&mut command, 0);
    assert_eq!(check(&checks, "credentials.anthropic")["status"], "ok");
    assert_eq!(check(&checks, "credentials.openai")["status"], "warning");
    assert_eq!(check(&checks, "sandbox")["status"], "warning");
    for name in verona_roles::defaults::BUILTIN_ROLES {
        assert_eq!(check(&checks, &format!("role.{name}"))["status"], "ok");
    }
    assert!(
        !serde_json::to_string(&checks)
            .expect("serialize")
            .contains(secret)
    );
    let Output {
        stdout,
        stderr,
        status,
    } = setup
        .doctor()
        .env("FIXTURE_PROVIDER_TOKEN", secret)
        .output()
        .expect("text output");
    assert!(status.success());
    for bytes in [stdout, stderr] {
        assert!(!String::from_utf8_lossy(&bytes).contains(secret));
    }
    let checks = report(&mut setup.doctor(), 1);
    let fix = check(&checks, "credentials.anthropic")["fix"]
        .as_str()
        .expect("fix");
    assert!(fix.contains("FIXTURE_PROVIDER_TOKEN") && !fix.contains("ANTHROPIC_API_KEY"));
}

#[test]
fn a_proxy_address_that_cannot_be_read_is_a_failed_check_without_the_value() {
    let setup = Setup::new();
    let doctor = |proxy: &str| {
        let mut command = setup.doctor();
        command
            .env("ANTHROPIC_API_KEY", "fixture-only-key")
            .env("HTTPS_PROXY", proxy);
        command
    };
    // An address that can be read adds no check.
    for proxy in [
        "",
        "http://user:synthetic-password@127.0.0.1:1",
        "socks5h://user:synthetic-password@127.0.0.1:1",
    ] {
        let checks = report(&mut doctor(proxy), 0);
        assert!(checks.iter().all(|check| check["name"] != "proxy"));
    }

    let bad = "socks9://user:synthetic-password@127.0.0.1:1";
    let checks = report(&mut doctor(bad), 1);
    let failed: Vec<_> = checks.iter().filter(|c| c["status"] == "failed").collect();
    assert_eq!(
        failed,
        [&serde_json::json!({
            "name": "proxy",
            "status": "failed",
            "message": "Verona sends no request through a client that uses a proxy: cannot read \
                a proxy address in `HTTPS_PROXY`; correct the value or unset the variable.",
            "fix": "Use an address such as http://proxy.example:3128, or unset the variable to \
                connect directly. In a user name or password, percent-encode characters such as \
                @ and /.",
        })]
    );
    let output = doctor(bad).output().expect("run text doctor");
    for bytes in [output.stdout, output.stderr] {
        assert!(!String::from_utf8_lossy(&bytes).contains("synthetic"));
    }
}

#[test]
fn a_role_says_which_model_the_data_policy_rules_out_and_why() {
    const REASON: &str = "claude-opus-5-6 needs 30-day data retention, which \
        providers.anthropic.data_policy.retention = \"zero\" rules out unless \
        providers.anthropic.data_policy.zero_retention_models lists the model";
    let setup = Setup::new();
    let doctor = |config: &[&str], expected| {
        let mut command = setup.doctor();
        command.env("ANTHROPIC_API_KEY", "fixture");
        for value in config {
            command.args(["-c", value]);
        }
        report(&mut command, expected)
    };
    let zero = "providers.anthropic.data_policy.retention=zero";
    let checks = doctor(&[], 0);
    assert_eq!(
        check(&checks, "role.main")["message"],
        "anthropic / claude-opus-5-6 (role main)"
    );
    let checks = doctor(&[zero], 0);
    let main = check(&checks, "role.main");
    assert_eq!(main["status"], "ok");
    assert_eq!(
        main["message"],
        format!("anthropic / claude-opus-5-5 (role main). {REASON}")
    );
    assert_eq!(
        check(&checks, "role.title")["message"],
        "anthropic / claude-haiku-5-5 (role title)"
    );
    let fable = "providers.anthropic.roles.main.policy_substitute=claude-fable-5-2";
    let checks = doctor(&[zero, fable], 1);
    let main = check(&checks, "role.main");
    assert_eq!(main["status"], "failed");
    let message = main["message"].as_str().expect("message");
    assert!(message.contains(REASON), "{message}");
    assert!(
        message.contains("claude-fable-5-2 needs 30-day"),
        "{message}"
    );
}

#[test]
fn doctor_reports_the_missing_host_sandbox_worker() {
    let setup = Setup::new();
    setup.user_file("sandbox.enabled = true\n");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 1);
    let sandbox = check(&checks, "sandbox");
    assert_eq!(sandbox["status"], "failed");
    assert!(
        sandbox["message"]
            .as_str()
            .unwrap()
            .contains("sandbox.worker")
    );
}

#[test]
fn doctor_names_the_invalid_sandbox_key_and_location_without_its_value() {
    let setup = Setup::new();
    setup.user_file("# host\nsandbox.enabled = 'private-sentinel'\n");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 1);
    let message = check(&checks, "sandbox")["message"].as_str().unwrap();
    assert!(message.contains("sandbox.enabled"), "{message}");
    assert!(message.contains("config.toml:2:"), "{message}");
    assert!(!message.contains("private-sentinel"));
}

#[test]
fn host_only_sections_are_not_reported_as_unknown_keys() {
    let setup = Setup::new();
    setup.user_file(
        r#"
[sandbox]
enabled = false

[credentials.anthropic]
env = ["FIXTURE_PROVIDER_TOKEN"]

[sandboxx]
enabled = true
"#,
    );
    let doctor = || {
        let mut command = setup.doctor();
        command
            .env("FIXTURE_PROVIDER_TOKEN", "fixture")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1");
        command
    };
    let checks = report(&mut doctor(), 0);
    let unknown: Vec<&str> = checks
        .iter()
        .filter(|c| c["name"] == "config")
        .filter_map(|c| c["message"].as_str())
        .filter(|message| message.starts_with("Unknown configuration key"))
        .collect();
    assert_eq!(unknown, ["Unknown configuration key sandboxx."]);
    assert_eq!(check(&checks, "sandbox")["status"], "warning");
    assert_eq!(check(&checks, "credentials.anthropic")["status"], "ok");

    let output = doctor().output().expect("run text doctor");
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).expect("UTF-8 output");
    assert_eq!(
        text.matches("Unknown configuration key").count(),
        1,
        "{text}"
    );
    assert!(
        text.contains("Unknown configuration key sandboxx."),
        "{text}"
    );
}

#[test]
fn host_only_sections_in_checkout_files_are_reported_with_their_file() {
    let setup = Setup::new();
    setup.user_file("[credentials.anthropic]\nenv = ['FIXTURE_PROVIDER_TOKEN']\n");
    fs::write(
        setup.root.join("project/.verona/config.toml"),
        "[sandbox]\nenabled = true\n",
    )
    .expect("project config");
    fs::write(
        setup.root.join("project/.verona/config.local.toml"),
        "[credentials.anthropic]\nenv = ['CHECKOUT_TOKEN']\n",
    )
    .expect("checkout-local config");
    let doctor = || {
        let mut command = setup.doctor();
        command
            .env("FIXTURE_PROVIDER_TOKEN", "fixture")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1");
        command
    };
    let checks = report(&mut doctor(), 0);
    let host_only: Vec<(&str, &str)> = checks
        .iter()
        .filter(|c| c["name"] == "config" && c["status"] == "warning")
        .map(|c| {
            (
                c["message"].as_str().expect("message"),
                c["fix"].as_str().expect("fix"),
            )
        })
        .collect();
    assert_eq!(host_only.len(), 2, "{checks:?}");
    let (sandbox, fix) = host_only[0];
    assert!(
        sandbox.starts_with("Host-only section [sandbox] is ignored in ")
            && sandbox.ends_with("/.verona/config.toml:1:2 (project layer)."),
        "{sandbox}"
    );
    assert_eq!(
        fix,
        "Move [sandbox] to the user or personal configuration file."
    );
    let (credentials, _) = host_only[1];
    assert!(
        credentials.starts_with("Host-only section [credentials] is ignored in ")
            && credentials.ends_with("/.verona/config.local.toml:1:2 (local layer)."),
        "{credentials}"
    );
    // The checkout's key source is not used.
    assert_eq!(check(&checks, "credentials.anthropic")["status"], "ok");

    let output = doctor().output().expect("run text doctor");
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).expect("UTF-8 output");
    assert_eq!(text.matches("Host-only section").count(), 2, "{text}");
    assert!(
        text.contains("Move [credentials] to the user or personal configuration file."),
        "{text}"
    );
}

#[test]
fn config_errors_report_location_and_independent_storage_failures_with_json_exit_one() {
    let setup = Setup::new();
    setup.user_file("[roles.bad\npassword = 'secret-settings-value'\n");
    fs::write(setup.root.join("store/data"), "obstructed").expect("block data root");
    let checks = report(&mut setup.doctor(), 1);
    let config = check(&checks, "config");
    assert_eq!(config["status"], "failed");
    assert!(
        config["message"]
            .as_str()
            .expect("message")
            .contains("config.toml:")
    );
    assert!(
        !serde_json::to_string(&checks)
            .expect("serialize")
            .contains("secret-settings-value")
    );
    assert_eq!(check(&checks, "storage.data")["status"], "failed");
    assert_eq!(check(&checks, "storage.state")["status"], "ok");
}

/// Each check that a malformed setting fails says which setting it is and where
/// it is set, and never shows its value (#791).
#[test]
fn a_malformed_setting_is_named_with_its_location_and_without_its_value() {
    let hook = "{name='a',type='command',point='before_tool',command='private-sentinel'";
    for (name, setting, message) in [
        (
            "credentials",
            "credentials.anthropic.env='private-sentinel'".to_owned(),
            "key `credentials.anthropic.env`: invalid credential source settings",
        ),
        (
            "transport.chat_completions",
            "chat_completions.lab.base_url='https://user:private-sentinel@example.invalid'"
                .to_owned(),
            "key `chat_completions.lab.base_url`: invalid chat_completions host settings",
        ),
        (
            "transport.chat_completions",
            "chat_completions.lab={base_url='http://localhost/v1',\
             headers={cookie='private-sentinel'}}"
                .to_owned(),
            "key `chat_completions.lab.headers`: invalid or reserved Chat Completions header",
        ),
        (
            "hooks",
            format!("hooks.handlers=[{hook},timeout_secs=0}}]"),
            "key `hooks.handlers`: invalid value, expected a whole number of seconds",
        ),
        (
            "hooks",
            format!("hooks.handlers=[{hook}}}]"),
            "key `hooks.handlers`: missing field `timeout_secs`",
        ),
    ] {
        let setup = Setup::new();
        let fails = |command: &mut Command, source: &str, layer: &str| {
            let checks = report(command.env("ANTHROPIC_API_KEY", "fixture"), 1);
            let row = check(&checks, name);
            assert_eq!(row["status"], "failed", "{row}");
            assert!(row["fix"].is_string(), "{row}");
            let shown = row["message"].as_str().unwrap();
            assert!(shown.contains(source), "{shown}");
            assert!(
                shown.contains(&format!(" ({layer} layer): {message}")),
                "{shown}"
            );
            let all = format!("{checks:?}");
            assert!(!all.contains("private-sentinel"), "{all}");
        };
        fails(
            setup.doctor().args(["-c", &setting]),
            "command-line overrides",
            "flags",
        );
        setup.user_file(&format!("# The user's settings\n{setting}\n"));
        fails(&mut setup.doctor(), "config.toml:2:", "user");
    }
}

/// A section that is no table stops the configuration from loading. The hooks,
/// the servers and the layouts all need the switch for Claude imports, and
/// only one check reports it (#791, #1465).
/// The error about a skill allowance can quote a path or a rule (#1429).
#[test]
fn a_setting_with_a_private_reason_is_named_with_its_location_only() {
    let claude = (
        "instructions.sources.claude='private-sentinel'",
        ("instructions.sources.claude", 22),
    );
    let grants = |setting| {
        let at = ("permissions.skill_grants", 13);
        ("permissions.skill_grants", (setting, at))
    };
    for (name, (setting, at_fault)) in [
        ("config", ("hooks='private-sentinel'", ("hooks", 1))),
        ("layouts", claude),
        grants("permissions.skill_grants=[{manifest='private-sentinel',allow='Read'}]"),
        grants("permissions.skill_grants=[{manifest='/../private-sentinel',allow='Read'}]"),
        grants("permissions.skill_grants=[{manifest='/x',allow='private-sentinel(*)'}]"),
    ] {
        let (key, column) = at_fault;
        let setup = Setup::new();
        let fails = |command: &mut Command, source: &str| {
            let checks = report(command.env("ANTHROPIC_API_KEY", "fixture"), 1);
            let failed = checks.iter().filter(|check| check["status"] == "failed");
            assert_eq!(
                failed
                    .map(|check| [&check["name"], &check["message"]])
                    .collect::<Vec<_>>(),
                [[name, &format!("Invalid value for {key} at {source}.")]]
            );
            assert!(!format!("{checks:?}").contains("private-sentinel"));
        };
        fails(
            setup.doctor().args(["-c", setting]),
            "command-line overrides (flags layer)",
        );
        setup.user_file(&format!("# The user's settings\n{setting}\n"));
        let file = setup.root.join("store/config/config.toml");
        fails(
            &mut setup.doctor(),
            &format!("{}:2:{column} (user layer)", file.display()),
        );
    }
}

/// One report names every setting that stops a session, each with its place
/// (#1465).
#[test]
fn each_invalid_setting_fails_a_check_of_its_own_in_one_report() {
    let setup = Setup::new();
    // The key at fault, its value and the check that fails.
    let settings = [
        ("instructions.precedence", "'private-sentinel'", "layouts"),
        ("visibility.ignore_files", "['private/sentinel']", "layouts"),
        ("credentials.lab.env", "'private-sentinel'", "credentials"),
        (
            "chat_completions.lab.base_url",
            "'private-sentinel'",
            "transport.chat_completions",
        ),
        ("roles.lab.fallback", "'private-sentinel'", "roles"),
        #[cfg(unix)]
        ("login_environment.timeout_ms", "0", "login_environment"),
        ("web_search.hosted", "'private-sentinel'", "web_search"),
        ("permissions.deny", "['private-sentinel(']", "permissions"),
        (
            "permissions.skill_grants",
            "[{manifest='private-sentinel',allow='Read'}]",
            "permissions.skill_grants",
        ),
        ("hooks.handlers", "'private-sentinel'", "hooks"),
        ("lsp.diagnostics.mode", "'private-sentinel'", "lsp"),
        ("editing.default", "'private-sentinel'", "editing"),
        ("budgets.session.tokens", "'private-sentinel'", "budgets"),
        ("ask_user.default_option", "'private-sentinel'", "ask_user"),
        (
            "prompt_cache.anthropic_ttl",
            "'private-sentinel'",
            "prompt_cache.anthropic_ttl",
        ),
        (
            "checks.after_edit",
            "['private-sentinel']",
            "checks.after_edit",
        ),
        ("decision.shadow", "'private-sentinel'", "decision.shadow"),
    ];
    setup.user_file(
        &settings
            .map(|(key, value, _)| format!("{key} = {value}\n"))
            .concat(),
    );
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 1);
    let text = format!("{checks:?}");
    assert!(!text.contains("private-sentinel"), "{text}");
    assert!(!text.contains("private/sentinel"), "{text}");
    let failed: Vec<_> = checks
        .iter()
        .filter(|check| check["status"] == "failed")
        .collect();
    assert_eq!(
        failed
            .iter()
            .map(|check| &check["name"])
            .collect::<Vec<_>>(),
        settings.map(|(_, _, name)| name)
    );
    for (line, (check, (key, _, _))) in failed.iter().zip(settings).enumerate() {
        let message = check["message"].as_str().unwrap();
        let place = format!("config.toml:{}:", line + 1);
        assert!(message.contains(key) && message.contains(&place), "{check}");
        assert!(check["fix"].is_string(), "{check}");
    }
}

/// Doctor reads the settings that name a program, and runs none of them.
#[cfg(unix)]
#[test]
fn a_program_in_a_setting_is_checked_without_running_it() {
    let setup = Setup::new();
    let program = setup.root.join("program");
    let marker = setup.root.join("did-run");
    verona_testkit::executable::write_executable(
        &program,
        &format!("#!/bin/sh\n: > '{}'\n", marker.display()),
    )
    .unwrap();
    let program = program.display();
    setup.user_file(&format!(
        "checks.after_edit = '{program}'\n\
         login_environment.enabled = true\n\
         [lsp]\n\
         tools = true\n\
         diagnostics.mode = 'auto'\n\
         servers.lab = {{command='{program}',install=['{program}'],languages={{lab=['lab']}}}}\n\
         [[hooks.handlers]]\n\
         name = 'lab'\n\
         point = 'user_message'\n\
         type = 'command'\n\
         command = '{program}'\n\
         timeout_secs = 5\n"
    ));
    let mut doctor = setup.doctor();
    doctor
        .env("ANTHROPIC_API_KEY", "fixture")
        .env("SHELL", program.to_string());
    let checks = report(&mut doctor, 0);
    assert!(!marker.exists(), "{checks:?}");
}

#[test]
fn an_invalid_base_url_variable_is_named_with_the_rule_that_it_breaks() {
    let setup = Setup::new();
    let mut doctor = setup.doctor();
    doctor.env("ANTHROPIC_API_KEY", "fixture").env(
        "ANTHROPIC_BASE_URL",
        "https://user:private-sentinel@example.invalid",
    );
    let checks = report(&mut doctor, 1);
    assert_eq!(
        check(&checks, "transport.anthropic")["message"],
        "invalid anthropic transport settings: invalid endpoint in ANTHROPIC_BASE_URL: \
         endpoint must not include a user name or password"
    );
    assert!(!format!("{checks:?}").contains("private-sentinel"));
}

#[test]
fn offline_permission_rules_report_failures_without_values_and_keep_checking() {
    for (user, project, error) in permission_rules::CASES {
        let setup = Setup::new();
        setup.user_file(user);
        fs::write(setup.root.join("project/.verona/config.toml"), project).unwrap();
        for json in [false, true] {
            let mut doctor = setup.doctor();
            doctor
                .env("HOME", setup.root.canonicalize().unwrap())
                .env("ANTHROPIC_API_KEY", "fixture");
            if json {
                doctor.arg("--json");
            }
            let out = doctor.output().unwrap();
            let text = String::from_utf8(out.stdout).unwrap();
            assert!(!text.contains("private-sentinel"));
            assert!(!String::from_utf8_lossy(&out.stderr).contains("private-sentinel"));
            assert_eq!(
                out.status.code(),
                Some(i32::from(error.is_some())),
                "{text}"
            );
            if json {
                let report: Value = serde_json::from_str(&text).unwrap();
                let checks = report["checks"].as_array().unwrap();
                let row = checks.iter().find(|row| row["name"] == "permissions");
                assert_eq!(
                    row.map(|row| row["status"].as_str().unwrap()),
                    error.map(|_| "failed")
                );
                assert_eq!(check(checks, "role.main")["status"], "ok");
            } else {
                assert_eq!(text.contains("[failed] permissions"), error.is_some());
                assert!(text.contains("role.main"));
            }
        }
    }
}

#[test]
fn flags_can_make_roles_unavailable_and_invalid_permissions_fail_independently() {
    let setup = Setup::new();
    let checks = report(
        setup.doctor().env("ANTHROPIC_API_KEY", "fixture").args([
            "-c",
            "providers.priority.global=['openai']",
            "-c",
            "permissions.default_mode=invalid",
        ]),
        1,
    );
    assert_eq!(check(&checks, "role.main")["status"], "failed");
    assert_eq!(check(&checks, "permissions")["status"], "failed");
    assert_eq!(check(&checks, "credentials.anthropic")["status"], "ok");
}

#[test]
fn an_unknown_permission_key_fails_and_other_unknown_keys_warn() {
    let setup = Setup::new();
    for (setting, name, status, message) in [
        (
            "permissions.denny=['private-sentinel']",
            "permissions",
            "failed",
            "Invalid value for permissions.denny at command-line overrides (flags layer).",
        ),
        (
            "checks.after_edti='private-sentinel'",
            "config",
            "warning",
            "Unknown configuration key checks.after_edti.",
        ),
    ] {
        let checks = report(
            setup
                .doctor()
                .env("ANTHROPIC_API_KEY", "fixture")
                .args(["-c", setting]),
            i32::from(status == "failed"),
        );
        assert!(
            checks.iter().any(|row| row["name"] == name
                && row["status"] == status
                && row["message"].as_str().unwrap().starts_with(message)),
            "{checks:?}"
        );
        assert!(
            !format!("{checks:?}").contains("private-sentinel"),
            "{checks:?}"
        );
    }
}

#[test]
fn project_helpers_and_servers_are_diagnosed_without_execution() {
    let setup = Setup::new();
    let marker = setup.root.join("did-run");
    let marker = marker.to_str().expect("path");
    fs::write(setup.root.join("project/.verona/config.toml"),format!(
        "[credentials.anthropic]\nhelper = ['touch', '{marker}']\n[mcp.servers.beta]\nenabled = false\n"
    )).expect("project config");
    fs::write(
        setup.root.join("project/.mcp.json"),
        serde_json::json!({"mcpServers":{"alpha":{"command":"touch","args":[marker]}}}).to_string(),
    )
    .expect("project MCP manifest");
    let checks = report(&mut setup.doctor(), 1);
    assert_eq!(check(&checks, "credentials.anthropic")["status"], "failed");
    let beta = &check(&checks, "server.beta")["message"];
    let unmatched = "has no command or url, and no MCP server in use has this name.";
    assert!(beta.as_str().unwrap().ends_with(unmatched), "{beta}");
    assert_eq!(check(&checks, "server.alpha")["status"], "warning");
    assert!(!setup.root.join("did-run").exists());
    fs::write(setup.root.join("project/.mcp.json"), "bad JSON").expect("invalid MCP manifest");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
    // No session reads the file before the checkout is trusted.
    assert_eq!(check(&checks, "servers.project")["status"], "warning");
    let manifest = setup.root.join("project/.mcp.json").canonicalize().unwrap();
    assert_eq!(
        check(&checks, "servers.project")["message"],
        format!(
            "Awaits checkout approval. After that, no session can start: \
             Cannot use {}: invalid MCP JSON on line 1.",
            manifest.display()
        )
    );
}

#[test]
fn mcp_merged_native_disabled_flag_turns_the_server_off() {
    let setup = Setup::new();
    setup.user_file("[mcp.servers.x]\ncommand='a'\ndisabled=true\n");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
    let server = check(&checks, "server.x");
    assert_eq!(server["status"], "ok");
    assert_eq!(server["message"], "Disabled in configuration.");
}

#[test]
fn mcp_merged_native_flag_must_be_boolean() {
    let setup = Setup::new();
    setup.user_file("[mcp.servers.x]\ncommand='private-command'\nenabled='no'\n");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 1);
    let server = check(&checks, "server.x");
    assert_eq!(server["status"], "failed");
    assert_eq!(
        server["message"],
        format!(
            "{}:3:1 (user layer): invalid MCP server setting mcp.servers.x.enabled: \
             enablement must be a boolean",
            setup.root.join("store/config/config.toml").display()
        )
    );
    assert!(
        !serde_json::to_string(&checks)
            .unwrap()
            .contains("private-command")
    );
}

#[test]
fn mcp_merged_project_override_reports_one_disabled_server() {
    let setup = Setup::new();
    let marker = setup.root.join("did-run");
    fs::write(
        setup.root.join("project/.mcp.json"),
        serde_json::json!({"mcpServers":{"x":{"command":"touch","args":[marker]}}}).to_string(),
    )
    .unwrap();
    setup.user_file("[mcp.servers.x]\nenabled=false\n");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
    let servers: Vec<_> = checks.iter().filter(|c| c["name"] == "server.x").collect();
    assert_eq!(servers.len(), 1, "{servers:?}");
    assert_eq!(servers[0]["status"], "ok");
    assert_eq!(servers[0]["message"], "Disabled in configuration.");
    assert!(!marker.exists());
}

#[test]
fn mcp_merged_invalid_override_replaces_the_imported_status_only_for_its_name() {
    let setup = Setup::new();
    fs::create_dir_all(setup.root.join("home")).unwrap();
    fs::write(
        setup.root.join("home/.claude.json"),
        r#"{"mcpServers":{"x":{"command":"private-command"}}}"#,
    )
    .unwrap();
    setup.user_file("[mcp.servers.x]\nargs=['private-arg']\n[mcp.servers.y]\ncommand='y'\n");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 1);
    assert_eq!(checks.iter().filter(|c| c["name"] == "server.x").count(), 1);
    assert_eq!(check(&checks, "server.x")["status"], "failed");
    assert_eq!(check(&checks, "server.y")["status"], "ok");
    assert!(!serde_json::to_string(&checks).unwrap().contains("private-"));
}

#[test]
fn mcp_merged_flags_replace_imported_flags_without_masking_active_servers() {
    let setup = Setup::new();
    fs::create_dir_all(setup.root.join("home")).unwrap();
    fs::write(
        setup.root.join("home/.claude.json"),
        r#"{"mcpServers":{"x":{"command":"a","enabled":"private-value"}}}"#,
    )
    .unwrap();
    fs::write(
        setup.root.join("project/.mcp.json"),
        r#"{"mcpServers":{"host":{"command":"project","disabled":true}}}"#,
    )
    .unwrap();
    setup.user_file("[mcp.servers.x]\ndisabled=false\n[mcp.servers.host]\ncommand='host'\n");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
    for name in ["server.x", "server.host"] {
        assert_eq!(checks.iter().filter(|c| c["name"] == name).count(), 1);
        assert_eq!(
            check(&checks, name)["message"],
            "Enabled. Connectivity is checked at session startup."
        );
    }
    assert_eq!(check(&checks, "layouts.claude.mcp")["status"], "ok");
    assert!(
        !serde_json::to_string(&checks)
            .unwrap()
            .contains("private-value")
    );
}

#[test]
fn mcp_merged_errors_follow_the_source_of_the_invalid_field() {
    let setup = Setup::new();
    fs::create_dir_all(setup.root.join("home")).unwrap();
    fs::write(
        setup.root.join("home/.claude.json"),
        r#"{"mcpServers":{"transport":{"url":"private-value"},"filter":{"command":"a"},"state":{"command":"a","disabled_tools":"private-value"}}}"#,
    ).unwrap();
    setup.user_file("[mcp.servers.transport]\nenabled=true\n[mcp.servers.filter]\nenabled_tools='private-value'\n[mcp.servers.state]\nenabled_tools=['name']\n");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 1);
    for (name, file) in [
        ("filter", "config.toml:4:1 (user layer)"),
        ("transport", ".claude.json"),
        ("state", ".claude.json"),
    ] {
        let server = check(&checks, &format!("server.{name}"));
        assert_eq!(server["status"], "failed");
        let start = format!("{file}: invalid MCP server setting ");
        assert!(
            server["message"].as_str().unwrap().contains(&start),
            "{server}"
        );
    }
    assert!(
        !serde_json::to_string(&checks)
            .unwrap()
            .contains("private-value")
    );
}

#[test]
fn mcp_merged_layouts_follow_the_host_execution_switch() {
    let setup = Setup::new();
    setup.user_file("[instructions.sources]\nclaude=false\n");
    fs::write(
        setup.root.join("project/.verona/config.toml"),
        "[instructions.sources]\nclaude=true\n",
    )
    .unwrap();
    fs::create_dir_all(setup.root.join("home")).unwrap();
    for file in ["project/.mcp.json", "home/.claude.json"] {
        fs::write(
            setup.root.join(file),
            r#"{"mcpServers":{"x":{"command":"private-command"}}}"#,
        )
        .unwrap();
    }
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
    assert!(!checks.iter().any(|c| c["name"] == "server.x"));
    let mut layouts = checks.iter().filter(|c| c["name"] == "layouts.claude.mcp");
    assert_eq!(layouts.clone().count(), 2);
    assert!(layouts.all(|c| {
        c["message"]
            .as_str()
            .unwrap()
            .contains("disabled by configuration")
    }));
}

/// No session reads the `.mcp.json` of a checkout that turns off the Claude
/// files, so doctor does not say that one fails after the approval (#1472).
#[test]
fn a_manifest_that_the_checkout_turns_off_is_not_checked() {
    let setup = Setup::new();
    let manifest = setup.root.join("project/.mcp.json");
    fs::write(&manifest, "bad JSON").expect("invalid MCP manifest");
    let settings = setup.root.join("project/.verona/config.toml");
    fs::write(settings, "instructions.sources.claude = false").expect("project config");
    for trusted in [false, true] {
        if trusted {
            setup.trust();
        }
        let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
        assert!(!checks.iter().any(|c| c["name"] == "servers.project"));
        let layout = check(&checks, "layouts.claude.mcp")["message"].as_str();
        let expected = format!(
            "{} (disabled by configuration)",
            manifest.canonicalize().unwrap().display()
        );
        assert_eq!(layout, Some(expected.as_str()));
    }
}

#[test]
fn a_manifest_over_the_size_limit_is_named() {
    let setup = Setup::new();
    let manifest = setup.root.join("project/.mcp.json");
    fs::write(&manifest, " ".repeat((1 << 20) + 1)).expect("large MCP manifest");
    let problem = format!(
        "{} exceeds 1 MiB.",
        manifest.canonicalize().unwrap().display()
    );
    for (trusted, exit, status, start) in [
        (
            false,
            0,
            "warning",
            "Awaits checkout approval. After that, no session can start: ",
        ),
        (true, 1, "failed", ""),
    ] {
        if trusted {
            setup.trust();
        }
        let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), exit);
        let project = check(&checks, "servers.project");
        assert_eq!(project["status"], status);
        assert_eq!(project["message"], format!("{start}{problem}"));
    }
}

#[test]
fn project_manifest_enablement_follows_the_session_startup_rule() {
    let setup = Setup::new();
    let manifest = setup.root.join("project/.mcp.json");
    fs::write(&manifest, "{}").expect("project MCP manifest");
    let disabled = "Disabled in configuration.";
    for trusted in [false, true] {
        if trusted {
            setup.trust();
        }
        let enabled = if trusted {
            ("ok", "Enabled. Connectivity is checked at session startup.")
        } else {
            ("warning", "Project server awaits checkout approval.")
        };
        let flag = format!(
            "{}: invalid MCP server setting mcpServers.x.enabled: enablement must be a boolean",
            manifest.canonicalize().unwrap().display()
        );
        let pending = format!("Awaits checkout approval. After that, no session can start: {flag}");
        let (exit, invalid) = if trusted {
            (1, ("failed", flag.as_str()))
        } else {
            (0, ("warning", pending.as_str()))
        };
        for (declaration, exit, (status, message)) in [
            (serde_json::json!({"command":"a"}), 0, enabled),
            (
                serde_json::json!({"command":"a","enabled":false}),
                0,
                ("ok", disabled),
            ),
            (
                serde_json::json!({"command":"a","disabled":true}),
                0,
                ("ok", disabled),
            ),
            (
                serde_json::json!({"command":"a","enabled":"no"}),
                exit,
                invalid,
            ),
        ] {
            fs::write(
                &manifest,
                serde_json::json!({"mcpServers":{"x":declaration}}).to_string(),
            )
            .expect("project MCP manifest");
            let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), exit);
            let server = check(&checks, "server.x");
            assert_eq!(
                (&server["status"], &server["message"]),
                (&Value::from(status), &Value::from(message)),
                "trusted={trusted} {declaration}"
            );
        }
    }
}

#[test]
fn broken_session_directories_and_catalog_are_reported_even_if_their_parent_is_writable() {
    let setup = Setup::new();
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
    let project = PathBuf::from(
        check(&checks, "storage.project")["message"]
            .as_str()
            .expect("project data path"),
    );
    fs::create_dir_all(project.join("catalog.db")).expect("obstruct catalog");
    fs::write(project.join("sessions"), "obstruction").expect("obstruct sessions");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 1);
    assert_eq!(check(&checks, "storage.project")["status"], "ok");
    assert_eq!(check(&checks, "storage.sessions")["status"], "failed");
    assert_eq!(check(&checks, "storage.catalog")["status"], "failed");
    assert_eq!(check(&checks, "storage.objects")["status"], "ok");
}

#[test]
fn unreadable_git_metadata_fails_the_project_storage_check() {
    let setup = Setup::new();
    // A directory gives an I/O error other than "not found" when read, even
    // for root, which file permissions would not stop.
    fs::create_dir_all(setup.root.join("project/.git/config")).expect("obstruct Git config");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 1);
    let project = check(&checks, "storage.project");
    assert_eq!(project["status"], "failed");
    assert!(
        project["message"]
            .as_str()
            .expect("message")
            .contains(".git/config"),
        "{project}"
    );
    assert_eq!(
        project["fix"],
        "Check that the project and its Git metadata are readable."
    );
    assert!(
        checks.iter().all(|c| c["name"] != "storage.sessions"),
        "no project paths without a project: {checks:?}"
    );
}

/// The settings are not at fault when Verona cannot tell which directory they
/// come from, so the check must not ask to correct them (#1482).
#[cfg(unix)]
#[test]
fn a_failed_look_for_git_is_not_reported_as_an_invalid_configuration() {
    let setup = Setup::new();
    let deep = verona_testkit::checkout::dir_without_git_lookup(&setup.root.join("project"));
    let checks = report(&mut setup.doctor_in(&deep), 1);
    let config = check(&checks, "config");
    assert_eq!(config["status"], "failed");
    let expected = format!(
        "cannot tell whether {} is the root of a Git repository: ",
        deep.display()
    );
    let message = config["message"].as_str().expect("message");
    assert!(message.starts_with(&expected), "{message}");
    let fix = "Check that the project and its Git metadata are readable.";
    assert_eq!(config["fix"], fix);
    assert_eq!(check(&checks, "storage.project")["fix"], fix);
}

#[test]
fn an_obstruction_under_the_object_store_fails_the_setup_check() {
    let setup = Setup::new();
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
    let staging = PathBuf::from(
        check(&checks, "storage.objects.tmp")["message"]
            .as_str()
            .expect("staging path"),
    );
    assert!(!staging.exists());
    fs::create_dir_all(staging.parent().expect("objects directory"))
        .expect("create objects directory");
    fs::write(&staging, "blocking file").expect("obstruct object staging");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 1);
    assert_eq!(check(&checks, "storage.objects.tmp")["status"], "failed");
    assert_eq!(check(&checks, "storage.objects")["status"], "ok");
    fs::remove_file(&staging).expect("remove obstruction");
    fs::create_dir(&staging).expect("create real staging directory");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
    assert_eq!(check(&checks, "storage.objects.tmp")["status"], "ok");
}

#[test]
fn openai_only_install_has_healthy_roles_and_marks_anthropic_optional() {
    let setup = Setup::new();
    let checks = report(
        setup
            .doctor()
            .env("OPENAI_API_KEY", "fixture-key")
            .env("OPENAI_BASE_URL", "http://127.0.0.1:1/v1"),
        0,
    );
    assert_eq!(check(&checks, "credentials.anthropic")["status"], "warning");
    assert_eq!(check(&checks, "credentials.openai")["status"], "ok");
    assert!(
        check(&checks, "role.main")["message"]
            .as_str()
            .unwrap()
            .contains("openai / gpt-")
    );
    let bad = report(
        setup
            .doctor()
            .env("OPENAI_API_KEY", "fixture-key")
            .env("OPENAI_BASE_URL", "file:///fixture")
            .env("GEMINI_BASE_URL", "file:///fixture"),
        1,
    );
    assert_eq!(check(&bad, "transport.openai")["status"], "failed");
    assert_eq!(check(&bad, "role.main")["status"], "failed");
    for (transport, variable) in [
        ("transport.openai", "OPENAI_BASE_URL"),
        ("transport.google", "GEMINI_BASE_URL"),
    ] {
        let transport = check(&bad, transport);
        assert_eq!(transport["status"], "failed");
        let fix = transport["fix"].as_str().expect("fix");
        assert!(fix.contains(variable), "{fix}");
    }
    let fix = check(&bad, "transport.google")["fix"]
        .as_str()
        .expect("fix");
    assert!(!fix.contains("GOOGLE_BASE_URL"), "{fix}");
    assert!(!bad.iter().any(|c| c["name"] == "transport.anthropic"));
}

#[test]
fn a_codex_configuration_that_cannot_be_listed_says_why_without_its_content() {
    let setup = Setup::new();
    let file = setup.root.join("project/.codex/config.toml");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    for (content, reason) in [
        (
            &b"[mcp_servers.alpha]\napi_key = PRIVATE-SENTINEL\n"[..],
            "invalid Codex configuration TOML on line 2",
        ),
        (
            b"[mcp_servers.PRIVATE-SENTINEL\xff]\n",
            "cannot read configuration: stream did not contain valid UTF-8",
        ),
    ] {
        fs::write(&file, content).unwrap();
        let checks = report(&mut setup.doctor(), 1);
        let codex = check(&checks, "layouts.codex.mcp");
        assert_eq!(codex["status"], "warning");
        let message = codex["message"].as_str().unwrap();
        assert!(
            message.ends_with(&format!("config.toml ({reason})")),
            "{message}"
        );
        assert!(!format!("{checks:?}").contains("PRIVATE-SENTINEL"));
    }
}

#[test]
fn layouts_report_loaded_disabled_and_discovery_only_sources_without_printing_content() {
    let setup = Setup::new();
    fs::create_dir_all(setup.root.join("project/.claude/skills")).unwrap();
    fs::create_dir_all(setup.root.join("project/.codex")).unwrap();
    fs::create_dir_all(setup.root.join("home/.agents/skills/greeting")).unwrap();
    fs::write(
        setup.root.join("home/.agents/skills/greeting/SKILL.md"),
        "---\nname: greeting\ndescription: Use this local fixture.\n---\nprivate skill body",
    )
    .unwrap();
    fs::create_dir_all(setup.root.join("home/.agents/skills/broken")).unwrap();
    fs::write(
        setup.root.join("home/.agents/skills/broken/SKILL.md"),
        "---\nname: broken\ndescription: [private skill field]\n---\nbody",
    )
    .unwrap();
    fs::write(
        setup.root.join("project/.claude/CLAUDE.md"),
        "private prompt text",
    )
    .unwrap();
    fs::write(
        setup.root.join("project/.codex/config.toml"),
        "[mcp_servers.alpha]\napi_key='private-MCP-key'\n",
    )
    .unwrap();
    let project = setup.root.join("project").canonicalize().unwrap();
    fs::write(setup.root.join("home/.claude.json"),serde_json::json!({
        "mcpServers":{"shared":{"token":"private-msg"}},
        "projects":{project.to_str().unwrap():{"mcpServers":{"local":{}}},"/elsewhere":{"mcpServers":{"foreign":{}}}}
    }).to_string()).unwrap();
    for enabled in [true, false] {
        let checks = report(
            setup
                .doctor()
                .args(["-c", &format!("instructions.sources.claude={enabled}")]),
            1,
        );
        let instruction = check(&checks, "layouts.claude.instruction")["message"]
            .as_str()
            .unwrap();
        assert!(instruction.contains(".claude/CLAUDE.md"));
        assert!(instruction.contains(if enabled {
            "Loaded in prompt"
        } else {
            "disabled by configuration"
        }));
        assert!(
            check(&checks, "layouts.codex.mcp")["message"]
                .as_str()
                .unwrap()
                .contains("declared servers: alpha")
        );
        assert!(
            check(&checks, "layouts.agents.skills")["message"]
                .as_str()
                .unwrap()
                .contains(".agents/skills")
        );
        assert!(
            check(&checks, "layouts.skill")["message"]
                .as_str()
                .unwrap()
                .contains("greeting/SKILL.md")
        );
        assert!(
            checks.iter().any(|check| check["message"]
                .as_str()
                .unwrap()
                .ends_with("broken/SKILL.md (invalid skill manifest)")),
            "{checks:?}"
        );
        let private = check(&checks, "layouts.claude.mcp")["message"]
            .as_str()
            .unwrap();
        assert!(private.contains(if enabled {
            "declared servers: local, shared"
        } else {
            "disabled by configuration"
        }));
        assert!(!private.contains("foreign"));
        let serialized = serde_json::to_string(&checks).unwrap();
        assert!(
            !serialized.contains("private prompt text")
                && !serialized.contains("private-MCP-key")
                && !serialized.contains("private skill body")
                && !serialized.contains("private skill field")
        );
    }
}

/// The name, status and message of each instruction file in the report.
fn instruction_checks(checks: &[Value]) -> Vec<[&str; 3]> {
    checks
        .iter()
        .filter(|c| c["name"].as_str().unwrap().ends_with("instruction"))
        .map(|c| [&c["name"], &c["status"], &c["message"]].map(|v| v.as_str().unwrap()))
        .collect()
}

#[test]
fn every_instruction_file_a_session_would_skip_or_cut_is_listed_once() {
    let setup = Setup::new();
    let user = setup.root.join("store/config/AGENTS.md");
    fs::create_dir_all(user.parent().unwrap()).unwrap();
    fs::write(&user, "private prompt text ".repeat(2_000)).unwrap();
    fs::write(setup.root.join("outside.md"), "private prompt text").unwrap();
    let project = setup.root.join("project").canonicalize().unwrap();
    // A directory in place of a file is unusable for every user.
    for blocked in ["AGENTS.md", ".claude/CLAUDE.md"] {
        fs::create_dir_all(project.join(blocked)).unwrap();
    }
    fs::write(
        project.join("CLAUDE.md"),
        "Read @CLAUDE.md, @AGENTS.md and @../outside.md.",
    )
    .unwrap();
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
    let message = |path: PathBuf, state| format!("{} ({state})", path.display());
    let capped = "Limited by the instruction byte cap";
    let claude = "layouts.claude.instruction";
    let other = "layouts.instruction";
    let expected = [
        (claude, "ok", message(project.join("CLAUDE.md"), capped)),
        (
            claude,
            "warning",
            message(project.join(".claude/CLAUDE.md"), "not a regular file"),
        ),
        (
            other,
            "warning",
            message(project.join("AGENTS.md"), "not a regular file"),
        ),
        (
            other,
            "warning",
            message(project.join("CLAUDE.md"), "instruction import cycle"),
        ),
        (
            other,
            "warning",
            message(
                project.join("AGENTS.md"),
                "instruction import is not a regular file",
            ),
        ),
        (
            other,
            "warning",
            message(
                project.join("../outside.md"),
                "external import requires host authorization: list the file in \
                 `external_imports`, in your own [instructions] settings, to allow it",
            ),
        ),
        (other, "ok", message(user, capped)),
    ];
    let expected: Vec<_> = expected
        .iter()
        .map(|(name, status, message)| [*name, *status, message.as_str()])
        .collect();
    assert_eq!(instruction_checks(&checks), expected);
    assert!(
        !serde_json::to_string(&checks)
            .unwrap()
            .contains("private prompt text")
    );
}

/// The status and message of each check of agent files in the report.
fn agent_checks(checks: &[Value]) -> Vec<[&str; 2]> {
    checks
        .iter()
        .filter(|c| c["name"] == "layouts.agent")
        .map(|c| [&c["status"], &c["message"]].map(|v| v.as_str().unwrap()))
        .collect()
}

/// Writes an agent file with this front matter and a body.
fn write_agent(path: PathBuf, header: &str) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, format!("---\n{header}\n---\nprivate-prompt")).unwrap();
    path
}

const UNTRUSTED: &str = "Project-defined programs and permission grants are restricted. Use verona trust to review this checkout.";

/// Agent files in the order of the report: the directory that holds `agents/`,
/// the name, the front matter, and what the report says, which is nothing for a
/// file that loads in full.
const AGENT_FILES: &[[&str; 4]] = &[
    [
        "project/.verona",
        "a-good",
        "description: Test\ntools: [read]",
        "",
    ],
    [
        "project/.verona",
        "b-misspelled",
        "description: Test\ntool: private-value",
        "skipped: unrecognized field tool at line 3",
    ],
    [
        "project/.verona",
        "c-type",
        "description: Test\ntools: private-value",
        "skipped: invalid front matter at line 3",
    ],
    [
        "project/.verona",
        "d-repeated",
        "description: Test\nrole: private-value\nrole: private-value",
        "skipped: repeated field at line 4",
    ],
    [
        "project/.verona",
        "e-blank",
        "description: Test\nrole: ' '",
        "skipped: role must contain non-whitespace text",
    ],
    [
        "store/config",
        "missing",
        "role: child",
        "skipped: missing field description",
    ],
    // The test saves a catalog with this alias.
    [
        "project/.claude",
        "a-alias",
        "name: fixture\ndescription: Test\nmodel: fixture-alias",
        "",
    ],
    [
        "project/.claude",
        "a-good",
        "name: fixture\ndescription: Test\nmodel: sonnet\ntools: Read, Grep",
        "",
    ],
    [
        "project/.claude",
        "a-inherit",
        "name: fixture\ndescription: Test\nmodel: inherit",
        "",
    ],
    [
        "project/.claude",
        "b-misspelled",
        "name: fixture\ndescription: Test\nmaxTurn: private-value",
        "skipped: unrecognized field maxTurn could be a misspelled maxTurns",
    ],
    [
        "project/.claude",
        "c-limits",
        "name: fixture\ndescription: Test\npermissionMode: private-value\nhooks: private-value",
        "skipped: Verona does not support permissionMode, hooks",
    ],
    [
        "project/.claude",
        "d-model",
        "name: fixture\ndescription: Test\nmodel: private-value",
        "skipped: the field model names a model that Verona does not know",
    ],
    // Claude Code has this name for a session and not for an agent.
    [
        "project/.claude",
        "d-session-model",
        "name: fixture\ndescription: Test\nmodel: best",
        "skipped: the field model names a model that Verona does not know",
    ],
    [
        "project/.claude",
        "e-denied",
        "name: fixture\ndescription: Test\ndisallowedTools: private-value",
        "skipped: the field disallowedTools names a tool, or some uses of one, that Verona cannot deny",
    ],
    [
        "project/.claude",
        "e-skill",
        "name: fixture\ndescription: Test\ndisallowedTools: Skill(private-value)",
        "skipped: the field disallowedTools names a tool, or some uses of one, that Verona cannot deny",
    ],
    [
        "project/.claude",
        "f-type",
        "name: fixture\ndescription: Test\ntools: {private-value: private-value}",
        "skipped: missing or invalid field tools",
    ],
    [
        "project/.claude",
        "g-yaml",
        "name: fixture\ndescription: Test\ncolor: [private-value",
        "skipped: invalid front matter at line 4",
    ],
    // The engine adds this tool to a session itself.
    [
        "project/.claude",
        "g-engine-tool",
        "name: fixture\ndescription: Test\ndisallowedTools: load_skill",
        "",
    ],
    [
        "home/.claude",
        "missing",
        "name: fixture",
        "skipped: missing or invalid field description",
    ],
    // The report has the files that load after the ones that do not.
    [
        "project/.claude",
        "h-ignored",
        "name: fixture\ndescription: Test\ncolor: private-value\nfixture-key: private-value",
        "imported in part: Verona does not use the field color",
    ],
    [
        "project/.claude",
        "h-ignored",
        "name: fixture\ndescription: Test\ncolor: private-value\nfixture-key: private-value",
        "imported in part: Verona does not use the field fixture-key",
    ],
    [
        "project/.claude",
        "i-tools",
        "name: fixture\ndescription: Test\ntools: [Read, private-value, other-private-value, Bash(private-value)]",
        "imported in part: the field tools allows only some uses of a tool, and Verona skips such an entry",
    ],
    [
        "project/.claude",
        "i-tools",
        "name: fixture\ndescription: Test\ntools: [Read, private-value, other-private-value, Bash(private-value)]",
        "imported in part: the field tools names a tool that Verona does not know",
    ],
];

#[test]
fn every_agent_file_that_is_skipped_or_imported_in_part_is_listed_without_its_values() {
    let setup = Setup::new();
    let mut feed: Value = serde_json::from_str(verona_catalog::snapshot::SNAPSHOT_JSON).unwrap();
    feed["anthropic"]["models"]["claude-sonnet-5-6"]["aliases"] =
        serde_json::json!(["fixture-alias"]);
    saved_catalog::save(
        &setup.root.join("store"),
        &feed.to_string(),
        verona_catalog::snapshot::SNAPSHOT_CHANGED,
    );
    let mut expected = Vec::new();
    for [dir, name, header, reason] in AGENT_FILES {
        let path = format!("{dir}/agents/{name}.md");
        // Give each agent a name of its own, so that no other one hides it.
        let header = header.replace("name: fixture\n", &format!("name: claude-{name}\n"));
        write_agent(setup.root.join(&path), &header);
        if !reason.is_empty() {
            expected.push(format!("/{path} ({reason})"));
        }
    }
    let mut doctor = setup.doctor();
    let output = doctor.env("ANTHROPIC_API_KEY", "fixture").output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let checks = report(&mut doctor, 0);
    // Nobody has trusted this checkout. A session reads these files anyway.
    assert_eq!(check(&checks, "workspace.trust")["message"], UNTRUSTED);
    let found = agent_checks(&checks);
    assert_eq!(found.len(), expected.len(), "{found:#?}");
    for ([status, message], end) in found.iter().zip(&expected) {
        assert_eq!(*status, "warning");
        assert!(message.ends_with(end), "{message}\n{end}");
    }
    let printed: Vec<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("[warning] layouts.agent: "))
        .collect();
    let messages: Vec<_> = found.iter().map(|[_, message]| *message).collect();
    assert_eq!(printed, messages);
    let json = serde_json::to_string(&checks).unwrap();
    for output in [text, json] {
        assert!(!output.contains("private-"), "{output}");
    }
}

#[cfg(unix)]
#[test]
fn an_agent_file_outside_the_project_is_listed_and_not_read() {
    let setup = Setup::new();
    let project = setup.root.join("project").canonicalize().unwrap();
    let outside = write_agent(setup.root.join("outside.md"), "misspelled: private-value");
    let mut expected = Vec::new();
    for dir in [".verona", ".claude"] {
        let agents = project.join(dir).join("agents");
        fs::create_dir_all(&agents).unwrap();
        // A search for Claude Code's files would enter a real directory.
        std::os::unix::fs::symlink(".", agents.join("directory.md")).unwrap();
        std::os::unix::fs::symlink(&outside, agents.join("link.md")).unwrap();
        for (file, reason) in [
            ("directory.md", "not a regular file"),
            (
                "link.md",
                "resolves outside the project or user directory that holds it",
            ),
        ] {
            let path = agents.join(file);
            expected.push(format!("{} (skipped: {reason})", path.display()));
        }
    }
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
    let expected: Vec<_> = expected.iter().map(|m| ["warning", m.as_str()]).collect();
    assert_eq!(agent_checks(&checks), expected);
}

#[test]
fn an_agent_file_is_listed_once_when_the_project_is_the_home_directory() {
    let setup = Setup::new();
    let project = setup.root.join("project").canonicalize().unwrap();
    let path = write_agent(project.join(".claude/agents/a.md"), "name: a");
    let mut doctor = setup.doctor();
    doctor
        .env("HOME", &project)
        .env("ANTHROPIC_API_KEY", "fixture");
    let expected = format!(
        "{} (skipped: missing or invalid field description)",
        path.display()
    );
    let checks = report(&mut doctor, 0);
    assert_eq!(agent_checks(&checks), [["warning", expected.as_str()]]);
}

#[test]
fn claude_agent_files_are_not_checked_when_a_session_would_not_load_them() {
    let setup = Setup::new();
    let project = setup.root.join("project").canonicalize().unwrap();
    write_agent(project.join(".claude/agents/a.md"), "color: red");
    let native = write_agent(project.join(".verona/agents/a.md"), "color: red");
    fs::write(
        project.join(".verona/config.toml"),
        "[instructions.sources]\nclaude = false\n",
    )
    .unwrap();
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
    let skipped = format!(
        "{} (skipped: unrecognized field color at line 2)",
        native.display()
    );
    assert_eq!(
        agent_checks(&checks),
        [
            [
                "ok",
                "Agent files for Claude Code are not checked or loaded: disabled by configuration."
            ],
            ["warning", skipped.as_str()],
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_field_and_a_path_in_an_agent_check_cannot_control_the_terminal() {
    let setup = Setup::new();
    let project = setup.root.join("project").canonicalize().unwrap();
    // YAML reads these escapes as the characters.
    let key = format!("\"{}\"", hostile::SHOWN);
    for (dir, required) in [(".verona", ""), (".claude", "name: fixture\n")] {
        let path = project.join(format!("{dir}/agents/{}.md", hostile::NAME));
        write_agent(path, "description: Test");
        let path = project.join(format!("{dir}/agents/key.md"));
        write_agent(path, &format!("{required}description: Test\n{key}: x"));
    }
    let mut doctor = setup.doctor();
    let output = doctor.env("ANTHROPIC_API_KEY", "fixture").output().unwrap();
    let text = hostile::printed(output.stdout);
    let shown = hostile::SHOWN;
    let lines: Vec<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("[warning] layouts.agent: "))
        .collect();
    let native = project.join(".verona/agents").display().to_string();
    let claude = project.join(".claude/agents").display().to_string();
    let expected = [
        format!("{native}/key.md (skipped: unrecognized field {shown} at line 3)"),
        format!("{native}/{shown}.md (skipped: the file name is not a valid name)"),
        format!("{claude}/{shown}.md (skipped: the file name is not a valid name)"),
        format!("{claude}/key.md (imported in part: Verona does not use the field {shown})"),
    ];
    assert_eq!(lines, expected);

    let checks = report(&mut doctor, 0);
    let messages = agent_checks(&checks);
    let expected = expected.map(|line| line.replace(shown, hostile::NAME));
    let expected: Vec<_> = expected.iter().map(|m| ["warning", m.as_str()]).collect();
    assert_eq!(messages, expected);
}

/// No session starts with settings that cannot say what the model may read, so
/// nothing says which instruction files one would load.
#[test]
fn instruction_files_are_not_checked_without_usable_rules_or_ignore_files() {
    let setup = Setup::new();
    let project = setup.root.join("project").canonicalize().unwrap();
    fs::write(project.join("CLAUDE.md"), "private prompt text").unwrap();
    setup.user_file("permissions.deny = ['Edit(']");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 1);
    assert_eq!(check(&checks, "permissions")["status"], "failed");
    let state = "not checked, because the permission rules cannot be used";
    let message = format!("{} ({state})", project.join("CLAUDE.md").display());
    assert_eq!(
        instruction_checks(&checks),
        [["layouts.claude.instruction", "warning", message.as_str()]]
    );

    setup.user_file("visibility.ignore_files = ['private/value']");
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 1);
    let failed = check(&checks, "layouts")["message"].as_str().unwrap();
    assert!(
        failed.starts_with("Invalid value for visibility.ignore_files at "),
        "{failed}"
    );
    assert!(!failed.contains("private/value"), "{failed}");
}

#[cfg(target_os = "linux")]
#[test]
fn an_override_that_cannot_be_read_is_a_warning() {
    let setup = Setup::new();
    let project = setup.root.join("project").canonicalize().unwrap();
    fs::write(project.join("AGENTS.md"), "replaced rules").unwrap();
    let path = project.join("AGENTS.override.md");
    // A regular file that opens but cannot be read, even by root. The user
    // allows it, because it is outside the project.
    std::os::unix::fs::symlink("/proc/self/mem", &path).unwrap();
    setup.user_file("instructions.external_imports = ['/proc/self/mem']");
    let error = fs::read(&path).unwrap_err();
    // A second name for the same file gets its own warning.
    let alias = project.join("CLAUDE.md");
    std::os::unix::fs::symlink(&path, &alias).unwrap();
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 0);
    let [path, alias] = [path, alias].map(|p| format!("{} ({error})", p.display()));
    assert_eq!(
        instruction_checks(&checks),
        [
            ["layouts.claude.instruction", "warning", alias.as_str()],
            ["layouts.codex.instruction", "warning", path.as_str()],
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_home_path_without_a_home_directory_is_a_warning() {
    let setup = Setup::new();
    setup.user_file("instructions.external_imports = ['~/listed.md']");
    let project = setup.root.join("project").canonicalize().unwrap();
    let path = project.join("CLAUDE.md");
    fs::write(&path, "Read @~/notes.md.").unwrap();
    let mut doctor = setup.doctor();
    doctor
        .env("HOME", "relative/home")
        .env("ANTHROPIC_API_KEY", "fixture");
    let checks = report(&mut doctor, 0);
    let loaded = format!("{} (Loaded in prompt)", path.display());
    assert_eq!(
        instruction_checks(&checks),
        [
            ["layouts.claude.instruction", "ok", loaded.as_str()],
            [
                "layouts.instruction",
                "warning",
                "~/notes.md (instruction import needs a home directory)"
            ],
            [
                "layouts.instruction",
                "warning",
                "~/listed.md (an entry of `external_imports`, in the [instructions] settings, \
                 needs a home directory)"
            ],
        ]
    );
}

#[test]
fn claude_state_declarations_are_read_with_the_session_startup_rules() {
    let setup = Setup::new();
    fs::create_dir_all(setup.root.join("home")).unwrap();
    let file = setup.root.join("home/.claude.json");
    let checked = "Checked by the servers.claude diagnostic";
    for (servers, layout, failure) in [
        (
            serde_json::json!({"off":{"command":"a","enabled":false},"on":{"command":"a"}}),
            "declared servers: off, on",
            None,
        ),
        (
            serde_json::json!({"bad":{"command":"a","enabled":"private-value"}}),
            "declared servers: bad",
            Some((
                "server.bad",
                format!(
                    "{}: invalid MCP server setting mcpServers.bad.enabled: \
                     enablement must be a boolean",
                    file.display()
                ),
            )),
        ),
        (
            serde_json::json!({"bad":"private-value"}),
            checked,
            Some((
                "servers.claude",
                format!(
                    "Cannot use {}: MCP declaration must be an object",
                    file.display()
                ),
            )),
        ),
    ] {
        fs::write(&file, serde_json::json!({"mcpServers":servers}).to_string()).unwrap();
        let exit = i32::from(failure.is_some());
        let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), exit);
        if let Some((name, message)) = failure {
            let failed = check(&checks, name);
            assert_eq!(failed["status"], "failed");
            assert_eq!(failed["message"], message);
        }
        let state = check(&checks, "layouts.claude.mcp");
        assert_eq!(state["status"], "ok");
        assert!(
            state["message"].as_str().unwrap().contains(layout),
            "{state}"
        );
        assert!(
            !serde_json::to_string(&checks)
                .unwrap()
                .contains("private-value")
        );
    }
    fs::write(
        setup.root.join("home/.claude.json"),
        b"{\"mcpServers\":\xff}",
    )
    .unwrap();
    let checks = report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), 1);
    let failed = check(&checks, "servers.claude");
    assert_eq!(failed["status"], "failed");
    assert_eq!(
        failed["message"],
        format!(
            "Cannot use {}: the file is not UTF-8: \
             invalid utf-8 sequence of 1 bytes from index 14",
            file.display()
        )
    );
    let state = &check(&checks, "layouts.claude.mcp")["message"];
    assert!(state.as_str().unwrap().contains(checked), "{state}");
}

#[test]
fn harness_home_overrides_select_the_matching_configuration_and_instruction_files() {
    let setup = Setup::new();
    let custom = setup.root.join("custom");
    fs::create_dir_all(&custom).unwrap();
    fs::create_dir_all(setup.root.join("home")).unwrap();
    fs::write(
        setup.root.join("home/.claude.json"),
        r#"{"mcpServers":{"wrong-account":{}}}"#,
    )
    .unwrap();
    fs::write(
        custom.join(".claude.json"),
        r#"{"mcpServers":{"selected-account":{}}}"#,
    )
    .unwrap();
    fs::write(custom.join("AGENTS.md"), "custom Codex guidance").unwrap();
    fs::write(custom.join("CLAUDE.md"), "custom Claude guidance").unwrap();
    let checks = report(
        setup
            .doctor()
            .env("CLAUDE_CONFIG_DIR", &custom)
            .env("CODEX_HOME", &custom),
        1,
    );
    let state = check(&checks, "layouts.claude.mcp")["message"]
        .as_str()
        .unwrap();
    assert!(state.contains("selected-account") && !state.contains("wrong-account"));
    for source in ["layouts.claude.instruction", "layouts.codex.instruction"] {
        assert!(
            check(&checks, source)["message"]
                .as_str()
                .unwrap()
                .contains("Loaded in prompt")
        );
    }
}

#[test]
fn empty_or_relative_harness_home_overrides_are_ignored() {
    let setup = Setup::new();
    let home = setup.root.join("home");
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::write(
        home.join(".claude.json"),
        r#"{"mcpServers":{"home-account":{}}}"#,
    )
    .unwrap();
    fs::write(home.join(".codex/AGENTS.md"), "home Codex guidance").unwrap();
    let checks = report(
        setup
            .doctor()
            .env("CLAUDE_CONFIG_DIR", "")
            .env("CODEX_HOME", "custom"),
        1,
    );
    let state = check(&checks, "layouts.claude.mcp")["message"]
        .as_str()
        .unwrap();
    assert!(
        state.starts_with(&home.join(".claude.json").display().to_string())
            && state.contains("home-account"),
        "{state}"
    );
    let codex = check(&checks, "layouts.codex.instruction")["message"]
        .as_str()
        .unwrap();
    assert_eq!(
        codex,
        format!(
            "{} (Loaded in prompt)",
            home.join(".codex/AGENTS.md").display()
        )
    );
}

#[test]
fn an_empty_base_url_variable_selects_the_default_endpoint() {
    let setup = Setup::new();
    let checks = report(
        setup
            .doctor()
            .env("OPENAI_API_KEY", "fixture-key")
            .env("ANTHROPIC_BASE_URL", "")
            .env("OPENAI_BASE_URL", "")
            .env("GEMINI_BASE_URL", ""),
        0,
    );
    assert!(
        !checks
            .iter()
            .any(|c| c["name"].as_str().unwrap().starts_with("transport.")),
        "{checks:?}"
    );
    assert_eq!(check(&checks, "role.main")["status"], "ok");
}

/// The account's home directory from the user database, looked up by name so
/// that `HOME` plays no part.
#[cfg(unix)]
fn account_home() -> String {
    let output = Command::new("sh")
        .args(["-c", r#"eval "printf %s ~$(id -un)""#])
        .env_remove("HOME")
        .output()
        .expect("look up the account's home directory");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).expect("UTF-8 home directory")
}

/// Runs doctor with `HOME` set to `home`, or removed for `None`, and without
/// `VERONA_HOME` or the XDG variables, so the storage roots come from the
/// home directory. A working directory that does not exist stops doctor
/// after the home and storage checks, before it reads configuration or
/// credentials under the account's real home.
#[cfg(unix)]
fn doctor_with_home(home: Option<&str>) -> Vec<Value> {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let missing = dir.path().join("missing");
    let mut command = Command::new(verona_testkit::binary_path!("verona"));
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .arg("doctor")
        .arg("-C")
        .arg(missing);
    if let Some(home) = home {
        command.env("HOME", home);
    }
    report(&mut command, 1)
}

#[cfg(unix)]
#[test]
fn storage_roots_and_the_permission_home_agree_when_home_is_unset_or_empty() {
    let account = account_home();
    assert!(std::path::Path::new(&account).is_absolute(), "{account:?}");
    for home in [None, Some("")] {
        let checks = doctor_with_home(home);
        let reported = check(&checks, "home");
        assert_eq!(reported["status"], "ok", "HOME={home:?}: {reported}");
        assert_eq!(reported["message"], account.as_str(), "HOME={home:?}");
        for root in ["config", "data", "state", "cache", "logs"] {
            let message = check(&checks, &format!("storage.{root}"))["message"]
                .as_str()
                .expect("storage message");
            assert!(
                std::path::Path::new(message).starts_with(&account),
                "HOME={home:?}: storage.{root} is {message:?}, outside {account:?}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn a_relative_home_gives_neither_storage_roots_nor_a_permission_home() {
    let checks = doctor_with_home(Some("relative/home"));
    assert_eq!(check(&checks, "home")["status"], "warning");
    let storage = check(&checks, "storage");
    assert_eq!(storage["status"], "failed");
    assert!(
        storage["message"]
            .as_str()
            .expect("storage message")
            .contains("absolute home directory"),
        "{storage}"
    );
    assert!(
        !checks
            .iter()
            .any(|c| c["name"].as_str().unwrap().starts_with("storage.")),
        "{checks:?}"
    );
}

// The CLI accepts these handlers but cannot end a session to run them (#795).
#[test]
fn session_end_hooks_are_a_warning_and_invalid_hook_settings_still_fail() {
    let setup = Setup::new();
    let handler = |name: &str, point: &str| {
        format!(
            "[[hooks.handlers]]\nname='{name}'\npoint='{point}'\ntype='command'\n\
             command='/bin/true'\ntimeout_secs=5\n"
        )
    };
    let doctor = || {
        let mut command = setup.doctor();
        command.env("ANTHROPIC_API_KEY", "fixture");
        command
    };
    setup.user_file(&handler("prompt-log", "user_message"));
    let checks = report(&mut doctor(), 0);
    assert!(!checks.iter().any(|c| c["name"] == "hooks"), "{checks:?}");

    setup.user_file(&format!(
        "{}{}",
        handler("prompt-log", "user_message"),
        handler("cleanup", "session_end")
    ));
    let checks = report(&mut doctor(), 0);
    let hooks = check(&checks, "hooks");
    assert_eq!(hooks["status"], "warning");
    let message = hooks["message"].as_str().expect("message");
    for expected in ["session_end", "`cleanup`", "verona CLI", "issues/399"] {
        assert!(message.contains(expected), "{message}");
    }
    assert!(!message.contains("prompt-log"), "{message}");
    let text = doctor().output().expect("text doctor");
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).expect("UTF-8 output");
    assert!(
        text.contains(&format!("[warning] hooks: {message}\n")),
        "{text}"
    );

    setup.user_file("");
    fs::create_dir_all(setup.root.join("home/.claude")).expect("create Claude home");
    fs::write(
        setup.root.join("home/.claude/settings.json"),
        serde_json::json!({"hooks":{
            "SessionEnd":[{"hooks":[{"type":"command","command":"echo done"}]}]
        }})
        .to_string(),
    )
    .expect("write Claude settings");
    let checks = report(&mut doctor(), 0);
    let hooks = check(&checks, "hooks");
    assert_eq!(hooks["status"], "warning");
    let message = hooks["message"].as_str().expect("message");
    assert!(
        message.contains("`claude.user.SessionEnd.0.0`"),
        "{message}"
    );
    assert!(!message.contains("echo"), "{message}");

    setup.user_file(&format!(
        "{}failure_policy='block'\n",
        handler("cleanup", "session_end")
    ));
    let checks = report(&mut doctor(), 1);
    let failures: Vec<_> = checks.iter().filter(|c| c["name"] == "hooks").collect();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0]["status"], "failed");
    let message = failures[0]["message"].as_str().expect("message");
    assert!(message.contains(".toml:1:"), "{message}");
    assert!(
        message.ends_with(
            " (user layer): key `hooks.handlers`: cannot register handler `cleanup`: \
             failure_policy only applies to before_tool"
        ),
        "{message}"
    );
}

#[test]
fn the_report_says_which_model_catalog_is_in_use_and_when_to_refresh_it() {
    let setup = Setup::new();
    let doctor = |config: &str, code: i32| {
        setup.user_file(config);
        report(setup.doctor().env("ANTHROPIC_API_KEY", "fixture"), code)
    };
    let bundled = format!(
        "Using the bundled model catalog of {}.",
        verona_catalog::snapshot::SNAPSHOT_DATE
    );
    let checks = doctor("", 0);
    assert_eq!(check(&checks, "catalog")["status"], "ok");
    assert_eq!(check(&checks, "catalog")["message"], bundled);

    let home = setup.root.join("store");
    let feed = saved_catalog::feed_without("anthropic", "claude-opus-5-6").to_string();
    let newer_main = "[providers.anthropic.roles.main]\nmodel = 'claude-opus-5-6'\n";
    for (text, at, reason) in [
        (&*feed, saved_catalog::OLDER, "older than the bundled one."),
        (
            "{",
            verona_catalog::snapshot::SNAPSHOT_CHANGED,
            "catalog JSON is invalid: EOF while parsing an object at line 1 column 1.",
        ),
    ] {
        saved_catalog::save(&home, text, at);
        let checks = doctor(newer_main, 0);
        let catalog = check(&checks, "catalog");
        assert_eq!(catalog["status"], "warning");
        assert_eq!(
            catalog["message"],
            format!("{bundled} Passed over the saved one: {reason}")
        );
        assert_eq!(
            catalog["fix"],
            "Run `verona models refresh` to replace the saved catalog."
        );
        assert_eq!(check(&checks, "role.main")["status"], "ok");
    }

    saved_catalog::save(&home, &feed, verona_catalog::snapshot::SNAPSHOT_CHANGED);
    let checks = doctor(newer_main, 1);
    let catalog = check(&checks, "catalog");
    assert_eq!(catalog["status"], "ok");
    assert_eq!(catalog["message"], "Using the saved model catalog.");
    let main = check(&checks, "role.main");
    assert_eq!(main["status"], "failed");
    let fix = main["fix"].as_str().expect("fix");
    assert!(fix.contains("`verona models refresh`"), "{fix}");
}
