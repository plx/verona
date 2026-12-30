//! Current-checkout hook authorization through run, resume and config (#284).

use super::*;

use std::{fs, io::ErrorKind};
use verona_model::{id::Seq, operation::OperationSettled, refs::ActorRef};
use verona_store::{journal::Journal, objects::ObjectStore};

fn put(f: &Fixture, path: &str, content: impl AsRef<[u8]>) {
    let file = f.root.join(path);
    fs::create_dir_all(file.parent().expect("fixture directory")).expect("create config parent");
    fs::write(file, content).expect("write hook settings");
}

async fn serve(expected: u64) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "fixture-only-key"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(expected)
        .mount(&server)
        .await;
    server
}

async fn success(command: &mut Command) -> Output {
    let output = command.output().await.expect("run fixture CLI");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

async fn start(f: &Fixture, url: &str) -> String {
    let out = success(f.command(url).args(["Test hooks", "-o", "json"])).await;
    let result: Value = serde_json::from_slice(&out.stdout).expect("run JSON");
    result["session"].as_str().expect("session ID").to_owned()
}

async fn resume(f: &Fixture, url: &str, id: &str) {
    let out = success(f.subcommand(url, "sessions").args([
        "resume",
        id,
        "--prompt",
        "Another turn",
        "--json",
    ]))
    .await;
    let result: Value = serde_json::from_slice(&out.stdout).expect("resume JSON");
    assert_eq!(result["session"], id);
}

// The error recorded for each failed hook in every session of the fixture's
// project. That includes a command hook that exits 1 without JSON output, as
// Python does on a failed `assert`.
fn hook_failures(f: &Fixture) -> Vec<String> {
    let store = project_store(f);
    let mut failures = Vec::new();
    for session in store.session_ids().expect("fixture sessions") {
        for event in store
            .read_events(&session, Seq::ZERO)
            .expect("recorded events")
        {
            let ActorRef::External { name: hook } = event.actor else {
                continue;
            };
            if event.kind != EventKind::OperationFailed {
                continue;
            }
            let settled: OperationSettled =
                serde_json::from_value(event.data).expect("settled operation");
            let reference = settled.result_ref.expect("failure result");
            let result = store
                .objects()
                .get(reference.as_digest())
                .expect("failure result object");
            let result: Value = serde_json::from_slice(&result.bytes).expect("failure JSON");
            failures.push(format!("{hook}: {}", result["error"]));
        }
    }
    failures
}

// Check all that the hooks have written to a file, or `None` for no file. A
// failed hook does not fail the run, so the message says why any hook failed.
#[track_caller]
fn assert_written(f: &Fixture, file: &str, expected: Option<&str>) {
    let written = match fs::read_to_string(f.root.join(file)) {
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        read => Some(read.expect("read hook output")),
    };
    assert_eq!(
        written.as_deref(),
        expected,
        "unexpected `{file}`; failed hooks: {:#?}",
        hook_failures(f)
    );
}

// A hook runs in a cleared environment, so under Cargo the name `python3`
// resolves through the default search path. On macOS that is the
// `/usr/bin/python3` shim, which can take seconds to start on a busy runner and
// outlasted a 10-second timeout there (#897). The run waits for every hook, so
// this bound only stops a hang.
fn claude_command(label: &str) -> Value {
    json!({
        "type": "command", "command": verona_testkit::checkout::python(),
        "args": ["-c", r#"
import json, os, sys
request = json.load(sys.stdin)
assert request["cwd"] == os.getcwd() == os.environ["CLAUDE_PROJECT_DIR"] == sys.argv[1]
assert "ANTHROPIC_API_KEY" not in os.environ
with open("events", "a") as out:
    print(sys.argv[2], request["hook_event_name"], file=out)
"#, "${CLAUDE_PROJECT_DIR}", label],
        "timeout": 120
    })
}

#[tokio::test]
async fn project_hooks_wait_for_trust_and_cold_resume_rechecks_it_without_replay() {
    let f = Fixture::new();
    let server = serve(4).await;
    let url = server.uri();
    put(
        &f,
        ".verona/config.toml",
        r#"
        [[hooks.handlers]]
        name = "submitted"
        point = "user_message"
        type = "command"
        command = "echo native >> events"
        timeout_secs = 5
    "#,
    );
    put(
        &f,
        ".claude/settings.json",
        json!({"hooks":{
            "SessionStart":[
                {"matcher":"resume","hooks":[claude_command("wrong")]},
                {"matcher":"startup","hooks":[claude_command("project")]}
            ],
            "UserPromptSubmit":[{"hooks":[claude_command("project")]}]
        }})
        .to_string(),
    );
    put(
        &f,
        ".claude/settings.local.json",
        json!({"hooks":{
            "UserPromptSubmit":[{"hooks":[claude_command("local")]}]
        }})
        .to_string(),
    );
    start(&f, &url).await;
    assert_written(&f, "events", None);
    success(f.subcommand("", "trust").arg("--yes")).await;
    success(f.subcommand("", "config").arg("validate")).await;
    // Validation must never spawn a hook.
    assert_written(&f, "events", None);
    let id = start(&f, &url).await;
    let turn = "native\nproject UserPromptSubmit\nlocal UserPromptSubmit\n";
    let first = format!("project SessionStart\n{turn}");
    assert_written(&f, "events", Some(&first));
    resume(&f, &url, &id).await;
    let before_revoke = format!("{first}{turn}");
    assert_written(&f, "events", Some(&before_revoke));
    success(f.subcommand("", "trust").arg("--revoke")).await;
    resume(&f, &url, &id).await;
    assert_written(&f, "events", Some(&before_revoke));
}

#[tokio::test]
async fn host_hooks_survive_untrusted_disabling_and_honor_the_host_source_toggle() {
    let f = Fixture::new();
    let server = serve(2).await;
    // A hook's environment is cleared, so `sh` resolves through the default
    // search path.
    let native = r#"
        [[hooks.handlers]]
        name = "host"
        point = "user_message"
        type = "command"
        command = "sh"
        args = ["-c", "echo host >> events"]
        timeout_secs = 5
    "#;
    put(&f, "home/config/config.toml", native);
    put(
        &f,
        "user/.claude/settings.json",
        json!({"hooks":{
            "UserPromptSubmit":[{"hooks":[claude_command("user")]}]
        }})
        .to_string(),
    );
    put(&f, ".verona/config.local.toml", "[hooks]\nhandlers=[]");
    put(&f, ".claude/settings.json", r#"{"disableAllHooks":true}"#);
    start(&f, &server.uri()).await;
    assert_written(&f, "events", Some("host\nuser UserPromptSubmit\n"));
    put(
        &f,
        "home/config/config.toml",
        format!("{native}\n[instructions.sources]\nclaude=false\n"),
    );
    start(&f, &server.uri()).await;
    assert_written(&f, "events", Some("host\nuser UserPromptSubmit\nhost\n"));
}

#[tokio::test]
async fn matching_command_can_block_an_allowed_tool_even_under_continue_policy() {
    let f = Fixture::new();
    put(
        &f,
        ".verona/config.toml",
        "[permissions]\nallow = ['Bash(printf:*)']\n",
    );
    let server = MockServer::start().await;
    let calls = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_: &wiremock::Request| {
            let index = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let body = if index.is_multiple_of(2) {
                response_with(
                    &json!({"type":"tool_use","id":format!("hooks-{index}"),"name":"shell","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":r#"{"command":"printf 'fixture allowed'"}"#}),
                    "tool_use",
                )
            } else {
                response()
            };
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .expect(6).mount(&server).await;
    success(f.subcommand("", "trust").arg("--yes")).await;
    for (index, code, policy, blocked) in [
        (1, 1, "continue", false),
        (3, 1, "block", true),
        (5, 2, "continue", true),
    ] {
        put(
            &f,
            ".claude/settings.json",
            json!({"hooks":{"PreToolUse":[
                {"matcher":"read|write","hooks":[claude_command("unexpected")]},
                {"matcher":"^shell$","hooks":[{
                    "type":"command","onFailure":policy,
                    "command":format!("echo matched >> events; echo fixture-note >&2; exit {code}")
                }]}
            ]}})
            .to_string(),
        );
        let run = success(
            f.command(&server.uri())
                .env("SHELL", "/bin/sh")
                .arg("Call the fixture tool"),
        )
        .await;
        // The default log warns about the failure, without the command (#1343).
        let log = String::from_utf8_lossy(&run.stderr);
        let warnings: Vec<_> = log
            .lines()
            .filter(|line| line.contains("a hook failed"))
            .collect();
        assert_eq!(warnings.len(), usize::from(code == 1), "{log}");
        for line in warnings {
            assert!(
                line.contains("claude.project.PreToolUse.1.0")
                    && line.contains("exited with status 1"),
                "{line}"
            );
        }
        assert!(!log.contains("echo matched"), "{log}");
        let body: Value = server.received_requests().await.unwrap()[index]
            .body_json()
            .unwrap();
        let last = body["messages"].as_array().unwrap().last().unwrap();
        let result = &last["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(
            result["is_error"].as_bool().unwrap_or(false),
            blocked,
            "{result}; failed hooks: {:#?}",
            hook_failures(&f)
        );
        if code == 2 {
            assert!(result.to_string().contains("fixture-note"), "{result}");
        }
    }
    assert_written(&f, "events", Some("matched\nmatched\nmatched\n"));
    // Before a tool call, exit 2 is a decision and exit 1 a recorded failure.
    let failure =
        r#"hook:claude.project.PreToolUse.1.0: "pre-tool command hook exited unsuccessfully""#;
    assert_eq!(hook_failures(&f), [failure, failure]);
}

// The shell reports a missing program only by its exit status, so without the
// warning nobody would learn that the hook does nothing (#1366).
#[tokio::test]
async fn a_hook_whose_program_is_missing_warns_and_the_run_and_a_resume_go_on() {
    let f = Fixture::new();
    let server = serve(2).await;
    let url = server.uri();
    put(
        &f,
        "home/config/config.toml",
        r#"
        [[hooks.handlers]]
        name = "misspelled"
        point = "user_message"
        type = "command"
        command = "verona-fixture-missing-hook --check"
        timeout_secs = 20
    "#,
    );
    put(
        &f,
        "user/.claude/settings.json",
        json!({"hooks":{"Stop":[{"hooks":[
            {"type":"command","command":"echo fixture-note; exit 1"},
            {"type":"command","command":"echo '{}'; exit 1"}
        ]}]}})
        .to_string(),
    );
    let run = success(f.command(&url).args(["Test hooks", "-o", "json"])).await;
    let log = String::from_utf8_lossy(&run.stderr);
    let warnings: Vec<_> = log
        .lines()
        .filter(|line| line.contains("a hook failed"))
        .collect();
    assert_eq!(warnings.len(), 2, "{log}");
    for (line, hook, failure) in [
        (warnings[0], "misspelled", "exited with status 127"),
        (warnings[1], "claude.user.Stop.0.0", "exited with status 1"),
    ] {
        assert!(line.contains(hook) && line.contains(failure), "{line}");
    }
    assert!(!log.contains("verona-fixture-missing-hook"), "{log}");
    assert!(!log.contains("fixture-note"), "{log}");
    let result: Value = serde_json::from_slice(&run.stdout).expect("run JSON");
    resume(&f, &url, result["session"].as_str().expect("session ID")).await;
    // Nothing that a failed hook printed reaches the model.
    for request in server.received_requests().await.unwrap() {
        let body = String::from_utf8_lossy(&request.body);
        assert!(!body.contains("fixture-note"), "{body}");
    }
    let turn = [
        r#"hook:misspelled: "command hook exited unsuccessfully""#,
        r#"hook:claude.user.Stop.0.0: "command hook exited unsuccessfully""#,
    ];
    assert_eq!(hook_failures(&f), [turn, turn].concat());
}

#[tokio::test]
async fn http_and_verification_need_trust_and_share_the_configured_continuation_bound() {
    let f = Fixture::new();
    let server = serve(4).await;
    let endpoint = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/event"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"outcome":"continue"})))
        .expect(1)
        .mount(&endpoint)
        .await;
    put(
        &f,
        ".verona/config.local.toml",
        format!(
            r#"
        [hooks]
        max_continuations = 2

        [[hooks.handlers]]
        name = "receipts"
        type = "http"
        point = "user_message"
        url = "{}/event"
        timeout_secs = 10

        [[hooks.handlers]]
        name = "review"
        type = "verify_until_green"
        command = "echo check >> checks && exit 1"
        timeout_secs = 5
    "#,
            endpoint.uri()
        ),
    );
    start(&f, &server.uri()).await;
    assert_written(&f, "checks", None);
    assert_eq!(endpoint.received_requests().await.unwrap().len(), 0);
    success(f.subcommand("", "trust").arg("--yes")).await;
    success(f.subcommand("", "config").arg("validate")).await;
    assert_eq!(endpoint.received_requests().await.unwrap().len(), 0);
    assert_written(&f, "checks", None);
    let id = start(&f, &server.uri()).await;
    assert_written(&f, "checks", Some("check\ncheck\ncheck\n"));
    let event: Value = endpoint.received_requests().await.unwrap()[0]
        .body_json()
        .unwrap();
    assert_eq!(event["session_id"], id);
    assert_eq!(event["event"]["point"], "user_message");
}

#[tokio::test]
async fn validation_ignores_untrusted_settings_and_reports_invalid_granted_commands() {
    let f = Fixture::new();
    put(
        &f,
        ".claude/settings.local.json",
        json!({"hooks":{
            "PreToolUse":[{"hooks":[{"type":"command", "command":"private-label", "if":"read"}]}]
        }})
        .to_string(),
    );
    success(f.subcommand("", "config").arg("validate")).await;
    success(f.subcommand("http://127.0.0.1:1", "doctor").arg("--json")).await;
    success(f.subcommand("", "trust").arg("--yes")).await;
    let error = f
        .subcommand("", "config")
        .arg("validate")
        .output()
        .await
        .unwrap();
    assert!(!error.status.success());
    let report = String::from_utf8_lossy(&error.stderr);
    assert!(
        report.contains("cannot import local Claude hooks from ")
            && report.contains(
                "/.claude/settings.local.json: invalid hook at \
                 `hooks.PreToolUse[0].hooks[0]`: invalid command or unsupported condition or option"
            ),
        "{report}"
    );
    assert!(!report.contains("private-label"));
    let doctor = f
        .subcommand("http://127.0.0.1:1", "doctor")
        .arg("--json")
        .output()
        .await
        .unwrap();
    assert!(!doctor.status.success());
    let diagnostic: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert!(
        diagnostic["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| { check["name"] == "hooks" && check["status"] == "failed" })
    );
    assert!(!diagnostic.to_string().contains("private-label"));
}
