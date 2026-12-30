//! A launcher that ignores `SIGCHLD` passes that on to Verona, which must not
//! pass it on to its commands (#1540). While Verona ignores the signal, Linux
//! also drops the exit status of each command that ends. macOS keeps it.

use super::*;
use verona_testkit::checkout::python;

/// Sets `SIGCHLD` to be ignored and becomes the program in its arguments, as
/// a shell does after `trap '' CHLD; exec verona`. Not every shell passes the
/// setting on, so this is Python.
const LAUNCHER: &str = "import os, signal, sys
signal.signal(signal.SIGCHLD, signal.SIG_IGN)
os.execvp(sys.argv[1], sys.argv[1:])";

/// Prints what the process that runs it does with `SIGCHLD`.
const DISPOSITION: &str = "import signal; print(signal.getsignal(signal.SIGCHLD).name)";

/// Runs a prompt with a `verona` that a program which ignores `SIGCHLD`
/// started. Its commands find Python in `FIXTURE_PYTHON`.
async fn run_launched(fixture: &Fixture, url: &str, settings: &str) {
    let config = fixture.root.join("home/config");
    std::fs::create_dir_all(&config).expect("host configuration directory");
    std::fs::write(config.join("config.toml"), settings).expect("write host settings");
    let python = python();
    let output = fixture
        .process(url, std::ffi::OsStr::new(&python))
        .env("FIXTURE_PYTHON", &python)
        .args(["-c", LAUNCHER, &verona_testkit::binary_path!("verona")])
        .args(["run", "--permission-mode", "bypass", "Hello."])
        .output()
        .await
        .expect("start verona");
    assert!(output.status.success(), "{output:?}");
}

#[tokio::test]
async fn a_credential_helper_works_if_the_launcher_ignores_sigchld() {
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        // The key is what the helper prints about its own `SIGCHLD`.
        .and(header("x-api-key", "SIG_DFL"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&model)
        .await;
    let settings = format!(
        "[credentials.anthropic]\nenv=[]\nhelper=[{},'-c','{DISPOSITION}']\n",
        json!(python())
    );
    run_launched(&Fixture::new(), &model.uri(), &settings).await;
}

/// The session's first command is the one that counts. Once Tokio has waited
/// for a command, it handles `SIGCHLD` by itself.
#[tokio::test]
async fn the_first_shell_command_works_if_the_launcher_ignores_sigchld() {
    let model = MockServer::start().await;
    let shell = json!({"command": format!(r#""$FIXTURE_PYTHON" -c '{DISPOSITION}'; exit 3"#)});
    let call = response_with(
        &json!({"type":"tool_use","id":"call","name":"shell","input":{}}),
        &json!({"type":"input_json_delta","partial_json":shell.to_string()}),
        "tool_use",
    );
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = request.body_json().expect("request body");
            let first = body["messages"].as_array().expect("messages").len() == 1;
            let reply = if first { call.clone() } else { response() };
            ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream")
        })
        .expect(2)
        .mount(&model)
        .await;
    run_launched(&Fixture::new(), &model.uri(), "").await;

    let requests = model.received_requests().await.expect("requests");
    let body: Value = requests[1].body_json().expect("request body");
    let messages = body["messages"].as_array().expect("messages");
    let result = messages.last().expect("the tool result")["content"][0]["content"].to_string();
    assert!(result.contains("Exit code: 3"), "{result}");
    assert!(result.contains("SIG_DFL"), "{result}");
}
