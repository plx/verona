//! Local committed spans, OTLP/HTTP flush, MCP propagation and CLI warnings (#631, #263, #1066, #1071, #1234, #1275, #1333).
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use verona_testkit::checkout::python;

#[path = "telemetry/retry.rs"]
mod retry;

// Give only stderr a real terminal (#1064), preserving the caller's pipes
// for command results or JSON-RPC.
#[cfg(unix)]
pub(super) fn terminal(fixture: &Fixture, url: &str) -> Command {
    let mut command = on_terminal(fixture, url, "stderr");
    command.env(verona_types::LOG_PRIVATE_ENV_VAR, "1");
    command
}

/// The binary with a real terminal as `stream`, `stdout` or `stderr`, and what
/// it writes there passed on. The terminal ends each line with `\r\n`. Linux
/// reports a closed PTY as EIO.
#[cfg(unix)]
pub(super) fn on_terminal(fixture: &Fixture, url: &str, stream: &str) -> Command {
    const WRAPPER: &str = r"
import errno, os, subprocess, sys
stream = sys.argv[1]
reader, writer = os.openpty()
child = subprocess.Popen(sys.argv[2:], **{stream: writer})
os.close(writer)
try:
    while chunk := os.read(reader, 4096):
        getattr(sys, stream).buffer.write(chunk)
except OSError as error:
    if error.errno != errno.EIO:
        raise
sys.exit(child.wait())
";
    let mut command = fixture.process(url, std::ffi::OsStr::new(&python()));
    command.args([
        "-c",
        WRAPPER,
        stream,
        &verona_testkit::binary_path!("verona"),
    ]);
    command
}

#[cfg(unix)]
#[tokio::test]
async fn only_standalone_terminal_logging_warns_even_when_quiet() {
    let fixture = Fixture::new();
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(5)
        .mount(&model)
        .await;
    for case in ["text", "json", "pipe", "file", "unset"] {
        let mut command = if case == "pipe" {
            let mut command = fixture.command(&model.uri());
            command.env(verona_types::LOG_PRIVATE_ENV_VAR, "1");
            command
        } else {
            let mut command = terminal(&fixture, &model.uri());
            command.arg("run");
            command
        };
        if case == "file" {
            command.args(["--log-file", "quiet.log"]);
        }
        if case == "unset" {
            command.env_remove(verona_types::LOG_PRIVATE_ENV_VAR);
        }
        let format = if case == "text" { "text" } else { "json" };
        let output = command
            .env(verona_types::LOG_ENV_VAR, "trace")
            .args(["private-question", "--quiet", "--log-format", format])
            .output()
            .await
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{case} {stderr}");
        assert_eq!(output.stdout, b"Hello.\n");
        let enabled = cfg!(all(debug_assertions, feature = "dev-disclosure"));
        let warning = "Private logging is enabled. All observers can see private values.";
        if enabled && case == "text" {
            assert_eq!(stderr.trim_end(), format!("verona: {warning}"));
        } else if enabled && case == "json" {
            let event: Value = serde_json::from_str(&stderr).unwrap();
            assert_eq!(event["level"], "WARN");
            assert_eq!(event["fields"]["message"], warning);
        } else {
            assert!(stderr.is_empty(), "{case} {stderr}");
        }
    }
    assert_eq!(std::fs::read(fixture.root.join("quiet.log")).unwrap(), b"");
}

pub(super) const PROFILE_WARNINGS: [&str; 3] = [
    "skipping invalid child agent profile; run `verona doctor` for details",
    "skipping invalid Claude subagent; run `verona doctor` for details",
    "partially imported Claude subagent; run `verona doctor` for details",
];

pub(super) fn profile_fixture() -> Fixture {
    let fixture = Fixture::new();
    for (file, header) in [
        (".verona/agents/fixture-native.md", "description: ' '"),
        (
            ".claude/agents/rejected.md",
            "name: fixture-rejected\ndescription: Test\nmodel: \"fixture\\nWARN fake event\"",
        ),
        (
            ".claude/agents/partial.md",
            "name: fixture-partial\ndescription: Test\ntools: [Read, FixtureOnly]",
        ),
    ] {
        let path = fixture.root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("---\n{header}\n---\nRead the greeting.")).unwrap();
    }
    fixture
}

fn records(log: &str) -> impl Iterator<Item = Value> {
    log.lines()
        .map(|line| serde_json::from_str(line).expect("structured log record"))
}

fn assert_profile_fields(events: &[Value], disclosed: bool) {
    let expected = [
        ("Native", "Description", "fixture-native.md"),
        ("Claude", "Model", "rejected.md"),
        ("Claude", "Tools", "partial.md"),
    ];
    assert_eq!(events.len(), expected.len(), "{events:?}");
    for (event, (source, field, file)) in events.iter().zip(expected) {
        let fields = &event["fields"];
        assert_eq!(fields["source"], source);
        assert_eq!(fields["field"], field);
        if disclosed {
            assert!(fields["path"].as_str().unwrap().ends_with(file), "{event}");
        } else {
            assert_eq!(fields["path"], verona_types::secret::REDACTED);
            assert!(!event.to_string().contains(file), "{event}");
        }
        for value in ["WARN fake event", "FixtureOnly", "non-whitespace text"] {
            assert!(!event.to_string().contains(value), "{event}");
        }
        assert!(fields.get("problem").is_none());
    }
    assert_eq!(events[0]["fields"]["failure"], "Invalid");
    assert_eq!(events[1]["fields"]["failure"], "Unsupported");
}

#[cfg(unix)]
#[tokio::test]
async fn profile_paths_require_a_development_terminal_and_rejected_values_are_never_disclosed() {
    let fixture = profile_fixture();
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(3)
        .mount(&model)
        .await;
    for sink in ["terminal", "file", "text"] {
        let mut command = terminal(&fixture, &model.uri());
        let format = if sink == "text" { "text" } else { "json" };
        command.args([
            "run",
            "Hello",
            "--log-level",
            "warn",
            "--log-format",
            format,
        ]);
        if sink == "file" {
            command.args(["--log-file", "profiles.jsonl"]);
        }
        let output = command.output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"Hello.\n");
        let stderr = String::from_utf8(output.stderr).unwrap();
        let enabled = cfg!(all(debug_assertions, feature = "dev-disclosure")) && sink != "file";
        if sink == "text" {
            assert_eq!(
                stderr.lines().count(),
                PROFILE_WARNINGS.len() + usize::from(enabled),
                "{stderr}"
            );
            for message in PROFILE_WARNINGS {
                assert!(stderr.contains(message), "{stderr}");
            }
            assert!(
                !stderr.contains("WARN fake event") && !stderr.contains("FixtureOnly"),
                "{stderr}"
            );
            assert_eq!(stderr.contains("fixture-native.md"), enabled, "{stderr}");
        } else {
            let log = if sink == "file" {
                assert!(stderr.is_empty(), "{stderr}");
                std::fs::read_to_string(fixture.root.join("profiles.jsonl")).unwrap()
            } else {
                stderr
            };
            let events: Vec<_> = records(&log)
                .filter(|e| e["target"] == "verona::run::profiles")
                .collect();
            assert_profile_fields(&events, enabled);
        }
    }
}

#[tokio::test]
async fn profile_warnings_keep_the_run_answer_separate_and_respect_quiet() {
    let fixture = profile_fixture();
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(2)
        .mount(&model)
        .await;
    for flag in ["--log-level=warn", "--quiet"] {
        let output = fixture
            .command(&model.uri())
            .env(verona_types::LOG_ENV_VAR, "trace")
            .args(["Hello", flag, "--log-format", "json"])
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"Hello.\n");
        let stderr = String::from_utf8(output.stderr).unwrap();
        if flag == "--quiet" {
            assert!(stderr.is_empty(), "{stderr}");
            continue;
        }
        let warnings: Vec<_> = records(&stderr).collect();
        assert_eq!(warnings.len(), PROFILE_WARNINGS.len(), "{stderr}");
        for (warning, message) in warnings.iter().zip(PROFILE_WARNINGS) {
            assert_eq!(warning["level"], "WARN");
            assert_eq!(warning["target"], "verona::run::profiles");
            assert_eq!(warning["fields"]["message"], message);
        }

        assert_profile_fields(&warnings, false);
    }
    for request in model.received_requests().await.unwrap() {
        let body: Value = request.body_json().unwrap();
        let tools = body["tools"].as_array().unwrap();
        let spawn = tools
            .iter()
            .find(|tool| tool["name"] == "child_spawn")
            .unwrap();
        let profiles = spawn["description"].as_str().unwrap();
        assert!(profiles.contains("fixture-partial"), "{profiles}");
        assert!(!profiles.contains("fixture-rejected"), "{profiles}");
        assert!(!profiles.contains("fixture-native"), "{profiles}");
    }
}

/// How many of `AGENT_KEYS`, from the first, could be a misspelled limit.
const MISSPELLED: usize = 8;

/// The keys in the files that `agent_field_fixture` writes, in the order that
/// discovery reads them, and the field that the log names for each.
/// Claude Code documents all but the first `MISSPELLED` and the last.
const AGENT_KEYS: [(&str, &str); 17] = [
    ("tool", "Tools"),
    ("disalowedTools", "DisallowedTools"),
    ("pemissionMode", "PermissionMode"),
    ("isolaton", "Isolation"),
    ("hook", "Hooks"),
    ("maxTurn", "MaxTurns"),
    ("mcp_servers", "McpServers"),
    ("skill", "Skills"),
    ("autoCompactWindow", "AutoCompactWindow"),
    ("background", "Background"),
    ("color", "Color"),
    ("effort", "Effort"),
    ("experimental", "Experimental"),
    ("initialPrompt", "InitialPrompt"),
    ("memory", "Memory"),
    ("omitClaudeMd", "OmitClaudeMd"),
    ("fixture-key", "Unrecognized"),
];

/// Claude agents `fixture-00` to `fixture-16`, each with one of `AGENT_KEYS`.
fn agent_field_fixture() -> Fixture {
    let fixture = Fixture::new();
    let agents = fixture.root.join(".claude/agents");
    std::fs::create_dir_all(&agents).unwrap();
    for (index, (key, _)) in AGENT_KEYS.iter().enumerate() {
        let text = format!(
            "---\nname: fixture-{index:02}\ndescription: Test\n{key}: private-value\n---\nWork."
        );
        std::fs::write(agents.join(format!("{index:02}.md")), text).unwrap();
    }
    fixture
}

#[tokio::test]
async fn a_misspelled_limit_skips_the_agent_and_another_unused_field_only_warns() {
    let fixture = agent_field_fixture();
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&model)
        .await;
    let output = fixture
        .command(&model.uri())
        .args(["Hello", "--log-format", "json"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let requests = model.received_requests().await.unwrap();
    let body: Value = requests[0].body_json().unwrap();
    let spawn = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "child_spawn")
        .unwrap();
    let offered = spawn["description"].as_str().unwrap();
    for (index, (key, _)) in AGENT_KEYS.iter().enumerate() {
        let name = format!("fixture-{index:02}");
        let loads = index >= MISSPELLED;
        assert_eq!(offered.contains(&name), loads, "{key}: {offered}");
    }

    let hidden = verona_types::secret::REDACTED;
    let expected = AGENT_KEYS.iter().enumerate().map(|(index, (_, field))| {
        if index < MISSPELLED {
            json!({
                "message": "skipping invalid Claude subagent; run `verona doctor` for details",
                "source": "Claude",
                "path": hidden,
                "field": field,
                "failure": format!("Misspelled({hidden})"),
            })
        } else {
            let field = match *field {
                "Unrecognized" => format!("Unrecognized({hidden})"),
                documented => documented.to_owned(),
            };
            json!({
                "message": "partially imported Claude subagent; run `verona doctor` for details",
                "source": "Claude",
                "path": hidden,
                "field": field,
            })
        }
    });
    let stderr = String::from_utf8(output.stderr).unwrap();
    let logged: Vec<_> = records(&stderr)
        .map(|mut event| event["fields"].take())
        .collect();
    // Discovery reports every skipped file before the first partial one.
    assert_eq!(logged, expected.collect::<Vec<_>>(), "{stderr}");
}

#[cfg(unix)]
#[tokio::test]
async fn only_a_development_terminal_shows_an_undocumented_agent_field_and_never_its_value() {
    let fixture = agent_field_fixture();
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&model)
        .await;
    let output = terminal(&fixture, &model.uri())
        .args(["run", "Hello", "--log-format", "json"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    let enabled = cfg!(all(debug_assertions, feature = "dev-disclosure"));
    let key = |name: &str| {
        if enabled {
            format!("{name:?}")
        } else {
            verona_types::secret::REDACTED.to_owned()
        }
    };
    let logged: Vec<_> = records(&stderr)
        .filter(|event| event["target"] == "verona::run::profiles")
        .map(|event| {
            [
                event["fields"]["field"].clone(),
                event["fields"]["failure"].clone(),
            ]
        })
        .collect();
    let expected = AGENT_KEYS.iter().enumerate().map(|(index, (name, field))| {
        if index < MISSPELLED {
            [json!(field), json!(format!("Misspelled({})", key(name)))]
        } else if *field == "Unrecognized" {
            [json!(format!("Unrecognized({})", key(name))), Value::Null]
        } else {
            [json!(field), Value::Null]
        }
    });
    assert_eq!(logged, expected.collect::<Vec<_>>(), "{stderr}");
    assert!(!stderr.contains("private-value"), "{stderr}");
}

/// The complete fields of the warning for `section` in a checkout's file.
pub(super) fn host_only(layer: &str, section: &str) -> Value {
    json!({
        "message": "ignored host-only section; run `verona config validate` for details",
        "layer": layer,
        "section": section,
    })
}

/// The fields of each warning from session setup. Startup logs nothing else here.
pub(super) fn setup_warnings(log: &str) -> Vec<Value> {
    records(log)
        .map(|mut event| {
            assert_eq!(event["level"], "WARN", "{log}");
            assert_eq!(event["target"], "verona::run::setup", "{log}");
            event["fields"].take()
        })
        .collect()
}

#[tokio::test]
async fn a_run_and_a_resume_log_each_unused_setting_without_its_private_text() {
    let fixture = Fixture::new();
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(4)
        .mount(&model)
        .await;
    let url = model.uri();
    let clean = fixture
        .command(&url)
        .args(["Hello", "-o", "json"])
        .output()
        .await
        .unwrap();
    assert!(
        clean.status.success() && clean.stderr.is_empty(),
        "{clean:?}"
    );
    let answer: Value = serde_json::from_slice(&clean.stdout).unwrap();
    let session = answer["session"].as_str().unwrap();

    let project = fixture.root.join(".verona");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("config.toml"),
        "[private-section]\nkey = 'private-value'\n[sandbox]\nworker = '/private-worker'\n",
    )
    .unwrap();
    std::fs::write(project.join("config.local.toml"), "[web_search]\n").unwrap();
    let overridden = ["-c", "private-flag='private-value'"];
    let configured = |subcommand| {
        let mut command = fixture.subcommand(&url, subcommand);
        command.env("VERONA_PRIVATE____VARIABLE", "private-value");
        command
    };
    let unknown = |layer: &str| {
        json!({
            "message": "unknown configuration key; run `verona config validate` for details",
            "layer": layer,
            "key": verona_types::secret::REDACTED,
        })
    };
    let shared = [
        unknown("project"),
        host_only("project", "sandbox"),
        host_only("local", "web_search"),
        json!({
            "message": "ignored environment variable; run `verona config validate` for details",
            "layer": "env",
            "variable": verona_types::secret::REDACTED,
        }),
    ];
    let mut run = configured("run");
    run.arg("Hello").args(overridden);
    let mut quiet = configured("run");
    quiet.args(["Hello", "--quiet"]).args(overridden);
    let mut resume = configured("sessions");
    resume.args(["resume", session, "--prompt", "Again."]);
    for (mut command, expected) in [
        (run, [&shared[..], &[unknown("flags")]].concat()),
        (quiet, vec![]),
        (resume, shared.to_vec()),
    ] {
        let output = command
            .args(["--log-format", "json"])
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"Hello.\n");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(setup_warnings(&stderr), expected, "{stderr}");
        assert!(!stderr.contains("private"), "{stderr}");
    }

    // The log sends the reader here for the text it leaves out.
    let details = configured("config")
        .arg("validate")
        .args(overridden)
        .output()
        .await
        .unwrap();
    let details = String::from_utf8(details.stdout).unwrap();
    for name in [
        "`private-section`",
        "[sandbox]",
        "[web_search]",
        "VERONA_PRIVATE____VARIABLE",
        "`private-flag`",
    ] {
        assert!(details.contains(name), "{details}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn only_a_development_terminal_shows_an_unknown_key_and_never_its_value() {
    let fixture = Fixture::new();
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(2)
        .mount(&model)
        .await;
    let enabled = cfg!(all(debug_assertions, feature = "dev-disclosure"));
    for format in ["text", "json"] {
        let output = terminal(&fixture, &model.uri())
            .args(["run", "Hello", "--log-format", format])
            .args(["-c", "private-flag='private-value'"])
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        // The disclosure warning takes the other line.
        assert_eq!(stderr.lines().count(), 1 + usize::from(enabled), "{stderr}");
        assert!(stderr.contains("unknown configuration key"), "{stderr}");
        assert_eq!(stderr.contains("private-flag"), enabled, "{stderr}");
        assert_eq!(
            stderr.contains(verona_types::secret::REDACTED),
            !enabled,
            "{stderr}"
        );
        assert!(!stderr.contains("private-value"), "{stderr}");
    }
}

fn checked_log(fixture: &Fixture, name: &str) -> String {
    let log = std::fs::read_to_string(fixture.root.join(name)).expect("local CLI log");
    for private in ["private-", "fixture-only-key", "Hello."] {
        assert!(!log.contains(private), "{log}");
    }
    log
}

fn events(fixture: &Fixture, name: &str) -> Vec<Value> {
    records(&checked_log(fixture, name))
        .filter(|event| event["target"] == "verona_telemetry::span")
        .collect()
}

async fn logged(f: &Fixture, command: &mut Command, name: &str) -> (Value, Vec<Value>) {
    let result = command
        .args([
            "--log-level",
            "info",
            "--log-format",
            "json",
            "--log-file",
            name,
        ])
        .output()
        .await
        .expect("run instrumented CLI");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let events = events(f, name);
    for event in &events {
        assert_eq!(event["level"], "INFO");
        assert_eq!(event["fields"]["message"], "finished");
        let spans = event["spans"].as_array().unwrap();
        assert_eq!(spans.len(), 2, "no enclosing attempt in this CLI run");
        assert_eq!(spans[0]["name"], "session");
        assert_eq!(spans[1], event["span"]);
    }
    (
        serde_json::from_slice(&result.stdout).expect("CLI result JSON"),
        events,
    )
}

#[tokio::test]
async fn an_actual_read_logs_only_live_committed_metadata_across_reopen() {
    let f = Fixture::new();
    std::fs::write(f.root.join("private-fixture.txt"), "private-result").unwrap();
    let model = MockServer::start().await;
    let index = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let stream = if index.fetch_add(1, Ordering::SeqCst) == 0 {
                response_with(
                    &json!({"type":"tool_use","id":"private-call","name":"read","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":r#"{"path":"private-fixture.txt"}"#}),
                    "tool_use",
                )
            } else {
                response_with(
                    &json!({"type":"text","text":""}),
                    &json!({"type":"text_delta","text":"private-reply"}),
                    "end_turn",
                )
            };
            ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
        })
        .expect(5)
        .mount(&model)
        .await;
    let url = model.uri();
    let (result, log) = logged(
        &f,
        f.command(&url).args(["private-question", "-o", "json"]),
        "fresh",
    )
    .await;
    let id = result["session"].as_str().unwrap();
    let sent: Value = model.received_requests().await.unwrap()[1]
        .body_json()
        .unwrap();
    assert!(sent["messages"].to_string().contains("private-result"));
    assert_eq!(log.len(), 3, "{log:#?}");
    for event in &log {
        assert_eq!(event["spans"][0]["session_id"], id);
        assert_eq!(event["span"]["outcome"], "ok");
    }
    let a = &log[0]["span"];
    let op = &log[1]["span"];
    let b = &log[2]["span"];
    for inference in [a, b] {
        assert_eq!(inference["name"], "invocation");
        assert!(inference["invocation_id"].is_string());
        assert_eq!(inference["provider"], "anthropic");
        assert!(inference["model"].is_string());
        assert_eq!(inference["input_tokens"], 8);
        assert_eq!(inference["output_tokens"], 2);
    }
    assert_ne!(a["invocation_id"], b["invocation_id"]);
    assert_eq!(op["name"], "operation");
    assert_eq!(op["kind"], "tool");
    assert_eq!(op["operation_name"], "read");
    assert!(op["operation_id"].is_string());

    let (_, resumed) = logged(
        &f,
        f.subcommand(&url, "sessions")
            .args(["resume", id, "--prompt", "private-next", "--json"]),
        "resume",
    )
    .await;
    assert_eq!(resumed.len(), 1, "{resumed:#?}");
    assert_eq!(resumed[0]["spans"][0]["session_id"], id);
    let next = &resumed[0]["span"];
    assert_eq!(next["name"], "invocation");
    assert_ne!(next["invocation_id"], a["invocation_id"]);
    assert_ne!(next["invocation_id"], b["invocation_id"]);

    // With no log variable the CLI's default level applies, and a blank one
    // counts as unset, as it does in verona-telemetry.
    for (name, blank) in [("quiet", false), ("blank", true)] {
        let mut command = f.command(&url);
        command.env_remove("VERONA_LOG").env_remove("RUST_LOG");
        if blank {
            command.env("VERONA_LOG", "").env("RUST_LOG", " ");
        }
        let quiet = command
            .args(["private-quiet", "--log-format", "json", "--log-file", name])
            .output()
            .await
            .unwrap();
        assert!(quiet.status.success(), "{name}");
        assert_eq!(events(&f, name), Vec::<Value>::new(), "{name}");
    }
}

async fn provider() -> MockServer {
    let model = MockServer::start().await;
    let index = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_: &wiremock::Request| {
            let step = index.fetch_add(1, Ordering::SeqCst);
            let call = match step {
                0 => Some(("echo", json!({"text":"private-argument"}))),
                1 => Some(("verona_list_resources", json!({}))),
                2 => Some(("verona_read_resource", json!({"uri":"test:private-uri"}))),
                _ => None,
            };
            let stream = call.map_or_else(response, |(tool, input)| {
                response_with(
                    &json!({
                        "type": "tool_use",
                        "id": format!("private-{step}"),
                        "name": format!("mcp__notes__{tool}"),
                        "input": {}
                    }),
                    &json!({
                        "type": "input_json_delta",
                        "partial_json": input.to_string()
                    }),
                    "tool_use",
                )
            });
            ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
        })
        .expect(4)
        .mount(&model)
        .await;
    model
}

async fn run_with_mcp(collector: &MockServer, enabled: bool) -> Vec<String> {
    let model = provider().await;
    let f = Fixture::new();
    let script = PathBuf::from(verona_testkit::package_path!(
        "../verona-mcp/tests/fixtures/resources.py"
    ));
    let dir = f.root.join("home/config");
    std::fs::create_dir_all(&dir).expect("make host configuration directory");
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "[mcp.servers.notes]\ncommand={}\nargs=['{}','trace']\n",
            json!(python()),
            script.display()
        ),
    )
    .expect("write fixture MCP settings");
    let mut command = f.command(&model.uri());
    let url = format!("{}/v1/traces", collector.uri());
    command
        .env_remove("OTEL_EXPORTER_OTLP_HEADERS")
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_HEADERS")
        .env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &url)
        .args([
            "private-question",
            "--model",
            "claude-opus-5-5",
            "--permission-mode",
            "bypass",
            "-o",
            "json",
        ]);
    if enabled {
        command.args(["--otel-traces-endpoint", &url]);
    }
    let (_, local) = logged(&f, &mut command, "mcp-log").await;
    assert_eq!(local.len(), 7, "one event per model and MCP operation");
    let requests = model.received_requests().await.expect("captured requests");
    let sent: Value = requests[3].body_json().expect("decode final request");
    assert!(sent["messages"].to_string().contains("private-output"));
    let parents = std::fs::read_to_string(dir.join("parents")).expect("captured trace parents");
    parents.lines().map(str::to_owned).collect()
}

fn wire_id(hex: &str) -> Vec<u8> {
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            u8::from_str_radix(std::str::from_utf8(pair).expect("ASCII digit pair"), 16)
                .expect("hex digits")
        })
        .collect()
}

#[tokio::test]
async fn sends_only_enabled_session_metadata_and_forwards_distinct_operation_parents() {
    let collector = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/traces"))
        .and(header("content-type", "application/x-protobuf"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&collector)
        .await;
    assert_eq!(
        run_with_mcp(&collector, false).await,
        ["none", "none", "none"]
    );
    assert!(collector.received_requests().await.unwrap().is_empty());
    let parents = run_with_mcp(&collector, true).await;
    assert_eq!(parents.len(), 3);
    let requests = collector.received_requests().await.unwrap();
    assert!(!requests.is_empty(), "CLI must flush before returning");
    let contains = |value: &[u8]| {
        requests
            .iter()
            .any(|r| r.body.windows(value.len()).any(|w| w == value))
    };
    assert!(contains(b"invoke_agent verona"));
    assert!(contains(b"chat claude-opus-5-5"));
    assert!(contains(b"execute_tool unknown"));
    assert!(!contains(b"mcp__notes__"));
    assert!(!contains(b"private-"));
    assert!(!contains(b"fixture-only-key"));
    let mut spans = std::collections::BTreeSet::new();
    for parent in &parents {
        let parts = parent.split('-').collect::<Vec<_>>();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], "00");
        assert_eq!(parts[1].len(), 32);
        assert_eq!(parts[2].len(), 16);
        assert_eq!(parts[3], "01");
        assert_eq!(parts[1], &parents[0][3..35]);
        assert!(spans.insert(parts[2]));
        assert!(contains(&wire_id(parts[1])) && contains(&wire_id(parts[2])));
    }
}

#[tokio::test]
async fn invalid_endpoint_never_echoes_credentials_or_sends_a_request() {
    let f = Fixture::new();
    let model = MockServer::start().await;
    for url in [
        "file:///private-url",
        "http://user:private-url@localhost/v1/traces",
        "https://example.invalid/path?key=private-url",
    ] {
        let out = f
            .command(&model.uri())
            .args(["--otel-traces-endpoint", url, "Hello"])
            .output()
            .await
            .unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("traces endpoint"), "{stderr}");
        assert!(!stderr.contains("private-url"));
    }
    assert!(model.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_trace_export_warns_on_stderr_and_leaves_the_run_and_its_json_alone() {
    let f = Fixture::new();
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&model)
        .await;
    let down = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        listener.local_addr().expect("its address").to_string()
    };
    let refusing = MockServer::start().await;
    Mock::given(header("x-api-key", "synthetic-collector-key"))
        .respond_with(ResponseTemplate::new(401).set_body_string("synthetic-collector-key"))
        .mount(&refusing)
        .await;
    for (collector, failure) in [
        (down, "connection refused"),
        (refusing.address().to_string(), "HTTP status 401"),
    ] {
        // The default log level, because the warning is for a user who set none.
        let out = f
            .command(&model.uri())
            .env(
                "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
                "x-api-key=synthetic-collector-key",
            )
            .args([
                "--otel-traces-endpoint",
                &format!("http://{collector}/v1/traces"),
                "--log-format",
                "json",
                "--output-format",
                "json",
                "Hello",
            ])
            .output()
            .await
            .expect("run the CLI");
        let stderr = String::from_utf8(out.stderr).expect("UTF-8 log");
        assert!(out.status.success(), "{stderr}");
        let result: Value = serde_json::from_slice(&out.stdout).expect("one JSON result");
        assert!(result["session"].is_string(), "{result}");
        let [line] = stderr.lines().collect::<Vec<_>>()[..] else {
            panic!("not one line: {stderr}");
        };
        let event: Value = serde_json::from_str(line).expect("a JSON log event");
        assert_eq!(event["level"], "WARN");
        assert_eq!(
            event["fields"],
            json!({
                "message": "traces are not reaching the OpenTelemetry collector",
                "failure": failure,
                "failed_exports": 1,
                "rejected_spans": 0,
            })
        );
        for private in ["synthetic-collector-key", collector.as_str(), "/v1/traces"] {
            assert!(!stderr.contains(private), "{stderr}");
        }
    }
}
