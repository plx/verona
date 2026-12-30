//! Replay two native Gemini streams through the production adapter (#158).
//! Synthetic tool exchange. No remote account, captured user data or live key.

#![cfg(test)]

use futures::{StreamExt, TryStreamExt};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_catalog::model::{Catalog, Modality};
use verona_content::{
    block::{
        Citation, CitationTarget, ContentBlock, DocumentBlock, ImageBlock, MediaSource,
        NativePayload, ServerToolCallBlock, ServerToolResultBlock, TextBlock, ToolCallBlock,
        ToolResultBlock,
    },
    item::{Item, Role},
};
use verona_provider::{
    adapter::{AdapterInfo, Change, Credentials, LoweredRequest, ProviderAdapter},
    error::{ErrorDetail, LowerError, ProviderError},
    event::{DecodedResponse, ResponseAccumulator, StopReason},
    http::{HttpConfig, ProxyConfig},
    request::{
        CanonicalRequest, Provenance, ReasoningControls, RequestItem, SystemBlock, ToolChoice,
        ToolDefinition,
    },
};
use verona_provider_compat::gemini::{self, GeminiClient};
use verona_types::secret::Secret;
use verona_types::{BilledTokens, MediaType, ReasoningEffort};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path, query_param},
};

const READ: &str = concat!(include_str!("fixtures/gemini/read.sse"), "\n");
const ANSWER: &str = concat!(include_str!("fixtures/gemini/answer.sse"), "\n");
const MODEL: &str = "gemini-4-carbon";

fn client(server: &MockServer) -> GeminiClient {
    GeminiClient::with_config(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .expect("loopback HTTP client")
    .with_base_url(&format!("{}/v1beta/", server.uri()))
    .expect("loopback API root")
}

fn key() -> Credentials {
    Credentials::ApiKey(Secret::new("fake-key-only"))
}

fn question() -> CanonicalRequest {
    let mut req = CanonicalRequest::new(MODEL);
    req.preamble
        .system
        .push(SystemBlock::new("instructions", "Use tools."));
    req.preamble.tools.push(ToolDefinition::function(
        "declaration",
        "read",
        "Read a file",
        json!({
            "type":"object","properties":{"path":{"type":"string"}},"required":["path"]
        }),
    ));
    req.items.push(RequestItem::new(
        "question",
        Item::text(Role::User, "Read greeting.txt."),
    ));
    req.reasoning = Some(ReasoningControls {
        effort: Some(ReasoningEffort::High),
        ..Default::default()
    });
    req.output.max_output_tokens = Some(BilledTokens::new(768));
    req.tool_choice = ToolChoice::Tool {
        name: "read".into(),
    };
    req
}

fn lower(adapter: &GeminiClient, request: &CanonicalRequest) -> (LoweredRequest, Value) {
    let prepared = adapter.lower(request).expect("lower recorded input");
    assert_eq!(prepared.unaccounted_sources(request).len(), 0);
    let body: Value = serde_json::from_slice(&prepared.body).expect("frozen JSON");
    assert!(
        prepared
            .source_map
            .mappings()
            .iter()
            .all(|entry| body.pointer(&entry.pointer).is_some())
    );
    (prepared, body)
}

async fn answer(
    adapter: &GeminiClient,
    request: LoweredRequest,
) -> Result<DecodedResponse, ProviderError> {
    let mut response = ResponseAccumulator::new();
    let mut stream = adapter.stream(request, key(), CancellationToken::new());
    while let Some(event) = stream.try_next().await? {
        response.apply(&event).expect("canonical event sequence");
    }
    Ok(response.finish())
}

fn assert_first_request(prepared: &LoweredRequest, body: &Value) {
    assert_eq!(
        body["generationConfig"],
        json!({"thinkingConfig":{"thinkingLevel":"high"},"maxOutputTokens":768})
    );
    assert_eq!(
        body["toolConfig"]["functionCallingConfig"],
        json!({"mode":"ANY","allowedFunctionNames":["read"]})
    );
    assert_eq!(
        body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["required"],
        json!(["path"])
    );
    assert_eq!(body["systemInstruction"]["parts"][0]["text"], "Use tools.");
    assert!(!format!("{prepared:?}").contains("fake-key-only"));
}

async fn recorded_exchange() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-4-carbon:streamGenerateContent"))
        .and(header("x-goog-api-key", "fake-key-only"))
        .and(query_param("alt", "sse"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = req.body_json().expect("Gemini JSON request");
            let stream = if body["contents"].as_array().expect("conversation").len() == 1 {
                READ
            } else {
                ANSWER
            };
            ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
        })
        .expect(2)
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn native_tool_exchange_replays_only_bound_originals_and_exact_frozen_bytes() {
    let server = recorded_exchange().await;
    let adapter = client(&server);
    let mut request = question();
    let (prepared, body) = lower(&adapter, &request);
    assert_first_request(&prepared, &body);
    let first = answer(&adapter, prepared.clone()).await.unwrap();
    assert_eq!(first.stop, Some(StopReason::ToolUse));
    assert_eq!(first.usage.input_tokens, Some(BilledTokens::new(81)));
    assert_eq!(first.usage.total_input_tokens(), BilledTokens::new(105));
    assert_eq!(first.usage.output_tokens, Some(BilledTokens::new(25)));
    assert_eq!(first.usage.reasoning_tokens, Some(BilledTokens::new(6)));
    assert_eq!(
        first
            .blocks
            .iter()
            .map(ContentBlock::kind)
            .collect::<Vec<_>>(),
        ["reasoning", "tool_call", "reasoning"]
    );
    assert!(first.blocks[0].is_provider_bound() && first.blocks[2].is_provider_bound());
    assert!(!first.blocks[1].is_provider_bound());
    // Round trip the canonical output before preparing the next request.
    let stored = serde_json::to_vec(&first.blocks).unwrap();
    request.items.push(RequestItem::new(
        "answer",
        Item::assistant(serde_json::from_slice(&stored).unwrap()),
    ));
    request.items.push(RequestItem::new(
        "file",
        Item::user(vec![
            ToolResultBlock::new("read-01", vec![ContentBlock::text("Hello, Vérona!")]).into(),
        ]),
    ));
    request.tool_choice = ToolChoice::Auto;
    let (next, body) = lower(&adapter, &request);
    let call = &body["contents"][1]["parts"][1];
    assert_eq!(
        *call,
        json!({
            "functionCall":{"id":"read-01","name":"read","args":{"path":"greeting.txt"}},
            "thoughtSignature":"c2lnbmF0dXJlLTE=",
        })
    );
    assert_eq!(
        body["contents"][2]["parts"][0]["functionResponse"],
        json!({
            "id":"read-01","name":"read","response":{"output":"Hello, Vérona!"}
        })
    );
    let final_answer = answer(&adapter, next.clone()).await.unwrap();
    assert_eq!(final_answer.stop, Some(StopReason::EndTurn));
    assert_eq!(final_answer.blocks[0], ContentBlock::text("Hello, Vérona!"));
    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent[0].body, prepared.body);
    assert_eq!(sent[1].body, next.body);
    for copy in [true, false] {
        let mut changed = request.clone();
        if copy {
            changed.items[1].provenance = Provenance::Copy;
        } else {
            changed.model = "gemini-4-neon".into();
        }
        let (filtered, body) = lower(&adapter, &changed);
        assert_eq!(
            filtered
                .transformations
                .iter()
                .filter(|t| t.change == Change::OmittedBound)
                .count(),
            2
        );
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"],
            call["functionCall"]
        );
        assert!(!body.to_string().contains("thoughtSignature"));
    }
    request.items.push(RequestItem::new(
        "reply",
        Item::assistant(final_answer.blocks),
    ));
    request.items.push(RequestItem::new(
        "followup",
        Item::text(Role::User, "Thanks."),
    ));
    let (_, replayed) = lower(&adapter, &request);
    assert_eq!(
        replayed["contents"][3]["parts"][1],
        json!({"text":"","thoughtSignature":"c2lnbmF0dXJlLTI="})
    );
}

#[tokio::test]
async fn http_and_stream_errors_retain_retry_metadata_without_echoing_provider_text() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "3")
                .set_body_json(
                    json!({"error":{"status":"RESOURCE_EXHAUSTED","message":"fake-key-only"}}),
                ),
        )
        .expect(1)
        .mount(&server)
        .await;
    let adapter = client(&server);
    let error = answer(&adapter, adapter.lower(&question()).unwrap())
        .await
        .unwrap_err();
    assert!(matches!(error, ProviderError::RateLimited { .. }));
    assert_eq!(error.retry_after(), Some(std::time::Duration::from_secs(3)));
    assert!(!format!("{error:?}").contains("fake-key-only"));
    server.reset().await;
    let failed = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"partial\"}]}}]}\n\ndata: {\"error\":{\"code\":503,\"status\":\"UNAVAILABLE\"}}\n\n";
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(failed, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let error = answer(&adapter, adapter.lower(&question()).unwrap())
        .await
        .unwrap_err();
    let ProviderError::StreamInterrupted { cause, decoded } = error else {
        panic!("lost partial output")
    };
    assert!(matches!(*cause, ProviderError::Overloaded { .. }));
    assert_eq!(decoded.blocks, [ContentBlock::text("partial")]);
}

#[tokio::test]
async fn invalid_requests_and_cancellation_never_reach_the_server() {
    let server = MockServer::start().await;
    let adapter = client(&server);
    let req = question();
    let prepared = adapter.lower(&req).unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        adapter.stream(prepared.clone(), key(), cancel).next().await,
        Some(Err(ProviderError::Cancelled))
    ));
    assert!(matches!(
        adapter
            .stream(
                prepared.clone(),
                Credentials::None,
                CancellationToken::new()
            )
            .next()
            .await,
        Some(Err(ProviderError::Auth(_)))
    ));
    for (unusable, reason) in [
        ("private\nkey", "failed to parse header value"),
        ("", "blank credential"),
    ] {
        let unusable = Credentials::ApiKey(Secret::new(unusable));
        let refused = adapter
            .stream(prepared.clone(), unusable, CancellationToken::new())
            .next()
            .await;
        let message = format!("the Gemini API key is not a valid header value: {reason}");
        assert_eq!(
            refused,
            Some(Err(ProviderError::Auth(ErrorDetail::new(message))))
        );
    }
    let mut modified = prepared;
    modified
        .headers
        .push(("x-goog-api-key".into(), "untrusted".into()));
    assert!(matches!(
        answer(&adapter, modified).await,
        Err(ProviderError::InvalidRequest(_))
    ));
    let mut changed = req;
    changed.model = "../elsewhere".into();
    assert!(adapter.lower(&changed).is_err());
    for endpoint in [
        "https://alice@example.com",
        "https://example.com?key=value",
        "http://example.org",
        "file:///private",
    ] {
        assert!(adapter.clone().with_base_url(endpoint).is_err());
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[test]
fn api_root_accepts_loopback_http_and_refuses_remote_http() {
    let adapter = GeminiClient::new().unwrap();
    for root in [
        "http://127.0.0.2/v1beta",
        "http://LOCALHOST",
        "http://[::1]",
    ] {
        adapter.clone().with_base_url(root).expect(root);
    }
    for root in [
        "http://localhost.example",
        "http://192.0.2.1",
        "https://example.org#private",
    ] {
        let error = adapter.clone().with_base_url(root).unwrap_err();
        assert!(!format!("{error:?}").contains("private"));
    }
}

#[test]
fn bundled_gemma_declares_images_and_refuses_pdf_attachments() {
    let client = GeminiClient::new().unwrap();
    for id in ["gemma-4-26b-a4b-it", "gemma-4-31b-it"] {
        let mut request = CanonicalRequest::new(id);
        let capabilities = client.capabilities(&request.model);
        assert!(capabilities.images && !capabilities.documents, "{id}");
        request
            .items
            .push(RequestItem::new("pdf", Item::user(vec![pdf(None)])));
        let error = client.lower(&request).unwrap_err();
        assert!(error.to_string().contains("PDF input"), "{error}");
    }
}

fn inline(media_type: MediaType) -> MediaSource {
    MediaSource::Base64 {
        media_type,
        data: "YQ==".into(),
    }
}

fn pdf(title: Option<&str>) -> ContentBlock {
    DocumentBlock {
        source: inline(MediaType::new("Application/PDF; name=manual.pdf").unwrap()),
        title: title.map(str::to_owned),
        context: None,
        enable_citations: false,
    }
    .into()
}

fn with_part(block: ContentBlock, nested: bool) -> CanonicalRequest {
    let mut request = question();
    if nested {
        let call = ToolCallBlock::new("call", "read", json!({}));
        let result = ToolResultBlock::new("call", vec![block]);
        request
            .items
            .push(RequestItem::new("call", Item::assistant(vec![call.into()])));
        request
            .items
            .push(RequestItem::new("result", Item::user(vec![result.into()])));
    } else {
        request.items[0].item.content.push(block);
    }
    request
}

fn catalog_with(input: Modality) -> std::sync::Arc<Catalog> {
    let bundled = verona_catalog::snapshot::bundled().unwrap();
    let mut model = bundled.get("google", MODEL).unwrap().clone();
    model.modalities.input = vec![Modality::Text, input];
    Catalog::new(None, [model]).unwrap().into()
}

#[test]
fn gemini_debug_summarizes_the_session_catalog() {
    let client = GeminiClient::new()
        .unwrap()
        .with_catalog(catalog_with(Modality::Image));
    let summary = format!("{client:?}");
    assert!(!summary.contains(MODEL));
    assert!(summary.contains("catalog_models: 1"));
}

#[test]
fn native_media_policy_covers_user_parts_and_function_results() {
    let client = GeminiClient::new().unwrap();
    let image: ContentBlock = ImageBlock {
        source: inline(MediaType::IMAGE_PNG),
    }
    .into();
    let text: ContentBlock = DocumentBlock {
        source: MediaSource::Text {
            media_type: MediaType::TEXT_PLAIN,
            text: "plain document".into(),
        },
        title: None,
        context: None,
        enable_citations: false,
    }
    .into();
    for images in [true, false] {
        let adapter = client.clone().with_catalog(catalog_with(if images {
            Modality::Image
        } else {
            Modality::Pdf
        }));
        let caps = adapter.capabilities(&MODEL.into());
        assert_eq!((caps.images, caps.documents), (images, !images));
        for nested in [true, false] {
            let (accepted, refused, reason) = if images {
                (image.clone(), pdf(Some("manual.pdf")), "PDF input")
            } else {
                (pdf(None), image.clone(), "image input")
            };
            let (_, body) = lower(&adapter, &with_part(accepted, nested));
            assert!(body.to_string().contains("inlineData"));
            let error = adapter.lower(&with_part(refused, nested)).unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
            let (_, body) = lower(&adapter, &with_part(text.clone(), nested));
            assert!(body.to_string().contains("plain document"));
            assert!(!body.to_string().contains("inlineData"));
        }
        let error = adapter
            .lower(&with_part(pdf(Some("private.pdf")), false))
            .unwrap_err();
        let reason = if images {
            "PDF input"
        } else {
            "document title"
        };
        assert!(error.to_string().contains(reason), "{error}");
        assert!(!error.to_string().contains("private.pdf"));
    }
    let unknown = client.with_catalog(Catalog::default().into());
    let caps = unknown.capabilities(&MODEL.into());
    assert!(caps.images && caps.documents);
    lower(&unknown, &with_part(image, false));
    lower(&unknown, &with_part(pdf(None), true));
    let error = unknown
        .lower(&with_part(pdf(Some("manual.pdf")), true))
        .unwrap_err();
    assert!(error.to_string().contains("annotation"), "{error}");
}

#[test]
fn another_providers_search_is_omitted_and_the_text_that_cites_it_stays() {
    let search = |provider: &str| {
        [
            ContentBlock::from(ServerToolCallBlock {
                provider: provider.into(),
                id: "srvtoolu_1".into(),
                name: "web_search".into(),
                input: json!({"query":"greeting"}),
                caller: None,
            }),
            ContentBlock::from(ServerToolResultBlock {
                provider: provider.into(),
                call_id: "srvtoolu_1".into(),
                result_type: "web_search_tool_result".into(),
                content: json!([{"title":"Greetings"}]),
                caller: None,
            }),
        ]
    };
    let adapter = GeminiClient::new().unwrap();
    let mut answer = search("anthropic").to_vec();
    answer.push(
        TextBlock {
            text: "A greeting is polite.".into(),
            citations: vec![Citation {
                target: CitationTarget::Url {
                    url: "https://example.org/greetings".into(),
                },
                cited_text: None,
                title: None,
                native: None,
            }],
            // Another provider's label is not sent, and is no omission (#1268).
            native: Some(NativePayload {
                provider: "openai".into(),
                value: json!({"phase":"final_answer"}),
            }),
        }
        .into(),
    );
    answer.push(ToolCallBlock::new("c1", "read", json!({"path":"greeting.txt"})).into());
    let result = ToolResultBlock::new("c1", vec![ContentBlock::text("Hello.")]);
    let mut request = question();
    request.items.extend([
        RequestItem::new("a1", Item::assistant(search("anthropic").to_vec())),
        RequestItem::new("q2", Item::text(Role::User, "Go on.")),
        RequestItem::new("a2", Item::assistant(answer)),
        RequestItem::new("r2", Item::user(vec![result.into()])),
    ]);
    let (prepared, body) = lower(&adapter, &request);
    // `a1` held nothing else, so the two questions around it meet.
    let history = json!([
        {"role":"user","parts":[{"text":"Read greeting.txt."},{"text":"Go on."}]},
        {"role":"model","parts":[
            {"text":"A greeting is polite."},
            {"functionCall":{"id":"c1","name":"read","args":{"path":"greeting.txt"}}},
        ]},
        {"role":"user","parts":[
            {"functionResponse":{"id":"c1","name":"read","response":{"output":"Hello."}}},
        ]},
    ]);
    assert_eq!(body["contents"], history);
    let omissions: Vec<_> = prepared
        .transformations
        .iter()
        .map(|t| match &t.change {
            Change::Omitted { reason } => (t.source.as_str(), t.block, reason.as_str()),
            other => panic!("unexpected change {other:?}"),
        })
        .collect();
    let call = "anthropic server tool call; only that provider can read it";
    let found = "anthropic server tool result; only that provider can read it";
    let citations = "citations with no Gemini form; the text was sent without them";
    assert_eq!(
        omissions,
        [
            ("a1", Some(0), call),
            ("a1", Some(1), found),
            ("a2", Some(0), call),
            ("a2", Some(1), found),
            ("a2", Some(2), citations),
        ]
    );
    // Vertex lowers through the same function.
    let vertex = gemini::lower_request(AdapterInfo::new("vertex", "1"), &request).unwrap();
    assert_eq!(vertex.transformations, prepared.transformations);

    // This adapter makes no such block, so one of its own is a bug.
    for block in search("google") {
        let mut request = question();
        let item = RequestItem::new("a", Item::assistant(vec![block]));
        request.items.push(item);
        assert!(matches!(
            adapter.lower(&request),
            Err(LowerError::Unsupported { what })
                if what == "unsupported Gemini content block or annotation"
        ));
    }
}

#[tokio::test]
async fn a_catalog_change_keeps_frozen_gemini_bytes_dispatchable() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ANSWER, "text/event-stream"))
        .expect(2)
        .mount(&server)
        .await;
    let adapter = client(&server).with_catalog(catalog_with(Modality::Pdf));
    let request = with_part(pdf(None), false);
    let (frozen, _) = lower(&adapter, &request);
    assert_eq!(frozen.adapter.version, "gemini-generate-content-v2");
    // The transport profile still writes the original untitled PDF bytes.
    let mut original = frozen.adapter.clone();
    original.version = "gemini-generate-content-v1".into();
    let old = gemini::lower_request(original, &request).unwrap();
    assert_eq!(old.body, frozen.body);
    let changed = adapter.with_catalog(catalog_with(Modality::Image));
    assert!(changed.lower(&request).is_err());
    answer(&changed, frozen.clone()).await.unwrap();
    answer(&changed, old.clone()).await.unwrap();
    let mut unknown = old.clone();
    unknown.adapter.version = "gemini-generate-content-v99".into();
    let mut foreign = old;
    foreign.adapter.id = "other".into();
    for invalid in [unknown, foreign] {
        assert!(matches!(
            answer(&changed, invalid).await,
            Err(ProviderError::InvalidRequest(_))
        ));
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|sent| sent.body == frozen.body));
}

#[test]
fn lowering_maps_native_controls_media_and_cache_evidence() {
    use verona_provider::request::CacheBreakpoint;
    let adapter = GeminiClient::new().unwrap();
    let mut request = question();
    request.preamble.system[0].cache_breakpoint = Some(CacheBreakpoint::default());
    request.output.stop_sequences = vec!["<done>".into()];
    request.output_schema = Some(json!({"type":"object","properties":{"value":{"type":"string"}}}));
    request.tool_choice = ToolChoice::None;
    request.items[0].item.content.push(
        ImageBlock {
            source: inline(MediaType::IMAGE_PNG),
        }
        .into(),
    );
    request.items[0].item.content.push(
        DocumentBlock {
            source: inline(MediaType::APPLICATION_PDF),
            title: None,
            context: None,
            enable_citations: false,
        }
        .into(),
    );
    let (prepared, body) = lower(&adapter, &request);
    assert!(matches!(
        prepared.transformations[0].change,
        Change::CacheBreakpointDropped { .. }
    ));
    assert_eq!(
        body["contents"][0]["parts"][1]["inlineData"]["mimeType"],
        "image/png"
    );
    assert_eq!(
        body["contents"][0]["parts"][2]["inlineData"]["mimeType"],
        "application/pdf"
    );
    assert_eq!(body["toolConfig"]["functionCallingConfig"]["mode"], "NONE");
    let generation = &body["generationConfig"];
    assert_eq!(generation["stopSequences"], json!(["<done>"]));
    assert_eq!(generation["responseMimeType"], "application/json");
    assert_eq!(
        generation["responseJsonSchema"],
        request.output_schema.clone().unwrap()
    );
    request.model = "gemini-2.5-flash-lite".into();
    assert!(adapter.lower(&request).is_err());
    request.reasoning = Some(ReasoningControls {
        budget_tokens: Some(BilledTokens::new(512)),
        ..Default::default()
    });
    let (_, body) = lower(&adapter, &request);
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        512
    );
    request.parallel_tool_calls = Some(false);
    request.tool_choice = ToolChoice::Required;
    assert!(adapter.lower(&request).is_err());
}

#[test]
fn a_token_cap_too_wide_for_the_api_is_refused_not_truncated() {
    type SetCap = fn(&mut CanonicalRequest, BilledTokens);
    let fields: [(&str, &str, SetCap); 2] = [
        (
            "maxOutputTokens",
            "/generationConfig/maxOutputTokens",
            |request, cap| request.output.max_output_tokens = Some(cap),
        ),
        (
            "thinkingBudget",
            "/generationConfig/thinkingConfig/thinkingBudget",
            |request, cap| {
                request.reasoning = Some(ReasoningControls {
                    budget_tokens: Some(cap),
                    ..Default::default()
                });
            },
        ),
    ];
    let adapter = GeminiClient::new().unwrap();
    // Vertex lowers through this entry point.
    let vertex = |request: &CanonicalRequest| {
        gemini::lower_request(AdapterInfo::new("vertex", "test"), request)
    };
    for (field, pointer, set) in fields {
        let mut request = question();
        request.model = "gemini-2.5-flash".into();
        request.reasoning = None;

        let largest = i32::MAX.unsigned_abs();
        set(&mut request, BilledTokens::new(largest.into()));
        for prepared in [adapter.lower(&request), vertex(&request)] {
            let body: Value = serde_json::from_slice(&prepared.expect(field).body).unwrap();
            assert_eq!(body.pointer(pointer), Some(&json!(largest)), "{field}");
        }

        for cap in [u64::from(largest) + 1, u64::MAX] {
            set(&mut request, BilledTokens::new(cap));
            for refused in [adapter.lower(&request), vertex(&request)] {
                let error = refused.expect_err(field);
                assert!(matches!(error, LowerError::Unsupported { .. }), "{error:?}");
                assert_eq!(
                    error.to_string(),
                    format!(
                        "not supported: {field} of {cap} tokens, \
                         above the API's limit of 2147483647"
                    )
                );
            }
        }
    }
}

#[test]
fn a_zero_output_cap_is_refused_and_a_zero_thinking_budget_is_sent() {
    let adapter = GeminiClient::new().unwrap();
    let mut request = question();
    request.model = "gemini-2.5-flash".into();
    request.reasoning = Some(ReasoningControls {
        budget_tokens: Some(BilledTokens::ZERO),
        ..Default::default()
    });
    let (_, body) = lower(&adapter, &request);
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        0
    );
    request.output.max_output_tokens = Some(BilledTokens::ZERO);
    assert_eq!(
        adapter.lower(&request).unwrap_err().to_string(),
        "not supported: zero Gemini output token limit"
    );
}

#[tokio::test]
async fn redirects_never_receive_the_google_key() {
    let original = MockServer::start().await;
    let destination = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", destination.uri()))
        .expect(1)
        .mount(&original)
        .await;
    let adapter = client(&original);
    let error = answer(&adapter, adapter.lower(&question()).unwrap())
        .await
        .unwrap_err();
    assert!(!error.is_retryable());
    assert!(destination.received_requests().await.unwrap().is_empty());
}
