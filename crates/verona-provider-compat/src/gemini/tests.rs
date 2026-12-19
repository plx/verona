//! Native stream boundaries and incomplete calls (#158).

use super::*;
use futures::stream::iter;
use proptest::prelude::*;
use serde_json::json;
use verona_content::{
    block::{ContentBlock, ToolResultBlock},
    item::{Item, Role},
};
use verona_provider::{
    adapter::SourceMap,
    event::{DecodedResponse, ResponseAccumulator, StopReason},
    request::RequestItem,
};
use verona_types::BilledTokens;

const ANSWER: &str = concat!(include_str!("../../tests/fixtures/gemini/answer.sse"), "\n");
const CALL: &str = concat!(include_str!("../../tests/fixtures/gemini/read.sse"), "\n");

#[test]
fn native_output_limit_overrides_the_shared_reservation() {
    for (body, expected) in [
        (r#"{"generationConfig":{"maxOutputTokens":17}}"#, 17),
        (
            r#"{"max_tokens":7,"generationConfig":{"maxOutputTokens":0}}"#,
            0,
        ),
        (
            r#"{"max_tokens":7,"generationConfig":{"maxOutputTokens":null}}"#,
            7,
        ),
        ("{}", 1024),
    ] {
        let request = LoweredRequest::new(
            AdapterInfo::new(GOOGLE_ADAPTER.clone(), "test"),
            ModelId::new("gemini-4-carbon"),
            body,
            SourceMap::new(),
        );
        assert_eq!(
            budget(&request).input,
            TokenBudget::for_request(&request).input
        );
        assert_eq!(budget(&request).output, expected, "{body}");
    }
}

fn decoder() -> stream::Decoder {
    let frozen = LoweredRequest::new(
        AdapterInfo::new(GOOGLE_ADAPTER.clone(), "test"),
        ModelId::new("gemini-4-carbon"),
        b"{}".as_slice(),
        SourceMap::new(),
    );
    stream::Decoder::new(&frozen, None)
}

async fn decode(chunks: Vec<Vec<u8>>) -> Result<DecodedResponse, ProviderError> {
    let mut stream = decoded_stream(
        decoder(),
        iter(chunks.into_iter().map(Ok)),
        CancellationToken::new(),
    );
    let mut output = ResponseAccumulator::new();
    while let Some(event) = stream.try_next().await? {
        output.apply(&event).expect("valid canonical stream");
    }
    Ok(output.finish())
}

proptest! {
    #[test]
    fn any_fragmentation_keeps_the_same_bound_blocks_and_usage(
        tool in any::<bool>(), sizes in prop::collection::vec(1usize..60, 1..35)
    ) {
        let body=if tool {CALL} else {ANSWER};
        let mut rest=body.as_bytes();
        let mut chunks=Vec::new();
        for length in sizes.iter().cycle() {
            if rest.is_empty(){break;}
            let (chunk,tail)=rest.split_at((*length).min(rest.len()));
            chunks.push(chunk.to_vec());
            rest=tail;
        }
        let all=futures::executor::block_on(decode(vec![body.as_bytes().to_vec()])).expect("valid cassette");
        let fragmented=futures::executor::block_on(decode(chunks)).expect("valid fragments");
        prop_assert_eq!(fragmented,all);
    }

    #[test]
    fn any_result_order_pairs_calls_and_source_pointers(
        priority in prop::collection::vec(any::<u8>(), 1..20)
    ) {
        let mut request = CanonicalRequest::new("gemini-4-carbon");
        request.items.push(RequestItem::new("start", Item::text(Role::User, "Read all.")));
        let calls = (0..priority.len()).map(|i| {
            ToolCallBlock::new(format!("c-{i}"), format!("read_{i}"), json!({})).into()
        }).collect();
        request.items.push(RequestItem::new("calls", Item::assistant(calls)));
        let mut order: Vec<_> = (0..priority.len()).collect();
        order.sort_by_key(|&i| priority[i]);
        for &i in &order {
            let result = ToolResultBlock::new(
                format!("c-{i}"), vec![ContentBlock::text(format!("out-{i}"))]
            );
            request.items.push(RequestItem::new(format!("r-{i}"), Item::user(vec![result.into()])));
        }
        let frozen = GeminiClient::new().unwrap().lower(&request).unwrap();
        let body: Value = serde_json::from_slice(&frozen.body).unwrap();
        prop_assert!(frozen.unaccounted_sources(&request).is_empty());
        for (pos, &i) in order.iter().enumerate() {
            let source = &request.items[pos + 2].source;
            let mapping = frozen.source_map.mappings().iter()
                .find(|m| &m.source == source)
                .unwrap();
            prop_assert_eq!(&mapping.pointer, &format!("/contents/2/parts/{i}"));
            let response = &body.pointer(&mapping.pointer).unwrap()["functionResponse"];
            prop_assert_eq!(&response["name"], &format!("read_{i}"));
            prop_assert_eq!(&response["id"], &format!("c-{i}"));
            prop_assert_eq!(&response["response"]["output"], &format!("out-{i}"));
        }
    }
}

async fn one_frame(body: Value) -> Result<DecodedResponse, ProviderError> {
    decode(vec![format!("data: {body}\n\n").into_bytes()]).await
}

#[tokio::test]
async fn incomplete_or_ambiguous_tool_calls_are_never_a_complete_turn() {
    for call in [
        json!({"name":"read","args":"{}"}),
        json!({"name":"read","args":{},"willContinue":true}),
        json!({"name":"read","partialArgs":[]}),
        json!({"name":"","args":{}}),
    ] {
        let response = one_frame(json!({
            "candidates":[{"content":{"parts":[{"functionCall":call}]},"finishReason":"STOP"}]
        }))
        .await;
        assert!(response.is_err());
    }
    let call = json!({"functionCall":{"name":"read","args":{},"id":"same"}});
    assert!(
        one_frame(json!({"candidates":[{"content":{"parts":[call,call]},"finishReason":"STOP"}]}))
            .await
            .is_err()
    );
    assert!(
        one_frame(json!({"candidates":[{"content":{"parts":[call]},"finishReason":"MAX_TOKENS"}]}))
            .await
            .is_err()
    );
    let partial = one_frame(json!({"candidates":[{"content":{"parts":[call]}}]})).await;
    assert!(matches!(
        partial,
        Err(ProviderError::StreamInterrupted { .. })
    ));
    let blocked = one_frame(json!({"promptFeedback":{"blockReason":"SAFETY"}}))
        .await
        .unwrap();
    assert_eq!(blocked.stop, Some(StopReason::ContentFilter));
}

#[tokio::test]
async fn parallel_calls_keep_the_first_signature_and_omit_generated_pairing_ids_on_replay() {
    let first = json!({"functionCall":{"id":"one","name":"read","args":{"path":"one"}},"thoughtSignature":"YQ=="});
    let second = json!({"functionCall":{"name":"read","args":{"path":"two"}}});
    let response = one_frame(
        json!({"candidates":[{"content":{"parts":[first,second]},"finishReason":"STOP"}]}),
    )
    .await
    .unwrap();
    let mut request = CanonicalRequest::new("gemini-4-carbon");
    request.items.push(RequestItem::new(
        "start",
        Item::text(Role::User, "Read both."),
    ));
    let ContentBlock::ToolCall(auto) = &response.blocks[2] else {
        panic!("missing parallel call")
    };
    let id = auto.id.clone();
    request
        .items
        .push(RequestItem::new("calls", Item::assistant(response.blocks)));
    request.items.push(RequestItem::new(
        "one",
        Item::user(vec![
            ToolResultBlock::new("one", vec![ContentBlock::text("first")]).into(),
        ]),
    ));
    request.items.push(RequestItem::new(
        "two",
        Item::user(vec![
            ToolResultBlock::error(id, vec![ContentBlock::text("missing")]).into(),
        ]),
    ));
    let adapter = GeminiClient::new().unwrap();
    let result = adapter.lower(&request).unwrap();
    let body: Value = serde_json::from_slice(&result.body).unwrap();
    assert_eq!(body["contents"][1]["parts"], json!([first, second]));
    assert_eq!(
        body["contents"][2]["parts"],
        json!([
            {"functionResponse":{"id":"one","name":"read","response":{"output":"first"}}},
            {"functionResponse":{"name":"read","response":{"error":"missing"}}}
        ])
    );
    assert!(!body.to_string().contains(GENERATED_ID));
    request.items.swap(2, 3);
    let reversed = adapter.lower(&request).unwrap();
    assert_eq!(result.body, reversed.body);
    assert_eq!(reversed.transformations.len(), 2);
    let mut changed = request.clone();
    if let ContentBlock::ToolCall(call) = &mut changed.items[1].item.content[0] {
        call.arguments["path"] = "another file".into();
    }
    assert!(adapter.lower(&changed).is_err());
    request.items[1].item.content.swap(1, 2);
    assert!(adapter.lower(&request).is_err());
}

#[tokio::test]
async fn signed_text_keeps_its_own_part_and_counters_can_arrive_across_frames() {
    let signed = json!({"text":"second","thoughtSignature":"c2ln"});
    let head = json!({"candidates":[{"content":{"parts":[{"text":"first"}]}}],
        "usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":2}});
    let end = json!({"candidates":[{"content":{"parts":[signed]},"finishReason":"STOP"}],
        "usageMetadata":{"cachedContentTokenCount":12,"candidatesTokenCount":7,"thoughtsTokenCount":3}});
    let reply = decode(vec![
        format!("data: {head}\n\ndata: {end}\n\n").into_bytes(),
    ])
    .await
    .unwrap();
    assert_eq!(reply.usage.input_tokens, Some(BilledTokens::new(88)));
    assert_eq!(reply.usage.total_input_tokens(), BilledTokens::new(100));
    assert_eq!(reply.usage.output_tokens, Some(BilledTokens::new(10)));
    let mut request = CanonicalRequest::new("gemini-4-carbon");
    request.items.push(RequestItem::new(
        "start",
        Item::text(Role::User, "List two."),
    ));
    request
        .items
        .push(RequestItem::new("reply", Item::assistant(reply.blocks)));
    request.items.push(RequestItem::new(
        "continue",
        Item::text(Role::User, "Continue."),
    ));
    let adapter = GeminiClient::new().unwrap();
    let body: Value = serde_json::from_slice(&adapter.lower(&request).unwrap().body).unwrap();
    assert_eq!(
        body["contents"][1]["parts"],
        json!([{"text":"first"},signed])
    );
    request.items[1].item.content[1] = ContentBlock::text("modified");
    assert!(adapter.lower(&request).is_err());
}

#[tokio::test]
async fn unknown_data_alongside_a_tool_and_hidden_only_answers_fail_closed() {
    for part in [
        json!({"inlineData":{},"functionCall":{"name":"read","args":{}}}),
        json!({"text":"thinking","thought":true}),
        json!({"text":"","thoughtSignature":"c2ln"}),
    ] {
        assert!(
            one_frame(json!({"candidates":[{"content":{"parts":[part]},"finishReason":"STOP"}]}))
                .await
                .is_err()
        );
    }
}

#[test]
fn gemini_speaks_its_own_dialect_and_accepts_no_request_extras() {
    let adapter = GeminiClient::new().unwrap();
    let mut request = CanonicalRequest::new("gemini-2.5-flash");
    request
        .items
        .push(RequestItem::new("q", Item::text(Role::User, "Hi.")));
    let dialect = adapter.dialect(&request.model);
    assert_eq!(dialect, WireDialect::Gemini);
    let key = dialect.extras_key(&adapter.info().id);
    assert_eq!(key, *verona_types::GOOGLE_NAMESPACE);
    request
        .extras
        .entry(key)
        .or_default()
        .insert("temperature".into(), json!(0.25));
    assert!(matches!(
        adapter.lower(&request),
        Err(LowerError::Unsupported { .. })
    ));
}

#[test]
fn google_rpc_errors_classify_keys_context_and_retry_without_echoing_untrusted_details() {
    let classify = |body| error::response(&body, None, Some("request".into()), None);
    let invalid_key = classify(
        json!({"code":400,"status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}],"message":"test-private-value"}),
    );
    assert!(matches!(invalid_key, ProviderError::Auth(_)));
    assert!(!format!("{invalid_key:?}").contains("test-private-value"));
    assert!(matches!(
        classify(
            json!({"code":400,"message":"The input token count exceeds the maximum number of tokens allowed."})
        ),
        ProviderError::ContextTooLong(_)
    ));
    assert!(matches!(
        classify(json!({"code":400,"status":"INVALID_ARGUMENT"})),
        ProviderError::InvalidRequest(_)
    ));
    assert!(matches!(
        classify(json!({"code":500})),
        ProviderError::Server(_)
    ));
    assert!(matches!(
        classify(json!({"status":"DEADLINE_EXCEEDED"})),
        ProviderError::Network(_)
    ));
}

#[tokio::test]
async fn cancellation_between_native_frames_retains_the_partial_answer() {
    let part = json!({"candidates":[{"content":{"parts":[{"text":"partial"}]}}]});
    let chunks =
        iter([Ok(format!("data: {part}\n\n").into_bytes())]).chain(futures::stream::pending());
    let cancel = CancellationToken::new();
    let mut stream = decoded_stream(decoder(), chunks, cancel.clone());
    while let Some(Ok(event)) = stream.next().await {
        if matches!(
            event,
            verona_provider::event::ProviderEvent::BlockDelta { .. }
        ) {
            cancel.cancel();
            break;
        }
    }
    let Some(Err(ProviderError::StreamInterrupted { cause, decoded })) = stream.next().await else {
        panic!("expected an interrupted response")
    };
    assert_eq!(*cause, ProviderError::Cancelled);
    assert_eq!(decoded.blocks, [ContentBlock::text("partial")]);
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn nonterminal_defaults_preserve_text_and_failures_are_not_empty_successes() {
    let frames = [
        json!({"promptFeedback":{"blockReason":"BLOCK_REASON_UNSPECIFIED"}}),
        json!({"candidates":[{"content":{"parts":[{"text":"the "}]},"finishReason":""}]}),
        json!({"candidates":[{"content":{"parts":[{"text":"next "}]},"finishReason":"FINISH_REASON_UNSPECIFIED"}]}),
        json!({"candidates":[{"content":{"parts":[{"text":"part"}]},"finishReason":"STOP"}]}),
    ];
    let response = decode(
        frames
            .map(|value| format!("data: {value}\n\n").into_bytes())
            .into(),
    )
    .await
    .unwrap();
    assert_eq!(response.stop, Some(StopReason::EndTurn));
    assert_eq!(response.blocks, [ContentBlock::text("the next part")]);

    let candidate = |reason: &str| {
        json!({"candidates":[{
            "finishReason":reason,"finishMessage":"private response details"
        }]})
    };
    for reason in [
        "MISSING_THOUGHT_SIGNATURE",
        "MALFORMED_FUNCTION_CALL",
        "UNEXPECTED_TOOL_CALL",
        "PUP_LIMITED_DISABLED",
    ] {
        let error = one_frame(candidate(reason)).await.unwrap_err();
        assert_eq!(error.detail().unwrap().code.as_deref(), Some(reason));
        assert!(!format!("{error:?}").contains("private response details"));
        if reason == "MISSING_THOUGHT_SIGNATURE" {
            assert!(matches!(error, ProviderError::InvalidRequest(_)));
            assert!(!error.is_retryable());
        }
    }
    for (reason, stop) in [
        ("CONTINUATION", StopReason::MaxOutputTokens),
        ("ESCALATION", StopReason::ContentFilter),
    ] {
        assert_eq!(one_frame(candidate(reason)).await.unwrap().stop, Some(stop));
    }
}

#[tokio::test]
async fn exhausting_the_output_budget_while_thinking_still_counts_billed_tokens() {
    let response = one_frame(json!({
        "candidates":[{"finishReason":"MAX_TOKENS"}],
        "usageMetadata":{"promptTokenCount":20,"thoughtsTokenCount":42,"totalTokenCount":62}
    }))
    .await
    .unwrap();
    assert_eq!(response.stop, Some(StopReason::MaxOutputTokens));
    assert_eq!(response.blocks, []);
    assert_eq!(response.usage.output_tokens, Some(BilledTokens::new(42)));
    assert_eq!(response.usage.reasoning_tokens, Some(BilledTokens::new(42)));
}

#[tokio::test]
async fn signed_thoughts_survive_replay_but_reject_edits() {
    let signed = json!({"thought":true,"text":"summary","thoughtSignature":"c2ln"});
    let response = one_frame(json!({"candidates":[{
        "content":{"parts":[signed,{"text":"done"}]}, "finishReason":"STOP"
    }]}))
    .await
    .unwrap();
    let mut request = CanonicalRequest::new("gemini-4-carbon");
    request
        .items
        .push(RequestItem::new("start", Item::text(Role::User, "Begin.")));
    request
        .items
        .push(RequestItem::new("answer", Item::assistant(response.blocks)));
    request
        .items
        .push(RequestItem::new("next", Item::text(Role::User, "Next.")));
    let adapter = GeminiClient::new().unwrap();
    let body: Value = serde_json::from_slice(&adapter.lower(&request).unwrap().body).unwrap();
    assert_eq!(body["contents"][1]["parts"][0], signed);
    if let ContentBlock::Reasoning(block) = &mut request.items[1].item.content[0] {
        block.text = "edited".into();
    }
    assert!(adapter.lower(&request).is_err());
}

#[test]
fn signatures_ignore_json_key_order_but_keep_array_order() {
    let first =
        signed_part(json!({"functionCall":{"name":"read","args":{"files":["a","b"],"start":1}}}));
    let other =
        signed_part(json!({"functionCall":{"args":{"start":1,"files":["a","b"]},"name":"read"}}));
    assert_eq!(first, other);
    let reordered =
        signed_part(json!({"functionCall":{"name":"read","args":{"files":["b","a"],"start":1}}}));
    assert_ne!(first, reordered);
}
