//! Golden Responses wire transcripts and interrupted stream coverage (#156).

#![cfg(test)]

use futures::{StreamExt, executor::block_on, stream};
use proptest::prelude::*;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_content::{
    block::{ContentBlock, ToolResultBlock},
    item::{Item, Role},
};
use verona_provider::{
    adapter::AdapterInfo,
    error::{ErrorDetail, MALFORMED_STREAM, ProviderError},
    event::{DecodedResponse, ProviderEvent, ResponseAccumulator, StopReason},
    request::{CanonicalRequest, RequestItem},
    sse::SseEvent,
};
use verona_provider_openai::{lower::lower_for, stream::StreamDecoder};
use verona_types::{AdapterId, BilledTokens, OPENAI_ADAPTER};

const INTERLEAVED: &str = include_str!("fixtures/stream/interleaved.sse");
const SNAPSHOT: &str = include_str!("fixtures/stream/snapshot-only.sse");
const INCOMPLETE: &str = include_str!("fixtures/stream/incomplete.sse");
const FAILED: &str = include_str!("fixtures/stream/failed.sse");

fn wire(fixture: &str) -> Vec<u8> {
    format!("{fixture}\n").into_bytes()
}
fn collect(
    chunks: Vec<Result<Vec<u8>, ProviderError>>,
) -> Vec<Result<ProviderEvent, ProviderError>> {
    block_on(
        StreamDecoder::new()
            .with_request_id(Some("req_fixture".into()))
            .into_stream(stream::iter(chunks), CancellationToken::new())
            .collect(),
    )
}
fn golden(fixture: &str) -> Value {
    let mut accumulator = ResponseAccumulator::new();
    let mut events = Vec::new();
    let mut error = None;
    for next in collect(vec![Ok(wire(fixture))]) {
        match next {
            Ok(event) => {
                accumulator.apply(&event).expect("valid canonical events");
                events.push(event);
            }
            Err(ProviderError::StreamInterrupted { cause, decoded }) => {
                assert_eq!(*decoded, accumulator.snapshot());
                error = Some(cause.to_string());
            }
            Err(err) => panic!("unexpected error {err}"),
        }
    }
    json!({"events":events, "response":accumulator.finish(), "error":error})
}

#[test]
fn fixture_transcripts_match_canonical_events_and_responses() {
    for (name, fixture) in [
        ("interleaved", INTERLEAVED),
        ("snapshot_only", SNAPSHOT),
        ("incomplete", INCOMPLETE),
        ("failed", FAILED),
    ] {
        insta::assert_snapshot!(
            name,
            serde_json::to_string_pretty(&golden(fixture)).expect("fixture decodes")
        );
    }
}

#[test]
fn file_annotations_keep_the_opaque_file_id_and_native_fields() {
    for kind in ["file_citation", "container_file_citation", "file_path"] {
        let fixture = INTERLEAVED.replace(
            r#""type":"url_citation","url":"https://example.org""#,
            &format!(r#""type":"{kind}","file_id":" Ω:/7 ""#),
        );
        let decoded = golden(&fixture);
        let citation = &decoded["response"]["blocks"][0]["citations"][0];
        assert_eq!(
            citation["target"],
            json!({"kind":"file","file_id":" Ω:/7 "})
        );
        assert_eq!(citation["native"]["value"]["file_id"], " Ω:/7 ");
        assert_eq!(citation["native"]["value"]["type"], kind);
    }
}

#[test]
fn only_client_tool_search_yields_an_executable_call() {
    for execution in ["client", "server"] {
        let item = json!({"type":"tool_search_call","execution":execution,"status":"completed",
            "id":"ts1","call_id":"lookup","arguments":{"query":"calendar"}});
        let mut start = item.clone();
        start["arguments"] = json!({});
        let frames = [
            json!({"type":"response.created","response":{"id":"resp1","model":"gpt-5.4","output":[]}}),
            json!({"type":"response.output_item.added","output_index":0,"item":start}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":"resp1","status":"completed","model":"gpt-5.4","output":[item]}}),
        ];
        let mut acc = ResponseAccumulator::new();
        for event in collect(
            frames
                .map(|data| Ok(format!("data: {data}\n\n").into_bytes()))
                .into(),
        ) {
            acc.apply(&event.unwrap()).unwrap();
        }
        let response = acc.finish();
        assert_eq!(response.blocks.len(), 1);
        if execution == "client" {
            assert_eq!(response.stop, Some(StopReason::ToolUse));
            let ContentBlock::ToolCall(search) = &response.blocks[0] else {
                panic!("missing search")
            };
            assert_eq!(search.id.as_str(), "lookup");
            assert_eq!(search.name.as_str(), "tool_search");
            assert_eq!(search.arguments, json!({"query":"calendar"}));
        } else {
            assert!(matches!(response.blocks[0], ContentBlock::Opaque(_)));
        }
    }
}

#[test]
fn completed_reasoning_and_tool_arguments_are_replayable_and_usage_is_not_double_counted() {
    let mut acc = ResponseAccumulator::new();
    for event in collect(vec![Ok(wire(INTERLEAVED))]) {
        acc.apply(&event.expect("complete fixture"))
            .expect("canonical event");
    }
    let response = acc.finish();
    assert_eq!(response.stop, Some(StopReason::ToolUse));
    assert_eq!(response.usage.total_input_tokens(), BilledTokens::new(100));
    assert_eq!(response.usage.reasoning_tokens, Some(BilledTokens::new(7)));
    let ContentBlock::ToolCall(tool) = &response.blocks[1] else {
        panic!("tool")
    };
    assert_eq!(tool.id.as_str(), "call_fixture");
    assert_eq!(tool.toolset.as_deref(), Some("workspace"));
    assert_eq!(tool.arguments, json!({"path":"README.md"}));
    let ContentBlock::Reasoning(r) = &response.blocks[2] else {
        panic!("reasoning")
    };
    assert_eq!(
        r.item_id.as_ref().expect("reasoning id").as_str(),
        "rs_fixture"
    );
    assert_eq!(r.encrypted.as_deref(), Some("encrypted-fixture"));
    assert_eq!(r.summary, ["Checked the inputs.", "Ready."]);
    assert_eq!(
        r.binding.as_ref().expect("bound replay").provider,
        *verona_types::OPENAI_NAMESPACE
    );
}

#[test]
fn failures_preserve_partial_output_and_request_id_and_end_the_stream() {
    let mut chunks = collect(vec![Ok(wire(FAILED))]);
    let Err(ProviderError::StreamInterrupted { cause, decoded }) =
        chunks.pop().expect("final error")
    else {
        panic!("partial error")
    };
    assert!(
        matches!(*cause,ProviderError::Server { detail: ErrorDetail{ref request_id,..}, .. } if request_id.as_ref()==Some(&"req_fixture".into()))
    );
    assert_eq!(decoded.blocks, [ContentBlock::text("Partial")]);
    assert!(!decoded.is_complete());
    let prefix = wire(
        FAILED
            .split("data: {\"type\":\"response.failed\"")
            .next()
            .unwrap()
            .trim_end(),
    );
    for tail in [
        vec![],
        vec![Err(ProviderError::Network {
            detail: ErrorDetail::new("fixture disconnect"),
            should_retry: None,
        })],
    ] {
        let events = collect([vec![Ok([prefix.clone(), b"\n".to_vec()].concat())], tail].concat());
        assert!(
            matches!(events.last(),Some(Err(ProviderError::StreamInterrupted{decoded,..})) if decoded.blocks==[ContentBlock::text("Partial")])
        );
    }
}

fn frame(value: &Value) -> SseEvent {
    SseEvent {
        data: value.to_string(),
        event: "message".into(),
        id: String::new(),
    }
}
#[test]
fn rejects_bad_indices_and_preserves_unknown_events() {
    let mut d = StreamDecoder::new();
    let extra = json!({"type":"response.future","new_fields":[4,5]});
    let unknown = d.decode(&frame(&extra)).expect("forward-compatible event");
    assert!(
        matches!(&unknown[..],[ProviderEvent::Passthrough(raw)] if raw.data==extra && raw.event_type.as_deref()==Some("response.future"))
    );
    d.decode(&frame(
        &json!({"type":"response.created","response":{"id":"r"}}),
    ))
    .unwrap();
    let err=d.decode(&frame(&json!({"type":"response.output_text.delta","output_index":7,"item_id":"missing","content_index":0,"delta":"x"}))).unwrap_err();
    assert!(
        matches!(err,ProviderError::Server { detail: ErrorDetail{ref code,..}, .. } if code.as_deref()==Some(MALFORMED_STREAM))
    );
    assert!(d.decode(&frame(&extra)).is_err());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(36))]
    #[test]
    fn canonical_events_and_failures_are_independent_of_transport_chunk_boundaries(sizes in prop::collection::vec(1usize..95,1..15), failed in any::<bool>()) {
        let bytes=wire(if failed {FAILED}else{INTERLEAVED});
        let expected=collect(vec![Ok(bytes.clone())]);
        let mut cursor=0;
        let chunks=sizes.into_iter().cycle().map_while(|size|{
            if cursor==bytes.len(){return None;}
            let end=(cursor+size).min(bytes.len());
            let chunk=bytes[cursor..end].to_vec();
            cursor=end;
            Some(Ok(chunk))
        }).collect();
        prop_assert_eq!(collect(chunks),expected);
    }
}

#[test]
fn failed_terminal_snapshot_delivers_unstreamed_output_and_usage_before_the_error() {
    let frames = [
        json!({"type":"response.created","response":{"id":"r","model":"fixture"}}),
        json!({"type":"response.failed","response":{"id":"r","error":{"code":"rate_limit_exceeded","message":"busy"},
            "output":[{"type":"message","id":"m","role":"assistant","content":[{"type":"output_text","text":"received only at failure","annotations":[]}]}],
            "usage":{"input_tokens":5,"output_tokens":2}}}),
    ];
    let chunks = frames
        .iter()
        .map(|v| Ok(format!("data: {v}\n\n").into_bytes()))
        .collect();
    let events = collect(chunks);
    let Some(Err(ProviderError::StreamInterrupted { cause, decoded })) = events.last() else {
        panic!("missing partial failure")
    };
    assert!(matches!(**cause, ProviderError::RateLimited { .. }));
    assert_eq!(
        decoded.blocks,
        [ContentBlock::text("received only at failure")]
    );
    assert_eq!(decoded.usage.input_tokens, Some(BilledTokens::new(5)));
    assert!(!decoded.is_complete());
}

#[test]
fn already_cancelled_stream_yields_no_events_and_errors_once() {
    let cancel = CancellationToken::new();
    cancel.cancel();
    let events = block_on(
        StreamDecoder::new()
            .into_stream(stream::iter([Ok(wire(INTERLEAVED))]), cancel)
            .collect::<Vec<_>>(),
    );
    assert_eq!(events, [Err(ProviderError::Cancelled)]);
}

#[test]
fn duplicate_final_snapshots_cannot_change_the_identity_or_content_already_emitted() {
    let start = json!({"type":"response.created","response":{"id":"r"}});
    let call =
        json!({"type":"function_call","id":"f","call_id":"c","name":"read","arguments":"{}"});
    for changed in [
        json!({"call_id":"wrong"}),
        json!({"name":"changed"}),
        json!({"arguments":"[]"}),
        json!({"namespace":"other"}),
    ] {
        let mut decoder = StreamDecoder::new();
        decoder.decode(&frame(&start)).unwrap();
        let done = json!({"type":"response.output_item.done","output_index":0,"item":call});
        decoder.decode(&frame(&done)).unwrap();
        let mut final_call = call.clone();
        for (key, value) in changed.as_object().unwrap() {
            final_call[key] = value.clone();
        }
        let terminal =
            json!({"type":"response.completed","response":{"id":"r","output":[final_call]}});
        assert!(decoder.decode(&frame(&terminal)).is_err());
    }
}

#[test]
fn program_caller_is_retained_on_streamed_functions() {
    let mut decoder = StreamDecoder::new();
    decoder
        .decode(&frame(
            &json!({"type":"response.created","response":{"id":"r"}}),
        ))
        .unwrap();
    let call = json!({"type":"function_call","id":"f","call_id":"c","name":"read","namespace":"files","arguments":"","caller":{"type":"program","caller_id":"program-1"}});
    let events = decoder
        .decode(&frame(
            &json!({"type":"response.output_item.added","output_index":0,"item":call}),
        ))
        .unwrap();
    let [
        ProviderEvent::BlockStart {
            block: ContentBlock::ToolCall(block),
            ..
        },
    ] = events.as_slice()
    else {
        panic!("expected tool call")
    };
    let caller = block.caller.as_ref().expect("program caller");
    assert_eq!(caller.tool_type, "program");
    assert_eq!(caller.call_id.as_str(), "program-1");
}

#[test]
fn terminal_reasoning_metadata_supersedes_the_completed_output_item() {
    let (prefix, terminal) = INTERLEAVED.rsplit_once("data: ").unwrap();
    let mut terminal: Value = serde_json::from_str(terminal).unwrap();
    let raw = &mut terminal["response"]["output"][2];
    raw["extension"] = json!({"version":2,"parts":["b","a"]});
    let expected = raw.clone();
    let mut acc = ResponseAccumulator::new();
    for event in collect(vec![Ok(wire(&format!("{prefix}data: {terminal}\n")))]) {
        acc.apply(&event.unwrap()).unwrap();
    }
    let response = acc.finish();
    let ContentBlock::Reasoning(block) = &response.blocks[2] else {
        panic!("reasoning block")
    };
    assert_eq!(block.native.as_ref().unwrap().value, expected);
}

#[test]
fn interrupted_completed_tool_round_keeps_finalized_reasoning_for_replay() {
    let (prefix, _) = INTERLEAVED.rsplit_once("data: ").unwrap();
    let mut events = collect(vec![Ok(wire(prefix))]);
    let Err(ProviderError::StreamInterrupted { decoded, .. }) = events.pop().unwrap() else {
        panic!("expected a disconnect before the terminal event")
    };
    assert!(decoded.stop.is_none());
    assert!(
        decoded.incomplete.is_empty(),
        "completed items stay replayable after disconnect"
    );
    assert!(
        matches!(&decoded.blocks[1], ContentBlock::ToolCall(call) if call.id.as_str() == "call_fixture")
    );
    let ContentBlock::Reasoning(block) = &decoded.blocks[2] else {
        panic!("expected reasoning")
    };
    assert_eq!(
        block.native.as_ref().unwrap().value["encrypted_content"],
        "encrypted-fixture"
    );
}

const LAB: &str = "lab";

/// Decode these frames for the built-in adapter or for the `lab` deployment.
fn decode(adapter: &AdapterId, frames: &[Value]) -> (Vec<ProviderEvent>, DecodedResponse) {
    let mut decoder = StreamDecoder::new();
    if *adapter != *OPENAI_ADAPTER {
        decoder = decoder.with_provider(adapter);
    }
    let mut accumulator = ResponseAccumulator::new();
    let mut events = Vec::new();
    for value in frames {
        for event in decoder.decode(&frame(value)).expect("valid frame") {
            accumulator.apply(&event).expect("valid canonical event");
            events.push(event);
        }
    }
    (events, accumulator.finish())
}

fn message(id: &str, phase: Option<&str>, text: &str) -> Value {
    let mut item = json!({"type":"message","id":id,"role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text,"annotations":[]}]});
    if let Some(phase) = phase {
        item["phase"] = json!(phase);
    }
    item
}

/// The frames that stream a message, with the phase on its first or only on
/// its last snapshot.
fn message_frames(i: usize, id: &str, phase: &str, text: &str, early: bool) -> Vec<Value> {
    let mut start = message(id, early.then_some(phase), "");
    start["content"] = json!([]);
    let at = json!({"output_index":i,"item_id":id,"content_index":0});
    let event = |kind: &str, field: &str, value: Value| {
        let mut event = at.clone();
        event["type"] = json!(kind);
        event[field] = value;
        event
    };
    let part = |text: &str| json!({"type":"output_text","text":text,"annotations":[]});
    vec![
        json!({"type":"response.output_item.added","output_index":i,"item":start}),
        event("response.content_part.added", "part", part("")),
        event("response.output_text.delta", "delta", json!(text)),
        event("response.content_part.done", "part", part(text)),
        json!({"type":"response.output_item.done","output_index":i,
            "item":message(id, (!early).then_some(phase), text)}),
    ]
}

#[test]
fn the_next_request_repeats_the_phase_of_each_streamed_message() {
    let call = json!({"type":"function_call","id":"fc","call_id":"c1","name":"read",
        "arguments":r#"{"path":"a.rs"}"#,"status":"completed"});
    let output = [
        message("m1", Some("commentary"), "Looking."),
        call.clone(),
        message("m2", Some("final_answer"), "Found it."),
    ];
    for adapter in [OPENAI_ADAPTER.clone(), AdapterId::new(LAB)] {
        for early in [true, false] {
            let mut frames = vec![json!({"type":"response.created","response":{"id":"r"}})];
            frames.extend(message_frames(0, "m1", "commentary", "Looking.", early));
            frames.push(json!({"type":"response.output_item.done","output_index":1,"item":call}));
            frames.extend(message_frames(2, "m2", "final_answer", "Found it.", early));
            frames.push(json!({"type":"response.completed","response":{"id":"r","output":output}}));
            let (events, response) = decode(&adapter, &frames);
            let late = events
                .iter()
                .filter(|event| matches!(event, ProviderEvent::TextMetadata { .. }))
                .count();
            assert_eq!(late, if early { 0 } else { 2 });
            assert!(response.is_complete());

            // The journal holds the answer as JSON.
            let recorded = serde_json::to_string(&Item::assistant(response.blocks)).unwrap();
            let answer: Item = serde_json::from_str(&recorded).unwrap();
            let mut request = CanonicalRequest::new("fixture-model");
            request.items = vec![
                RequestItem::new("q", Item::text(Role::User, "Read a.rs.")),
                RequestItem::new("a", answer),
                RequestItem::new(
                    "r",
                    Item::user(vec![
                        ToolResultBlock::new("c1", vec![ContentBlock::text("fn a() {}")]).into(),
                    ]),
                ),
            ];
            let lowered = lower_for(&request, AdapterInfo::new(adapter.clone(), "1"), false)
                .expect("valid history");
            let body: Value = serde_json::from_slice(&lowered.body).unwrap();
            let sent = |phase: &str, text: &str| {
                json!({"type":"message","role":"assistant","phase":phase,
                    "content":[{"type":"output_text","text":text}]})
            };
            let input = body["input"].as_array().unwrap();
            assert_eq!(input.len(), 5, "{adapter}, early: {early}");
            assert_eq!(input[1], sent("commentary", "Looking."));
            assert_eq!(input[2]["type"], "function_call");
            assert_eq!(input[3], sent("final_answer", "Found it."));
            assert_eq!(input[4]["type"], "function_call_output");
        }
    }
}

#[test]
fn a_late_phase_reaches_a_finished_block_and_a_missing_one_changes_nothing() {
    let native = |response: &DecodedResponse| {
        let [ContentBlock::Text(text)] = response.blocks.as_slice() else {
            panic!("one text block")
        };
        text.native.clone().map(|native| native.value)
    };
    let start = json!({"type":"response.created","response":{"id":"r"}});
    let done = |phase| json!({"type":"response.output_item.done","output_index":0,"item":message("m", phase, "Hi.")});
    let end = |phase| json!({"type":"response.completed","response":{"id":"r","output":[message("m", phase, "Hi.")]}});
    for (item, terminal, expected) in [
        (None, None, None),
        (None, Some("final_answer"), Some("final_answer")),
        (Some("commentary"), None, Some("commentary")),
        (
            Some("commentary"),
            Some("final_answer"),
            Some("final_answer"),
        ),
        // A phase that a later API adds is kept as it came.
        (Some("later"), Some("later"), Some("later")),
    ] {
        let (_, response) = decode(&OPENAI_ADAPTER, &[start.clone(), done(item), end(terminal)]);
        assert!(response.is_complete());
        assert_eq!(
            native(&response),
            expected.map(|phase| json!({"phase":phase})),
            "{item:?}, {terminal:?}"
        );
    }

    // A refusal is part of a labeled message too.
    let refusal = json!({"type":"message","id":"m","role":"assistant","phase":"final_answer",
        "content":[{"type":"refusal","refusal":"No."}]});
    let terminal = json!({"type":"response.completed","response":{"id":"r","output":[refusal]}});
    let (_, response) = decode(&OPENAI_ADAPTER, &[start, terminal]);
    assert_eq!(native(&response), Some(json!({"phase":"final_answer"})));
}

#[test]
fn a_late_phase_reaches_text_and_refusals_and_skips_a_part_that_verona_does_not_model() {
    let message = |phase: Option<&str>| {
        let mut item = message("m", phase, "Hi.");
        let parts = item["content"].as_array_mut().unwrap();
        parts.push(json!({"type":"refusal","refusal":"No."}));
        parts.push(json!({"type":"future_part","data":1}));
        item
    };
    let frames = [
        json!({"type":"response.created","response":{"id":"r"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":message(None)}),
        json!({"type":"response.completed",
            "response":{"id":"r","output":[message(Some("final_answer"))]}}),
    ];
    let (_, response) = decode(&OPENAI_ADAPTER, &frames);
    assert!(response.is_complete());
    let [
        ContentBlock::Text(text),
        ContentBlock::Text(refusal),
        ContentBlock::Opaque(part),
    ] = response.blocks.as_slice()
    else {
        panic!("text, a refusal and an unknown part")
    };
    for block in [text, refusal] {
        let native = block.native.as_ref().expect("the late phase");
        assert_eq!(native.value, json!({"phase":"final_answer"}));
    }
    assert_eq!(part.raw, json!({"type":"future_part","data":1}));
}

#[test]
fn an_interrupted_message_keeps_its_phase() {
    let mut frames = vec![json!({"type":"response.created","response":{"id":"r"}})];
    frames.extend(message_frames(0, "m", "commentary", "Looking.", true));
    frames.truncate(4);
    let (_, response) = decode(&OPENAI_ADAPTER, &frames);
    assert!(!response.is_complete());
    let [ContentBlock::Text(text)] = response.blocks.as_slice() else {
        panic!("one text block")
    };
    assert_eq!(text.text, "Looking.");
    assert_eq!(
        text.native.as_ref().unwrap().value,
        json!({"phase":"commentary"})
    );
}
