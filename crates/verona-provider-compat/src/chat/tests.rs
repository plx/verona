//! Chat Completions stream, transport and lowering tests (#157).

mod profiles;

use std::time::Duration;

use super::*;
use proptest::prelude::*;
use serde_json::{Value, json};
use verona_content::{
    block::{ContentBlock, ProviderBinding, ReasoningBlock, ToolCallBlock, ToolResultBlock},
    item::{Item, Role},
};
use verona_provider::{
    adapter::Change,
    event::{DecodedResponse, ResponseAccumulator, StopReason},
    request::{RequestItem, SystemBlock, ToolChoice, ToolDefinition},
};
use verona_types::secret::Secret;
use verona_types::{BilledTokens, BlockIndex};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

fn request() -> CanonicalRequest {
    let mut input = CanonicalRequest::new("vendor/name:tag");
    input
        .preamble
        .system
        .push(SystemBlock::new("instructions", "Be helpful."));
    input.preamble.tools.push(ToolDefinition::function(
        "tool",
        "probe",
        "Read a label.",
        json!({"type":"object"}),
    ));
    input.items.push(RequestItem::new(
        "question",
        Item::text(Role::User, "Check the status."),
    ));
    input
}

fn chunk(delta: &Value, finish: Option<&str>) -> String {
    let body = json!({"id":"chat-1","model":"returned","choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    format!("data: {body}\n\n")
}

fn begin(id: &str, index: usize, args: &str) -> Value {
    json!({"index":index,"id":id,"type":"function","function":{"name":"probe","arguments":args}})
}

fn end(reason: &str) -> String {
    chunk(&json!({}), Some(reason)) + "data: [DONE]\n\n"
}

async fn collect(mut events: ProviderStream) -> Result<DecodedResponse, ProviderError> {
    let mut response = ResponseAccumulator::new();
    while let Some(next) = events.next().await {
        response.apply(&next?).expect("canonical order");
    }
    Ok(response.finish())
}

fn decode(s: &str, width: usize) -> ProviderStream {
    let packets = s
        .as_bytes()
        .chunks(width)
        .map(|c| Ok(c.to_vec()))
        .collect::<Vec<_>>();
    decoded_stream(
        decode::Decoder::new(None, None),
        stream::iter(packets),
        CancellationToken::new(),
    )
}

fn client(base: &str) -> ChatClient {
    ChatClient::new("custom", base).expect("valid URL")
}

#[tokio::test]
async fn streams_parallel_tool_calls_and_trailing_usage_over_the_shared_transport() {
    let server = MockServer::start().await;
    let chat = client(&format!("{}/proxy/v1/", server.uri()))
        .with_headers(&BTreeMap::from([("X-App".into(), "fixture-header".into())]))
        .unwrap();
    let mut input = request();
    input.tool_choice = ToolChoice::Tool {
        name: "probe".into(),
    };
    input.output.max_output_tokens = Some(BilledTokens::new(100));
    input.parallel_tool_calls = Some(false);
    let wire = chat.lower(&input).unwrap();
    assert_eq!(TokenBudget::for_request(&wire).output, 100);
    assert_eq!(wire.headers, Vec::new());
    assert!(!format!("{chat:?} {wire:?}").contains("fixture-header"));
    assert_eq!(chat.capabilities(&input.model), Capabilities::default());
    let mut body = chunk(&json!({"role":"assistant","content":"Now"}), None);
    body += &chunk(
        &json!({"tool_calls":[begin("t0",0,"{\"a\":"),begin("t1",1,"{\"b\":")]}),
        None,
    );
    body += &chunk(
        &json!({"tool_calls":[{"index":1,"function":{"arguments":"2}"}},{"index":0,"function":{"arguments":"1}"}}]}),
        None,
    );
    body += &chunk(&json!({}), Some("tool_calls"));
    body += "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":13,\"completion_tokens\":5,\"prompt_tokens_details\":{\"cached_tokens\":3},\"completion_tokens_details\":{\"reasoning_tokens\":1}}}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/proxy/v1/chat/completions"))
        .and(header("Authorization", "Bearer fixture-key"))
        .and(header("X-App", "fixture-header"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let output = collect(chat.stream(
        wire,
        Credentials::ApiKey(Secret::new("fixture-key")),
        CancellationToken::new(),
    ))
    .await
    .unwrap();
    let sent: Value = server.received_requests().await.unwrap()[0]
        .body_json()
        .unwrap();
    assert_eq!(sent["model"], "vendor/name:tag");
    assert_eq!(sent["tool_choice"]["function"]["name"], "probe");
    assert_eq!(sent["tools"][0]["function"]["parameters"]["type"], "object");
    assert_eq!(sent["max_completion_tokens"], 100);
    assert_eq!(sent["parallel_tool_calls"], false);
    assert_eq!(sent["stream_options"]["include_usage"], true);
    assert!(!sent.to_string().contains("fixture-"));
    assert_eq!(output.stop, Some(StopReason::ToolUse));
    assert_eq!(output.model, Some("returned".into()));
    assert_eq!(output.usage.input_tokens, Some(BilledTokens::new(10)));
    assert_eq!(output.usage.cache_read_tokens, Some(BilledTokens::new(3)));
    assert_eq!(output.usage.output_tokens, Some(BilledTokens::new(5)));
    assert_eq!(output.usage.reasoning_tokens, Some(BilledTokens::new(1)));
    assert_eq!(
        output.blocks,
        [
            ContentBlock::text("Now"),
            ToolCallBlock::new("t0", "probe", json!({"a":1})).into(),
            ToolCallBlock::new("t1", "probe", json!({"b":2})).into()
        ]
    );
}

#[test]
fn adjacency_omissions_and_every_source_survive_lowering() {
    let chat = client("https://example.test/v1");
    let mut input = request();
    input.items.push(RequestItem::copy(
        "proposal",
        Item::assistant(vec![
            ReasoningBlock {
                text: "omit this".into(),
                binding: Some(ProviderBinding::provider("other")),
                ..Default::default()
            }
            .into(),
            ContentBlock::text("Checking."),
            ToolCallBlock::new("id", "probe", json!({"label":"abc"})).into(),
        ]),
    ));
    assert!(matches!(chat.lower(&input), Err(LowerError::Protocol(_))));
    input.items.push(RequestItem::new(
        "answer",
        Item::user(vec![
            ToolResultBlock::error("id", vec![ContentBlock::text("gone")]).into(),
            ContentBlock::text("Please recover."),
        ]),
    ));
    let wire = chat.lower(&input).unwrap();
    let body: Value = serde_json::from_slice(&wire.body).unwrap();
    assert_eq!(
        body["messages"][2]["tool_calls"][0]["function"]["arguments"],
        r#"{"label":"abc"}"#
    );
    assert_eq!(
        body["messages"][3],
        json!({"role":"tool","tool_call_id":"id","content":"Tool execution failed.\ngone"})
    );
    assert_eq!(body["messages"][4]["content"], "Please recover.");
    assert!(!body.to_string().contains("omit this"));
    assert_eq!(wire.transformations[0].change, Change::OmittedBound);
    assert_eq!(
        wire.unaccounted_sources(&input),
        Vec::<&verona_provider::request::RequestSourceRef>::new()
    );
    for mapping in wire.source_map.mappings() {
        assert!(body.pointer(&mapping.pointer).is_some(), "{mapping:?}");
    }
    input.items.insert(
        2,
        RequestItem::new("break", Item::text(Role::User, "interrupt")),
    );
    assert!(matches!(
        chat.lower(&input),
        Err(LowerError::Unsupported { .. })
    ));
}

/// The call and the result of a search that `provider` ran.
fn search(provider: &str) -> [ContentBlock; 2] {
    let id = "srvtoolu_1";
    [
        json!({"type":"server_tool_call","provider":provider,"id":id,"name":"web_search",
            "input":{"query":"status"}}),
        json!({"type":"server_tool_result","provider":provider,"call_id":id,
            "result_type":"web_search_tool_result","content":[]}),
    ]
    .map(|block| serde_json::from_value(block).expect("recorded search block"))
}

#[test]
fn another_providers_search_leaves_its_text_and_calls_and_no_empty_message() {
    let chat = client("https://example.test/v1");
    // Another provider's label is not sent, and is no omission (#1268).
    let cited = json!({"type":"text","text":"All systems are up.",
        "citations":[{"target":{"kind":"url","url":"https://example.org/status"}}],
        "native":{"provider":"openai","value":{"phase":"final_answer"}}});
    let mut answer = search("anthropic").to_vec();
    answer.push(serde_json::from_value(cited).unwrap());
    answer.push(ToolCallBlock::new("id", "probe", json!({})).into());
    let mut input = request();
    let result = ToolResultBlock::new("id", vec![ContentBlock::text("up")]);
    input.items.extend([
        RequestItem::new("a1", Item::assistant(search("anthropic").to_vec())),
        RequestItem::new("q2", Item::text(Role::User, "Go on.")),
        RequestItem::new("a2", Item::assistant(answer)),
        RequestItem::new("r2", Item::user(vec![result.into()])),
    ]);
    let wire = chat.lower(&input).unwrap();
    let body: Value = serde_json::from_slice(&wire.body).unwrap();
    assert_eq!(
        body["messages"],
        json!([
            {"role":"system","content":"Be helpful."},
            {"role":"user","content":"Check the status."},
            {"role":"user","content":"Go on."},
            {"role":"assistant","content":"All systems are up.","tool_calls":[
                {"id":"id","type":"function","function":{"name":"probe","arguments":"{}"}}
            ]},
            {"role":"tool","tool_call_id":"id","content":"up"},
        ])
    );
    assert_eq!(wire.unaccounted_sources(&input).len(), 0);
    let omissions: Vec<_> = wire
        .transformations
        .iter()
        .filter_map(|t| match &t.change {
            Change::Omitted { reason } => Some((t.source.as_str(), t.block, reason.as_str())),
            _ => None,
        })
        .collect();
    let call = "anthropic server tool call; only that provider can read it";
    let found = "anthropic server tool result; only that provider can read it";
    assert_eq!(
        omissions,
        [
            ("a1", Some(0), call),
            ("a1", Some(1), found),
            ("a2", Some(0), call),
            ("a2", Some(1), found),
        ]
    );
    // This adapter makes no such block, so one of its own is a bug.
    for block in search("custom") {
        let mut input = request();
        let kind = block.kind();
        let item = RequestItem::new("a", Item::assistant(vec![block]));
        input.items.push(item);
        assert!(matches!(
            chat.lower(&input),
            Err(LowerError::Unsupported { what })
                if what == format!("Chat Completions content block {kind}")
        ));
    }
}

#[test]
fn request_settings_stay_under_the_provider_name() {
    let chat = client("https://example.test/v1");
    let mut input = request();
    let dialect = chat.dialect(&input.model);
    assert_eq!(dialect, WireDialect::ChatCompletions);
    let key = dialect.extras_key(&chat.info().id);
    assert_eq!(key.as_str(), "custom");
    input.extras.insert(
        key,
        serde_json::Map::from_iter([("temperature".to_owned(), json!(0.25))]),
    );
    let body: Value = serde_json::from_slice(&chat.lower(&input).unwrap().body).unwrap();
    assert_eq!(body["temperature"], 0.25);
}

#[test]
fn deployment_identity_and_transport_fields_are_host_owned() {
    for bad in [
        "file:///secret",
        "http://user:pass@example.org",
        "https://h/?k=abc",
        "https://h/v1#f",
    ] {
        assert!(ChatClient::new("client", bad).is_err());
    }
    let chat = client("https://example.test/v1");
    let mut input = request();
    for name in [
        "Authorization",
        "Host",
        "Transfer-Encoding",
        "Content-Length",
        "Cookie",
    ] {
        assert!(
            chat.clone()
                .with_headers(&BTreeMap::from([(name.into(), "bad".into())]))
                .is_err()
        );
    }
    let mut frozen = chat.lower(&input).unwrap();
    frozen.headers.push(("X-App".into(), "foreign".into()));
    assert!(chat.request(&frozen, &Credentials::None).is_err());
    for field in ["messages", "model", "tools", "n", "stream", "authorization"] {
        input.extras.insert(
            "custom".into(),
            serde_json::Map::from_iter([(field.to_owned(), json!(1))]),
        );
        assert!(chat.lower(&input).is_err());
    }
}

#[tokio::test]
async fn aborted_or_contradictory_streams_never_yield_a_completed_tool_call() {
    let initial = chunk(&json!({"tool_calls":[begin("c",0,"{")]}), None);
    for tail in [
        String::new(),
        chunk(&json!({}), Some("tool_calls")),
        "data: [DONE]\n\n".into(),
        "data: {\"error\":{\"message\":\"private\"}}\n\n".into(),
        chunk(&json!({"tool_calls":[begin("new",0,"}")]}), None),
        chunk(&json!({"tool_calls":[begin("other",99,"{}")]}), None),
        end("stop"),
        end("length"),
        end("content_filter"),
    ] {
        let error = collect(decode(&(initial.clone() + &tail), 11))
            .await
            .unwrap_err();
        let ProviderError::StreamInterrupted { decoded, cause } = error else {
            panic!("expected interruption")
        };
        assert!(decoded.stop.is_none());
        assert_eq!(decoded.blocks.len(), 1);
        assert!(!format!("{cause:?}").contains("private"));
    }
    let done = collect(decode(&(initial + &end("tool_calls")), 1))
        .await
        .unwrap();
    assert_eq!(
        done.blocks[0],
        ToolCallBlock::new("c", "probe", json!("{")).into()
    );
}

#[tokio::test]
async fn cancellation_and_status_errors_do_not_replay_or_echo_private_diagnostics() {
    let server = MockServer::start().await;
    let chat = client(&server.uri());
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "7")
                .set_body_string("private"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let wire = chat.lower(&request()).unwrap();
    let token = CancellationToken::new();
    token.cancel();
    assert!(matches!(
        collect(chat.stream(wire.clone(), Credentials::None, token)).await,
        Err(ProviderError::Cancelled)
    ));
    let err = collect(chat.stream(wire, Credentials::None, CancellationToken::new()))
        .await
        .unwrap_err();
    assert!(!format!("{err:?}").contains("private"));
    assert!(matches!(err,ProviderError::RateLimited{retry_after:Some(t),..} if t.as_secs()==7));
}

fn stream_failure(code: Option<&str>) -> ErrorDetail {
    ErrorDetail {
        code: code.map(str::to_owned),
        ..ErrorDetail::new("Chat Completions stream failed")
    }
}

fn rejected(status: u16, error: &Value) -> ProviderError {
    rejected_with(status, error, None)
}

fn rejected_with(status: u16, error: &Value, should_retry: Option<bool>) -> ProviderError {
    http_error(HttpError::Status(Box::new(HttpStatusError {
        status: reqwest::StatusCode::from_u16(status).unwrap(),
        headers: HeaderMap::new(),
        request_id: Some("req-1".into()),
        retry_after: Some(RETRY_AFTER),
        should_retry,
        body: json!({ "error": error }).to_string(),
    })))
}

const RETRY_AFTER: Duration = Duration::from_secs(7);

#[test]
fn an_unrecognized_rejection_takes_the_shared_default_for_its_status() {
    let error = json!({"code": "future_code", "message": "private"});
    for code in 300..=599 {
        for should_retry in [None, Some(true), Some(false)] {
            let detail = ErrorDetail {
                request_id: Some("req-1".into()),
                ..ErrorDetail::new("Chat Completions request failed")
            };
            let status = reqwest::StatusCode::from_u16(code).unwrap();
            assert_eq!(
                rejected_with(code, &error, should_retry),
                ProviderError::from_status(status, detail, Some(RETRY_AFTER), should_retry),
                "{code} {should_retry:?}"
            );
        }
    }
}

#[test]
fn transport_failures_keep_the_request_id_and_a_fixed_message() {
    let error = http_error(HttpError::IdleTimeout {
        after: RETRY_AFTER,
        request_id: Some("req-1".into()),
    });
    let detail = ErrorDetail {
        request_id: Some("req-1".into()),
        ..ErrorDetail::new("Chat Completions request failed")
    };
    assert_eq!(
        error,
        ProviderError::Network {
            detail,
            should_retry: None
        }
    );
}

#[tokio::test]
async fn error_frames_are_classified_by_code_like_rejected_requests() {
    type Variant = fn(ErrorDetail) -> ProviderError;
    let cases: [(&str, u16, Variant); 3] = [
        (
            "context_length_exceeded",
            400,
            ProviderError::ContextTooLong,
        ),
        ("insufficient_quota", 429, ProviderError::InvalidRequest),
        (
            "billing_hard_limit_reached",
            429,
            ProviderError::InvalidRequest,
        ),
    ];
    for (code, status, variant) in cases {
        for key in ["code", "type"] {
            let error = json!({ key: code, "message": "private" });
            let frame = format!("data: {}\n\n", json!({ "error": error }));
            let streamed = collect(decode(&frame, 9)).await.unwrap_err();
            assert_eq!(streamed, variant(stream_failure(Some(code))), "{frame}");
            assert!(!streamed.is_retryable());
            assert!(!format!("{streamed:?}").contains("private"));
            let detail = ErrorDetail {
                status: Some(status),
                code: Some(code.into()),
                request_id: Some("req-1".into()),
                ..ErrorDetail::new("Chat Completions request failed")
            };
            assert_eq!(rejected(status, &error), variant(detail));
        }
    }
}

#[tokio::test]
async fn an_error_frame_after_partial_output_interrupts_without_a_retry() {
    let body = chunk(&json!({"content":"partial"}), None)
        + "data: {\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"private\"}}\n\n";
    let error = collect(decode(&body, 13)).await.unwrap_err();
    assert!(!error.is_retryable());
    assert!(!format!("{error:?}").contains("private"));
    let ProviderError::StreamInterrupted { cause, decoded } = error else {
        panic!("expected interruption")
    };
    assert_eq!(
        *cause,
        ProviderError::ContextTooLong(stream_failure(Some("context_length_exceeded")))
    );
    assert_eq!(decoded.blocks, [ContentBlock::text("partial")]);
    assert!(decoded.stop.is_none());
}

#[tokio::test]
async fn unrecognized_error_payloads_remain_retryable_server_errors() {
    for frame in [
        "event: error\ndata: {\"message\":\"private\"}\n\n",
        "event: error\ndata: {\"error\":{\"type\":\"server_error\",\"message\":\"private\"}}\n\n",
        "event: error\ndata: private\n\n",
        "data: {\"error\":\"private\"}\n\n",
        "data: {\"error\":{\"code\":\"server_error\",\"message\":\"private\"}}\n\n",
    ] {
        let error = collect(decode(frame, 5)).await.unwrap_err();
        assert_eq!(
            error,
            ProviderError::Server {
                detail: stream_failure(None),
                should_retry: None
            },
            "{frame}"
        );
        assert!(error.is_retryable());
    }
    // A null error member is not an error.
    let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"error\":null}\n\ndata: [DONE]\n\n";
    let out = collect(decode(body, 5)).await.unwrap();
    assert_eq!(out.blocks, [ContentBlock::text("ok")]);
    assert_eq!(out.stop, Some(StopReason::EndTurn));
}

#[tokio::test]
async fn malformed_chunks_report_the_parse_category_and_position() {
    for (data, message) in [
        (
            r#"{"choices":"private"}"#,
            "invalid Chat Completions chunk: data error at line 1 column 20",
        ),
        (
            r#"{"choices":[{"index":0,"delta":{"content":7}}]}"#,
            "invalid Chat Completions chunk: data error at line 1 column 43",
        ),
        (
            r#"{"choices":[}"#,
            "invalid Chat Completions chunk: syntax error at line 1 column 13",
        ),
        (
            r#"{"choices":"#,
            "invalid Chat Completions chunk: EOF error at line 1 column 11",
        ),
    ] {
        let error = collect(decode(&format!("data: {data}\n\n"), 4))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            ProviderError::malformed_stream(message, None),
            "{data}"
        );
    }
}

#[tokio::test]
async fn a_credential_that_cannot_be_a_header_is_refused_with_the_reason_but_not_its_text() {
    let chat = client("http://127.0.0.1:1/v1");
    for (key, reason) in [
        ("private\nkey", "failed to parse header value"),
        (" ", "blank credential"),
    ] {
        let key = Credentials::ApiKey(Secret::new(key));
        let wire = chat.lower(&request()).expect("a request that lowers");
        let refused = collect(chat.stream(wire, key, CancellationToken::new())).await;
        let message =
            format!("the Chat Completions credential is not a valid header value: {reason}");
        assert_eq!(
            refused.unwrap_err(),
            ProviderError::InvalidRequest(ErrorDetail::new(message))
        );
    }
}

#[tokio::test]
async fn cancellation_after_a_delta_keeps_the_exact_partial_output() {
    let token = CancellationToken::new();
    let bytes = chunk(&json!({"content":"partial"}), None);
    let chunks = stream::iter([Ok(bytes.into_bytes())]).chain(stream::pending());
    let mut events = decoded_stream(decode::Decoder::new(None, None), chunks, token.clone());
    for _ in 0..3 {
        events.next().await.expect("event").expect("valid frame");
    }
    token.cancel();
    let error = events
        .next()
        .await
        .expect("cancel notification")
        .unwrap_err();
    let ProviderError::StreamInterrupted { cause, decoded } = error else {
        panic!("expected partial response");
    };
    assert!(matches!(*cause, ProviderError::Cancelled));
    assert_eq!(decoded.blocks, [ContentBlock::text("partial")]);
    assert_eq!(decoded.incomplete, [BlockIndex::FIRST]);
    assert!(events.next().await.is_none());
}

#[tokio::test]
async fn preserves_refusal_text_and_distinguishes_other_stops_without_inventing_usage() {
    for (reason, expected) in [
        ("stop", StopReason::EndTurn),
        ("content_filter", StopReason::ContentFilter),
        ("length", StopReason::MaxOutputTokens),
    ] {
        let message = chunk(&json!({"content":"hello"}), None) + &end(reason);
        let out = collect(decode(&message, 17)).await.unwrap();
        assert_eq!(out.stop, Some(expected));
        assert_eq!(out.usage.input_tokens, None);
        assert_eq!(out.usage.output_tokens, None);
    }
    let refusal = chunk(&json!({"refusal":"No"}), None)
        + &chunk(&json!({"refusal":"."}), None)
        + &end("stop");
    let out = collect(decode(&refusal, 3)).await.unwrap();
    assert_eq!(out.blocks, vec![ContentBlock::text("No.")]);
    assert_eq!(
        out.stop,
        Some(StopReason::Refusal {
            category: None,
            explanation: Some("No.".into())
        })
    );
}

proptest! {
    #[test]
    fn byte_boundaries_do_not_change_utf8_or_arguments(width in 1usize..60,text in ".{0,40}", offset in 0usize..65) {
        let args=json!({"text":text});
        let raw=args.to_string();
        let split=raw.char_indices().nth(offset).map_or(raw.len(),|(idx,_)|idx);
        let first=chunk(&json!({"content":"🔎","tool_calls":[begin("x",0,&raw[..split])]}),None);
        let second=chunk(&json!({"tool_calls":[{"index":0,"function":{"arguments":&raw[split..]}}]}),None);
        let result=futures::executor::block_on(collect(decode(&(first+&second+&end("tool_calls")),width))).unwrap();
        prop_assert!(result.is_complete());
        prop_assert_eq!(result.blocks,vec![ContentBlock::text("🔎"),ToolCallBlock::new("x","probe",args).into()]);
    }
}

#[tokio::test]
async fn a_redirect_never_receives_the_key_a_custom_header_or_the_conversation() {
    let headers = BTreeMap::from([("X-Gateway-Key".to_owned(), "fixture-header".to_owned())]);
    let build = |base: &str| client(base).with_headers(&headers).expect("valid header");
    let key = Credentials::ApiKey(Secret::new("fixture-key"));
    verona_testkit::redirect::refused_by_adapter(build, &request(), &key).await;
}
