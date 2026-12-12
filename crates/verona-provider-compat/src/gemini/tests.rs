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

const ANSWER: &str = concat!(include_str!("../../tests/fixtures/gemini/answer.sse"), "\n");
const CALL: &str = concat!(include_str!("../../tests/fixtures/gemini/read.sse"), "\n");

fn decoder() -> stream::Decoder {
    let frozen = LoweredRequest::new(
        AdapterInfo::new(PROVIDER, "test"),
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
        CancelToken::new(),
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
}

async fn one_frame(body: serde_json::Value) -> Result<DecodedResponse, ProviderError> {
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
    let body: serde_json::Value = serde_json::from_slice(&result.body).unwrap();
    assert_eq!(body["contents"][1]["parts"], json!([first, second]));
    assert_eq!(
        body["contents"][2]["parts"],
        json!([
            {"functionResponse":{"id":"one","name":"read","response":{"output":"first"}}},
            {"functionResponse":{"name":"read","response":{"error":"missing"}}}
        ])
    );
    assert!(!body.to_string().contains(GENERATED_ID));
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
    assert_eq!(reply.usage.input_tokens, Some(88));
    assert_eq!(reply.usage.total_input_tokens(), 100);
    assert_eq!(reply.usage.output_tokens, Some(10));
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
    let cancel = CancelToken::new();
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
