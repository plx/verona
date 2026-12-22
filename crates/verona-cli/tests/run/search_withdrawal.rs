//! Hosted search ends when the user enters plan mode, also between two sends
//! of one request and while a search is unfinished (#1222).
//!
//! The mock provider applies the documented rules for a server tool call that
//! has no result yet, and answers a request that breaks one with a 400 error:
//! <https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons#when-a-server-tool-is-still-waiting>

use super::search_epoch::{Offer, check, finished, later_epochs, offer, set_mode};
use super::{
    Client, DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, start_client, timeout,
};
use crate::web_search::configure;
use futures::future::join_all;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncWrite};
use verona_types::time::{Clock, SystemClock};

const HOSTED: &str = "[web_search]\nhosted=true\n";
const SEARXNG: &str = "searxng_url='http://127.0.0.1:9/search'\n";
/// How long the provider asks for before a retry or before its quota resets.
/// The user changes the mode in this time.
const BUSY: Duration = Duration::from_secs(5);

/// What the provider does with one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Refuse it for now.
    Busy,
    /// Call the client's `read` tool.
    Read,
    /// As `Read`, and report that the request quota is used up for now.
    ReadToLimit,
    /// Start a search and call the client's `write` tool. The search waits
    /// for the tool result.
    SearchAndWrite,
    /// Pause the turn before a search runs.
    Pause,
    /// End the turn, after the results of the searches that waited.
    Answer,
}

fn messages(body: &Value) -> &Vec<Value> {
    body["messages"].as_array().expect("messages")
}

fn blocks(message: &Value) -> &Vec<Value> {
    message["content"].as_array().expect("content blocks")
}

/// The ids of the server tool calls in `body` that have no result.
fn waiting(body: &Value) -> Vec<&Value> {
    let all = || messages(body).iter().flat_map(blocks);
    all()
        .filter(|block| block["type"] == "server_tool_use")
        .map(|block| &block["id"])
        .filter(|id| {
            !all().any(|b| b["type"] == "web_search_tool_result" && &b["tool_use_id"] == *id)
        })
        .collect()
}

/// Why the API rejects `body`, if it does.
pub(super) fn refusal(body: &Value) -> Option<&'static str> {
    let calls = |message: &Value| {
        blocks(message)
            .iter()
            .any(|b| b["type"] == "server_tool_use")
    };
    if !waiting(body).is_empty() {
        if offer(body) != Offer::Hosted {
            return Some("but no `web_search` tool was provided");
        }
        let ended = messages(body)
            .iter()
            .skip_while(|message| !calls(message))
            .filter(|message| message["role"] != "assistant")
            .flat_map(blocks)
            .any(|block| block["type"] != "tool_result");
        if ended {
            return Some("was found without a corresponding `web_search_tool_result` block");
        }
    } else if messages(body)
        .last()
        .is_some_and(|m| m["role"] == "assistant")
    {
        return Some("The conversation must end with a user message");
    }
    (!check(body).0).then_some("The block is bound to a different conversation")
}

/// An answer that streams each of `blocks` whole.
pub(super) fn stream(blocks: &[Value], reason: &str) -> String {
    let mut events = vec![json!({"type":"message_start","message":{"id":"m1",
        "model":"claude-opus-5-6","role":"assistant","content":[],
        "usage":{"input_tokens":8,"output_tokens":1}}})];
    for (index, block) in blocks.iter().enumerate() {
        events.push(json!({"type":"content_block_start","index":index,"content_block":block}));
        events.push(json!({"type":"content_block_stop","index":index}));
    }
    events.push(
        json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},
        "usage":{"output_tokens":2}}),
    );
    events.push(json!({"type":"message_stop"}));
    let mut stream = String::new();
    for data in events {
        use std::fmt::Write;
        let kind = data["type"].as_str().expect("event type");
        write!(stream, "event: {kind}\ndata: {data}\n\n").expect("write SSE");
    }
    stream
}

/// Answers with `steps` in order, then with text. If `thinks`, each new turn
/// starts with a thinking block.
async fn provider(thinks: bool, steps: Vec<Step>) -> MockServer {
    let server = MockServer::start().await;
    let next = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = request.body_json().expect("JSON request");
            if let Some(message) = refusal(&body) {
                return ResponseTemplate::new(400).set_body_json(json!({"type":"error",
                    "error":{"type":"invalid_request_error","message":message}}));
            }
            let at = next.fetch_add(1, Ordering::SeqCst);
            let step = steps.get(at).copied().unwrap_or(Step::Answer);
            let mut content = Vec::new();
            // The results of the searches that waited come first.
            if thinks && waiting(&body).is_empty() {
                content.push(json!({"type":"thinking","thinking":"","signature":check(&body).1}));
            }
            let text = |text: &str| json!({"type":"text","text":text});
            let search = json!({"type":"server_tool_use","id":format!("srvtoolu_{at}"),
                "name":"web_search","input":{"query":"Rust"}});
            let call = |name: &str, input: Value| {
                json!({"type":"tool_use","id":format!("toolu_{at}"),"name":name,"input":input})
            };
            let reason = match step {
                Step::Busy => {
                    return ResponseTemplate::new(529)
                        .insert_header("retry-after", BUSY.as_secs().to_string())
                        .set_body_json(json!({"type":"error",
                            "error":{"type":"overloaded_error","message":"Overloaded"}}));
                }
                Step::Read | Step::ReadToLimit => {
                    content.push(call("read", json!({"path":"AGENTS.md"})));
                    "tool_use"
                }
                Step::SearchAndWrite => {
                    content.push(text("I search and write."));
                    content.push(search);
                    content.push(call("write", json!({"path":"new-file","content":"refused"})));
                    "tool_use"
                }
                Step::Pause => {
                    content.push(text("I search."));
                    content.push(search);
                    "pause_turn"
                }
                Step::Answer => {
                    for id in waiting(&body) {
                        content.push(json!({"type":"web_search_tool_result","tool_use_id":id,
                            "content":[]}));
                    }
                    content.push(text("Answer."));
                    "end_turn"
                }
            };
            let reply = ResponseTemplate::new(200)
                .set_body_raw(stream(&content, reason), "text/event-stream");
            if step == Step::ReadToLimit {
                let reset = SystemClock.now().saturating_add(BUSY).as_millis();
                let reset = jiff::Timestamp::from_millisecond(reset).expect("reset time");
                return reply
                    .insert_header("anthropic-ratelimit-requests-remaining", "0")
                    .insert_header("anthropic-ratelimit-requests-reset", reset.to_string());
            }
            reply
        })
        .mount(&server)
        .await;
    server
}

/// Waits until the provider received `count` requests.
async fn received(server: &MockServer, count: usize) -> Vec<wiremock::Request> {
    timeout(DEADLINE, async {
        loop {
            let requests = server.received_requests().await.expect("recorded requests");
            if requests.len() >= count {
                return requests;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the provider received the requests")
}

pub(super) async fn bodies(server: &MockServer) -> Vec<Value> {
    let requests = server.received_requests().await.expect("recorded requests");
    requests
        .iter()
        .map(|request| request.body_json().expect("JSON request"))
        .collect()
}

async fn send_message<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    client: &mut Client<R, W>,
    id: u32,
    session: &Value,
) {
    client
        .send(
            id,
            "session/send_message",
            json!({"command_id":format!("message-{id}"),"session":session,
                "content":[{"kind":"text","text":"Go on."}]}),
        )
        .await;
    finished(client).await;
}

/// The JSON object that `reference`, from a recorded event, names.
pub(super) fn recorded(fixture: &Fixture, reference: &Value) -> Value {
    use verona_store::objects::ObjectStore;
    let reference: verona_model::id::ObjectRef =
        serde_json::from_value(reference.clone()).expect("object reference");
    let object = crate::project_store(fixture)
        .objects()
        .get(reference.as_digest())
        .expect("recorded object");
    serde_json::from_slice(&object.bytes).expect("JSON object")
}

/// The errors of the invocations that failed, in order.
fn failures(fixture: &Fixture, session: &str) -> Vec<String> {
    crate::session_events(fixture, session)
        .iter()
        .filter(|event| event.kind.as_str() == "invocation.failed")
        .map(|event| {
            let record = recorded(fixture, &event.data["progress"]["error_ref"]);
            record["message"].as_str().expect("message").to_owned()
        })
        .collect()
}

#[tokio::test]
async fn plan_mode_during_a_backoff_withdraws_hosted_search_from_the_retry() {
    let cases = [
        ("", false, "plan", Offer::Absent),
        (SEARXNG, false, "plan", Offer::Local),
        ("", true, "plan", Offer::Absent),
        // This mode still allows hosted search.
        ("", true, "accept-edits", Offer::Hosted),
    ];
    join_all(cases.map(|(settings, thinks, mode, after)| async move {
        let model = provider(thinks, vec![Step::Read, Step::Busy]).await;
        let fixture = Fixture::new();
        configure(&fixture, &format!("{HOSTED}{settings}"));
        let mut command = fixture.subcommand(&model.uri(), "serve");
        let (mut child, mut client) = start_client(command.arg("--stdio"));
        let session = client.prompt().await;
        received(&model, 2).await;
        set_mode(&mut client, 5, &session, mode).await;
        assert_eq!(bodies(&model).await.len(), 2, "the retry still waits");
        finished(&mut client).await;
        drop(client);
        let status = timeout(DEADLINE, child.wait()).await.expect("exit");
        assert!(status.expect("status").success());

        let case = format!("{settings} {thinks} {mode}");
        let requests = received(&model, 3).await;
        let sent = bodies(&model).await;
        let offers: Vec<_> = sent.iter().map(offer).collect();
        assert_eq!(offers, [Offer::Hosted, Offer::Hosted, after], "{case}");
        let session = session.as_str().expect("session id");
        let withdrawn = after != Offer::Hosted;
        // Without a withdrawal the retry repeats the same bytes.
        assert_eq!(requests[1].body == requests[2].body, !withdrawn, "{case}");
        let errors = failures(&fixture, session);
        if withdrawn {
            assert_eq!(errors, ["hosted web search is no longer allowed"], "{case}");
        } else {
            assert_eq!(errors, [""; 0], "{case}");
        }
        let epochs = usize::from(withdrawn && thinks);
        assert_eq!(
            later_epochs(&fixture, session),
            vec![(json!("preamble_change"), 1); epochs],
            "{case}"
        );
    }))
    .await;
}

/// The provider client holds a request back until the quota that the last
/// answer reported allows it. No send of this request has failed.
#[tokio::test]
async fn plan_mode_withdraws_hosted_search_from_a_request_in_the_rate_limit_queue() {
    let cases = [("plan", Offer::Absent), ("accept-edits", Offer::Hosted)];
    join_all(cases.map(|(mode, after)| async move {
        let model = provider(false, vec![Step::ReadToLimit]).await;
        let fixture = Fixture::new();
        configure(&fixture, HOSTED);
        let mut command = fixture.subcommand(&model.uri(), "serve");
        let (mut child, mut client) = start_client(command.arg("--stdio"));
        let session = client.prompt().await;
        // The second request is prepared.
        for _ in 0..2 {
            client
                .until(|n| n["params"]["event"]["type"] == "invocation_started")
                .await;
        }
        set_mode(&mut client, 5, &session, mode).await;
        assert_eq!(bodies(&model).await.len(), 1, "the request still waits");
        finished(&mut client).await;
        drop(client);
        let status = timeout(DEADLINE, child.wait()).await.expect("exit");
        assert!(status.expect("status").success());

        let offers: Vec<_> = bodies(&model).await.iter().map(offer).collect();
        assert_eq!(offers, [Offer::Hosted, after], "{mode}");
        let withdrawn = after != Offer::Hosted;
        assert_eq!(
            failures(&fixture, session.as_str().expect("session id")),
            vec!["hosted web search is no longer allowed"; usize::from(withdrawn)],
            "{mode}"
        );
    }))
    .await;
}

#[tokio::test]
async fn plan_mode_drops_a_search_that_waits_for_a_client_tool() {
    let cases = [(false, false), (false, true), (true, false), (true, true)];
    join_all(cases.map(|(thinks, plan)| async move {
        let model = provider(thinks, vec![Step::SearchAndWrite]).await;
        let fixture = Fixture::new();
        configure(&fixture, HOSTED);
        let mut command = fixture.subcommand(&model.uri(), "serve");
        let (mut child, mut client) = start_client(command.arg("--stdio"));
        let session = client.prompt().await;
        let frame = client
            .until(|n| n["params"]["pending"][0]["tool"] == "write")
            .await;
        let approval = &frame["params"]["pending"][0]["approval"];
        if plan {
            set_mode(&mut client, 5, &session, "plan").await;
        }
        client
            .send(
                6,
                "session/answer_approval",
                json!({"session":session,"command_id":"review","approval":approval,
                    "answer":{"kind":"allow_once"}}),
            )
            .await;
        finished(&mut client).await;
        // The call stays out when hosted search is allowed again.
        set_mode(&mut client, 7, &session, "default").await;
        send_message(&mut client, 8, &session).await;
        drop(client);
        let status = timeout(DEADLINE, child.wait()).await.expect("exit");
        assert!(status.expect("status").success());

        let sent = bodies(&model).await;
        let case = format!("thinks: {thinks}, plan: {plan}");
        assert_eq!(sent.len(), 3, "{case}");
        for body in &sent[1..] {
            let messages = body["messages"].to_string();
            assert_eq!(messages.contains("srvtoolu_0"), !plan, "{case}: {messages}");
            assert!(messages.contains("I search and write."), "{messages}");
        }
        assert_eq!(failures(&fixture, session.as_str().expect("id")), [""; 0]);
        assert_eq!(offer(&sent[1]) == Offer::Hosted, !plan, "{case}");
    }))
    .await;
}

#[tokio::test]
async fn plan_mode_drops_the_search_of_a_paused_turn() {
    let cases = [(false, false), (false, true), (true, false), (true, true)];
    join_all(cases.map(|(thinks, plan)| async move {
        // Plan mode starts while the request that continues the turn waits.
        let model = provider(thinks, vec![Step::Pause, Step::Busy]).await;
        let fixture = Fixture::new();
        configure(&fixture, HOSTED);
        let mut command = fixture.subcommand(&model.uri(), "serve");
        let (mut child, mut client) = start_client(command.arg("--stdio"));
        let session = client.prompt().await;
        received(&model, 2).await;
        if plan {
            set_mode(&mut client, 5, &session, "plan").await;
        }
        finished(&mut client).await;
        set_mode(&mut client, 6, &session, "default").await;
        send_message(&mut client, 7, &session).await;
        drop(client);
        let status = timeout(DEADLINE, child.wait()).await.expect("exit");
        assert!(status.expect("status").success());

        let sent = bodies(&model).await;
        let case = format!("thinks: {thinks}, plan: {plan}");
        assert_eq!(sent.len(), 4, "{case}");
        for body in &sent[2..] {
            let messages = body["messages"].to_string();
            assert_eq!(messages.contains("srvtoolu_0"), !plan, "{case}: {messages}");
            assert_eq!(
                messages.contains("Hosted web search is no longer available"),
                plan,
                "{case}: {messages}"
            );
            assert!(messages.contains("I search."), "{messages}");
        }
        assert_eq!(offer(&sent[2]) == Offer::Hosted, !plan, "{case}");
    }))
    .await;
}
