//! Replay synthetic Bedrock Messages exchanges via the official Rust SDK (#222).

#![cfg(test)]

use std::{sync::Arc, time::Duration};

use aws_sdk_bedrockruntime::{
    Config,
    config::{Credentials as AwsCredentials, Region},
};
use aws_smithy_eventstream::frame::write_message_to;
use aws_smithy_types::event_stream::{Header, HeaderValue, Message};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use futures::StreamExt;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_catalog::model::{Catalog, Modality};
use verona_content::block::{
    ContentBlock, ImageBlock, MediaSource, ToolCallBlock, ToolResultBlock,
};
use verona_content::item::{Item, Role};
use verona_provider::{
    adapter::{Credentials, ProviderAdapter, ProviderStream, WireDialect},
    error::{LowerError, ProviderError},
    event::{ProviderEvent, ResponseAccumulator, StopReason},
    request::{CanonicalRequest, RequestItem, ToolDefinition, ToolLoad},
};
use verona_provider_anthropic::lower;
use verona_provider_cloud::bedrock::Bedrock;
use verona_types::secret::Secret;
use verona_types::time::{ManualClock, Timestamp};
use verona_types::{BilledTokens, BlockIndex, MediaType, ModelId, ProviderId};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

const PROFILE: &str = "us.anthropic.claude-sonnet-4-6";
/// The header of a GIF of one pixel, which is all that lowering reads.
const PIXEL: &str = "R0lGODlhAQABAAAAADs=";

fn fixture() -> Value {
    serde_json::from_str(include_str!("bedrock/messages.json")).expect("decode exchange")
}

fn client(url: &str) -> Bedrock {
    let config = Config::builder()
        .behavior_version_latest()
        .region(Region::new("us-east-1"))
        .endpoint_url(url)
        .credentials_provider(AwsCredentials::new(
            "fixture-id",
            "fixture-secret",
            Some("fixture-session".into()),
            None,
            "fixture",
        ))
        .build();
    Bedrock::from_config(&config)
}

fn request(model: &str) -> CanonicalRequest {
    let mut request = CanonicalRequest::new(model);
    request.output.max_output_tokens = Some(BilledTokens::new(128));
    request.items.push(RequestItem::new(
        "input",
        Item::text(Role::User, "Say hello."),
    ));
    request
        .extras
        .entry("anthropic".into())
        .or_default()
        .insert(
            "betas".into(),
            json!(["context-1m-2025-08-07", "interleaved-thinking-2025-05-14"]),
        );
    request
}

fn header(key: &str, value: &str) -> Header {
    Header::new(key.to_owned(), HeaderValue::String(value.to_owned().into()))
}

fn response(events: &[Value]) -> ResponseTemplate {
    response_with_failure(events, None)
}

fn response_with_failure(events: &[Value], failure: Option<&str>) -> ResponseTemplate {
    response_with_exception(events, failure.map(|kind| (kind, "fixture-private")))
}

fn response_with_exception(events: &[Value], failure: Option<(&str, &str)>) -> ResponseTemplate {
    let mut body = Vec::new();
    for event in events {
        let payload = serde_json::to_vec_pretty(event).expect("encode message");
        let message = Message::new(
            serde_json::to_vec(&json!({"bytes":BASE64_STANDARD.encode(payload)}))
                .expect("encode event envelope"),
        )
        .add_header(header(":message-type", "event"))
        .add_header(header(":event-type", "chunk"))
        .add_header(header(":content-type", "application/json"));
        write_message_to(&message, &mut body).expect("encode AWS frame");
    }
    if let Some((failure, text)) = failure {
        let message = Message::new(json!({ "message": text }).to_string().into_bytes())
            .add_header(header(":message-type", "exception"))
            .add_header(header(":exception-type", failure))
            .add_header(header(":content-type", "application/json"));
        write_message_to(&message, &mut body).expect("encode exception frame");
    }
    ResponseTemplate::new(200)
        .insert_header("x-amzn-requestid", "request-1")
        .insert_header("x-amzn-bedrock-content-type", "application/json")
        .set_body_raw(body, "application/vnd.amazon.eventstream")
}

async fn server(reply: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(reply)
        .expect(1)
        .mount(&server)
        .await;
    server
}

fn stream(client: &Bedrock, cancel: CancellationToken) -> ProviderStream {
    let prepared = client.lower(&request(PROFILE)).expect("prepare replay");
    client.stream(prepared, Credentials::None, cancel)
}

#[tokio::test]
async fn replays_a_signed_messages_exchange_with_exact_prepared_bytes() {
    let exchange = fixture();
    let server = server(response(exchange["events"].as_array().unwrap())).await;
    let adapter = client(&server.uri());
    let input = request(PROFILE);
    let prepared = adapter.lower(&input).unwrap();
    assert_eq!(prepared, adapter.lower(&input).unwrap());
    assert_eq!(prepared.adapter.id.as_str(), "bedrock");
    assert_eq!(prepared.headers, Vec::<(String, String)>::new());
    assert_eq!(prepared.model.as_str(), exchange["deployment"]);
    let expected: Value = serde_json::from_slice(&prepared.body).unwrap();
    assert_eq!(expected, exchange["request"]);
    let first_party = lower::lower(&input).unwrap();
    assert_eq!(first_party.source_map, prepared.source_map);
    assert_eq!(first_party.transformations, prepared.transformations);
    assert!(!format!("{adapter:?}{prepared:?}").contains("fixture-secret"));

    let body = prepared.body.clone();
    let mut frames = adapter.stream(prepared, Credentials::None, CancellationToken::new());
    let mut observed = ResponseAccumulator::new();
    while let Some(frame) = frames.next().await {
        observed.apply(&frame.unwrap()).unwrap();
    }
    let result = observed.finish();
    assert_eq!(result.response_id.as_deref(), Some("fixture-1"));
    assert_eq!(result.stop, Some(StopReason::EndTurn));
    assert_eq!(result.usage.total_input_tokens(), BilledTokens::new(24));
    assert_eq!(result.usage.output_tokens, Some(BilledTokens::new(3)));
    assert!(
        serde_json::to_string(&result.blocks)
            .unwrap()
            .contains("Hello!")
    );

    let requests = server.received_requests().await.unwrap();
    let request = &requests[0];
    assert_eq!(request.body, body);
    assert_eq!(
        request.url.path(),
        format!("/model/{PROFILE}/invoke-with-response-stream")
    );
    assert_eq!(request.headers["content-type"], "application/json");
    assert_eq!(request.headers["x-amz-security-token"], "fixture-session");
    assert!(
        request.headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("AWS4-HMAC-SHA256 ")
    );
    assert!(!request.headers.contains_key("x-api-key"));
}

#[tokio::test]
async fn speaks_messages_and_reads_request_settings_from_the_messages_extras() {
    let server = MockServer::start().await;
    let adapter = client(&server.uri());
    let dialect = adapter.dialect(&ModelId::new(PROFILE));
    assert_eq!(dialect, WireDialect::Messages);
    let id = adapter.info().id;
    let key = dialect.extras_key(&id);
    assert_eq!(key, *verona_types::ANTHROPIC_NAMESPACE);

    // The Anthropic lowerer sends unrecognized extras as top-level fields.
    let mut input = request(PROFILE);
    input
        .extras
        .entry(key)
        .or_default()
        .insert("temperature".into(), json!(0.25));
    let body: Value = serde_json::from_slice(&adapter.lower(&input).unwrap().body).unwrap();
    assert_eq!(body["temperature"], 0.25);

    // The adapter id is not an extras namespace.
    let mut input = request(PROFILE);
    input
        .extras
        .entry("bedrock".into())
        .or_default()
        .insert("temperature".into(), json!(0.25));
    assert!(adapter.lower(&input).is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[test]
fn a_loaded_tool_is_sent_as_its_manual_whatever_form_the_model_id_has() {
    let client = client("http://127.0.0.1:9");
    let load = ToolLoad {
        call_id: "lookup".into(),
        name: "mcp__local__weather".into(),
        description: "Forecast".into(),
        input_schema: json!({"type":"object"}),
    };
    for (model, inline_on_the_claude_api) in [
        ("claude-opus-4-8", true),
        ("anthropic.claude-opus-4-8", true),
        ("us.anthropic.claude-opus-4-8", true),
        ("claude-opus-4-6", false),
        ("us.anthropic.claude-opus-4-6-v1", false),
    ] {
        let mut input = request(model);
        input.preamble.tools.push(ToolDefinition::function(
            ToolLoad::SEARCH_SOURCE,
            ToolLoad::SEARCH,
            "Find a tool",
            json!({"type":"object"}),
        ));
        let call = ToolCallBlock::new("lookup", ToolLoad::SEARCH, json!({}));
        let found = ToolResultBlock::new("lookup", vec![ContentBlock::text("Found one.")]);
        input.items.extend([
            RequestItem::new("call", Item::assistant(vec![call.into()])),
            RequestItem::new("result", Item::user(vec![found.into()])),
            RequestItem {
                tool_load: Some(load.clone()),
                ..RequestItem::new("definition", load.manual())
            },
        ]);
        let first_party = lower::lower(&input).unwrap();
        let first_party = String::from_utf8(first_party.body.to_vec()).unwrap();
        assert_eq!(
            first_party.contains("tool_addition"),
            inline_on_the_claude_api,
            "{model}"
        );

        let prepared = client.lower(&input).unwrap();
        let body: Value = serde_json::from_slice(&prepared.body).unwrap();
        assert!(!body.to_string().contains("tool_addition"), "{model}");
        assert_eq!(
            body["anthropic_beta"],
            json!(["context-1m-2025-08-07", "interleaved-thinking-2025-05-14"]),
            "{model}"
        );
        let source = "definition".into();
        let mapping = prepared.source_map.locate(&source).next().unwrap();
        assert_eq!(mapping.pointer, "/messages/2/content/1", "{model}");
        assert_eq!(body["messages"][2]["role"], "user", "{model}");
        let ContentBlock::Text(manual) = &load.manual().content[0] else {
            panic!("a manual is text");
        };
        assert_eq!(
            body["messages"][2]["content"][1]["text"], manual.text,
            "{model}"
        );
    }
    let version = format!("2-messages-{}", lower::ADAPTER_VERSION);
    assert_eq!(client.info().version, version);
}

#[test]
fn a_catalog_that_lists_no_image_input_for_a_model_disables_it() {
    let bundled = client("http://127.0.0.1:9");
    let models = lower::bundled_catalog()
        .models()
        .cloned()
        .map(|mut model| {
            if model.provider.as_str() == ProviderId::ANTHROPIC
                && model.id.as_str() == "claude-sonnet-4-6"
            {
                model.modalities.input = vec![Modality::Text];
            }
            model
        })
        .collect::<Vec<_>>();
    let catalog = Arc::new(Catalog::new(None, models).unwrap());
    let text_only = bundled.clone().with_catalog(catalog);
    assert_eq!(format!("{text_only:?}"), "Bedrock { .. }");

    for model in [PROFILE, "claude-sonnet-4-6"] {
        let id = ModelId::new(model);
        assert!(bundled.capabilities(&id).images, "{model}");
        assert!(!text_only.capabilities(&id).images, "{model}");

        let mut input = request(model);
        let image = ContentBlock::Image(ImageBlock {
            source: MediaSource::Base64 {
                media_type: MediaType::IMAGE_GIF,
                data: PIXEL.into(),
            },
        });
        input.items[0].item.content.push(image);
        let body: Value = serde_json::from_slice(&bundled.lower(&input).unwrap().body).unwrap();
        let sent = &body["messages"][0]["content"][1];
        assert_eq!(sent["source"]["data"], PIXEL, "{model}");
        let refused = text_only.lower(&input).unwrap_err();
        assert!(
            matches!(&refused, LowerError::Unsupported { what }
                if what.contains("does not advertise this media input")),
            "{model}: {refused}"
        );
    }
    // The other models keep what the catalog lists for them.
    let other = ModelId::new("us.anthropic.claude-opus-4-8");
    assert!(text_only.capabilities(&other).images);
}

#[tokio::test]
async fn refuses_an_unknown_model_reserved_fields_and_non_sdk_credentials_before_dispatch() {
    let server = MockServer::start().await;
    let client = client(&server.uri());
    assert!(client.lower(&request("unknown")).is_err());
    for field in ["anthropic_version", "anthropic_beta"] {
        let mut input = request(PROFILE);
        input
            .extras
            .get_mut("anthropic")
            .unwrap()
            .insert(field.into(), json!("wrong"));
        assert!(client.lower(&input).is_err());
    }
    for betas in [
        json!(["inline-tools-2026-09-15"]),
        json!(["context-1m-2025-08-07", "inline-tools-2026-09-15"]),
    ] {
        let mut input = request(PROFILE);
        let extras = input.extras.get_mut("anthropic").unwrap();
        extras.insert("betas".into(), betas);
        // The Claude API accepts the same request.
        lower::lower(&input).unwrap();
        assert_eq!(
            client.lower(&input).unwrap_err(),
            LowerError::Unsupported {
                what: "Bedrock does not accept the inline-tools beta".into()
            }
        );
    }
    let prepared = client.lower(&request("claude-opus-4-6")).unwrap();
    assert_eq!(prepared.model.as_str(), "anthropic.claude-opus-4-6-v1");
    let mut frames = client.stream(
        prepared,
        Credentials::ApiKey(Secret::new("fixture-token")),
        CancellationToken::new(),
    );
    assert!(matches!(
        frames.next().await,
        Some(Err(ProviderError::Auth(_)))
    ));
    assert!(frames.next().await.is_none());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut frames = stream(&client, cancel);
    assert!(matches!(
        frames.next().await,
        Some(Err(ProviderError::Cancelled))
    ));
    assert!(frames.next().await.is_none());
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn service_failures_are_classified_once_without_leaking_signed_requests() {
    for (status, code) in [
        (403, "AccessDeniedException"),
        (429, "ThrottlingException"),
        (400, "ValidationException"),
        (503, "ServiceUnavailableException"),
    ] {
        let reply = ResponseTemplate::new(status)
            .insert_header("x-amzn-requestid", "failed-1")
            .insert_header("x-amzn-errortype", code)
            .insert_header("retry-after", "7")
            .set_body_json(json!({"message":"prompt is too long: fixture-private"}));
        let server = server(reply).await;
        let mut frames = stream(&client(&server.uri()), CancellationToken::new());
        let failure = frames.next().await.unwrap().unwrap_err();
        assert!(frames.next().await.is_none());
        let detail = failure.detail().unwrap();
        assert_eq!(detail.request_id, Some("failed-1".into()));
        assert_eq!(detail.status, Some(status));
        assert_eq!(detail.code.as_deref(), Some(code));
        assert!(!format!("{failure:?}").contains("fixture-"));
        match status {
            403 => assert!(matches!(failure, ProviderError::Auth(_))),
            429 => {
                assert!(matches!(failure, ProviderError::RateLimited { .. }));
                assert_eq!(failure.retry_after().unwrap().as_secs(), 7);
            }
            400 => assert!(matches!(failure, ProviderError::ContextTooLong(_))),
            503 => assert!(matches!(failure, ProviderError::Overloaded { .. })),
            _ => panic!("the cases have no other HTTP status"),
        }
    }
}

#[tokio::test]
async fn a_throttled_request_reports_the_delay_that_the_response_names() {
    // Thirty seconds before the date below.
    let clock = Arc::new(ManualClock::new(Timestamp::from_unix_secs(784_111_747)));
    let date = ("retry-after", "Sun, 06 Nov 1994 08:49:37 GMT");
    for (headers, expected) in [
        (&[date][..], Duration::from_secs(30)),
        (
            &[date, ("x-amz-retry-after", "1500")],
            Duration::from_millis(1_500),
        ),
    ] {
        let reply = headers.iter().fold(
            ResponseTemplate::new(429)
                .insert_header("x-amzn-errortype", "ThrottlingException")
                .set_body_json(json!({"message": "fixture-private"})),
            |reply, (name, value)| reply.insert_header(*name, *value),
        );
        let server = server(reply).await;
        let client = client(&server.uri()).with_clock(Arc::<ManualClock>::clone(&clock));
        let mut frames = stream(&client, CancellationToken::new());
        let failure = frames.next().await.unwrap().unwrap_err();
        assert!(matches!(failure, ProviderError::RateLimited { .. }));
        assert_eq!(failure.retry_after(), Some(expected), "{headers:?}");
    }
}

#[tokio::test]
async fn only_a_validation_exception_saying_the_prompt_is_too_long_is_context_too_long() {
    let events = fixture();
    let partial = &events["events"].as_array().unwrap()[..3];
    for (text, context) in [
        ("Prompt is too long: 1000001 tokens > 1000000 maximum", true),
        ("prompt is too long", true),
        ("messages: roles must alternate", false),
    ] {
        let expected = |failure: &ProviderError| match failure {
            ProviderError::ContextTooLong(_) => context,
            ProviderError::InvalidRequest(_) => !context,
            _ => false,
        };

        // Rejected before the stream opens.
        let reply = ResponseTemplate::new(400)
            .insert_header("x-amzn-requestid", "failed-1")
            .insert_header("x-amzn-errortype", "ValidationException")
            .set_body_json(json!({ "message": text }));
        let rejecting = server(reply).await;
        let mut frames = stream(&client(&rejecting.uri()), CancellationToken::new());
        let failure = frames.next().await.unwrap().unwrap_err();
        assert!(expected(&failure), "{text}: {failure:?}");

        // Reported as an exception part way through the stream.
        let reply = response_with_exception(partial, Some(("validationException", text)));
        let interrupting = server(reply).await;
        let mut frames = stream(&client(&interrupting.uri()), CancellationToken::new());
        let mut cause = None;
        while let Some(frame) = frames.next().await {
            if let Err(ProviderError::StreamInterrupted { cause: inner, .. }) = frame {
                cause = Some(*inner);
            }
        }
        let cause = cause.expect("an exception after the first delta");
        assert!(expected(&cause), "mid-stream {text}: {cause:?}");
    }
}

#[tokio::test]
async fn stream_exception_after_a_partial_reply_preserves_the_service_error_class() {
    let events = fixture();
    let server = server(response_with_failure(
        &events["events"].as_array().unwrap()[..3],
        Some("throttlingException"),
    ))
    .await;
    let mut frames = stream(&client(&server.uri()), CancellationToken::new());
    while let Some(frame) = frames.next().await {
        if let Err(ProviderError::StreamInterrupted { cause, decoded }) = frame {
            assert_eq!(decoded.incomplete, [BlockIndex::FIRST]);
            assert!(!format!("{cause:?}").contains("fixture-private"));
            assert!(
                matches!(*cause, ProviderError::RateLimited { .. }),
                "{cause:?}"
            );
            assert!(frames.next().await.is_none());
            return;
        }
    }
    panic!("expected a throttling exception after the first delta");
}

#[tokio::test]
async fn a_malformed_event_carries_the_shared_code_and_the_request_id() {
    let server = server(response(&[json!({"private": "no type"})])).await;
    let mut frames = stream(&client(&server.uri()), CancellationToken::new());
    assert_eq!(
        frames.next().await,
        Some(Err(ProviderError::malformed_stream(
            "invalid Bedrock stream event",
            Some("request-1".into())
        )))
    );
    assert!(frames.next().await.is_none());
}

#[tokio::test]
async fn interruption_keeps_only_the_events_already_decoded() {
    for cancelled in [true, false] {
        let events = fixture();
        let server = server(response(&events["events"].as_array().unwrap()[..3])).await;
        let cancel = CancellationToken::new();
        let mut frames = stream(&client(&server.uri()), cancel.clone());
        let mut observed = ResponseAccumulator::new();
        let failure = loop {
            match frames.next().await.expect("incomplete stream fails") {
                Ok(event) => {
                    observed.apply(&event).unwrap();
                    if cancelled && matches!(event, ProviderEvent::BlockDelta { .. }) {
                        cancel.cancel();
                    }
                }
                Err(failure) => break failure,
            }
        };
        let ProviderError::StreamInterrupted { cause, decoded } = failure else {
            panic!("expected a partial result");
        };
        assert_eq!(*decoded, observed.snapshot());
        assert_eq!(decoded.incomplete, [BlockIndex::FIRST]);
        assert_eq!(matches!(*cause, ProviderError::Cancelled), cancelled);
        assert!(frames.next().await.is_none());
    }
}
