//! A run whose output nobody reads names the session that it saved (#1498).
use super::*;
use closed_output::{cause, closed};

/// Runs `command` with a closed standard output. Returns the session that its
/// error names.
async fn saved_session(command: &mut Command) -> String {
    let child = command.stdout(closed()).spawn().expect("launch CLI");
    let output = child.wait_with_output().await.expect("wait for CLI");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8(output.stderr).expect("UTF-8");
    let end = format!(", but could not show its output: {}\n", cause());
    let (_, session) = error
        .strip_suffix(&end)
        .and_then(|error| error.rsplit_once(": saved session "))
        .unwrap_or_else(|| panic!("{error}"));
    session.parse::<SessionId>().expect("session ID");
    session.to_owned()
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
