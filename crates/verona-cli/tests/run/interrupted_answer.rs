//! An interrupted answer with a tool call goes back with every block that it
//! finished (#1241).
//!
//! The mock provider stops in the middle of its first answer, and the user
//! interrupts it there. It then checks the thinking and the server tool calls
//! that the next request sends back, as in `search_epoch` and
//! `search_withdrawal`.

use super::search_epoch::check;
use super::search_withdrawal::{bodies, recorded, refusal, stream};
use super::{DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, start_client, timeout};
use crate::web_search::configure;
use futures::future::join_all;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Where [`stalling`] stops an answer.
const STALL: &str = ": the provider is still writing\n\n";

/// Forwards to `provider`, but stops an answer at [`STALL`] and leaves its
/// connection open. A `wiremock` server cannot send part of an answer.
async fn stalling(provider: &MockServer) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let provider = *provider.address();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut server = TcpStream::connect(provider).await.expect("connect");
                let (mut requests, mut to_client) = client.split();
                let (mut answers, mut to_server) = server.split();
                let forward = async {
                    let (mut answer, mut sent) = (Vec::new(), 0);
                    while answers.read_buf(&mut answer).await? > 0 {
                        let stall = answer
                            .windows(STALL.len())
                            .position(|bytes| bytes == STALL.as_bytes());
                        let end = stall.unwrap_or(answer.len()).max(sent);
                        to_client.write_all(&answer[sent..end]).await?;
                        sent = end;
                        if stall.is_some() {
                            return std::future::pending().await;
                        }
                    }
                    std::io::Result::Ok(())
                };
                // Either side may close the connection at any time.
                tokio::select! {
                    _ = tokio::io::copy(&mut requests, &mut to_server) => {}
                    _ = forward => {}
                }
            });
        }
    });
    url
}

/// `answer` to `body`, with a signature on each thinking block.
fn signed(body: &Value, answer: &[Value]) -> Vec<Value> {
    let mut body = body.clone();
    let messages = body["messages"].as_array_mut().expect("messages");
    let at = messages.len();
    messages.push(json!({"role":"assistant","content":[]}));
    for block in answer {
        let mut block = block.clone();
        match block["type"].as_str() {
            Some("thinking") => block["signature"] = json!(check(&body).1),
            Some("redacted_thinking") => block["data"] = json!(check(&body).1),
            _ => {}
        }
        let content = body["messages"][at]["content"].as_array_mut();
        content.expect("content").push(block);
    }
    body["messages"][at]["content"]
        .as_array()
        .expect("content")
        .clone()
}

/// Stops in the middle of the last block of `first`, then answers with text.
async fn provider(first: Vec<Value>) -> MockServer {
    let server = MockServer::start().await;
    let started = AtomicBool::new(false);
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = request.body_json().expect("JSON request");
            if let Some(message) = refusal(&body) {
                return ResponseTemplate::new(400).set_body_json(json!({"type":"error",
                    "error":{"type":"invalid_request_error","message":message}}));
            }
            let answer = if started.swap(true, Ordering::SeqCst) {
                let text = json!({"type":"text","text":"Answer."});
                stream(
                    &signed(&body, &[json!({"type":"thinking","thinking":""}), text]),
                    "end_turn",
                )
            } else {
                let answer = stream(&signed(&body, &first), "tool_use");
                let (finished, _) = answer
                    .rsplit_once("event: content_block_stop")
                    .expect("a block that stops");
                format!("{finished}{STALL}")
            };
            ResponseTemplate::new(200).set_body_raw(answer, "text/event-stream")
        })
        .mount(&server)
        .await;
    server
}

/// The positions of the blocks that the last prepared request reports as
/// left out.
fn omitted(fixture: &Fixture, session: &str) -> Vec<Value> {
    let events = crate::session_events(fixture, session);
    let prepared = events
        .iter()
        .rfind(|event| event.kind.as_str() == "invocation.prepared")
        .expect("a prepared request");
    let reference = &prepared.data["reported_transformations_ref"];
    if reference.is_null() {
        return Vec::new();
    }
    recorded(fixture, reference)
        .as_array()
        .expect("transformations")
        .iter()
        .filter(|change| change["change"] == "omitted")
        .map(|change| change["block"].clone())
        .collect()
}

#[tokio::test]
async fn the_request_after_an_interrupted_answer_sends_its_finished_blocks_back() {
    let thinking = || json!({"type":"thinking","thinking":""});
    let redacted = json!({"type":"redacted_thinking"});
    let search = || {
        json!({"type":"server_tool_use","id":"srvtoolu_0","name":"web_search",
            "input":{"query":"Rust"}})
    };
    let found = json!({"type":"web_search_tool_result","tool_use_id":"srvtoolu_0","content":[{
        "type":"web_search_result","title":"Rust","url":"https://example.org/rust",
        "encrypted_content":"encrypted-fixture","page_age":"today"}]});
    let cited = json!({"type":"text","text":"Rust is a language.","citations":[{
        "type":"web_search_result_location","url":"https://example.org/rust","title":"Rust",
        "encrypted_index":"index-fixture","cited_text":"Rust"}]});
    let call =
        |id: &str| json!({"type":"tool_use","id":id,"name":"read","input":{"path":"AGENTS.md"}});
    // What comes before a finished call, and the block that the next request
    // leaves out.
    let cases = [
        (vec![thinking(), redacted, thinking()], None),
        (vec![thinking(), search(), found, thinking(), cited], None),
        // The API cannot run this search any more, because the next request
        // has a new message from the user.
        (vec![thinking(), search()], Some(1)),
    ];
    join_all(cases.map(|(mut finished, left_out)| async move {
        finished.push(call("toolu_finished"));
        let answer = [finished.clone(), vec![call("toolu_unfinished")]].concat();
        let model = provider(answer).await;
        let fixture = Fixture::new();
        configure(&fixture, "[web_search]\nhosted=true\n");
        let mut command = fixture.subcommand(&stalling(&model).await, "serve");
        let (mut child, mut client) = start_client(command.arg("--stdio"));
        let session = client.prompt().await;
        client
            .until(|n| {
                let event = &n["params"]["event"];
                event["type"] == "block_started" && event["index"] == finished.len()
            })
            .await;
        let stop = json!({"session":session,"command_id":"stop"});
        client.send(5, "session/interrupt", stop).await;
        client
            .until(|n| n["params"]["event"]["outcome"]["kind"] == "interrupted")
            .await;
        let more = json!({"session":session,"command_id":"more",
            "content":[{"kind":"text","text":"Go on."}]});
        client.send(6, "session/send_message", more).await;
        let next = client
            .until(|n| n["params"]["event"]["type"] == "invocation_finished")
            .await;
        let outcome = &next["params"]["event"]["outcome"];
        assert_eq!(outcome["kind"], "completed", "{outcome}");
        drop(client);
        let status = timeout(DEADLINE, child.wait()).await.expect("exit");
        assert!(status.expect("status").success());

        let sent = bodies(&model).await;
        assert_eq!(sent.len(), 2, "{finished:?}");
        let mut expected = signed(&sent[0], &finished);
        if let Some(at) = left_out {
            expected.remove(at);
        }
        assert_eq!(sent[1]["messages"][1]["content"], json!(expected));
        let session = session.as_str().expect("session id");
        assert_eq!(
            json!(omitted(&fixture, session)),
            json!(Vec::from_iter(left_out))
        );
    }))
    .await;
}
