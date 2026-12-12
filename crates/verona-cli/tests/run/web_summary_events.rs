//! Only the tool receipt can render a fetch summary in a client transcript (#274).
use super::super::web_summary::{ANSWER, fixture, servers, stream, summary};
use super::{Client, DEADLINE, Value, json, response, stdio, timeout};
use tokio::io::{AsyncBufRead, AsyncWrite};

async fn transcript<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    client: &mut Client<R, W>,
    accepted: bool,
) -> Vec<Value> {
    let mut auxiliary = Value::Null;
    let mut events = Vec::new();
    client
        .until(|frame| {
            let event = &frame["params"]["event"];
            if event["type"] == "invocation_started" && event["role"] == "summarizer" {
                auxiliary = event["invocation"].clone();
            }
            if !auxiliary.is_null() && event["invocation"] == auxiliary {
                match event["type"].as_str() {
                    Some("invocation_started" | "usage_updated") => {}
                    Some("invocation_finished") => {
                        assert!(event.get("output").is_none(), "{event}");
                        assert_eq!(event["usage"]["input_tokens"], 8);
                        events.push(event.clone());
                    }
                    _ => panic!("unexpected auxiliary preview: {event}"),
                }
            }
            if event["type"] == "tool_call_finished" {
                let result = event["result"].to_string();
                assert_eq!(result.contains(ANSWER), accepted, "{event}");
                assert_eq!(
                    result.contains("summarizer could not answer"),
                    !accepted,
                    "{event}"
                );
                events.push(event.clone());
            } else {
                assert!(!frame.to_string().contains(ANSWER), "{frame}");
            }
            event["type"] == "invocation_finished" && event["output"].to_string().contains("Hello.")
        })
        .await;
    assert_eq!(events.len(), 2);
    events
}

#[tokio::test]
async fn web_summary_never_appears_as_an_assistant_message_live_or_on_replay() {
    let body = response().replace("Hello.", ANSWER);
    let truncated = stream(body.replace("end_turn", "max_tokens"));
    let failed = stream(format!(
        "{}event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"invalid_request_error\",\"message\":\"interrupted\"}}}}\n\n",
        body.split_once("event: message_delta").unwrap().0
    ));
    for (auxiliary, accepted) in [(summary(), true), (truncated, false), (failed, false)] {
        let (provider, _page) = servers(auxiliary).await;
        let f = fixture();
        let (mut live, mut client) = stdio(&f, &provider.uri(), true);
        let session = client.prompt().await;
        let receipt = client.until(|n| n["params"]["command"] == "ask").await;
        let events = transcript(&mut client, accepted).await;
        drop(client);
        assert!(
            timeout(DEADLINE, live.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        let (mut offline, mut replay) = stdio(&f, &provider.uri(), false);
        replay.initialize().await;
        replay
            .send(
                2,
                "session/subscribe",
                json!({"session":session,"after":receipt["params"]["seq"]}),
            )
            .await;
        assert_eq!(transcript(&mut replay, accepted).await, events);
        replay
            .until(|n| n["method"] == "session/subscription_closed")
            .await;
        drop(replay);
        assert!(
            timeout(DEADLINE, offline.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert_eq!(provider.received_requests().await.unwrap().len(), 3);
    }
}
