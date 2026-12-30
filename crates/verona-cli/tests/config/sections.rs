//! Compare offline validation with the owners of the built-in settings (#1035).

use std::{collections::BTreeSet, path::Path, process::Command};

use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

use serde_json::Value;
use verona_config::{
    load::{Config, Loader},
    schema::{
        ASK_USER, BUDGETS, CHAT_COMPLETIONS, CHECKPOINTS, CHECKS, CREDENTIALS, DECISION, EDITING,
        HOOKS, INSTRUCTIONS, LOGIN_ENVIRONMENT, LSP, MCP, PERMISSIONS, PROMPT_CACHE, PROVIDERS,
        ROLES, SANDBOX, Schema, SectionSpec, VISIBILITY, WEB_SEARCH,
    },
};
use verona_credentials::{environment::SecretEnvironment, resolve::CredentialsConfig};
use verona_testkit::checkout::config_root;

use super::Project;
use Activation::{Host, Merged, Trusted};
use Peer::{Decoder, Models};

// Describes the sample key. A section may have keys with different authority.
#[derive(Clone, Copy)]
enum Activation {
    Merged,
    Trusted,
    Host,
}

#[derive(Clone, Copy)]
enum Peer {
    Decoder(fn(&Config, &Path) -> bool),
    Models,
}

#[derive(Clone, Copy)]
enum Decision {
    Offline(Activation, &'static str, &'static str, Peer),
    Inactive(&'static str),
}

const fn example(
    section: SectionSpec,
    active: Activation,
    accepted: &'static str,
    rejected: &'static str,
    peer: Peer,
) -> (SectionSpec, Decision) {
    (section, Decision::Offline(active, accepted, rejected, peer))
}

const CASES: &[(SectionSpec, Decision)] = &[
    example(
        ROLES,
        Merged,
        "roles.reviewer.fallback='main'",
        "roles.reviewer.fallback='reviewer'",
        Models,
    ),
    example(
        PROVIDERS,
        Merged,
        "providers.priority.global=['openai']",
        "providers.priority.global=42",
        Models,
    ),
    example(
        PERMISSIONS,
        Merged,
        "permissions.approval_timeout_ms=250",
        "permissions.approval_timeout_ms=0",
        Decoder(|c, _| verona_permissions::approval::ApprovalConfig::from_config(c).is_ok()),
    ),
    // Even disabled capture has a timeout on an unsandboxed Unix host.
    #[cfg(unix)]
    example(
        LOGIN_ENVIRONMENT,
        Host,
        "login_environment.timeout_ms=250",
        "login_environment.timeout_ms=0",
        Decoder(|c, _| {
            c.section::<verona_exec::login::LoginSettings>(&LOGIN_ENVIRONMENT)
                .is_ok()
        }),
    ),
    #[cfg(not(unix))]
    (
        LOGIN_ENVIRONMENT,
        Decision::Inactive("Only Unix has login shell capture."),
    ),
    example(
        ASK_USER,
        Host,
        "ask_user.default_option=2",
        "ask_user.default_option=5",
        Decoder(host_controls),
    ),
    example(
        CHECKS,
        Trusted,
        "checks.after_edit='private-sentinel'",
        "checks.after_edit=['private-sentinel']",
        Decoder(|c, _| verona_core::checks::configured(c).is_ok()),
    ),
    example(
        HOOKS,
        Trusted,
        "hooks.handlers=[{name='audit',point='user_message',type='command',command='private-sentinel',timeout_secs=1}]",
        "hooks.handlers=[{name='audit',point='user_message',type='command',command='private-sentinel',timeout_secs=0}]",
        Decoder(|c, root| {
            verona_hooks::config::load(c, root, &config_root(root), false, None).is_ok()
        }),
    ),
    example(
        DECISION,
        Merged,
        "decision.rules=[{question='route',state='^ready$',option='private-sentinel',confidence=0.75}]",
        "decision.rules=[{question='route',state='^ready$',option='private-sentinel',confidence=1.5}]",
        Decoder(|c, _| verona_decision::rules::RulesBackend::from_config(c).is_ok()),
    ),
    example(
        LSP,
        Trusted,
        "lsp.diagnostics.timeout_ms=250",
        "lsp.diagnostics.timeout_ms=0",
        Decoder(|c, _| verona_lsp::registry::Registry::from_config(c).is_ok()),
    ),
    example(
        INSTRUCTIONS,
        Merged,
        "instructions.precedence='agents_last'",
        "instructions.precedence='first'",
        Decoder(|c, _| {
            c.section::<verona_instructions::imports::InstructionSettings>(&INSTRUCTIONS)
                .is_ok()
        }),
    ),
    example(
        VISIBILITY,
        Merged,
        "visibility.ignore_files=['.aiexclude']",
        "visibility.ignore_files=['../.aiexclude']",
        Decoder(|c, _| verona_config::ignore_files::visibility(c).is_ok()),
    ),
    example(
        CHECKPOINTS,
        Merged,
        "checkpoints.ignore_files=['.aiexclude']",
        "checkpoints.ignore_files=['../.aiexclude']",
        Decoder(|c, _| verona_config::ignore_files::checkpoints(c).is_ok()),
    ),
    example(
        EDITING,
        Merged,
        "editing.default='exact-replace'",
        "editing.default='both'",
        Decoder(|c, _| {
            c.section::<verona_tools_patch::selection::EditPolicy>(&EDITING)
                .is_ok()
        }),
    ),
    example(
        BUDGETS,
        Host,
        "budgets.session.tokens=1000",
        "budgets.session.tokens='lots'",
        Decoder(host_controls),
    ),
    example(
        PROMPT_CACHE,
        Merged,
        "prompt_cache.anthropic_ttl='1h'",
        "prompt_cache.anthropic_ttl='private-sentinel'",
        Decoder(|c, _| verona_core::controls::anthropic_cache_ttl(c).is_ok()),
    ),
    example(
        CHAT_COMPLETIONS,
        Host,
        "chat_completions.lab.base_url='https://example.invalid/v1'",
        "chat_completions.lab.base_url='https://user:private-sentinel@example.invalid/v1'",
        Models,
    ),
    example(
        WEB_SEARCH,
        Host,
        "web_search.searxng_url='https://example.invalid'",
        "web_search.searxng_url='https://user:private-sentinel@example.invalid'",
        Decoder(|c, _| {
            c.section::<verona_tools_web::search::Settings>(&WEB_SEARCH)
                .is_ok()
        }),
    ),
    example(
        MCP,
        Trusted,
        "mcp.servers.lab.url='https://example.invalid/mcp'",
        "mcp.servers.lab.url='https://user:private-sentinel@example.invalid/mcp'",
        Decoder(|c, root| {
            verona_mcp::config::Servers::discover(
                c,
                &config_root(root),
                root,
                false,
                None,
                &SecretEnvironment::default(),
            )
            .is_ok()
        }),
    ),
    example(
        SANDBOX,
        Host,
        "sandbox.enabled=false",
        "sandbox.enabled=true",
        Decoder(|c, root| {
            c.section::<verona_sandbox::Settings>(&SANDBOX)
                .unwrap()
                .unwrap()
                .configured(root)
                .is_ok()
        }),
    ),
    example(
        CREDENTIALS,
        Host,
        // The variable supplies the key before the helper can run.
        "credentials.lab={env=['ANTHROPIC_API_KEY'],helper=['private-sentinel']}",
        "credentials.lab.helper='private-sentinel'",
        Decoder(|c, _| c.get_section::<CredentialsConfig>().is_ok()),
    ),
];

fn host_controls(host: &Config, _: &Path) -> bool {
    verona_core::controls::validate_host_controls(host).is_ok()
}

fn coverage(schema: &Schema, cases: &[(SectionSpec, Decision)]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for (spec, decision) in cases {
        let name = spec.name;
        if !seen.insert(name) {
            return Err(format!("duplicate validation case for [{name}]"));
        }
        if !schema.is_known(name) {
            return Err(format!("remove the retired validation case for [{name}]"));
        }
        if matches!(decision, Decision::Inactive(reason) if reason.trim().is_empty()) {
            return Err(format!("explain why [{name}] has no offline check"));
        }
        if let Decision::Offline(_, good, bad, _) = decision
            && (good.trim().is_empty() || bad.trim().is_empty())
        {
            return Err(format!("supply both examples for [{name}]"));
        }
    }
    for spec in schema.sections() {
        if !seen.contains(spec.name) {
            return Err(format!(
                "add a validation case for [{}] in tests/config/sections.rs",
                spec.name
            ));
        }
    }
    Ok(())
}

#[test]
fn coverage_names_missing_duplicate_retired_and_unexplained_sections() {
    let new = SectionSpec {
        name: "uncovered",
        ..ROLES
    };
    let mut schema = Schema::builtin();
    schema.register(new);
    let mut cases = CASES.to_vec();
    let problem = |cases: &[_]| coverage(&schema, cases).unwrap_err();
    assert!(problem(&cases).contains("add a validation case for [uncovered]"));
    cases.push(example(new, Merged, " ", "uncovered.limit=0", Models));
    assert!(problem(&cases).contains("supply both examples for [uncovered]"));
    *cases.last_mut().unwrap() = example(
        new,
        Merged,
        "uncovered.limit=1",
        "uncovered.limit=0",
        Models,
    );
    coverage(&schema, &cases).unwrap();
    cases.last_mut().unwrap().1 = Decision::Inactive(" ");
    assert!(problem(&cases).contains("explain why [uncovered]"));
    let entry = cases.last_mut().unwrap();
    entry.1 = Decision::Inactive("Only a live server can negotiate the protocol.");
    coverage(&schema, &cases).unwrap();
    assert!(
        coverage(&Schema::builtin(), &cases)
            .unwrap_err()
            .contains("retired validation case for [uncovered]")
    );
    cases.push((new, Decision::Inactive("Requires a server handshake.")));
    assert!(problem(&cases).contains("duplicate validation case for [uncovered]"));
}

fn json(command: &mut Command, name: &str, accepted: bool) -> Value {
    let out = command.arg("--json").output().unwrap();
    for bytes in [&out.stdout, &out.stderr] {
        assert!(
            !String::from_utf8_lossy(bytes).contains("private-sentinel"),
            "[{name}] exposed a private value"
        );
    }
    let body: Value = serde_json::from_slice(&out.stdout).expect("one JSON report");
    assert_eq!(
        out.status.code(),
        Some(i32::from(!accepted)),
        "[{name}] {body}"
    );
    body
}

fn validate(project: &Project, name: &str, accepted: bool) -> Value {
    let body = json(&mut project.run(&["validate"]), name, accepted);
    assert_eq!(body["valid"], accepted, "[{name}] {body}");
    if !accepted {
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains(name),
            "[{name}] {body}"
        );
    }
    body
}

// Models reads the same role and deployment settings as startup. A malformed
// credential section stops it before it can construct a credential resolver.
fn models(project: &Project, name: &str) -> Value {
    let mut command = project.command("models");
    command.args(["roles", "-c", "credentials.fixture.env=0"]);
    json(&mut command, name, false)
}

#[test]
fn every_builtin_has_an_offline_validation_decision() {
    coverage(&Schema::builtin(), CASES).unwrap();
    let defaults = Project::new();
    assert_eq!(
        validate(&defaults, "defaults", true)["warnings"],
        serde_json::json!([])
    );
    let stop = models(&defaults, "defaults");
    assert!(stop["error"].as_str().unwrap().contains("credential"));
    for &(spec, decision) in CASES {
        let Decision::Offline(_, good, bad, peer) = decision else {
            continue;
        };
        let project = Project::new();
        for (sample, accepted) in [(good, true), (bad, false)] {
            project.write("home/config/config.toml", sample);
            let report = validate(&project, spec.name, accepted);
            if accepted {
                assert_eq!(report["warnings"], serde_json::json!([]), "[{}]", spec.name);
            }
            match peer {
                Decoder(read) => {
                    // Only the user layer is populated, so it is also the host and execution view.
                    let config = Loader::new()
                        .user_file(project.root.join("home/config/config.toml"))
                        .load()
                        .unwrap();
                    assert!(config.get(&spec.path()).is_some(), "[{}]", spec.name);
                    assert_eq!(
                        read(&config, &project.root.join("work")),
                        accepted,
                        "startup [{}]",
                        spec.name
                    );
                }
                Models => {
                    let body = models(&project, spec.name);
                    let expected = if accepted { &stop } else { &report };
                    assert_eq!(body["error"], expected["error"], "[{}]", spec.name);
                }
            }
        }
    }
}

/// An unknown key next to a valid one, in each section and in each table
/// whose keys the loader checks (#1228).
#[test]
fn no_section_accepts_an_unknown_key_without_a_message() {
    coverage(&Schema::builtin(), CASES).unwrap();
    for &(spec, decision) in CASES {
        let Decision::Offline(_, good, _, _) = decision else {
            continue;
        };
        let listed = spec.known_keys.iter().map(|known| known.table);
        for table in listed.chain([&[][..]]) {
            let key = spec.key(table.iter().copied()).child("mystery").to_string();
            let project = Project::new();
            project.write("home/config/config.toml", &format!("{good}\n{key}=1\n"));
            let out = project.run(&["validate", "--json"]).output().unwrap();
            let body: Value = serde_json::from_slice(&out.stdout).unwrap();
            let messages = [&body["error"], &body["warnings"]].map(Value::to_string);
            assert!(
                messages.iter().any(|message| message.contains(&key)),
                "[{}] accepts {key} without a message: {body}",
                spec.name
            );
        }
    }
}

/// The samples above that a session does not read when it starts. Only
/// `config validate` rejects them.
const UNREAD_AT_START: [SectionSpec; 2] = [CHECKPOINTS, DECISION];

/// More keys with an invalid value, which the sample of their section does not
/// have.
const MORE_REJECTED: &[(&str, &str)] = &[
    ("decision.shadow", "3"),
    (
        "decision.shadow",
        "{revision='',sample='challenge',max_requests=1,concurrency=1,timeout_ms=1,\
         min_probability=0.5,min_confidence=0.5}",
    ),
    ("mcp.servers", "3"),
    (
        "mcp.servers",
        "{lab={command='private-sentinel',headers={a='private-sentinel'}}}",
    ),
    ("mcp.servers", "{lab='private-sentinel'}"),
    ("lsp.servers", "3"),
    (
        "lsp.servers",
        "{lab={command='private-sentinel',languages={rust=['rs']}}}",
    ),
    ("permissions.deny", "['Edit(']"),
    ("permissions.default_mode", "'private-sentinel'"),
    ("web_search.hosted", "'private-sentinel'"),
];

/// Runs `command`, with a key for each built-in provider, on a model that
/// `server` stands for.
fn with_models(mut command: Command, server: &str) -> Command {
    for provider in ["ANTHROPIC", "OPENAI", "GEMINI"] {
        command
            .env(format!("{provider}_API_KEY"), "fixture-credential")
            .env(format!("{provider}_BASE_URL"), server);
    }
    command
}

/// The name and the message of each failed check of `verona doctor`.
fn failed_checks(project: &Project, name: &str, server: &str) -> Vec<(String, String)> {
    let mut doctor = with_models(project.command("doctor"), server);
    let output = doctor.output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("private-sentinel"), "[{name}] {text}");
    let failed: Vec<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("[failed] ")?.split_once(": "))
        .map(|(check, message)| (check.to_owned(), message.to_owned()))
        .collect();
    let code = i32::from(!failed.is_empty());
    assert_eq!(output.status.code(), Some(code), "[{name}] {text}");
    failed
}

/// `verona run`, `config validate` and `doctor` accept and reject the same
/// values. Where they reject one, `run` stops before it sends a request with
/// the error of `validate`, and `doctor` has one failed check, which names the
/// key (#1465).
#[tokio::test]
async fn each_command_rejects_a_value_that_no_session_can_start_with() {
    coverage(&Schema::builtin(), CASES).unwrap();
    // An answer that `run` does not retry.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let mut samples = Vec::new();
    for &(spec, decision) in CASES {
        if let Decision::Offline(_, good, bad, _) = decision {
            let starts = UNREAD_AT_START
                .iter()
                .any(|unread| unread.name == spec.name);
            samples.push((spec.name, good.to_owned(), true, true));
            samples.push((spec.name, bad.to_owned(), false, starts));
        }
    }
    for (key, value) in MORE_REJECTED {
        samples.push((*key, format!("{key}={value}"), false, false));
    }
    let mut requests = 0;
    for (name, sample, valid, starts) in samples {
        let project = Project::new();
        project.write("home/config/config.toml", &sample);
        let report = json(&mut project.run(&["validate"]), name, valid);
        // Every place is on the only line of the file.
        let place = "home/config/config.toml:1:";

        // A session connects to a valid server, so this one never starts.
        if name != MCP.name || !valid {
            let mut run = with_models(project.command("run"), &server.uri());
            run.arg("Go").stdin(std::process::Stdio::null());
            let output = tokio::process::Command::from(run).output().await.unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            requests += usize::from(starts);
            let sent = server.received_requests().await.unwrap().len();
            assert_eq!(sent, requests, "[{name}] {sample}: {stderr}");
            if !starts {
                let error = report["error"].as_str().unwrap();
                assert!(stderr.contains(error), "[{name}] {stderr} has no {error}");
                assert!(error.contains(place), "{error}");
            }
        }

        let failed = failed_checks(&project, name, &server.uri());
        assert_eq!(failed.len(), usize::from(!starts), "{sample}: {failed:?}");
        for (check, message) in failed {
            assert!(
                message.contains(name) && message.contains(place),
                "[{name}] {check}: {message}"
            );
        }
    }
}

#[test]
fn checkout_examples_apply_only_at_their_declared_authority() {
    for &(spec, decision) in CASES {
        let Decision::Offline(active, _, bad, _) = decision else {
            continue;
        };
        let unread = UNREAD_AT_START
            .iter()
            .any(|unread| unread.name == spec.name);
        let project = Project::new();
        project.write("work/.verona/config.toml", bad);
        for trusted in [false, true] {
            if trusted {
                project.trust();
            }
            let accepted = match active {
                Merged => false,
                Trusted => !trusted,
                Host => true,
            };
            validate(&project, spec.name, accepted);
            let failed = failed_checks(&project, spec.name, "http://127.0.0.1:1");
            assert_eq!(
                failed.len(),
                usize::from(!accepted && !unread),
                "{failed:?}"
            );

            // With the same value in the user's file too, no check blames the
            // checkout for a setting that it cannot set.
            project.write("home/config/config.toml", bad);
            let failed = failed_checks(&project, spec.name, "http://127.0.0.1:1");
            assert_eq!(failed.is_empty(), unread, "{failed:?}");
            if accepted {
                let shown = format!("{failed:?}");
                assert!(!shown.contains("work/.verona"), "{shown}");
            }
            project.write("home/config/config.toml", "");
        }
    }
}

/// `run`, `config validate` and `doctor` agree about a file of Claude, and each
/// names it (#1472). A session does not read the file of a checkout that is not
/// trusted, so doctor only warns about it.
#[tokio::test]
async fn each_command_rejects_a_claude_file_that_no_session_can_start_with() {
    const STATE: &str = ".claude.json";
    const MANIFEST: &str = "work/.mcp.json";
    const HOOKS: &str = ".claude/settings.json";
    let server = |server: &str| format!("{{\"mcpServers\":{{\"lab\":{server}}}}}");
    // It rejects each request, and `run` does not repeat a rejected one.
    let models = MockServer::start().await;
    let url = r#"{"url":"https://user:private-sentinel@example.invalid/mcp"}"#;
    let flag = r#"{"command":"private-sentinel","disabled":"private-sentinel"}"#;
    for (file, text, name) in [
        (STATE, "private-sentinel".to_owned(), "servers.claude"),
        (STATE, server("\"private-sentinel\""), "servers.claude"),
        (STATE, server(url), "server.lab"),
        (STATE, server(flag), "server.lab"),
        (MANIFEST, "private-sentinel".to_owned(), "servers.project"),
        (MANIFEST, server("\"private-sentinel\""), "servers.project"),
        (MANIFEST, server(url), "server.lab"),
        (MANIFEST, server(flag), "server.lab"),
        (HOOKS, "private-sentinel".to_owned(), "hooks"),
        (HOOKS, "{\"hooks\":{\"Stop\":3}}".to_owned(), "hooks"),
    ] {
        let project = Project::new();
        std::fs::create_dir(project.root.join(".claude")).unwrap();
        project.write(file, &text);
        for trusted in [false, true] {
            if trusted {
                project.trust();
            }
            let case = format!("{file} {text} trusted: {trusted}");
            let accepted = file == MANIFEST && !trusted;
            let report = json(&mut project.run(&["validate"]), &case, accepted);

            let mut run = with_models(project.command("run"), &models.uri());
            run.arg("Go").stdin(std::process::Stdio::null());
            let output = tokio::process::Command::from(run).output().await.unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(!stderr.contains("private-sentinel"), "{case}: {stderr}");
            // Only a session that starts sends a request.
            let requests = models.received_requests().await.unwrap().len();
            assert_eq!(requests, usize::from(accepted), "{case}: {stderr}");
            models.reset().await;

            let mut doctor = with_models(project.command("doctor"), &models.uri());
            let checks = json(&mut doctor, &case, accepted)["checks"].take();
            let failed = |check: &&Value| check["status"] == "failed";
            let checks = checks.as_array().unwrap();
            assert_eq!(checks.iter().filter(failed).count(), usize::from(!accepted));
            let check = checks.iter().find(|check| check["name"] == name).unwrap();
            let message = check["message"].as_str().unwrap();
            assert!(message.contains(file), "{case}: {message}");
            if accepted {
                assert_eq!(check["status"], "warning", "{case}");
                assert!(
                    message.starts_with("Awaits checkout approval."),
                    "{message}"
                );
            } else {
                let error = report["error"].as_str().unwrap();
                assert!(stderr.contains(error), "{case}: {stderr} has no {error}");
                assert!(error.contains(file), "{case}: {error}");
            }
        }
    }
}

/// An entry with only filters or flags can belong to a server of another
/// project. It stops no session, and `config validate` and `doctor` say so if
/// no server has its name (#1512).
#[tokio::test]
async fn an_mcp_entry_without_a_server_stops_no_session_and_is_reported() {
    // It rejects each request, and `run` does not repeat a rejected one.
    let models = MockServer::start().await;
    let project = Project::new();
    let marker = project.root.join("started");
    let touch = serde_json::json!({"mcpServers":{"lab":{"command":"touch","args":[marker]}}});
    for (entry, enabled) in [
        ("{enabled_tools=['private-sentinel']}", true),
        ("{enabled=false}", false),
    ] {
        project.write(
            "home/config/config.toml",
            &format!("mcp.servers.lab={entry}"),
        );
        for (manifest, turned_off) in [(false, false), (true, false), (true, true)] {
            if manifest {
                project.write("work/.mcp.json", &touch.to_string());
            }
            // Then no session reads the `.mcp.json`, also after the approval.
            let switch = "instructions.sources.claude=false";
            project.write(
                "work/.verona/config.toml",
                if turned_off { switch } else { "" },
            );
            let case = format!("{entry}, .mcp.json: {manifest}, turned off: {turned_off}");

            let warnings = validate(&project, MCP.name, true)["warnings"].take();
            let mut run = with_models(project.command("run"), &models.uri());
            run.arg("Go").stdin(std::process::Stdio::null());
            let output = tokio::process::Command::from(run).output().await.unwrap();
            let output = format!("{output:?}");
            assert!(!output.contains("private-sentinel"), "{case}: {output}");
            // Only a session that starts sends a request.
            let requests = models.received_requests().await.unwrap().len();
            assert_eq!(requests, 1, "{case}: {output}");
            models.reset().await;
            let mut doctor = with_models(project.command("doctor"), &models.uri());
            let checks = json(&mut doctor, &case, true)["checks"].take();
            let mut checks = checks.as_array().unwrap().iter();
            let check = checks.find(|check| check["name"] == "server.lab").unwrap();
            let message = check["message"].as_str().unwrap();

            if manifest && !turned_off {
                assert_eq!(warnings, serde_json::json!([]), "{case}");
                let expected = if enabled {
                    "Project server awaits checkout approval."
                } else {
                    "Disabled in configuration."
                };
                assert_eq!(message, expected, "{case}");
            } else {
                let warning = warnings[0].as_str().unwrap();
                assert!(
                    warning.contains("home/config/config.toml:1:13 (user layer): mcp.servers.lab "),
                    "{case}: {warning}"
                );
                assert_eq!(check["status"], "warning", "{case}");
                assert_eq!(message, format!("{warning}."), "{case}");
            }
        }
        std::fs::remove_file(project.root.join("work/.mcp.json")).unwrap();
    }
    assert!(!marker.exists());

    // The text of an override can be a value that the person keeps private.
    project.write("home/config/config.toml", "");
    let argument = "mcp.servers.lab.enabled_tools=['private-sentinel']";
    let mut command = project.run(&["validate", "-c", argument]);
    let warnings = json(&mut command, MCP.name, true)["warnings"].take();
    let start = "command-line overrides (flags layer): mcp.servers.lab ";
    assert!(
        warnings[0].as_str().unwrap().starts_with(start),
        "{warnings}"
    );
}

#[test]
fn disabled_mcp_skips_its_url_but_local_search_is_independent_of_hosted_search() {
    let p = Project::new();
    p.write(
        "home/config/config.toml",
        "mcp.servers.lab={enabled=false,url='https://u:private-sentinel@example.invalid'}",
    );
    validate(&p, MCP.name, true);
    p.write("home/config/config.toml", "web_search.hosted=false\nweb_search.searxng_url='https://u:private-sentinel@example.invalid'");
    validate(&p, WEB_SEARCH.name, false);
}
