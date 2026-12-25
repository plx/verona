//! `verona run` shows the notices that the journal keeps (#1455).
use super::*;

/// The lines of standard error that are not from the log.
pub(super) fn told(stderr: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter_map(|line| line.strip_prefix("verona run: "))
        .map(str::to_owned)
        .collect()
}

/// Runs `command` with a standard error that nobody reads.
pub(super) async fn without_a_reader(command: &mut Command) -> Output {
    let (reader, stderr) = std::io::pipe().expect("pipe");
    drop(reader);
    let child = command.stderr(stderr).spawn().expect("launch CLI");
    child.wait_with_output().await.expect("wait for CLI")
}

/// Each answer costs 10 tokens of the 12 that a session has.
async fn provider() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&server)
        .await;
    server
}

fn limited() -> Fixture {
    let fixture = Fixture::new();
    let config = fixture.root.join("home/config");
    std::fs::create_dir_all(&config).expect("host config directory");
    std::fs::write(
        config.join("config.toml"),
        "[budgets.session]\ntokens = 12\n",
    )
    .expect("host settings");
    fixture
}

const WARNING: &str = "Budget session/tokens is at 10 of 12.";
const STOP: &str = "budget session/tokens reached its limit of 12 (spent 20)";

#[tokio::test]
async fn a_recorded_notice_is_on_standard_error_once_and_not_again_after_a_resume() {
    let server = provider().await;
    let fixture = limited();
    let first = fixture.run(&server.uri(), "json").await;
    assert!(first.status.success(), "{first:?}");
    assert_eq!(told(&first.stderr), [WARNING]);
    let result: Value = serde_json::from_slice(&first.stdout).expect("one JSON result");
    assert_eq!(result["text"], "Hello.");
    assert_eq!(result["error"], Value::Null);
    let session = result["session"].as_str().expect("session ID");

    // The next turn spends the rest. The journal keeps that reason as a notice
    // too, and the turn after it only fails with it.
    for requests in [2, 2] {
        let mut resume = fixture.subcommand(&server.uri(), "sessions");
        resume.args(["resume", session, "--prompt", "Again.", "--json"]);
        let resumed = resume.output().await.expect("resume the session");
        assert_eq!(resumed.status.code(), Some(1), "{resumed:?}");
        assert_eq!(told(&resumed.stderr), [STOP]);
        let result: Value = serde_json::from_slice(&resumed.stdout).expect("one JSON result");
        assert_eq!(result["error"], STOP);
        let sent = server.received_requests().await.expect("requests");
        assert_eq!(sent.len(), requests);
    }
}

#[tokio::test]
async fn standard_output_has_a_recorded_notice_only_as_an_event_of_stream_json() {
    let server = provider().await;
    let text = limited().run(&server.uri(), "text").await;
    assert_eq!(told(&text.stderr), [WARNING]);
    assert_eq!(String::from_utf8_lossy(&text.stdout).trim_end(), "Hello.");

    let stream = limited().run(&server.uri(), "stream-json").await;
    assert_eq!(told(&stream.stderr), [""; 0]);
    let notices: Vec<Value> = String::from_utf8(stream.stdout)
        .expect("UTF-8 on standard output")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("client event"))
        .filter(|event| event["event"]["type"] == "notice")
        .map(|event| event["event"].clone())
        .collect();
    let warning = json!({"type": "notice", "level": "warning", "text": WARNING});
    assert_eq!(notices, [warning]);
}

#[tokio::test]
async fn a_recorded_notice_does_not_end_the_run_if_nobody_reads_standard_error() {
    let server = provider().await;
    let fixture = limited();
    let finish = async |command: &mut Command| {
        let output = without_a_reader(command).await;
        let result: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
        (output.status.code(), result)
    };
    let mut run = fixture.subcommand(&server.uri(), "run");
    let (code, first) = finish(run.args(["--output-format", "json", "Hello?"])).await;
    assert_eq!((code, &first["status"]), (Some(0), &json!("completed")));

    // The notice about the stop is the run's error too.
    let session = first["session"].as_str().expect("session ID");
    let mut resume = fixture.subcommand(&server.uri(), "sessions");
    resume.args(["resume", session, "--prompt", "Again.", "--json"]);
    let (code, resumed) = finish(&mut resume).await;
    assert_eq!((code, &resumed["error"]), (Some(1), &json!(STOP)));
}
