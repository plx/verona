//! A client of the server gets one error event for a turn that fails outside of
//! a model request (#1440).
use super::{Client, Fixture, stdio};
use crate::failed_turns::{PROMPT, REFUSAL, REPORT, provider, recorded};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncWrite};

/// Resumes `session` and runs a turn that breaks its contract, one that the
/// provider refuses and one that succeeds. An event comes before those of the
/// next turn, so the client then has every event of the first two.
async fn check<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    client: &mut Client<R, W>,
    fixture: &Fixture,
    session: &Value,
) {
    let recorded = crate::session_events(fixture, session.as_str().expect("session id"));
    let after = recorded.last().expect("events").seq.get();

    client.initialize().await;
    let resume = json!({"command_id":"resume","session":session});
    client.send(2, "session/resume_session", resume).await;
    client.until(|n| n["id"] == 2).await;
    let subscribe = json!({"session":session,"after":after});
    client.send(3, "session/subscribe", subscribe).await;
    client.until(|n| n["id"] == 3).await;
    let ended = |event: &Value| event["type"] == "error" || event["type"] == "invocation_finished";

    let mut errors = Vec::new();
    let mut outcomes = Vec::new();
    for (id, prompt, events) in [(4, PROMPT, 2), (5, "Fail.", 1), (6, "Count.", 1)] {
        let content = json!([{"kind":"text","text":prompt}]);
        let message = json!({"command_id":format!("ask/{id}"),"session":session,"content":content});
        client.send(id, "session/send_message", message).await;
        for _ in 0..events {
            let mut frame = client.until(|n| ended(&n["params"]["event"])).await;
            let mut event = frame["params"]["event"].take();
            if event["type"] == "error" {
                errors.push(event["error"].take());
            } else {
                outcomes.push(event["outcome"].take());
            }
        }
    }
    assert_eq!(errors, [json!({"kind":"internal","message":REPORT})]);
    assert_eq!(outcomes.len(), 3, "{outcomes:?}");
    assert!(outcomes[1].to_string().contains(REFUSAL), "{outcomes:?}");
    for good in [&outcomes[0], &outcomes[2]] {
        assert!(!good.to_string().contains("failed"), "{good}");
    }
}

#[tokio::test]
async fn a_stdio_client_gets_one_error_event_for_a_failed_turn() {
    let fixture = Fixture::new();
    let server = provider().await;
    let session = recorded(&fixture, &server.uri()).await;
    let (mut child, mut client) = stdio(&fixture, &server.uri(), true);
    check(&mut client, &fixture, &session).await;
    drop(client);
    let status = super::timeout(super::DEADLINE, child.wait()).await;
    let status = status.expect("the server exits").expect("wait");
    assert!(status.success());
}

#[cfg(unix)]
#[tokio::test]
async fn a_socket_client_gets_one_error_event_for_a_failed_turn() {
    let fixture = Fixture::new();
    let server = provider().await;
    let session = recorded(&fixture, &server.uri()).await;
    // Unix socket paths have a small limit on macOS.
    let dir = tempfile::tempdir_in("/tmp").expect("socket directory");
    let path = dir.path().join("verona.sock");
    let mut command = fixture.subcommand(&server.uri(), "serve");
    let _child = command.arg("--socket").arg(&path).spawn().expect("serve");
    let mut client = super::socket_client(super::socket_stream(&path).await);
    check(&mut client, &fixture, &session).await;
}
