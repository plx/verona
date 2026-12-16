//! Reduced local server recordings and dialect boundaries (#197).
//! Sources and transformations are in tests/local/README.md.

use super::local::{
    DiscoveryError,
    LocalServer::{self, LlamaCpp, LmStudio, Ollama, Vllm},
    suggested_output_limit,
};
use super::*;
use std::fmt::Write as _;
use verona_types::BilledTokens;

mod discovery;

fn recording(name: &str) -> String {
    let recordings: Value =
        serde_json::from_str(include_str!("../../../tests/local/exchanges.json")).unwrap();
    let mut body = String::new();
    for choice in recordings[name].as_array().unwrap() {
        let packet = json!({"id":"fixture","model":"recorded","choices":[choice]});
        write!(body, "data: {packet}\n\n").unwrap();
    }
    body + "data: [DONE]\n\n"
}

async fn replay(server: LocalServer, name: &str) -> DecodedResponse {
    let endpoint = MockServer::start().await;
    let base = format!("{}/v1", endpoint.uri());
    let chat = server.client("local", &base).unwrap();
    let mut input = request();
    input.output.max_output_tokens = Some(BilledTokens::new(64));
    let wire = chat.lower(&input).unwrap();
    let body: Value = serde_json::from_slice(&wire.body).unwrap();
    let (expected, absent) = if server == Vllm {
        ("max_completion_tokens", "max_tokens")
    } else {
        ("max_tokens", "max_completion_tokens")
    };
    assert_eq!(body[expected], 64);
    assert!(body.get(absent).is_none());
    assert_eq!(TokenBudget::for_request(&wire).output, 64);
    assert!(client(&base).request(&wire, &Credentials::None).is_err());
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(recording(name), "text/event-stream"))
        .expect(1)
        .mount(&endpoint)
        .await;
    let output = collect(chat.stream(wire, Credentials::None, CancelToken::new()))
        .await
        .unwrap();
    assert_eq!(output.model.as_deref(), Some("recorded"));
    assert_eq!(output.usage.input_tokens, None);
    assert_eq!(output.usage.output_tokens, None);
    assert_eq!(
        output.stop,
        Some(if server == Ollama {
            StopReason::EndTurn
        } else {
            StopReason::ToolUse
        })
    );
    output
}

#[tokio::test]
async fn reduced_recordings_cross_the_normal_http_and_accumulator_path() {
    let ollama = replay(Ollama, "ollama").await;
    // No public text. The reasoning fragment must stay out of conversation history.
    assert_eq!(ollama.blocks, Vec::<ContentBlock>::new());
    let llama = replay(LlamaCpp, "llama-cpp").await;
    assert_eq!(
        llama.blocks,
        [ContentBlock::from(ToolCallBlock::new(
            "call-0",
            "get_time",
            json!({})
        ))]
    );
    let single = replay(LmStudio, "lm-studio-single").await;
    let mut expected = vec![
        ContentBlock::text("Looking up…"),
        ToolCallBlock::new("call-0", "get_current_date", json!({})).into(),
    ];
    assert_eq!(single.blocks, expected);
    let pair = replay(LmStudio, "lm-studio-pair").await;
    expected.push(ToolCallBlock::new("call-1", "get_current_time", json!({})).into());
    assert_eq!(pair.blocks, expected);
    let vllm = replay(Vllm, "vllm").await;
    assert_eq!(
        vllm.blocks,
        [ContentBlock::from(ToolCallBlock::new(
            "local-fixture-0",
            "get_current_weather",
            json!({"location":"London","unit":"fahrenheit"})
        ))]
    );
}

async fn local_decode(profile: LocalServer, data: &str) -> Result<DecodedResponse, ProviderError> {
    let packets = data
        .as_bytes()
        .chunks(13)
        .map(|c| Ok(c.to_vec()))
        .collect::<Vec<_>>();
    collect(decoded_stream(
        decode::Decoder::new(None, Some(profile)),
        stream::iter(packets),
        CancelToken::new(),
    ))
    .await
}

#[tokio::test]
async fn plain_stop_needs_explicit_profile_and_complete_structured_calls() {
    for name in ["lm-studio-single", "vllm"] {
        let data = recording(name);
        assert!(collect(decode(&data, 17)).await.is_err());
        for profile in [Ollama, LlamaCpp] {
            assert!(local_decode(profile, &data).await.is_err());
        }
    }
    for malformed in ["", "{", "[]", "null", "{}{}"] {
        let data = chunk(
            &json!({"tool_calls":[begin("one",0,"{}"), begin("two",1,malformed)]}),
            None,
        ) + &end("stop");
        for profile in [LmStudio, Vllm] {
            assert!(local_decode(profile, &data).await.is_err());
        }
    }
    let partial = chunk(&json!({"tool_calls":[begin("one",0,"{}")]}), None);
    for reason in ["content_filter", "length"] {
        assert!(
            local_decode(Vllm, &(partial.clone() + &end(reason)))
                .await
                .is_err()
        );
    }
    let refusal = chunk(&json!({"refusal":"declined"}), None);
    assert!(
        local_decode(Vllm, &(partial + &refusal + &end("stop")))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_unindexed_ollama_call_must_be_isolated_and_complete() {
    let call = json!({"function":{"name":"probe","arguments":"{}"}});
    let first = chunk(&json!({"tool_calls":[call]}), None);
    let tail = end("tool_calls");
    let data = first.clone() + &tail;
    assert!(collect(decode(&data, 13)).await.is_err());
    assert!(local_decode(Vllm, &data).await.is_err());
    let answer = local_decode(Ollama, &data).await.unwrap();
    assert_eq!(
        answer.blocks,
        [ContentBlock::from(ToolCallBlock::new(
            "local-chat-1-0",
            "probe",
            json!({})
        ))]
    );
    let no_id = data.replace("\"id\":\"chat-1\",", "");
    assert!(local_decode(Ollama, &no_id).await.is_err());
    let duplicate = chunk(&json!({"tool_calls":[call,call]}), None);
    let partial = chunk(
        &json!({"tool_calls":[{"function":{"name":"probe","arguments":"{"}}]}),
        None,
    );
    let indexed = chunk(&json!({"tool_calls":[begin("next",1,"{}")]}), None);
    for bad in [first.clone() + &first, duplicate, partial, first + &indexed] {
        assert!(local_decode(Ollama, &(bad + &tail)).await.is_err());
    }
}

#[tokio::test]
async fn repeated_vllm_names_and_empty_continuation_types_still_pin_the_call() {
    let first = chunk(&json!({"tool_calls":[begin("first",0,"{")]}), None);
    let next = chunk(
        &json!({"tool_calls":[{"index":0,"type":"","function":{"name":"probe","arguments":"}"}}]}),
        None,
    );
    let data = first.clone() + &next + &end("stop");
    let output = local_decode(Vllm, &data).await.unwrap();
    assert_eq!(
        output.blocks,
        [ContentBlock::from(ToolCallBlock::new(
            "first",
            "probe",
            json!({})
        ))]
    );
    assert!(local_decode(LmStudio, &data).await.is_err());
    let wrong = next.replace("probe", "other");
    assert!(
        local_decode(Vllm, &(first.clone() + &wrong + &end("stop")))
            .await
            .is_err()
    );
    let changed = chunk(&json!({"tool_calls":[begin("other",0,"}")]}), None);
    assert!(
        local_decode(Vllm, &(first + &changed + &end("stop")))
            .await
            .is_err()
    );
}
