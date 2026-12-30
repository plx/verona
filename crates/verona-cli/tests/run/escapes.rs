//! An answer cannot control the terminal that shows it, and a file or a program
//! gets it as the model wrote it (#1262).

use super::{
    hostile::{NAME, SHOWN, printed},
    *,
};

async fn answering(text: &str) -> MockServer {
    let server = MockServer::start().await;
    let reply = response_with(
        &json!({"type":"text","text":""}),
        &json!({"type":"text_delta","text":text}),
        "end_turn",
    );
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream"))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn an_error_of_the_provider_cannot_add_a_line_to_the_error_of_a_run() {
    let error = json!({"type":"error","error":{"type":"invalid_request_error","message":NAME}});
    let page = ResponseTemplate::new(400).set_body_string(NAME);
    for rejection in [ResponseTemplate::new(400).set_body_json(error), page] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(rejection)
            .mount(&server)
            .await;
        let out = Fixture::new().run(&server.uri(), "json").await;
        assert_eq!(out.status.code(), Some(1));
        let shown = printed(out.stderr);
        let expected = format!("verona run: invalid request: {SHOWN} (HTTP 400)\n");
        assert!(shown.ends_with(&expected), "{shown}");
        // A JSON parser still reads the original text.
        let result: Value = serde_json::from_str(&printed(out.stdout)).expect("one JSON result");
        assert_eq!(
            result["error"],
            format!("invalid request: {NAME} (HTTP 400)")
        );
    }
}

#[tokio::test]
async fn an_mcp_server_that_refuses_to_start_cannot_add_a_line_to_the_error() {
    // One server refuses the handshake and the other the list of its tools.
    for listed in [false, true] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(move |request: &wiremock::Request| {
                let request: Value = request.body_json().expect("a JSON-RPC message");
                let mut reply = json!({"jsonrpc":"2.0", "id":request["id"]});
                if listed && request["method"] == "server/discover" {
                    reply["result"] = json!({
                        "resultType":"complete", "supportedVersions":["2026-07-28"],
                        "capabilities":{"tools":{}}, "ttlMs":0, "cacheScope":"private"
                    });
                } else {
                    reply["error"] = json!({"code":-32000, "message":NAME});
                }
                ResponseTemplate::new(200).set_body_json(reply)
            })
            .mount(&server)
            .await;
        let fixture = Fixture::new();
        let config = fixture.root.join("home/config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("config.toml"),
            format!("[mcp.servers.docs]\nurl = '{}/mcp'\n", server.uri()),
        )
        .unwrap();
        let out = fixture.run("http://127.0.0.1:9", "text").await;
        assert_eq!(out.status.code(), Some(1));
        let shown = printed(out.stderr);
        assert!(
            shown.contains("starting MCP server docs: ") && shown.contains(SHOWN),
            "{listed}: {shown}"
        );
    }
}

async fn stdout(command: &mut Command) -> Vec<u8> {
    let out = command.output().await.expect("run the CLI");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// What a terminal received, with the `\r\n` that it ends each line with as the
/// `\n` that the command wrote.
#[cfg(unix)]
fn received(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .expect("UTF-8 output")
        .replace("\r\n", "\n")
}

#[tokio::test]
async fn json_results_escape_the_answer_and_a_pipe_gets_its_original_bytes() {
    let answer = format!("One {NAME}\n\ttwo\r\n");
    let server = answering(&answer).await;
    let fixture = Fixture::new();
    let prompt = format!("Read {NAME}.");
    let url = server.uri();
    let run = |format: &str| {
        let mut command = fixture.command(&url);
        command.args([&prompt, "-o", format]);
        command
    };
    assert_eq!(
        stdout(&mut run("text")).await,
        format!("{answer}\n").as_bytes()
    );
    let result = printed(stdout(&mut run("json")).await);
    let result: Value = serde_json::from_str(&result).expect("one JSON result");
    assert_eq!(result["text"], answer);
    let events = printed(stdout(&mut run("stream-json")).await);
    let events: Vec<ClientEvent> = events
        .lines()
        .map(|line| serde_json::from_str(line).expect("one event on each line"))
        .collect();
    let events = serde_json::to_value(events).expect("events");
    for original in [&answer, &prompt] {
        let original = json!(original).to_string();
        assert!(events.to_string().contains(&original), "{events}");
    }
}

#[tokio::test]
async fn structured_output_is_escaped_as_json() {
    let value = json!({"note": NAME});
    let server = answering(&value.to_string()).await;
    let fixture = Fixture::new();
    std::fs::write(
        fixture.root.join("note.schema.json"),
        json!({"type":"object","properties":{"note":{"type":"string"}},"required":["note"],
            "additionalProperties":false})
        .to_string(),
    )
    .unwrap();
    let mut run = fixture.command(&server.uri());
    run.args(["--output-schema", "note.schema.json", "Write a note."]);
    let shown = printed(stdout(&mut run).await);
    assert_eq!(serde_json::from_str::<Value>(&shown).unwrap(), value);
}

#[cfg(unix)]
#[tokio::test]
async fn a_terminal_shows_an_answer_and_a_recorded_request_with_escapes() {
    let server = answering(&format!("One {NAME}\n\ttwo é")).await;
    let fixture = Fixture::new();
    let url = server.uri();
    let mut run = telemetry::on_terminal(&fixture, &url, "stdout");
    run.args(["run", &format!("Read {NAME}.")]);
    // The line break in the answer is part of its layout.
    let name = SHOWN.replace(r"\n", "\n");
    assert_eq!(
        received(stdout(&mut run).await),
        format!("One {name}\n\ttwo é\n")
    );

    let mut sessions = fixture.subcommand(&url, "sessions");
    let listed: Value =
        serde_json::from_slice(&stdout(sessions.args(["list", "--json"])).await).unwrap();
    let events = session_events(&fixture, listed[0]["session"].as_str().unwrap());
    let prepared = events
        .iter()
        .find(|event| event.kind.as_str() == "invocation.prepared")
        .expect("a prepared request");
    let id = prepared.data["invocation_id"].as_str().unwrap();
    let request = server.received_requests().await.unwrap().remove(0).body;
    let request = String::from_utf8(request).unwrap();
    assert!(request.contains("\u{9b}2J\u{202e}"), "{request}");

    let mut piped = fixture.subcommand(&url, "inspect");
    let piped = String::from_utf8(stdout(piped.args(["invocation", id])).await).unwrap();
    assert!(piped.contains(&request), "{piped}");
    let mut inspect = telemetry::on_terminal(&fixture, &url, "stdout");
    let shown = received(stdout(inspect.args(["inspect", "invocation", id])).await);
    let shown = printed(shown.into_bytes());
    let escaped = verona_types::escape::Escaped::block(&request).to_string();
    assert_ne!(escaped, request);
    assert!(shown.contains(&escaped), "{shown}");
}
