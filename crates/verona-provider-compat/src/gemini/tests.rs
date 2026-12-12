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
        let response=one_frame(json!({"candidates":[{"content":{"parts":[{"functionCall":call}]},"finishReason":"STOP"}]})).await;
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
    request.items[1].item.content.swap(1, 2);
    assert!(adapter.lower(&request).is_err());
}
