//! Replayed thinking always follows the `tools` it was produced under (#1204).
//!
//! The mock provider runs the prefix check that Anthropic documents, and
//! answers a request that fails it with a 400 error:
//! <https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks>

use super::super::web_search::{completed, configure, search_tools};
use super::{
    Client, DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, start_client, timeout,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncBufRead, AsyncWrite};
use verona_types::Blake3Digest;

const HOSTED: &str = "[web_search]\nhosted=true\n";
const SEARXNG: &str = "searxng_url='http://127.0.0.1:9/search'\n";
const ASK: &str = "[[permissions.rules]]\neffect='ask'\ntool={name='web_search'}\n";

/// How a request offers `web_search`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Offer {
    Absent,
    Local,
    Hosted,
}

/// What one request offered, and how many thinking blocks it replayed.
type Sent = (Offer, usize);

/// Removes what the prefix check does not compare: cache markers.
fn compared(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(compared),
        Value::Object(fields) => {
            fields.remove("cache_control");
            fields.values_mut().for_each(compared);
        }
        _ => {}
    }
}

/// The signature of a thinking block that follows the content `before` it and
/// the thinking block signed `previous`.
fn signature(body: &Value, before: &[Value], previous: Option<&str>) -> String {
    let mut prefix = json!([body["system"], body["tools"], before]);
    compared(&mut prefix);
    Blake3Digest::of(json!([prefix, previous]).to_string().as_bytes()).to_string()
}

/// Whether every replayed thinking block passes the check, and the signature
/// for the next one. A redacted block carries its signature in `data`.
pub(super) fn check(body: &Value) -> (bool, String) {
    let mut valid = true;
    let mut before = Vec::new();
    let mut previous = None;
    for message in body["messages"].as_array().expect("messages") {
        for block in message["content"].as_array().expect("content blocks") {
            let sent = match block["type"].as_str() {
                Some("thinking") => &block["signature"],
                Some("redacted_thinking") => &block["data"],
                _ => {
                    before.push(json!([message["role"], block]));
                    continue;
                }
            };
            let sent = sent.as_str().expect("signature");
            valid &= sent == signature(body, &before, previous);
            previous = Some(sent);
        }
    }
    (valid, signature(body, &before, previous))
}

/// One answer: a call to the named tool, or the final text.
pub(super) type Step = Option<(&'static str, Value)>;

fn answer(step: usize, action: &Step, signature: Option<&str>) -> String {
    let (block, delta, reason) = match action {
        Some((tool, args)) => (
            json!({"type":"tool_use","id":format!("action-{step}"),"name":tool,"input":{}}),
            json!({"type":"input_json_delta","partial_json":args.to_string()}),
            "tool_use",
        ),
        None => (
            json!({"type":"text","text":""}),
            json!({"type":"text_delta","text":format!("Answer {step}.")}),
            "end_turn",
        ),
    };
    let reply = super::super::response_with(&block, &delta, reason);
    match signature {
        Some(signature) => super::super::thinking_first(&reply, signature),
        None => reply,
    }
}

/// Answers with `steps` in order, then with text. Each answer starts with a
/// thinking block if `thinks`.
pub(super) async fn provider(thinks: bool, steps: Vec<Step>) -> MockServer {
    let server = MockServer::start().await;
    let next = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = request.body_json().expect("JSON request");
            let (valid, signature) = check(&body);
            if !valid {
                return ResponseTemplate::new(400).set_body_json(json!({
                    "type":"error",
                    "error":{"type":"invalid_request_error","message":
                        "The block is bound to a different conversation"}
                }));
            }
            let step = next.fetch_add(1, Ordering::SeqCst);
            let action = steps.get(step).cloned().flatten();
            let signature = thinks.then_some(signature.as_str());
            ResponseTemplate::new(200)
                .set_body_raw(answer(step, &action, signature), "text/event-stream")
        })
        .mount(&server)
        .await;
    server
}

pub(super) fn offer(body: &Value) -> Offer {
    match search_tools(body)[..] {
        [] => Offer::Absent,
        [tool] if tool["type"] == "web_search_20250305" => Offer::Hosted,
        [_] => Offer::Local,
        ref tools => panic!("several search tools: {tools:?}"),
    }
}

/// How many thinking blocks a request replays.
pub(super) fn thinking(body: &Value) -> usize {
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .flat_map(|message| message["content"].as_array().expect("content blocks"))
        .filter(|block| block["type"] == "thinking")
        .count()
}

async fn sent(server: &MockServer) -> Vec<Sent> {
    let requests = server.received_requests().await.expect("recorded requests");
    requests
        .iter()
        .map(|request| {
            let body: Value = request.body_json().expect("JSON request");
            (offer(&body), thinking(&body))
        })
        .collect()
}

/// Why each epoch after the first started, with the bound entries it dropped.
pub(super) fn later_epochs(fixture: &Fixture, session: &str) -> Vec<(Value, usize)> {
    super::super::session_events(fixture, session)
        .iter()
        .filter(|event| event.data["rebuild"].is_object())
        .map(|event| {
            let dropped = event.data["cost"]["bound_content_dropped"].as_array();
            let reason = event.data["rebuild"]["epoch"]["reason"].clone();
            (reason, dropped.map_or(0, Vec::len))
        })
        .collect()
}

pub(super) async fn resume(fixture: &Fixture, url: &str, session: &str) {
    let output = fixture
        .subcommand(url, "sessions")
        .args(["resume", session, "--prompt", "Continue.", "--json"])
        .output()
        .await
        .expect("resume");
    completed(&output);
}

/// Waits for the final text of a run.
pub(super) async fn finished<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    client: &mut Client<R, W>,
) {
    client
        .until(|n| {
            n["params"]["event"]["type"] == "invocation_finished"
                && n["params"]["event"]["output"]
                    .to_string()
                    .contains("Answer")
        })
        .await;
}

pub(super) async fn set_mode<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    client: &mut Client<R, W>,
    id: u32,
    session: &Value,
    mode: &str,
) {
    set_control(
        client,
        id,
        session,
        json!({"kind":"permission_mode","mode":mode}),
    )
    .await;
}

pub(super) async fn set_control<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    client: &mut Client<R, W>,
    id: u32,
    session: &Value,
    control: Value,
) {
    client
        .send(
            id,
            "session/set_control",
            json!({"session":session,"command_id":format!("control-{id}"),"control":control}),
        )
        .await;
    client.until(|frame| frame["id"] == id).await;
}

#[tokio::test]
async fn accepting_a_plan_keeps_the_tools_ahead_of_replayed_thinking() {
    let plan = json!({"items":[{"text":"Write a fixture","status":"pending"}]});
    for (settings, thinks, before, after) in [
        (HOSTED.to_owned(), true, Offer::Absent, Offer::Absent),
        (
            format!("{HOSTED}{SEARXNG}"),
            true,
            Offer::Local,
            Offer::Local,
        ),
        // With no thinking to replay, the change invalidates nothing.
        (HOSTED.to_owned(), false, Offer::Absent, Offer::Hosted),
    ] {
        let steps = vec![
            Some(("update_plan", plan.clone())),
            Some(("submit_plan", json!({}))),
        ];
        let model = provider(thinks, steps).await;
        let fixture = Fixture::new();
        configure(&fixture, &settings);
        let mut command = fixture.subcommand(&model.uri(), "serve");
        command.args(["--stdio", "-c", "permissions.default_mode=plan"]);
        let (mut child, mut client) = start_client(&mut command);
        let session = client.prompt().await;
        let frame = client
            .until(|n| n["params"]["pending"][0]["tool"] == "submit_plan")
            .await;
        let approval = &frame["params"]["pending"][0]["approval"];
        client
            .send(
                5,
                "session/answer_approval",
                json!({"session":session,"command_id":"review","approval":approval,
                    "answer":{"kind":"allow_once"}}),
            )
            .await;
        finished(&mut client).await;
        drop(client);
        let status = timeout(DEADLINE, child.wait()).await.expect("exit");
        assert!(status.expect("status").success());
        let session = session.as_str().expect("session id");
        resume(&fixture, &model.uri(), session).await;

        let blocks = |count: usize| if thinks { count } else { 0 };
        assert_eq!(
            sent(&model).await,
            [
                (before, 0),
                (before, blocks(1)),
                (after, blocks(2)),
                (after, blocks(3)),
            ],
            "{settings}"
        );
        assert_eq!(later_epochs(&fixture, session), []);
    }
}

#[tokio::test]
async fn entering_plan_mode_withdraws_hosted_search_in_a_new_epoch() {
    for (settings, without) in [
        (HOSTED.to_owned(), Offer::Absent),
        (format!("{HOSTED}{SEARXNG}"), Offer::Local),
    ] {
        // Plan mode starts while the second call waits for an approval.
        let read = json!({"path":"AGENTS.md"});
        let write = json!({"path":"new-file","content":"refused"});
        let steps = vec![Some(("read", read)), Some(("write", write))];
        let model = provider(true, steps).await;
        let fixture = Fixture::new();
        configure(&fixture, &settings);
        let mut command = fixture.subcommand(&model.uri(), "serve");
        let (mut child, mut client) = start_client(command.arg("--stdio"));
        let session = client.prompt().await;
        let frame = client
            .until(|n| n["params"]["pending"][0]["tool"] == "write")
            .await;
        let approval = &frame["params"]["pending"][0]["approval"];
        set_mode(&mut client, 5, &session, "plan").await;
        client
            .send(
                6,
                "session/answer_approval",
                json!({"session":session,"command_id":"review","approval":approval,
                    "answer":{"kind":"allow_once"}}),
            )
            .await;
        finished(&mut client).await;
        // Leaving plan mode allows hosted search again, but the thinking
        // since then was produced without it.
        set_mode(&mut client, 7, &session, "default").await;
        client
            .send(
                8,
                "session/send_message",
                json!({"command_id":"more","session":session,
                    "content":[{"kind":"text","text":"Go on."}]}),
            )
            .await;
        finished(&mut client).await;
        drop(client);
        let status = timeout(DEADLINE, child.wait()).await.expect("exit");
        assert!(status.expect("status").success());

        assert_eq!(
            sent(&model).await,
            [
                (Offer::Hosted, 0),
                (Offer::Hosted, 1),
                (without, 0),
                (without, 1),
            ],
            "{settings}"
        );
        let session = session.as_str().expect("session id");
        assert_eq!(
            later_epochs(&fixture, session),
            [(json!("preamble_change"), 2)]
        );
        // The new epoch keeps the conversation and its tool rounds.
        let requests = model.received_requests().await.expect("requests");
        let body: Value = requests[2].body_json().expect("JSON request");
        let messages = body["messages"].to_string();
        for kept in [
            "Greet me.",
            "fixture greeting",
            "new-file",
            "permission mode changed",
        ] {
            assert!(messages.contains(kept), "{kept}: {messages}");
        }
        assert!(!fixture.root.join("new-file").exists());
    }
}

#[tokio::test]
async fn a_resumed_session_keeps_its_offer_unless_it_is_no_longer_allowed() {
    let kept = |offer| vec![(offer, 0), (offer, 1), (offer, 2)];
    let withdrawn = |before, after| vec![(before, 0), (after, 0), (after, 1)];
    let other = SEARXNG.replace(":9/", ":8/");
    for (first, second, expected) in [
        // Hosted search becomes available, as with a newer model table.
        (
            format!("{HOSTED}{ASK}"),
            HOSTED.to_owned(),
            kept(Offer::Absent),
        ),
        (
            format!("{HOSTED}{SEARXNG}{ASK}"),
            format!("{HOSTED}{SEARXNG}"),
            kept(Offer::Local),
        ),
        (HOSTED.to_owned(), HOSTED.to_owned(), kept(Offer::Hosted)),
        // A new rule rules it out.
        (
            HOSTED.to_owned(),
            format!("{HOSTED}{ASK}"),
            withdrawn(Offer::Hosted, Offer::Absent),
        ),
        (
            format!("{HOSTED}{SEARXNG}"),
            format!("{HOSTED}{SEARXNG}{ASK}"),
            withdrawn(Offer::Hosted, Offer::Local),
        ),
        // The host withdraws the route that the session recorded.
        (
            HOSTED.to_owned(),
            String::new(),
            withdrawn(Offer::Hosted, Offer::Absent),
        ),
        (
            format!("[web_search]\n{SEARXNG}"),
            format!("[web_search]\n{other}"),
            withdrawn(Offer::Local, Offer::Absent),
        ),
    ] {
        let model = provider(true, Vec::new()).await;
        let fixture = Fixture::new();
        configure(&fixture, &first);
        let started = completed(&fixture.run(&model.uri(), "json").await);
        let session = started["session"].as_str().expect("session id");
        // Going back to the first settings changes nothing either.
        for settings in [&second, &first] {
            configure(&fixture, settings);
            resume(&fixture, &model.uri(), session).await;
        }
        assert_eq!(sent(&model).await, expected, "{first} then {second}");
        let epochs = usize::from(expected[1].1 == 0);
        assert_eq!(
            later_epochs(&fixture, session),
            vec![(json!("preamble_change"), 1); epochs]
        );
    }
}
