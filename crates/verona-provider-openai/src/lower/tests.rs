//! Offline wire fixtures and source-map invariants for #155.
use super::*;
use crate::client::OpenAiClient;
use proptest::prelude::*;
use verona_catalog::model::Modality;
use verona_content::block::{ImageBlock, OpaqueBlock, ProviderBinding, TextBlock, ToolCallBlock};
use verona_content::item::Item;
use verona_provider::adapter::{Credentials, ProviderAdapter};
use verona_provider::request::{ReasoningControls, SystemBlock, ToolDefinition};
use verona_types::OPENAI_NAMESPACE;

fn base() -> CanonicalRequest {
    CanonicalRequest::new("fixture-model")
}

#[test]
fn client_tool_search_links_the_load_to_its_exact_result_and_keeps_the_prefix() {
    use verona_provider::request::ToolLoad;
    let mut request = CanonicalRequest::new("gpt-5.4");
    request.preamble.tools.push(ToolDefinition::function(
        ToolLoad::SEARCH_SOURCE,
        ToolLoad::SEARCH,
        "Find",
        json!({"type":"object"}),
    ));
    let first = checked(&request).1;
    assert_eq!(first["tools"][0]["type"], "tool_search");
    assert_eq!(first["tools"][0]["execution"], "client");
    let load = ToolLoad {
        call_id: "s2".into(),
        name: "mcp__remote__weather".into(),
        description: "Forecast".into(),
        input_schema: json!({"type":"object"}),
    };
    let mut capability = RequestItem::new("load", load.manual());
    capability.tool_load = Some(load);
    let search =
        |id: &str| ToolCallBlock::new(id, ToolLoad::SEARCH, json!({"query":"forecast"})).into();
    request.items = vec![
        RequestItem::new("a", Item::assistant(vec![search("s1"), search("s2")])),
        RequestItem::new(
            "r",
            Item::user(vec![result("s1", "empty"), result("s2", "found")]),
        ),
        capability,
    ];
    let wire = checked(&request).1;
    assert_eq!(wire["tools"], first["tools"]);
    assert_eq!(wire["input"].as_array().unwrap().len(), 4);
    assert_eq!(wire["input"][1]["type"], "tool_search_call");
    assert_eq!(wire["input"][1]["arguments"], json!({"query":"forecast"}));
    assert_eq!(wire["input"][2]["tools"], json!([]));
    assert_eq!(
        wire["input"][3],
        json!({"type":"tool_search_output",
            "execution":"client","status":"completed","call_id":"s2","tools":[{
                "type":"function","name":"mcp__remote__weather","description":"Forecast",
                "defer_loading":true,"strict":false,"parameters":{"type":"object"}
            }]
        })
    );
    for model in ["gpt-5.3-codex", "unknown"] {
        request.model = model.into();
        let fallback = checked(&request).1;
        assert_eq!(fallback["tools"][0]["type"], "function");
        assert!(fallback["input"].to_string().contains("call_tool"));
    }
    request.model = "gpt-6.3-astra".into();
    request.items.drain(..2);
    let retained = checked(&request).1;
    assert_eq!(retained["tools"], first["tools"]);
    assert!(retained["input"].to_string().contains("call_tool"));
}

#[test]
fn client_search_preserves_failed_call_details_beside_an_empty_success() {
    use verona_provider::request::ToolLoad;
    let mut request = CanonicalRequest::new("gpt-5.4");
    request.preamble.tools.push(ToolDefinition::function(
        ToolLoad::SEARCH_SOURCE,
        ToolLoad::SEARCH,
        "Find",
        json!({"type":"object"}),
    ));
    let tools = checked(&request).1["tools"].clone();
    let search =
        |id: &str| ToolCallBlock::new(id, ToolLoad::SEARCH, json!({"query":"weather"})).into();
    let denied = ToolResultBlock::error(
        "denied",
        vec![ContentBlock::text("Search denied by policy.")],
    );
    request.items = vec![
        RequestItem::new(
            "calls",
            Item::assistant(vec![search("denied"), search("empty")]),
        ),
        RequestItem::new(
            "answers",
            Item::user(vec![
                result("empty", "No matches"),
                ContentBlock::ToolResult(denied),
            ]),
        ),
    ];
    let (frozen, wire) = checked(&request);
    let _: sdk::CreateResponse = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(wire["tools"], tools);
    let input = &wire["input"];
    assert_eq!(input[0]["type"], "function_call");
    assert_eq!(input[0]["name"], ToolLoad::SEARCH);
    assert_eq!(input[0]["call_id"], "denied");
    assert_eq!(input[1]["type"], "tool_search_call");
    assert_eq!(
        input[2],
        json!({"type":"tool_search_output","call_id":"empty",
        "execution":"client","status":"completed","tools":[]})
    );
    assert_eq!(
        input[3],
        json!({"type":"function_call_output","call_id":"denied","output":[
            {"type":"input_text","text":"Tool execution failed."},
            {"type":"input_text","text":"Search denied by policy."}
        ]})
    );
    assert_eq!(
        frozen
            .source_map
            .resolve("/input/3")
            .unwrap()
            .source
            .as_str(),
        "answers"
    );
}

fn plain() -> CanonicalRequest {
    let mut r = base();
    r.preamble
        .system
        .push(SystemBlock::new("sys-1", "Use terse answers."));
    r.preamble
        .system
        .push(SystemBlock::new("sys-2", "Keep file paths intact."));
    r.items.push(RequestItem::new(
        "q",
        Item::text(Role::User, "Describe the workspace."),
    ));
    r.items.push(RequestItem::new(
        "a",
        Item::text(Role::Assistant, "It is a Rust workspace."),
    ));
    r.items.push(RequestItem::new(
        "q2",
        Item::text(Role::User, "Now inspect its tests."),
    ));
    r.output.max_output_tokens = Some(BilledTokens::new(120));
    r
}

fn tool_request() -> CanonicalRequest {
    let mut r = base();
    r.preamble.tools.push(ToolDefinition::function(
        "read-schema",
        "read",
        "Read a file.",
        json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
    ));
    r.items.push(RequestItem::new(
        "q",
        Item::text(Role::User, "Read both files."),
    ));
    r.parallel_tool_calls = Some(true);
    r.tool_choice = ToolChoice::Tool {
        name: "read".into(),
    };
    r
}

fn call(id: &str, path: &str) -> ContentBlock {
    ContentBlock::ToolCall(ToolCallBlock::new(id, "read", json!({"path":path})))
}
fn result(id: &str, text: &str) -> ContentBlock {
    ContentBlock::ToolResult(ToolResultBlock::new(id, vec![ContentBlock::text(text)]))
}

fn reasoning() -> ReasoningBlock {
    ReasoningBlock {
        summary: vec![
            "Checked the first result.".into(),
            "Next step available.".into(),
        ],
        encrypted: Some("AA+/fixture==".into()),
        item_id: Some("rs_fixture".into()),
        binding: Some(ProviderBinding::model(
            OPENAI_NAMESPACE.clone(),
            "fixture-model",
        )),
        ..Default::default()
    }
}

fn checked(r: &CanonicalRequest) -> (LoweredRequest, Value) {
    let frozen = lower(r).unwrap();
    let body = serde_json::from_slice::<Value>(&frozen.body).unwrap();
    assert_eq!(
        frozen.unaccounted_sources(r),
        Vec::<&RequestSourceRef>::new()
    );
    for mapping in frozen.source_map.mappings() {
        assert!(body.pointer(&mapping.pointer).is_some(), "{mapping:?}");
        assert_eq!(frozen.source_map.resolve(&mapping.pointer), Some(mapping));
    }
    assert_eq!(lower(r).unwrap().body, frozen.body);
    assert_eq!(frozen.headers, []);
    (frozen, body)
}

/// Check a body against the pinned SDK's types.
///
/// The SDK describes an earlier answer only as the API returned it, with an
/// id, a status and annotations. Verona does not keep them for text and sends
/// the text alone, so this fills them in.
fn check_sdk_types(body: &Value) {
    let mut body = body.clone();
    let mut answers = 0;
    for item in body["input"].as_array_mut().unwrap() {
        if item["role"] == "assistant" {
            answers += 1;
            item["id"] = json!("msg_fixture");
            item["status"] = json!("completed");
            for part in item["content"].as_array_mut().unwrap() {
                part["annotations"] = json!([]);
            }
        }
    }
    let request: sdk::CreateResponse = serde_json::from_value(body).unwrap();
    let sdk::InputParam::Items(items) = request.input else {
        panic!("expected a list of input items");
    };
    // The SDK also reads an assistant message with `input_text`, as an
    // `EasyInputMessage`, although the API refuses it.
    let output = |item: &&sdk::InputItem| {
        matches!(
            item,
            sdk::InputItem::Item(sdk::Item::Message(sdk::MessageItem::Output(_)))
        )
    };
    assert_eq!(items.iter().filter(output).count(), answers);
}

#[test]
fn plain_text_and_each_instruction_have_independent_sources() {
    let (frozen, body) = checked(&plain());
    check_sdk_types(&body);
    assert_eq!(
        frozen
            .source_map
            .resolve("/instructions")
            .unwrap()
            .source
            .as_str(),
        "sys-1"
    );
    assert_eq!(
        frozen
            .source_map
            .resolve("/input/0")
            .unwrap()
            .source
            .as_str(),
        "sys-2"
    );
    insta::assert_json_snapshot!("responses_text", body);
}

#[test]
fn functions_and_tool_choice() {
    let (_, body) = checked(&tool_request());
    let _: sdk::CreateResponse = serde_json::from_value(body.clone()).unwrap();
    insta::assert_json_snapshot!("responses_tools", body);
}

#[test]
fn parallel_calls_and_reversed_results_keep_their_ids_and_source_blocks() {
    let mut r = tool_request();
    r.items.push(RequestItem::new(
        "calls",
        Item::assistant(vec![
            ContentBlock::text("Reading."),
            call("b", "b.rs"),
            call("a", "a.rs"),
        ]),
    ));
    r.items.push(RequestItem::new(
        "results",
        Item::user(vec![
            result("a", "first"),
            result("b", "second"),
            ContentBlock::text("What changed?"),
        ]),
    ));
    let (frozen, body) = checked(&r);
    check_sdk_types(&body);
    assert_eq!(
        frozen.source_map.resolve("/input/2").unwrap().block,
        Some(1)
    );
    assert_eq!(
        frozen
            .source_map
            .resolve("/input/4")
            .unwrap()
            .source
            .as_str(),
        "results"
    );
    insta::assert_json_snapshot!("responses_parallel", body);
}

/// The built-in adapter, an Azure deployment and an Open Responses server.
fn responses_adapters() -> [AdapterInfo; 3] {
    [
        adapter_info(),
        AdapterInfo::new("azure.resource.deployment", "1"),
        AdapterInfo::new("lab", "1"),
    ]
}

#[test]
fn only_an_assistant_message_holds_output_text() {
    let mut r = base();
    r.items = vec![
        RequestItem::new("q", Item::text(Role::User, "Question.")),
        RequestItem::new(
            "a",
            Item::assistant(vec![
                ContentBlock::text("First part."),
                ContentBlock::text("Second part."),
            ]),
        ),
        RequestItem::new("s", Item::text(Role::System, "Notice.")),
    ];
    for adapter in responses_adapters() {
        let frozen = lower_for(&r, adapter.clone(), false).unwrap();
        let body: Value = serde_json::from_slice(&frozen.body).unwrap();
        assert_eq!(
            body["input"],
            json!([
                {"type":"message","role":"user","content":[
                    {"type":"input_text","text":"Question."}]},
                {"type":"message","role":"assistant","content":[
                    {"type":"output_text","text":"First part."},
                    {"type":"output_text","text":"Second part."}]},
                {"type":"message","role":"system","content":[
                    {"type":"input_text","text":"Notice."}]},
            ]),
            "{adapter:?}"
        );
        // Each block of the answer keeps its own source.
        let second = frozen.source_map.resolve("/input/1/content/1").unwrap();
        assert_eq!((second.source.as_str(), second.block), ("a", Some(1)));
        assert_eq!(frozen.transformations, []);
    }
}

/// Text from an answer of `provider`, with the phase of its message.
fn phased(provider: &BindingNamespace, phase: &str, text: &str) -> ContentBlock {
    TextBlock {
        native: Some(crate::wire::phase_payload(provider.clone(), phase)),
        ..TextBlock::new(text)
    }
    .into()
}

#[test]
fn a_phase_labels_its_own_message_and_goes_only_to_the_provider_that_sent_it() {
    let text = |text: &str| json!({"type":"output_text","text":text});
    let sent = |phase: Option<&str>, content: &[Value]| {
        let mut message = json!({"type":"message","role":"assistant","content":content});
        if let Some(phase) = phase {
            message["phase"] = json!(phase);
        }
        message
    };
    for from in responses_adapters() {
        let provider = BindingNamespace::for_adapter(&from.id);
        let answer = Item::assistant(vec![
            phased(&provider, "commentary", "One."),
            phased(&provider, "commentary", "Two."),
            phased(&provider, "final_answer", "Three."),
            ContentBlock::text("Four."),
        ]);
        // A copy keeps its text, and so the label of the text.
        for item in [
            RequestItem::new("a", answer.clone()),
            RequestItem::copy("a", answer),
        ] {
            let mut r = base();
            r.items.push(item);
            for to in responses_adapters() {
                let frozen = lower_for(&r, to.clone(), false).unwrap();
                let body: Value = serde_json::from_slice(&frozen.body).unwrap();
                let whole = [text("One."), text("Two."), text("Three."), text("Four.")];
                let (expected, third) = if from == to {
                    let labeled = json!([
                        sent(Some("commentary"), &whole[..2]),
                        sent(Some("final_answer"), &whole[2..3]),
                        sent(None, &whole[3..]),
                    ]);
                    (labeled, "/input/1/content/0")
                } else {
                    (json!([sent(None, &whole)]), "/input/0/content/2")
                };
                assert_eq!(body["input"], expected, "{from:?} to {to:?}");
                assert_eq!(frozen.source_map.resolve(third).unwrap().block, Some(2));
                assert_eq!(frozen.unaccounted_sources(&r).len(), 0);
                // The text is whole without the label, so nothing was lost.
                assert_eq!(frozen.transformations, []);
            }
        }
    }
}

#[test]
fn only_an_assistant_message_has_a_phase_and_the_sdk_reads_it() {
    let labeled = phased(&OPENAI_NAMESPACE, "commentary", "Looking.");
    let mut r = base();
    r.items = vec![
        RequestItem::new("q", Item::user(vec![labeled.clone()])),
        RequestItem::new("a", Item::assistant(vec![labeled])),
    ];
    let (_, body) = checked(&r);
    check_sdk_types(&body);
    assert_eq!(body["input"][0].get("phase"), None);
    let message: sdk::EasyInputMessage = serde_json::from_value(json!({
        "type":"message","role":"assistant","content":"Looking.","phase":body["input"][1]["phase"],
    }))
    .unwrap();
    assert_eq!(message.phase, Some(sdk::MessagePhase::Commentary));
}

#[test]
fn an_assistant_message_refuses_media_and_records_what_it_changes() {
    let mut cited = TextBlock::new("Cited.");
    cited.citations = serde_json::from_value(
        json!([{"target":{"kind":"url","url":"https://example.org/serde"}}]),
    )
    .unwrap();
    let notes = document(MediaSource::Text {
        media_type: MediaType::TEXT_PLAIN,
        text: "Notes.".into(),
    });
    for adapter in responses_adapters() {
        for media in [image("image/png"), document(inline("application/pdf"))] {
            let mut r = base();
            r.items.push(RequestItem::new(
                "a",
                Item::assistant(vec![ContentBlock::text("See this."), media]),
            ));
            let rejection = lower_for(&r, adapter.clone(), false).unwrap_err();
            assert!(
                matches!(
                    rejection,
                    Rejection::Element { ref at, block: Some(1), reason }
                        if at.as_str() == "a" && reason == "assistant history must be text"
                ),
                "{adapter:?}: {rejection:?}"
            );
        }

        let mut r = base();
        r.items.push(RequestItem::new(
            "a",
            Item::assistant(vec![ContentBlock::Text(cited.clone()), notes.clone()]),
        ));
        let frozen = lower_for(&r, adapter.clone(), false).unwrap();
        let body: Value = serde_json::from_slice(&frozen.body).unwrap();
        assert_eq!(
            body["input"][0]["content"],
            json!([
                {"type":"output_text","text":"Cited."},
                {"type":"output_text","text":"Notes."},
            ]),
            "{adapter:?}"
        );
        let change = |block, change| Transformation {
            source: "a".into(),
            block: Some(block),
            change,
        };
        assert_eq!(
            frozen.transformations,
            [
                change(
                    0,
                    Change::Omitted {
                        reason: "citations; the text was sent without them".into()
                    }
                ),
                change(
                    1,
                    Change::Converted {
                        reason: "lowered an inline text document to text".into()
                    }
                ),
            ]
        );
    }
}

#[test]
fn encrypted_reasoning_replays_in_place_and_is_omitted_for_incompatible_sources() {
    let mut r = tool_request();
    r.reasoning = Some(ReasoningControls {
        effort: Some(ReasoningEffort::High),
        summary: Some(ReasoningSummary::Concise),
        budget_tokens: None,
    });
    r.items.push(RequestItem::new(
        "assistant",
        Item::assistant(vec![
            ContentBlock::Reasoning(reasoning()),
            call("read-a", "a.rs"),
        ]),
    ));
    r.items.push(RequestItem::new(
        "answer",
        Item::user(vec![result("read-a", "data")]),
    ));
    let (_, body) = checked(&r);
    let _: sdk::CreateResponse = serde_json::from_value(body.clone()).unwrap();
    assert_eq!(body["input"][1]["encrypted_content"], "AA+/fixture==");
    insta::assert_json_snapshot!("responses_reasoning", body);
    r.items[1].provenance = Provenance::Copy;
    let (frozen, body) = checked(&r);
    assert_eq!(body["input"][1]["type"], "function_call");
    assert!(
        frozen
            .transformations
            .iter()
            .any(|c| c.block == Some(0) && c.change == Change::OmittedBound)
    );
    r.items[1].provenance = Provenance::Original;
    r.model = "different".into();
    let (frozen, body) = checked(&r);
    assert!(!body.to_string().contains("AA+/fixture"));
    assert_eq!(frozen.transformations[0].change, Change::OmittedBound);
}

#[test]
fn provider_native_items_and_multimodal_tool_failures_preserve_payloads() {
    let mut r = tool_request();
    let raw = json!({"type":"future_output","custom":[1,{"note":"verbatim"}]});
    r.items.push(RequestItem::new(
        "call",
        Item::assistant(vec![
            ContentBlock::Opaque(OpaqueBlock::new(OPENAI_NAMESPACE.clone(), raw.clone())),
            call("a", "image"),
        ]),
    ));
    r.items.push(RequestItem::new(
        "result",
        Item::user(vec![ContentBlock::ToolResult(ToolResultBlock::error(
            "a",
            vec![ContentBlock::Image(ImageBlock {
                source: MediaSource::File {
                    provider: OPENAI_NAMESPACE.clone(),
                    file_id: "file-x".into(),
                },
            })],
        ))]),
    ));
    let (frozen, body) = checked(&r);
    assert_eq!(body["input"][1], raw);
    assert_eq!(body["input"][3]["output"][1]["file_id"], "file-x");
    assert!(matches!(
        frozen.transformations[0].change,
        Change::Converted { .. }
    ));
}

#[test]
fn a_token_count_too_wide_for_the_api_is_rejected_not_truncated() {
    let mut r = plain();
    r.output.max_output_tokens = Some(BilledTokens::new(u32::MAX.into()));
    assert_eq!(checked(&r).1["max_output_tokens"], u32::MAX);
    for tokens in [u64::from(u32::MAX) + 1, u64::MAX].map(BilledTokens::new) {
        r.output.max_output_tokens = Some(tokens);
        let rejection = lower(&r).expect_err("does not fit the field");
        assert!(
            matches!(
                rejection,
                Rejection::TokensOutOfRange {
                    field: "max_output_tokens",
                    tokens: found,
                } if found == tokens
            ),
            "{rejection:?}"
        );
    }
    assert_eq!(
        lower(&r).expect_err("does not fit").to_string(),
        "max_output_tokens is 18446744073709551615 tokens, above the API's limit of 4294967295"
    );
    r.output.max_output_tokens = Some(BilledTokens::ZERO);
    assert!(matches!(lower(&r), Err(Rejection::Setting(..))));
}

#[test]
fn image_and_document_preserve_opaque_file_ids() {
    let id = " Ω:/7 ";
    let source = MediaSource::File {
        provider: OPENAI_NAMESPACE.clone(),
        file_id: id.into(),
    };
    let mut req = base();
    req.items.push(RequestItem::new(
        "media",
        Item::user(vec![
            ImageBlock {
                source: source.clone(),
            }
            .into(),
            DocumentBlock {
                source,
                title: None,
                context: None,
                enable_citations: false,
            }
            .into(),
        ]),
    ));
    let (_, body) = checked(&req);
    let parts = &body["input"][0]["content"];
    assert_eq!(parts[0]["file_id"], id);
    assert_eq!(parts[1]["file_id"], id);
}

fn inline(media_type: &str) -> MediaSource {
    // Read as recorded, so text that does not validate is kept.
    MediaSource::Base64 {
        media_type: MediaType::deserialize_recorded(Value::from(media_type)).unwrap(),
        data: "AA==".into(),
    }
}

fn image(media_type: &str) -> ContentBlock {
    ContentBlock::Image(ImageBlock {
        source: inline(media_type),
    })
}

fn document(source: MediaSource) -> ContentBlock {
    ContentBlock::Document(DocumentBlock {
        source,
        title: None,
        context: None,
        enable_citations: false,
    })
}

#[test]
fn inline_media_types_match_ignoring_case_and_parameters_and_keep_their_text() {
    let mut r = base();
    r.items.push(RequestItem::new(
        "media",
        Item::user(vec![
            image("Image/PNG; x=y"),
            document(inline("application/PDF")),
            document(inline("Text/Plain; charset=utf-8")),
        ]),
    ));
    let (_, body) = checked(&r);
    let content = &body["input"][0]["content"];
    assert_eq!(content[0]["image_url"], "data:Image/PNG; x=y;base64,AA==");
    assert_eq!(content[1]["file_data"], "data:application/PDF;base64,AA==");
    assert_eq!(content[1]["filename"], "document.pdf");
    assert_eq!(content[2]["filename"], "document.txt");

    for block in [
        image("png"),
        image("text/plain"),
        document(inline("application/x-pdf")),
    ] {
        let mut r = base();
        r.items
            .push(RequestItem::new("media", Item::user(vec![block])));
        assert!(
            matches!(lower(&r), Err(Rejection::Element { at, block: Some(0), .. }) if at.as_str() == "media")
        );
    }
}

#[test]
fn bundled_media_inputs_match_the_client_and_keep_unknown_models_permissive() {
    let client = OpenAiClient::new().unwrap();
    for (id, pdf, reasoning) in [
        ("gpt-5", false, true),
        ("gpt-4o-mini", true, false),
        ("fixture-model", true, true),
    ] {
        let mut request = CanonicalRequest::new(id);
        let caps = client.capabilities(&request.model);
        assert_eq!(
            (caps.images, caps.documents, caps.reasoning),
            (true, pdf, reasoning),
            "{id}"
        );
        request.items.push(RequestItem::new(
            "media",
            Item::user(vec![
                image("image/png"),
                document(inline("application/pdf")),
            ]),
        ));
        if pdf {
            assert_eq!(
                client.lower(&request).unwrap().body,
                checked(&request).0.body
            );
        } else {
            let err = lower(&request).unwrap_err();
            assert!(
                matches!(err, Rejection::Element { ref at, block: Some(1), reason }
                if at.as_str() == "media" && reason.contains("PDF")),
                "{err}"
            );
        }
    }
}

fn media_catalog(input: Modality) -> Arc<Catalog> {
    let catalog = bundled_catalog().unwrap();
    let mut model = catalog.get(ProviderId::OPENAI, "gpt-5").unwrap().clone();
    model.modalities.input = vec![Modality::Text, input];
    Arc::new(Catalog::new(None, [model]).unwrap())
}

fn media_request(block: ContentBlock, nested: bool) -> CanonicalRequest {
    let mut req = CanonicalRequest::new("gpt-5");
    let input = if nested {
        req.items.push(RequestItem::new(
            "call",
            Item::assistant(vec![call("a", "manual")]),
        ));
        ToolResultBlock::new("a", vec![block]).into()
    } else {
        block
    };
    req.items
        .push(RequestItem::new("answer", Item::user(vec![input])));
    req
}

fn media_part(body: &Value, nested: bool) -> &Value {
    if nested {
        &body["input"][1]["output"][0]
    } else {
        &body["input"][0]["content"][0]
    }
}

#[test]
fn catalog_media_checks_apply_to_messages_and_tool_results_before_freezing() {
    let client = OpenAiClient::new().unwrap();
    let image = image("IMAGE/png; x=y");
    let pdf = document(inline("Application/PDF; x=y"));
    let image_file = ContentBlock::Document(DocumentBlock {
        source: inline("Image/PNG; x=y"),
        title: Some("private.png".into()),
        context: None,
        enable_citations: false,
    });
    for (input, allowed, rejected, reason, kind) in [
        (Modality::Image, &image, &pdf, "PDF", "input_image"),
        (Modality::Pdf, &pdf, &image, "image", "input_file"),
    ] {
        let replacement = media_catalog(input);
        let adapter = client.clone().with_catalog(Arc::clone(&replacement));
        let caps = adapter.capabilities(&"gpt-5".into());
        assert_eq!(
            (caps.images, caps.documents),
            (kind == "input_image", kind == "input_file")
        );
        // A filename makes an image representable as input_file. Both
        // ordinary messages and function outputs still carry image bytes.
        let image_files = [false, true].map(|nested| {
            let file = media_request(image_file.clone(), nested);
            let compatible = lower_for(&file, AdapterInfo::new("lab", "1"), false).unwrap();
            let body: Value = serde_json::from_slice(&compatible.body).unwrap();
            assert!(body.to_string().contains("data:Image/PNG; x=y;base64,AA=="));
            match adapter.lower(&file) {
                Ok(_) => true,
                Err(error) => {
                    assert!(error.to_string().contains("image input"), "{error}");
                    assert!(!error.to_string().contains("private.png"));
                    false
                }
            }
        });
        assert_eq!(image_files, [caps.images; 2]);
        for nested in [false, true] {
            let canonical = media_request(allowed.clone(), nested);
            let frozen = adapter.lower(&canonical).unwrap();
            assert_eq!(
                frozen,
                lower_with_catalog(&canonical, &replacement).unwrap()
            );
            let wire: Value = serde_json::from_slice(&frozen.body).unwrap();
            assert_eq!(media_part(&wire, nested)["type"], kind);
            let error = adapter
                .lower(&media_request(rejected.clone(), nested))
                .unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
            let text = document(MediaSource::Text {
                media_type: MediaType::TEXT_PLAIN,
                text: "the plain text".into(),
            });
            let text_wire = adapter.lower(&media_request(text, nested)).unwrap();
            let body: Value = serde_json::from_slice(&text_wire.body).unwrap();
            assert!(body.to_string().contains("the plain text"));
            assert!(!body.to_string().contains("input_file"));

            if kind == "input_file" {
                // The bundled gpt-5 does not accept new PDF inputs. Its
                // transport must still build the exact previously frozen body.
                assert!(client.lower(&canonical).is_err());
                let http = client.build_request(&frozen, &Credentials::None).unwrap();
                assert_eq!(http.body().unwrap().as_bytes(), Some(frozen.body.as_ref()));
            }
        }
    }
}

#[test]
fn image_urls_and_file_ids_require_image_input_in_messages_and_tool_results() {
    let client = OpenAiClient::new()
        .unwrap()
        .with_catalog(media_catalog(Modality::Pdf));
    let url = "https://example.org/chart.png";
    let file_id = "file-chart";
    for (source, field, value) in [
        (MediaSource::Url { url: url.into() }, "image_url", url),
        (
            MediaSource::File {
                provider: OPENAI_NAMESPACE.clone(),
                file_id: file_id.into(),
            },
            "file_id",
            file_id,
        ),
    ] {
        let image = ContentBlock::Image(ImageBlock { source });
        for nested in [false, true] {
            let request = media_request(image.clone(), nested);
            let (_, allowed) = checked(&request);
            assert_eq!(media_part(&allowed, nested)[field], value);
            let error = client.lower(&request).unwrap_err();
            assert!(
                error.to_string().contains("image input"),
                "{field}, nested={nested}: {error}"
            );
        }
    }
}

#[tokio::test]
async fn a_frozen_v1_tool_pdf_survives_a_catalog_change_on_the_wire() {
    use futures::TryStreamExt;
    use tokio_util::sync::CancellationToken;
    use verona_provider::http::{HttpClient, HttpConfig, ProxyConfig};
    use wiremock::matchers::{body_bytes, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Captured from lower() at 592e7cfc before native media checks (#1048).
    // Version 2 changed only the text of assistant messages (#1260), and
    // version 3 only those that had a phase (#1268).
    const V1_BODY: &str = concat!(
        r#"{"model":"gpt-5","stream":true,"store":false,"include":["reasoning.encrypted_content"],"#,
        r#""input":[{"arguments":"{\"path\":\"manual\"}","call_id":"a","name":"read","#,
        r#""type":"function_call"},{"call_id":"a","output":[{"file_data":"data:Application/PDF; x=y;base64,AA==","#,
        r#""filename":"document.pdf","type":"input_file"}],"type":"function_call_output"}]}"#,
    );
    let request = media_request(document(inline("Application/PDF; x=y")), true);
    let frozen = lower_with_catalog(&request, &media_catalog(Modality::Pdf)).unwrap();
    assert_eq!(
        frozen.adapter,
        AdapterInfo::new(OPENAI_ADAPTER.clone(), "3")
    );
    assert_eq!(frozen.headers, []);
    assert_eq!(std::str::from_utf8(&frozen.body).unwrap(), V1_BODY);

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(body_bytes(V1_BODY.as_bytes()))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                include_str!("../../tests/fixtures/stream/snapshot-only.sse"),
                "\n\n"
            ),
            "text/event-stream",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let http = HttpClient::new(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .unwrap();
    let client = OpenAiClient::with_http(http)
        .unwrap()
        .with_catalog(media_catalog(Modality::Image))
        .with_base_url(&server.uri())
        .unwrap();
    let error = client.lower(&request).unwrap_err();
    assert!(error.to_string().contains("PDF input"), "{error}");
    client
        .stream(frozen, Credentials::None, CancellationToken::new())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
}

#[test]
fn omitting_pdf_input_does_not_exclude_other_or_untyped_files() {
    let mut request = CanonicalRequest::new("gpt-5");
    request.items.push(RequestItem::new(
        "files",
        Item::user(vec![
            document(inline("text/plain")),
            document(MediaSource::Url {
                url: "https://example.org/report.pdf".into(),
            }),
            document(MediaSource::File {
                provider: OPENAI_NAMESPACE.clone(),
                file_id: "file-report".into(),
            }),
        ]),
    ));
    let (_, body) = checked(&request);
    let parts = &body["input"][0]["content"];
    assert_eq!(parts[0]["filename"], "document.txt");
    assert_eq!(parts[1]["file_url"], "https://example.org/report.pdf");
    assert_eq!(parts[2]["file_id"], "file-report");
}

#[test]
fn validation_rejects_orphan_results_control_conflicts_and_unrepresentable_content() {
    let mut r = plain();
    r.items.push(RequestItem::new(
        "orphan",
        Item::user(vec![result("missing", "output")]),
    ));
    assert!(matches!(lower(&r), Err(Rejection::Protocol(_))));
    let mut r = plain();
    for key in ["input", "store", "previous_response_id", "authorization"] {
        r.extras.insert(
            OPENAI_NAMESPACE.clone(),
            Map::from_iter([(key.into(), json!("overridden"))]),
        );
        assert!(matches!(lower(&r), Err(Rejection::Setting(..))));
    }
    r.extras.insert(
        OPENAI_NAMESPACE.clone(),
        Map::from_iter([("temperature".into(), json!("wrong"))]),
    );
    // The text names the setting and does not quote its value (#1440).
    let error = lower(&r).unwrap_err();
    assert_eq!(
        error.to_string(),
        "unsupported Responses setting: the value of temperature is not valid"
    );
    r.extras.insert(
        OPENAI_NAMESPACE.clone(),
        Map::from_iter([("metadata".into(), json!({"fixture":"yes"}))]),
    );
    let (_, body) = checked(&r);
    assert_eq!(body["metadata"]["fixture"], "yes");
    r.items.push(RequestItem::new(
        "image",
        Item::user(vec![ContentBlock::Image(ImageBlock {
            source: MediaSource::File {
                provider: "foreign".into(),
                file_id: "unreadable".into(),
            },
        })]),
    ));
    assert!(
        matches!(lower(&r),Err(Rejection::Element{at,block:Some(0),..}) if at.as_str()=="image")
    );
}

proptest! {
    #[test]
    fn arbitrary_parallel_calls_resolve_to_original_positions(
        paths in prop::collection::vec(".{0,42}",1..13),
        reversed in any::<bool>(),
    ) {
        let mut r=tool_request();
        let calls=paths.iter().enumerate().map(|(i,p)|call(&format!("call{i}"),p)).collect();
        let mut results:Vec<_>=paths.iter().enumerate().map(|(i,p)|result(&format!("call{i}"),p)).collect();
        if reversed {results.reverse();}
        r.items.push(RequestItem::new("calls",Item::assistant(calls)));
        r.items.push(RequestItem::new("results",Item::user(results)));
        let (frozen,body)=checked(&r);
        for (i,path) in paths.iter().enumerate(){
            let arguments=body["input"][1+i]["arguments"].as_str().unwrap();
            prop_assert_eq!(serde_json::from_str::<Value>(arguments).unwrap(),json!({"path":path}));
            let result_index=if reversed {paths.len()-1-i}else{i};
            let ptr=format!("/input/{}",1+paths.len()+result_index);
            prop_assert_eq!(frozen.source_map.resolve(&ptr).unwrap().block,Some(result_index));
            prop_assert_eq!(&body.pointer(&ptr).unwrap()["call_id"],&json!(format!("call{i}")));
        }
    }
}

#[test]
fn forced_hosted_tool_selects_the_native_type() {
    let mut r = plain();
    r.preamble.tools.push(ToolDefinition {
        source: "search-tool".into(),
        spec: ToolSpec::Native {
            provider: OPENAI_NAMESPACE.clone(),
            name: "search-docs".into(),
            definition: json!({"type":"file_search","vector_store_ids":["vs_fixture"]}),
        },
        cache_breakpoint: None,
    });
    r.tool_choice = ToolChoice::Tool {
        name: "search-docs".into(),
    };
    let (_, body) = checked(&r);
    assert_eq!(body["tool_choice"], json!({"type":"file_search"}));
}

#[test]
fn copies_preserve_unbound_native_items_and_omit_only_bound_data() {
    let mut r = base();
    let raw = json!({"type":"new_output","data":[42]});
    let mut bound = OpaqueBlock::new(OPENAI_NAMESPACE.clone(), json!({"type":"bound_output"}));
    bound.binding = Some(ProviderBinding::model(
        OPENAI_NAMESPACE.clone(),
        "fixture-model",
    ));
    let unbound = OpaqueBlock {
        provider: OPENAI_NAMESPACE.clone(),
        raw: raw.clone(),
        binding: None,
    };
    r.items.push(RequestItem::copy(
        "copied",
        Item::assistant(vec![
            ContentBlock::Opaque(unbound),
            ContentBlock::Opaque(bound),
        ]),
    ));
    let (frozen, body) = checked(&r);
    assert_eq!(body["input"], json!([raw]));
    assert_eq!(frozen.transformations.len(), 1);
    assert_eq!(frozen.transformations[0].block, Some(1));
    assert_eq!(frozen.transformations[0].change, Change::OmittedBound);
    assert_eq!(
        frozen.source_map.resolve("/input/0").unwrap().block,
        Some(0)
    );
}

/// A search that `provider` ran, and a sentence that cites it.
fn cited_search(provider: &BindingNamespace) -> Vec<ContentBlock> {
    let citation = json!({"target":{"kind":"url","url":"https://example.org/serde"}});
    serde_json::from_value(json!([
        {"type":"server_tool_call","provider":provider,"id":"s1","name":"web_search","input":{}},
        {"type":"server_tool_result","provider":provider,"call_id":"s1",
            "result_type":"web_search_tool_result","content":[{"title":"Serde"}]},
        {"type":"text","text":"Serde is a framework.","citations":[citation]},
    ]))
    .expect("recorded search")
}

#[test]
fn another_providers_search_is_omitted_and_the_text_that_cites_it_stays() {
    let anthropic = &*verona_types::ANTHROPIC_NAMESPACE;
    let mut only_search = cited_search(anthropic);
    only_search.pop();
    let mut answer = cited_search(anthropic);
    answer.push(call("c1", "serde.md"));
    let mut r = base();
    r.items = vec![
        RequestItem::new("q1", Item::text(Role::User, "What is Serde?")),
        RequestItem::new("a1", Item::assistant(only_search)),
        RequestItem::new("q2", Item::text(Role::User, "Go on.")),
        RequestItem::new("a2", Item::assistant(answer)),
        RequestItem::new("r2", Item::user(vec![result("c1", "notes")])),
    ];
    let (frozen, body) = checked(&r);
    let message = |role: &str, kind: &str, text: &str| json!({"type":"message","role":role,"content":[{"type":kind,"text":text}]});
    let input = body["input"].as_array().unwrap();
    // `a1` held nothing else, so it leaves no empty message behind.
    assert_eq!(
        input[..3],
        [
            message("user", "input_text", "What is Serde?"),
            message("user", "input_text", "Go on."),
            message("assistant", "output_text", "Serde is a framework."),
        ]
    );
    assert_eq!(input[3]["type"], "function_call");
    assert_eq!(input[4]["type"], "function_call_output");
    assert_eq!(input.len(), 5);
    let omitted = |source: &str, block, reason: &str| Transformation {
        source: source.into(),
        block: Some(block),
        change: Change::Omitted {
            reason: reason.into(),
        },
    };
    let call = "anthropic server tool call; only that provider can read it";
    let found = "anthropic server tool result; only that provider can read it";
    let citations = "citations; the text was sent without them";
    let omissions = [
        omitted("a1", 0, call),
        omitted("a1", 1, found),
        omitted("a2", 0, call),
        omitted("a2", 1, found),
        omitted("a2", 2, citations),
    ];
    assert_eq!(frozen.transformations, omissions);

    // Azure and Open Responses lower through the same function.
    let lab = lower_for(&r, AdapterInfo::new("lab", "1"), false).unwrap();
    assert_eq!(lab.transformations, omissions);
}

#[test]
fn a_server_tool_block_of_the_target_provider_is_an_error() {
    for (provider, adapter) in [
        (&*OPENAI_NAMESPACE, adapter_info()),
        (&"lab".into(), AdapterInfo::new("lab", "1")),
    ] {
        for block in cited_search(provider).drain(..2) {
            let mut r = base();
            r.items
                .push(RequestItem::new("a", Item::assistant(vec![block])));
            assert!(matches!(
                lower_for(&r, adapter.clone(), true),
                Err(Rejection::Element { block: Some(0), reason, .. })
                    if reason == "native server tool needs its original Responses item"
            ));
        }
    }
}

#[test]
fn structured_responses_preserve_verbosity_and_fall_back_for_unsupported_shapes() {
    let mut request = plain();
    let extras = request.extras.entry("openai".into()).or_default();
    extras.insert("text".into(), json!({"verbosity":"low"}));
    request.output_schema =
        Some(json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}));
    let (_, body) = checked(&request);
    assert_eq!(
        body["text"],
        json!({"verbosity":"low","format":{"type":"json_schema","name":"verona_result","strict":true,
        "schema":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"],"additionalProperties":false}}})
    );
    request.extras.get_mut("openai").unwrap()["text"]["format"] = json!({"type":"text"});
    assert!(
        lower(&request)
            .unwrap_err()
            .to_string()
            .contains("text.format")
    );
    request.extras.clear();
    for schema in [
        json!({"type":"integer"}),
        json!({"type":"object","properties":{"optional":{"type":"boolean"}}}),
    ] {
        request.output_schema = Some(schema);
        assert!(checked(&request).1.get("text").is_none());
    }
}

#[test]
fn nonreasoning_catalog_models_omit_replay_and_reject_active_controls() {
    let mut req = CanonicalRequest::new("gpt-4.1");
    let block = ReasoningBlock {
        encrypted: Some("opaque".into()),
        binding: Some(ProviderBinding::provider(OPENAI_NAMESPACE.clone())),
        ..Default::default()
    };
    req.items.push(RequestItem::new(
        "a",
        Item::assistant(vec![block.into(), ContentBlock::text("Visible")]),
    ));
    let (frozen, wire) = checked(&req);
    assert!(wire.get("include").is_none());
    assert!(wire.get("reasoning").is_none());
    assert!(!wire.to_string().contains("opaque"));
    assert_eq!(frozen.transformations.len(), 1);
    for controls in [
        ReasoningControls {
            effort: Some(ReasoningEffort::High),
            ..Default::default()
        },
        ReasoningControls {
            summary: Some(ReasoningSummary::Auto),
            ..Default::default()
        },
    ] {
        req.reasoning = Some(controls);
        assert!(
            matches!(lower(&req),Err(Rejection::Setting(message)) if message.contains("does not support reasoning"))
        );
    }
    req.reasoning = Some(ReasoningControls {
        effort: Some(ReasoningEffort::None),
        summary: Some(ReasoningSummary::Omitted),
        ..Default::default()
    });
    assert!(checked(&req).1.get("reasoning").is_none());
}

#[test]
fn authoritative_native_item_must_belong_to_the_bound_reasoning() {
    let mut req = CanonicalRequest::new("gpt-6.2-astra");
    for (provider, raw) in [
        (
            "other",
            json!({"type":"reasoning","encrypted_content":"cipher","id":"rs"}),
        ),
        (
            OPENAI_NAMESPACE.as_str(),
            json!({"type":"message","encrypted_content":"cipher","id":"rs"}),
        ),
        (
            OPENAI_NAMESPACE.as_str(),
            json!({"type":"reasoning","encrypted_content":"changed","id":"rs"}),
        ),
        (
            OPENAI_NAMESPACE.as_str(),
            json!({"type":"reasoning","encrypted_content":"cipher","id":"other"}),
        ),
        (
            OPENAI_NAMESPACE.as_str(),
            json!({"type":"reasoning","encrypted_content":"cipher"}),
        ),
    ] {
        let block = ReasoningBlock {
            encrypted: Some("cipher".into()),
            item_id: Some("rs".into()),
            native: Some(verona_content::block::NativePayload {
                provider: provider.into(),
                value: raw,
            }),
            binding: Some(ProviderBinding::provider(OPENAI_NAMESPACE.clone())),
            ..Default::default()
        };
        req.items = vec![RequestItem::new("a", Item::assistant(vec![block.into()]))];
        assert!(matches!(lower(&req), Err(Rejection::Element { .. })));
    }
}

proptest! {
    #[test]
    fn persisted_reasoning_replays_unknown_native_metadata(
        extension in prop::collection::btree_map(".{0,12}", prop::collection::vec(".{0,24}", 0..5), 0..5),
        ciphertext in "[A-Za-z0-9+/=]{1,64}",
    ) {
        let raw = json!({"type":"reasoning","id":"rs","summary":[],"encrypted_content":ciphertext,"metadata":extension});
        let reasoning = ReasoningBlock {
            item_id: Some("rs".into()),
            encrypted: Some(ciphertext),
            binding: Some(ProviderBinding::provider(OPENAI_NAMESPACE.clone())),
            native: Some(verona_content::block::NativePayload {provider: OPENAI_NAMESPACE.clone(), value: raw.clone()}),
            ..Default::default()
        };
        let bytes = serde_json::to_vec(&Item::assistant(vec![reasoning.into()])).unwrap();
        let mut req = base();
        req.items.push(RequestItem::new("a", serde_json::from_slice(&bytes).unwrap()));
        let (_, body) = checked(&req);
        prop_assert_eq!(&body["input"][0], &raw);
    }
}
