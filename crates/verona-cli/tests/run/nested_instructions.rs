//! `verona run` loads the instruction files of a directory that a tool
//! reaches, unless a setting turns that off (#797).

use super::*;

/// Has the model read `sub/file.txt` in every turn, and then answer.
async fn server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = request.body_json().expect("Messages request");
            let last = body["messages"].as_array().and_then(|all| all.last());
            let answered = last.is_some_and(|last| last.to_string().contains("tool_result"));
            let reply = if answered {
                response()
            } else {
                let id = format!("read-{}", body["messages"].as_array().map_or(0, Vec::len));
                let input = json!({"path":"sub/file.txt"}).to_string();
                response_with(
                    &json!({"type":"tool_use","id":id,"name":"read","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":input}),
                    "tool_use",
                )
            };
            ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream")
        })
        .mount(&server)
        .await;
    server
}

/// Runs `command` and returns its session.
async fn finish(command: &mut Command) -> String {
    let output = command.output().await.expect("run verona");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}");
    let result: Value = serde_json::from_slice(&output.stdout).expect("JSON result");
    result["session"].as_str().expect("session").to_owned()
}

/// The sources of the session's instruction snapshots.
fn sources(fixture: &Fixture, session: &str) -> Vec<String> {
    let events = session_events(fixture, session).into_iter();
    events
        .filter(|event| event.kind == EventKind::SnapshotRecorded)
        .map(|event| event.data["source"].as_str().expect("source").to_owned())
        .filter(|source| source.starts_with("instructions"))
        .collect()
}

#[tokio::test]
async fn a_read_loads_the_files_of_its_directory_once_per_session_unless_turned_off() {
    let server = server().await;
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.root.join("sub")).unwrap();
    std::fs::write(fixture.root.join("sub/AGENTS.md"), "Nested rules.").unwrap();
    std::fs::write(fixture.root.join("sub/file.txt"), "contents").unwrap();
    // How often each request from `first` on has the nested rules in its
    // messages.
    let requests = async |first: usize| {
        let requests = server.received_requests().await.unwrap();
        let requests = requests.iter().skip(first);
        let bodies = requests.map(|request| request.body_json().unwrap());
        bodies
            .map(|body: Value| {
                let count = |field: &str, text: &str| body[field].to_string().matches(text).count();
                let greeting = "Use the fixture greeting.";
                assert_eq!(count("system", greeting), 1);
                assert_eq!(count("messages", greeting), 0);
                assert_eq!(count("system", "Nested rules."), 0);
                count("messages", "Nested rules.")
            })
            .collect::<Vec<_>>()
    };

    let mut command = fixture.command(&server.uri());
    let session = finish(command.args(["Read the file.", "-o", "json"])).await;
    assert_eq!(requests(0).await, [0, 1]);
    assert_eq!(
        sources(&fixture, &session),
        ["instructions", "instructions:sub"]
    );

    let mut command = fixture.subcommand(&server.uri(), "sessions");
    finish(command.args(["resume", &session, "--prompt", "Read it again.", "--json"])).await;
    assert_eq!(requests(2).await, [1, 1]);
    assert_eq!(sources(&fixture, &session).len(), 2);

    let off = ["-c", "instructions.nested=false"];
    let mut command = fixture.command(&server.uri());
    let command = command.args(["Read the file.", "-o", "json"]).args(off);
    let session = finish(command).await;
    assert_eq!(requests(4).await, [0, 0]);
    assert_eq!(sources(&fixture, &session), ["instructions"]);

    // The start is recorded all the same, so the setting can change later.
    let mut command = fixture.subcommand(&server.uri(), "sessions");
    finish(command.args(["resume", &session, "--prompt", "Read it again.", "--json"])).await;
    assert_eq!(requests(6).await, [0, 1]);
}
