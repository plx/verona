//! A turn that fails outside of a model request tells its caller why, once
//! (#1440). It keeps its exit code if nobody reads the reason (#1479).
use super::*;

/// The prompt of the turn that breaks the output contract. The model repeats it
/// in its answer.
pub(super) const PROMPT: &str = "Key fixture-secret is in /home/ada/notes";
/// What a client gets for that turn.
pub(super) const REPORT: &str = "final response does not satisfy the output contract";
/// What the provider says about the turn that it refuses.
pub(super) const REFUSAL: &str = "the fixture refuses this request";

fn answer(text: &str) -> ResponseTemplate {
    let block = json!({"type":"text","text":""});
    let delta = json!({"type":"text_delta","text":text});
    let body = response_with(&block, &delta, "end_turn");
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

/// A provider that gives an answer which breaks the contract to [`PROMPT`],
/// refuses `Fail.`, and gives a good answer to `Count.`.
pub(super) async fn provider() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = request.body_json().expect("request JSON");
            let messages = body["messages"].as_array().expect("messages");
            // The prompt after a failed request is in the same message.
            let last = messages.last().expect("a message").to_string();
            let prompts = [PROMPT, "Fail.", "Count."];
            let prompt = prompts.into_iter().max_by_key(|prompt| last.rfind(prompt));
            if prompt == Some(PROMPT) {
                answer(&json!({"count":PROMPT}).to_string())
            } else if prompt == Some("Fail.") {
                let error = json!({"type":"invalid_request_error","message":REFUSAL});
                ResponseTemplate::new(400).set_body_json(json!({"type":"error","error":error}))
            } else {
                answer(&json!({"count":42}).to_string())
            }
        })
        .mount(&server)
        .await;
    server
}

/// Runs `prompt` under the output contract.
async fn run(fixture: &Fixture, url: &str, prompt: &str, format: &str) -> Output {
    let schema = json!({
        "type":"object","properties":{"count":{"type":"integer"}},"required":["count"]
    });
    std::fs::write(fixture.root.join("contract.json"), schema.to_string()).expect("write schema");
    let mut command = fixture.command(url);
    let contract = ["--output-schema", "contract.json", "--schema-retries", "0"];
    command.arg(prompt).args(contract).args(["-o", format]);
    command.output().await.expect("run verona")
}

/// Records a session that keeps the output contract when it is resumed.
pub(super) async fn recorded(fixture: &Fixture, url: &str) -> Value {
    let output = run(fixture, url, "Count.", "json").await;
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).expect("JSON result");
    result["session"].clone()
}

#[tokio::test]
async fn a_run_prints_the_error_of_a_failed_turn_once_with_its_details() {
    let server = provider().await;
    for format in ["text", "json", "stream-json"] {
        let fixture = Fixture::new();
        let output = run(&fixture, &server.uri(), PROMPT, format).await;
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8(output.stderr).expect("UTF-8");
        assert_eq!(stderr.matches(REPORT).count(), 1, "{stderr}");
        assert!(stderr.contains("expected integer, got string"), "{stderr}");
        let stdout = String::from_utf8(output.stdout).expect("UTF-8");
        let reports = stdout.matches(REPORT).count();
        match format {
            "text" => assert_eq!(stdout, ""),
            "json" => assert_eq!(reports, 1, "{stdout}"),
            _ => {
                let events: Vec<Value> = stdout
                    .lines()
                    .map(|line| serde_json::from_str(line).expect("an event"))
                    .collect();
                let last = events.last().expect("events");
                assert_eq!(last["event"]["type"], "error", "{last}");
                assert_eq!(last["event"]["error"]["message"], REPORT);
                assert_eq!(reports, 1, "{stdout}");
            }
        }
    }
}

#[tokio::test]
async fn a_failed_turn_keeps_its_exit_code_and_result_if_nobody_reads_standard_error() {
    let server = provider().await;
    let fixture = Fixture::new();
    let mut run = fixture.command(&server.uri());
    let output = notices::without_a_reader(run.args(["-o", "json", "Fail."])).await;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let first: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
    assert_eq!(first["status"], "failed");
    assert!(first["error"].to_string().contains(REFUSAL), "{first}");

    for (format, reports) in [("text", 0), ("stream-json", 1)] {
        let mut run = fixture.command(&server.uri());
        let output = notices::without_a_reader(run.args(["-o", format, "Fail."])).await;
        assert_eq!(output.status.code(), Some(1), "{format}: {output:?}");
        let stdout = String::from_utf8(output.stdout).expect("UTF-8");
        assert_eq!(stdout.matches(REFUSAL).count(), reports, "{stdout}");
    }

    let session = first["session"].as_str().expect("session ID");
    let mut resume = fixture.subcommand(&server.uri(), "sessions");
    resume.args(["resume", session, "--prompt", "Fail.", "--json"]);
    let output = notices::without_a_reader(&mut resume).await;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let resumed: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
    assert_eq!(resumed["session"], first["session"]);
    assert_eq!(resumed["status"], "failed");
}
