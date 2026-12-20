//! Exercise opt-in Open Responses state over real loopback connections (#586).

use futures::{SinkExt, TryStreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};
use tokio_util::sync::CancellationToken;
use verona_content::item::{Item, Role};
use verona_provider::{
    adapter::{Credentials, ProviderAdapter},
    error::ProviderError,
    event::{DecodedResponse, ResponseAccumulator},
    request::{CanonicalRequest, Provenance, RequestItem, SystemBlock, ToolDefinition},
};
use verona_provider_compat::responses::{Conversation, Feature, Turn};
use verona_types::secret::Secret;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_bytes, header, method, path},
};

use super::{body, client, question};

#[path = "state/upstream.rs"]
mod upstream;

type Peer = WebSocketStream<TcpStream>;

fn credentials() -> Credentials {
    Credentials::ApiKey(Secret::new("fixture"))
}

fn conversation(base: &str, model: &str) -> Conversation {
    client(base)
        .with_model(model, [Feature::WebSocket, Feature::Compaction])
        .conversation(model, credentials())
        .expect("configured session")
}

async fn bind() -> (TcpListener, Conversation) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}/v1", listener.local_addr().expect("address"));
    (listener, conversation(&base, "gpt-5.4"))
}

async fn accept(listener: &TcpListener) -> Peer {
    let (tcp, _) = listener.accept().await.expect("accept");
    accept_hdr_async(tcp, |req: &Request, mut response: Response| {
        assert_eq!(req.uri().path(), "/v1/responses");
        assert_eq!(req.headers()["authorization"], "Bearer fixture");
        response
            .headers_mut()
            .insert("x-request-id", "upgrade-1".parse().expect("id"));
        Ok(response)
    })
    .await
    .expect("upgrade")
}

async fn receive(peer: &mut Peer) -> Value {
    let raw = peer
        .try_next()
        .await
        .expect("read")
        .expect("frame")
        .into_text()
        .expect("text");
    let data: Value = serde_json::from_str(&raw).expect("message");
    assert_eq!(data["type"], "response.create");
    assert_eq!(data["store"], false);
    for key in ["stream", "background", "stream_options"] {
        assert!(data.get(key).is_none());
    }
    data
}

async fn reply(peer: &mut Peer, id: &str, items: Value) {
    for (index, (kind, output)) in [
        ("response.created", json!([])),
        ("response.completed", items),
    ]
    .into_iter()
    .enumerate()
    {
        let event = json!({"type":kind,"sequence_number":index,"response":{"id":id,"model":"gpt-5.4","output":output}});
        peer.send(Message::text(event.to_string()))
            .await
            .expect("reply");
    }
}

fn answer() -> Value {
    json!([{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"OK","annotations":[]}]}])
}

async fn drain(
    turn: Turn<'_>,
    cancel: CancellationToken,
) -> Result<DecodedResponse, ProviderError> {
    let mut events = turn.stream(cancel);
    let mut response = ResponseAccumulator::new();
    while let Some(event) = events.try_next().await? {
        response.apply(&event).expect("valid events");
    }
    Ok(response.finish())
}

fn extend(request: &mut CanonicalRequest, source: &str, result: DecodedResponse, text: &str) {
    request
        .items
        .push(RequestItem::new(source, Item::assistant(result.blocks)));
    request.items.push(RequestItem::new(
        format!("{source}-question"),
        Item::text(Role::User, text),
    ));
}

async fn seed(
    listener: &TcpListener,
    chain: &mut Conversation,
    request: &mut CanonicalRequest,
) -> Peer {
    let turn = chain.turn(request, "first").expect("first");
    let exact = body(turn.lowered());
    assert!(exact.get("previous_response_id").is_none());
    assert_eq!(turn.lowered().unaccounted_sources(request).len(), 0);
    let serve = async {
        let mut peer = accept(listener).await;
        assert_eq!(receive(&mut peer).await, exact);
        reply(&mut peer, "resp_1", answer()).await;
        peer
    };
    let (result, peer) = tokio::join!(drain(turn, CancellationToken::new()), serve);
    extend(request, "first", result.expect("first response"), "Next");
    peer
}

#[test]
fn explicit_model_features_do_not_change_the_sse_default() {
    let base = "http://127.0.0.1:1/v1";
    let request = question();
    let client = client(base).with_model("gpt-5.4", [Feature::WebSocket]);
    assert!(client.conversation("GPT-5.4", credentials()).is_err());
    let mut ws = client
        .conversation("gpt-5.4", credentials())
        .expect("exact");
    assert!(ws.compact(&request).is_err());
    assert!(ws.turn(&request, "q").is_err());
    assert!(ws.turn(&CanonicalRequest::new("another"), "a").is_err());
    let stateless = body(&client.lower(&request).expect("normal route"));
    assert_eq!(stateless["stream"], true);
    assert!(stateless.get("type").is_none());
    let mut http = client
        .with_model("gpt-5.4", [Feature::Compaction])
        .conversation("gpt-5.4", credentials())
        .expect("compact only");
    assert!(http.turn(&request, "a").is_err());
    assert!(http.compact(&CanonicalRequest::new("")).is_err());
    assert!(!format!("{http:?}").contains("fixture"));
}

#[tokio::test]
async fn sequential_calls_reuse_the_socket_and_only_the_exact_original_prefix() {
    let (listener, mut chain) = bind().await;
    let mut request = question();
    request.preamble.system = vec![
        SystemBlock::new("s", "initial"),
        SystemBlock::new("more", "second"),
    ];
    let mut peer = seed(&listener, &mut chain, &mut request).await;
    for edit in 0..5 {
        let mut other = request.clone();
        match edit {
            0 => other.items[1].provenance = Provenance::Copy,
            1 => other.items[1].source = "replaced".into(),
            2 => other.items[0].item = Item::text(Role::User, "amended"),
            3 => other.preamble.system[0].text = "different".into(),
            _ => other.items[1].item = Item::text(Role::Assistant, "changed"),
        }
        let fresh = chain.turn(&other, "reply").expect("rebuild");
        assert!(body(fresh.lowered()).get("previous_response_id").is_none());
    }
    let turn = chain.turn(&request, "reply").expect("continue");
    assert_eq!(turn.lowered().unaccounted_sources(&request).len(), 0);
    let wire = body(turn.lowered());
    assert_eq!(wire["previous_response_id"], "resp_1");
    assert_eq!(wire["input"].as_array().expect("input").len(), 1);
    assert_eq!(wire["input"][0]["content"][0]["text"], "Next");
    assert_eq!(wire["instructions"], "initial");
    assert_eq!(
        turn.lowered()
            .source_map
            .resolve("/input/0")
            .expect("rebased source")
            .source
            .as_str(),
        "first-question"
    );
    let serve = async {
        assert_eq!(receive(&mut peer).await, wire);
        reply(&mut peer, "resp_2", answer()).await;
    };
    let (reply2, ()) = tokio::join!(drain(turn, CancellationToken::new()), serve);
    assert_eq!(
        reply2.expect("success").response_id.as_deref(),
        Some("resp_2")
    );
    let new = question();
    let turn = chain.turn(&new, "third").expect("restart");
    let serve = async {
        assert!(
            receive(&mut peer)
                .await
                .get("previous_response_id")
                .is_none()
        );
        reply(&mut peer, "resp_3", answer()).await;
    };
    let (third, ()) = tokio::join!(drain(turn, CancellationToken::new()), serve);
    assert_eq!(
        third.expect("success").response_id.as_deref(),
        Some("resp_3")
    );
}

#[tokio::test]
async fn failed_continuations_lose_their_socket_and_never_retry_silently() {
    for code in [
        "previous_response_not_found",
        "websocket_connection_limit_reached",
        "invalid_request_error",
    ] {
        let (listener, mut chain) = bind().await;
        let mut request = question();
        let mut peer = seed(&listener, &mut chain, &mut request).await;
        let turn = chain.turn(&request, "second").expect("turn");
        let serve = async {
            assert_eq!(receive(&mut peer).await["previous_response_id"], "resp_1");
            let error =
                json!({"type":"error","status":400,"error":{"code":code,"message":"missing"}});
            peer.send(Message::text(error.to_string()))
                .await
                .expect("fail");
        };
        let (result, ()) = tokio::join!(drain(turn, CancellationToken::new()), serve);
        let error = result.expect_err("no implicit retry");
        let detail = error.detail().expect("provider error");
        assert_eq!(detail.code.as_deref(), Some(code));
        assert_eq!(detail.request_id.as_deref(), Some("upgrade-1"));
        let turn = chain.turn(&request, "second").expect("explicit retry");
        let wire = body(turn.lowered());
        assert!(wire.get("previous_response_id").is_none());
        assert_eq!(wire["input"].as_array().expect("history").len(), 3);
        let serve = async {
            let mut fresh = accept(&listener).await;
            assert_eq!(receive(&mut fresh).await, wire);
            reply(&mut fresh, "resp_new", answer()).await;
        };
        let (result, ()) = tokio::join!(drain(turn, CancellationToken::new()), serve);
        assert_eq!(
            result.expect("recovered").response_id.as_deref(),
            Some("resp_new")
        );
    }
}

#[tokio::test]
async fn cancellation_preserves_partial_output_but_forgets_the_chain() {
    let (listener, mut chain) = bind().await;
    let mut request = question();
    let mut peer = seed(&listener, &mut chain, &mut request).await;
    let token = CancellationToken::new();
    let turn = chain.turn(&request, "second").expect("turn");
    let mut events = turn.stream(token.clone());
    let serve = async {
        receive(&mut peer).await;
        let event = json!({"type":"response.created","response":{"id":"live"}});
        peer.send(Message::text(event.to_string()))
            .await
            .expect("start");
    };
    let (event, ()) = tokio::join!(events.try_next(), serve);
    assert!(event.expect("start").is_some());
    token.cancel();
    let error = events.try_next().await.expect_err("cancelled");
    let ProviderError::StreamInterrupted { decoded, cause } = error else {
        panic!("missing partial")
    };
    assert_eq!(decoded.response_id.as_deref(), Some("live"));
    assert_eq!(*cause, ProviderError::Cancelled);
    drop(events);
    let turn = chain.turn(&request, "second").expect("retry");
    assert!(body(turn.lowered()).get("previous_response_id").is_none());
}

fn resource() -> Value {
    json!({"object":"response.compaction","id":"compact_1","created_at":123,
        "output":[{"type":"message","role":"user","content":"question"},
            {"type":"compaction","id":"cmp_1","encrypted_content":"opaque","extension":{"nested":true}}],
        "usage":{"input_tokens":9,"output_tokens":2,"total_tokens":11}})
}

#[tokio::test]
async fn compact_binds_a_window_preserves_unknown_fields_and_rebases_sources() {
    let server = MockServer::start().await;
    let mut chain = conversation(&server.uri(), "gpt-5.4");
    let mut request = question();
    request.preamble.tools.push(ToolDefinition::function(
        "lookup",
        "lookup",
        "lookup",
        json!({"type":"object"}),
    ));
    request
        .extras
        .entry("lab".into())
        .or_default()
        .insert("prompt_cache_key".into(), json!("stable"));
    let post = chain.compact(&request).expect("prepare");
    let data = body(post.lowered());
    assert_eq!(data["prompt_cache_key"], "stable");
    assert_eq!(data.as_object().expect("body").len(), 3);
    assert_eq!(post.lowered().unaccounted_sources(&request).len(), 0);
    Mock::given(method("POST"))
        .and(path("/responses/compact"))
        .and(header("Authorization", "Bearer fixture"))
        .and(header("Accept", "application/json"))
        .and(body_bytes(post.lowered().body.to_vec()))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-request-id", "request-a")
                .set_body_json(resource()),
        )
        .expect(1)
        .mount(&server)
        .await;
    let receipt = post.send(CancellationToken::new()).await.expect("window");
    assert_eq!(receipt.request_id(), Some("request-a"));
    assert_eq!(receipt.id(), "compact_1");
    assert!(!format!("{receipt:?}").contains("opaque"));
    request
        .items
        .push(RequestItem::new("next", Item::text(Role::User, "next")));
    let original = request.clone();
    for edit in 0..4 {
        let mut other = original.clone();
        match edit {
            0 => other.items[0].provenance = Provenance::Copy,
            1 => other.items[0].source = "other".into(),
            2 => other.preamble.tools.clear(),
            _ => other.items[0].item = Item::text(Role::User, "different"),
        }
        let turn = chain.turn(&other, "a").expect("full history");
        assert!(!body(turn.lowered()).to_string().contains("opaque"));
    }
    let turn = chain.turn(&original, "a").expect("new chain");
    let wire = body(turn.lowered());
    assert_eq!(
        &wire["input"].as_array().expect("input")[..2],
        receipt.output()
    );
    assert_eq!(wire["input"][2]["content"][0]["text"], "next");
    assert!(wire.get("previous_response_id").is_none());
    assert_eq!(turn.lowered().unaccounted_sources(&original).len(), 0);
    for mapping in turn.lowered().source_map.mappings() {
        assert!(wire.pointer(&mapping.pointer).is_some(), "{mapping:?}");
    }
    assert_eq!(
        turn.lowered()
            .source_map
            .resolve("/input/2")
            .expect("new")
            .source
            .as_str(),
        "next"
    );
}

#[tokio::test]
async fn refused_or_malformed_compaction_does_not_publish_a_window() {
    for (status, mut body) in [
        (200, resource()),
        (
            422,
            json!({"error":{"message":"model","code":"invalid_request_error"}}),
        ),
    ] {
        let server = MockServer::start().await;
        let mut chain = conversation(&server.uri(), "gpt-5.4");
        if status == 200 {
            body["output"][1]["encrypted_content"] = Value::Null;
        }
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("x-request-id", "rejected")
                    .set_body_json(body),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut request = question();
        let err = chain
            .compact(&request)
            .expect("prepared")
            .send(CancellationToken::new())
            .await
            .expect_err("reject");
        assert_eq!(
            err.detail().expect("detail").request_id.as_deref(),
            Some("rejected")
        );
        request
            .items
            .push(RequestItem::new("next", Item::text(Role::User, "next")));
        let turn = chain.turn(&request, "a").expect("recover");
        assert_eq!(
            super::body(turn.lowered())["input"]
                .as_array()
                .expect("input")
                .len(),
            2
        );
    }
}

#[tokio::test]
async fn fresh_process_recovers_from_only_the_canonical_history() {
    use std::{env, process::Stdio, time::Duration};
    use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

    const PORT: &str = "VERONA_TEST_OPEN_RESPONSES_RESTART_PORT";
    if let Ok(value) = env::var(PORT) {
        let port = value.parse::<u16>().expect("port");
        let history: CanonicalRequest =
            serde_json::from_reader(std::io::stdin()).expect("read history");
        let mut child = conversation(&format!("http://127.0.0.1:{port}/v1"), "gpt-5.4");
        let turn = child.turn(&history, "second").expect("recover");
        let response = drain(turn, CancellationToken::new())
            .await
            .expect("cold stream");
        assert_eq!(response.response_id.as_deref(), Some("new_session"));
        return;
    }
    let (listener, mut chain) = bind().await;
    let mut request = question();
    let peer = seed(&listener, &mut chain, &mut request).await;
    let turn = chain.turn(&request, "second").expect("warm");
    assert_eq!(body(turn.lowered())["previous_response_id"], "resp_1");
    drop((peer, chain));
    let history = serde_json::to_vec(&request).expect("canonical");
    let port = listener.local_addr().expect("local").port();
    let mut child = Command::new(env::current_exe().expect("runner"))
        .args([
            "--exact",
            "state::fresh_process_recovers_from_only_the_canonical_history",
        ])
        .env_clear()
        .env(PORT, port.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("fresh process");
    child
        .stdin
        .take()
        .expect("pipe")
        .write_all(&history)
        .await
        .expect("send history");
    let serve = async {
        let mut fresh = accept(&listener).await;
        let full = receive(&mut fresh).await;
        assert!(full.get("previous_response_id").is_none());
        let expected = client("http://127.0.0.1:1")
            .lower(&request)
            .expect("stateless");
        assert_eq!(full["input"], body(&expected)["input"]);
        reply(&mut fresh, "new_session", answer()).await;
        assert!(child.wait().await.expect("exit").success());
    };
    timeout(Duration::from_secs(20), serve)
        .await
        .expect("restart took too long");
}

#[tokio::test]
async fn tool_continuation_validates_the_whole_round_before_sending_only_the_result() {
    use verona_content::block::{ContentBlock, ToolResultBlock};
    let (listener, mut chain) = bind().await;
    let mut request = question();
    request.preamble.tools.push(ToolDefinition::function(
        "tool",
        "find",
        "Find",
        json!({"type":"object"}),
    ));
    let turn = chain.turn(&request, "assistant").expect("first");
    let serve = async {
        let mut peer = accept(&listener).await;
        receive(&mut peer).await;
        reply(
            &mut peer,
            "resp_tool",
            json!([{"type":"function_call","id":"fc_1",
            "call_id":"call_1","name":"find","arguments":"{}","status":"completed"}]),
        )
        .await;
        peer
    };
    let (result, mut peer) = tokio::join!(drain(turn, CancellationToken::new()), serve);
    request.items.push(RequestItem::new(
        "assistant",
        Item::assistant(result.expect("tool call").blocks),
    ));
    assert!(chain.turn(&request, "next").is_err());
    let output = ToolResultBlock::new("call_1", vec![ContentBlock::text("found")]);
    request.items.push(RequestItem::new(
        "result",
        Item::new(Role::User, vec![output.into()]),
    ));
    let turn = chain.turn(&request, "next").expect("complete tool round");
    assert_eq!(turn.lowered().unaccounted_sources(&request).len(), 0);
    let serve = async {
        let wire = receive(&mut peer).await;
        assert_eq!(wire["previous_response_id"], "resp_tool");
        assert_eq!(wire["input"].as_array().expect("input").len(), 1);
        assert_eq!(wire["input"][0]["call_id"], "call_1");
        assert_eq!(wire["input"][0]["type"], "function_call_output");
        reply(&mut peer, "final", answer()).await;
    };
    let (result, ()) = tokio::join!(drain(turn, CancellationToken::new()), serve);
    assert!(result.expect("answer").is_complete());
}

#[tokio::test]
async fn cancelled_compaction_sends_nothing_and_oversize_replies_are_bounded() {
    let server = MockServer::start().await;
    let mut chain = conversation(&server.uri(), "gpt-5.4");
    let request = question();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = chain
        .compact(&request)
        .expect("prepare")
        .send(cancel)
        .await
        .expect_err("cancelled");
    assert_eq!(error, ProviderError::Cancelled);
    assert_eq!(server.received_requests().await.expect("recorded").len(), 0);
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-request-id", "large")
                .set_body_bytes(vec![b' '; 16 * 1024 * 1024 + 1]),
        )
        .expect(1)
        .mount(&server)
        .await;
    let error = chain
        .compact(&request)
        .expect("prepare")
        .send(CancellationToken::new())
        .await
        .expect_err("too large");
    let detail = error.detail().expect("detail");
    assert_eq!(detail.request_id.as_deref(), Some("large"));
    assert!(detail.message.contains("16 MiB"));
}

// A zero queue budget makes refusal observable without wall-clock sleeps.
fn limited(base: &str) -> super::OpenResponsesClient {
    use verona_provider::ratelimit::{Limits, RateLimits};

    let http = super::HttpClient::new(super::HttpConfig {
        proxy: super::ProxyConfig::Disabled,
        ..Default::default()
    })
    .expect("loopback")
    .with_rate_limits(RateLimits::new(
        Limits::default(),
        std::time::Duration::ZERO,
    ));
    super::OpenResponsesClient::with_http("limited", base, http)
        .expect("API root")
        .with_model("gpt-5.4", [Feature::WebSocket, Feature::Compaction])
}

async fn check_cooldown(client: &super::OpenResponsesClient) {
    let mut another = client
        .conversation("gpt-5.4", credentials())
        .expect("second session");
    let request = question();
    let turn = another.turn(&request, "next").expect("valid turn");
    assert!(matches!(
        drain(turn, CancellationToken::new()).await,
        Err(ProviderError::Admission(_))
    ));
    let lowered = client.lower(&request).expect("lower HTTP request");
    assert!(matches!(
        super::send(client, lowered, credentials()).await,
        Err(ProviderError::Admission(_))
    ));
    let compact = another.compact(&request).expect("prepare compact");
    assert!(matches!(
        compact.send(CancellationToken::new()).await,
        Err(ProviderError::Admission(_))
    ));
}

#[tokio::test]
async fn rejected_upgrade_shares_retry_after_with_websocket_and_http() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "120"))
        .mount(&server)
        .await;
    let client = limited(&format!("{}/v1", server.uri()));
    let mut chain = client
        .conversation("gpt-5.4", credentials())
        .expect("session");
    let request = question();
    let turn = chain.turn(&request, "reply").expect("turn");
    assert!(matches!(drain(turn,CancellationToken::new()).await,
        Err(ProviderError::RateLimited {retry_after: Some(wait),..}) if wait == std::time::Duration::from_secs(120)));
    check_cooldown(&client).await;
    let mut other = client
        .conversation("gpt-5.4", Credentials::ApiKey(Secret::new("other")))
        .expect("different account");
    let turn = other.turn(&request, "reply").expect("turn");
    assert!(matches!(
        drain(turn, CancellationToken::new()).await,
        Err(ProviderError::RateLimited { .. })
    ));
    assert_eq!(server.received_requests().await.expect("requests").len(), 2);
}

#[tokio::test]
async fn accepted_upgrade_shares_quota_with_websocket_and_http() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let client = limited(&format!(
        "http://{}/v1",
        listener.local_addr().expect("address")
    ));
    let mut chain = client
        .conversation("gpt-5.4", credentials())
        .expect("session");
    let request = question();
    let turn = chain.turn(&request, "reply").expect("turn");
    let serve = async {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut peer = accept_hdr_async(tcp, |_: &Request, mut response: Response| {
            response.headers_mut().insert(
                "x-ratelimit-remaining-requests",
                "0".parse().expect("remaining"),
            );
            response
                .headers_mut()
                .insert("x-ratelimit-reset-requests", "2m0s".parse().expect("reset"));
            Ok(response)
        })
        .await
        .expect("upgrade");
        receive(&mut peer).await;
        reply(&mut peer, "resp_1", answer()).await;
    };
    let (result, ()) = tokio::join!(drain(turn, CancellationToken::new()), serve);
    assert!(result.expect("completed").is_complete());
    drop(listener);
    check_cooldown(&client).await;
    let turn = chain.turn(&request, "later").expect("reused connection");
    assert!(matches!(
        drain(turn, CancellationToken::new()).await,
        Err(ProviderError::Admission(_))
    ));
}
