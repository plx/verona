//! A run whose output nobody reads names the session that it saved (#1498),
//! and says why its turn failed (#1507).
use super::*;
use closed_output::{cause, closed};

/// Runs `command` with a closed standard output. Returns the session that its
/// error names.
async fn saved_session(command: &mut Command) -> String {
    let (told, session) = unread(command).await;
    assert_eq!(told, [""; 0]);
    session
}

/// Runs `command` with a closed standard output. Returns what it says before
/// its error, and the session that the error names.
async fn unread(command: &mut Command) -> (Vec<String>, String) {
    let child = command.stdout(closed()).spawn().expect("launch CLI");
    let output = child.wait_with_output().await.expect("wait for CLI");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    // The turn's own messages name `run`, also for `sessions resume`.
    let told = notices::told(&output.stderr);
    let error = String::from_utf8(output.stderr).expect("UTF-8");
    let error = error.lines().last().expect("an error");
    let end = format!(", but could not show its output: {}", cause());
    let (command, session) = error
        .strip_suffix(&end)
        .and_then(|error| error.split_once(": saved session "))
        .unwrap_or_else(|| panic!("{error}"));
    let told = told.into_iter().filter(|line| !error.ends_with(line));
    assert!(
        ["verona run", "verona sessions"].contains(&command),
        "{error}"
    );
    session.parse::<SessionId>().expect("session ID");
    (told.collect(), session.to_owned())
}

#[tokio::test]
async fn a_run_names_the_session_that_it_saved_if_it_cannot_show_its_output() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&server)
        .await;
    let url = server.uri();
    let fixture = Fixture::new();
    for format in ["stream-json", "json", "text"] {
        let mut run = fixture.command(&url);
        let session = saved_session(run.args(["-o", format, "Hello?"])).await;

        // A lost event interrupts the turn. The other formats write only once
        // the turn has ended, so its answer is in the session.
        let mut show = fixture.subcommand(&url, "sessions");
        let shown = show.args(["show", &session, "--json"]).output().await;
        let shown = shown.expect("show the session");
        let shown: Value = serde_json::from_slice(&shown.stdout).expect("one JSON result");
        assert_eq!(shown["session"], session, "{format}");
        if format != "stream-json" {
            assert_eq!(shown["invocations"], 1, "{format}");
        }

        let mut resume = fixture.subcommand(&url, "sessions");
        resume.args(["resume", &session, "--prompt", "Again?"]);
        assert_eq!(saved_session(&mut resume).await, session, "{format}");
    }
}

#[tokio::test]
async fn a_failed_turn_says_why_if_the_run_cannot_show_its_output() {
    let server = failed_turns::provider().await;
    let url = server.uri();
    let fixture = Fixture::new();
    let mut run = fixture.command(&url);
    let (told, session) = unread(run.args(["-o", "json", "Fail."])).await;
    let mut resume = fixture.subcommand(&url, "sessions");
    resume.args(["resume", &session, "--prompt", "Fail.", "--json"]);
    let (resumed, same) = unread(&mut resume).await;
    assert_eq!(same, session);
    for told in [told, resumed] {
        let [reason] = &told[..] else {
            panic!("{told:?}");
        };
        assert!(reason.contains(failed_turns::REFUSAL), "{reason}");
    }
}

#[tokio::test]
async fn a_stopped_turn_says_why_if_the_run_cannot_show_its_text() {
    let server = MockServer::start().await;
    let block = json!({"type":"text","text":""});
    let delta = json!({"type":"text_delta","text":"I cannot."});
    let refusal = response_with(&block, &delta, "refusal");
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(refusal, "text/event-stream"))
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    let (told, _) = unread(fixture.command(&server.uri()).arg("Hello?")).await;
    let [reason] = &told[..] else {
        panic!("{told:?}");
    };
    assert!(reason.starts_with("model stopped: Refusal"), "{reason}");
}
