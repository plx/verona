//! A permission rule that cannot be used stops a session before any model
//! request (#1353).

#[path = "../fixtures/permission_rules.rs"]
mod permission_rules;

use super::{Fixture, Mock, MockServer, ResponseTemplate, method, response, response_with};
use serde_json::{Value, json};
use tokio::process::Command;
use wiremock::matchers::path;

const CONFIG: &str = "home/config/config.toml";
const CHECKOUT: &str = ".verona/config.toml";
const LOCAL: &str = ".verona/config.local.toml";

/// Has the model call `read` once in each session and then finish.
async fn provider() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = request.body_json().expect("JSON request");
            let reply = if body["messages"].to_string().contains("tool_result") {
                response()
            } else {
                response_with(
                    &json!({"type":"tool_use","id":"call","name":"read","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":r#"{"path":"AGENTS.md"}"#}),
                    "tool_use",
                )
            };
            ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream")
        })
        .mount(&server)
        .await;
    server
}

async fn requests(server: &MockServer) -> usize {
    server.received_requests().await.expect("requests").len()
}

fn write(fixture: &Fixture, file: &str, text: &str) {
    let path = fixture.root.join(file);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("configuration directory");
    std::fs::write(path, text).expect("write configuration");
}

/// Runs `command` and returns its exit code and output.
async fn finish(command: &mut Command) -> (i32, String, String) {
    let output = command.output().await.expect("run verona");
    (
        output.status.code().expect("exit code"),
        String::from_utf8(output.stdout).expect("UTF-8 output"),
        String::from_utf8(output.stderr).expect("UTF-8 diagnostics"),
    )
}

#[tokio::test]
async fn a_run_and_validation_agree_on_the_rules_and_a_refused_run_sends_no_request() {
    let server = provider().await;
    let url = server.uri();
    for (user, checkout, expected) in permission_rules::CASES {
        let fixture = Fixture::new();
        // The cases need the parent of the working directory as the home.
        let home = fixture.root.canonicalize().expect("fixture directory");
        let work = home.join("work");
        write(&fixture, CONFIG, user);
        write(&fixture, &format!("work/{CHECKOUT}"), checkout);
        write(&fixture, "work/AGENTS.md", "Use the fixture greeting.");
        let command = |name| {
            let mut command = fixture.subcommand(&url, name);
            command.current_dir(&work).env("HOME", &home);
            command
        };
        let before = requests(&server).await;
        let (code, stdout, stderr) = finish(command("run").arg("Read the notes.")).await;
        let sent = requests(&server).await - before;
        let (invalid, _, reason) = finish(command("config").arg("validate")).await;
        if let Some(expected) = expected {
            assert_eq!((code, sent, invalid), (1, 0, 1), "{stderr}{reason}");
            assert_eq!(stdout, "");
            assert!(stderr.contains(expected), "{stderr}");
            let message = stderr.strip_prefix("verona run: ").expect("an error");
            assert_eq!(reason.strip_prefix("verona config: "), Some(message));
        } else {
            // The scheduler compiled the same rules for the call.
            assert_eq!((code, sent, invalid), (0, 2, 0), "{stderr}{reason}");
            assert_eq!(stdout, "Hello.\n");
        }
    }
}

#[tokio::test]
async fn resuming_a_session_checks_the_current_rules_before_any_request() {
    let server = provider().await;
    let url = server.uri();
    let fixture = Fixture::new();
    let mut run = fixture.command(&url);
    let (code, stdout, stderr) = finish(run.args(["Read the notes.", "-o", "json"])).await;
    assert_eq!(code, 0, "{stderr}");
    let result: Value = serde_json::from_str(&stdout).expect("JSON result");
    let session = result["session"].as_str().expect("session id");
    let events = super::session_events(&fixture, session).len();
    let before = requests(&server).await;

    let resume = async || {
        let mut command = fixture.subcommand(&url, "sessions");
        finish(command.args(["resume", session, "--prompt", "Again."])).await
    };
    write(
        &fixture,
        CONFIG,
        "[permissions]\nrules = [{effect='deny', tool={glob='{a'}}]\n",
    );
    let (code, _, stderr) = resume().await;
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("config.toml:2:1 (user layer): rule 0 of the user rules"),
        "{stderr}"
    );
    assert_eq!(requests(&server).await, before);
    assert_eq!(super::session_events(&fixture, session).len(), events);

    // The refusal left the session as it was.
    write(&fixture, CONFIG, "");
    let (code, _, stderr) = resume().await;
    assert_eq!(code, 0, "{stderr}");
    assert!(requests(&server).await > before);
}

#[tokio::test]
async fn the_error_names_the_entry_and_its_source() {
    let fixture = Fixture::new();
    let url = "http://127.0.0.1:1";
    let bad = "{effect='deny', tool={glob='{a'}}";
    let good = "{effect='ask', tool={name='write'}}";
    let allow = "{effect='allow', tool={name='write'}}";
    let list = format!("[permissions]\n\nrules = [{good}, {bad}]\n");
    let profile = format!("[profiles.lab.permissions]\nrules = [{bad}]\n");
    // The untrusted checkout's allow rule is left out before the rules compile.
    let checkout = format!("[permissions]\nrules = [{allow}, {bad}]\n");
    let flag = format!("permissions.rules=[{bad}]");
    let lab = ["-c", "profile=lab"];
    let flags = ["-c", &flag];
    for (file, text, arguments, entry, place) in [
        (
            CONFIG,
            &list,
            &[][..],
            "rules[1]",
            "config.toml:3:1 (user layer): rule 1 of the user rules",
        ),
        (
            CONFIG,
            &profile,
            &lab,
            "rules[0]",
            "config.toml:2:1 (user layer): rule 0 of the user rules",
        ),
        (
            CHECKOUT,
            &checkout,
            &[],
            "rules[1]",
            "config.toml:2:1 (project layer): rule 0 of the project rules",
        ),
        (
            LOCAL,
            &list,
            &[],
            "rules[1]",
            "config.local.toml:3:1 (local layer): rule 1 of the local rules",
        ),
        (
            "",
            &flag,
            &flags,
            "rules[0]",
            "command-line overrides (flags layer): rule 0 of the flags rules",
        ),
    ] {
        for name in [CONFIG, CHECKOUT, LOCAL] {
            write(&fixture, name, if name == file { text } else { "" });
        }
        let mut run = fixture.command(url);
        let (code, _, stderr) = finish(run.arg("Hello.").args(arguments)).await;
        assert_eq!(code, 1, "{stderr}");
        let entry = format!("verona run: checking permissions.{entry} from ");
        assert!(stderr.starts_with(&entry), "{entry}: {stderr}");
        assert!(stderr.contains(place), "{place}: {stderr}");
        assert!(stderr.contains("has an invalid glob"), "{stderr}");
    }
}

/// A rule can be valid for one home directory and not for another.
#[tokio::test]
async fn a_claude_rule_that_needs_a_missing_home_is_named_by_its_entry() {
    let fixture = Fixture::new();
    write(
        &fixture,
        CONFIG,
        "[permissions]\nrules = [{effect='ask', tool={name='write'}}]\n\
         deny = ['Bash(rm *)', 'Edit(~/notes/**)']\n",
    );
    let mut run = fixture.command("http://127.0.0.1:1");
    // A relative HOME gives no home directory.
    let (code, _, stderr) = finish(run.arg("Hello.").env("HOME", "relative/home")).await;
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.starts_with("verona run: checking permissions.deny[1] from "),
        "{stderr}"
    );
    // The matcher counts the rules of the whole layer.
    assert!(
        stderr.ends_with(
            "config.toml:3:1 (user layer): rule 2 of the user rules needs a home directory, \
             and none is set\n"
        ),
        "{stderr}"
    );
}

/// A Claude list can fail before its rules reach the matcher.
#[tokio::test]
async fn a_claude_list_that_cannot_be_imported_is_named_with_its_source() {
    let fixture = Fixture::new();
    for (list, step, detail) in [
        (
            "['Bash(rm *)', 'Unknown(x)']",
            "importing",
            "permissions.deny[1] \"Unknown(x)\": ",
        ),
        ("[1]", "reading", "expected a string"),
    ] {
        write(
            &fixture,
            CONFIG,
            &format!("[permissions]\n\ndeny = {list}\n"),
        );
        let mut reasons = Vec::new();
        for (command, arguments) in [("run", ["Hello."]), ("config", ["validate"])] {
            let mut run = fixture.subcommand("http://127.0.0.1:1", command);
            let (code, _, stderr) = finish(run.args(arguments)).await;
            assert_eq!(code, 1, "{stderr}");
            let start = format!("verona {command}: ");
            reasons.push(stderr.strip_prefix(&start).expect("an error").to_owned());
        }
        let [run, validate] = &reasons[..] else {
            unreachable!("two commands ran");
        };
        assert_eq!(run, validate);
        assert!(
            run.starts_with(&format!("{step} permissions.deny from ")),
            "{run}"
        );
        assert!(run.contains("config.toml:3:1 (user layer): "), "{run}");
        assert!(run.contains(detail), "{run}");
    }
}
