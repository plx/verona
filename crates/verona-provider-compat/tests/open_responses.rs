//! Exercise the portable Responses profile through its provider interface (#221).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the opt-in acceptance suites run bun from OPEN_RESPONSES_SOURCE, and a state test reruns this binary as its server"
)]

use futures::StreamExt;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_content::{
    block::{
        ContentBlock, ImageBlock, MediaSource, NativePayload, OpaqueBlock, ProviderBinding,
        TextBlock, ToolResultBlock,
    },
    item::{Item, Role},
};
use verona_provider::{
    adapter::{Change, Credentials, LoweredRequest, ProviderAdapter, WireDialect},
    error::ProviderError,
    event::{DecodedResponse, ResponseAccumulator, StopReason},
    http::{HttpClient, HttpConfig, ProxyConfig},
    request::{CanonicalRequest, ReasoningControls, RequestItem, ToolDefinition, ToolLoad},
};
use verona_provider_compat::responses::{Feature, OpenResponsesClient};
use verona_types::secret::Secret;
use verona_types::{BilledTokens, ReasoningEffort};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_bytes, header, method, path},
};

fn client(base: &str) -> OpenResponsesClient {
    let http = HttpClient::new(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .expect("loopback HTTP pool");
    OpenResponsesClient::with_http("lab", base, http).expect("fixture API root")
}

fn question() -> CanonicalRequest {
    let mut request = CanonicalRequest::new("gpt-5.4");
    request.items.push(RequestItem::new(
        "q",
        Item::text(Role::User, "Find the file."),
    ));
    request
}

fn body(request: &LoweredRequest) -> Value {
    serde_json::from_slice(&request.body).expect("frozen request JSON")
}

async fn send(
    client: &OpenResponsesClient,
    request: LoweredRequest,
    credentials: Credentials,
) -> Result<DecodedResponse, ProviderError> {
    let mut stream = client.stream(request, credentials, CancellationToken::new());
    let mut response = ResponseAccumulator::new();
    while let Some(event) = stream.next().await {
        response
            .apply(&event?)
            .expect("well-formed provider sequence");
    }
    Ok(response.finish())
}

#[test]
fn portable_history_preserves_roles_and_uses_only_the_deployments_options() {
    let client = client("http://127.0.0.1:8000/v1/");
    let mut request = question();
    request.items.push(RequestItem::new(
        "a",
        Item::text(Role::Assistant, "Looking now."),
    ));
    request.items.push(RequestItem::new(
        "q2",
        Item::text(Role::User, "Also read it."),
    ));
    request
        .extras
        .entry("lab".into())
        .or_default()
        .insert("temperature".into(), json!(0.5));
    request
        .extras
        .entry("openai".into())
        .or_default()
        .insert("temperature".into(), json!(0.25));
    request.preamble.tools.push(ToolDefinition::function(
        ToolLoad::SEARCH_SOURCE,
        ToolLoad::SEARCH,
        "Discover",
        json!({"type":"object"}),
    ));
    let dialect = client.dialect(&request.model);
    assert_eq!(dialect, WireDialect::Responses);
    assert_eq!(dialect.extras_key(&client.info().id).as_str(), "lab");
    let frozen = client.lower(&request).unwrap();
    assert_eq!(frozen.adapter.version, "open-responses-v3");
    assert_eq!(frozen.unaccounted_sources(&request).len(), 0);
    let wire = body(&frozen);
    assert_eq!(wire["store"], false);
    assert_eq!(wire["stream"], true);
    assert_eq!(wire["temperature"], 0.5);
    assert_eq!(wire["input"][0]["content"][0]["type"], "input_text");
    assert_eq!(wire["input"][1]["content"][0]["type"], "output_text");
    assert_eq!(wire["input"][2]["content"][0]["type"], "input_text");
    assert_eq!(wire["tools"][0]["type"], "function");
    assert!(wire.get("include").is_none());
    request.parallel_tool_calls = Some(true);
    assert!(client.lower(&request).is_err());
    let client = client.with_model("gpt-5.4", [Feature::ParallelTools]);
    assert_eq!(
        body(&client.lower(&request).unwrap())["parallel_tool_calls"],
        true
    );
    request.model = "another".into();
    assert!(client.lower(&request).is_err());
}

#[test]
fn chat_and_responses_accept_checked_proxy_roots_and_hide_rejected_values() {
    use verona_provider_compat::chat::ChatClient;
    use verona_types::{HttpEndpoint, endpoint::ApiRoot, error::ErrorChain};

    let checked = HttpEndpoint::<ApiRoot>::new("http://proxy.example/v1").unwrap();
    ChatClient::new("chat", checked.clone()).unwrap();
    OpenResponsesClient::new("responses", checked).unwrap();
    for bad in [
        "http:///x",
        "https://private@proxy.example",
        "http://proxy.example?private",
    ] {
        let chat = ChatClient::new("chat", bad).unwrap_err();
        let responses = OpenResponsesClient::new("responses", bad).unwrap_err();
        for diagnostic in [ErrorChain::new(&chat), ErrorChain::new(&responses)] {
            let message = diagnostic.to_string();
            assert!(
                message.contains("expected an explicit host")
                    || message.contains("must not include"),
                "{message}"
            );
            assert!(!message.contains("private"));
        }
    }
}

#[test]
fn unregistered_media_and_openai_file_identifiers_are_rejected() {
    let mut request = question();
    request.items[0].item.content.push(
        ImageBlock {
            source: MediaSource::File {
                provider: "lab".into(),
                file_id: "file-1".into(),
            },
        }
        .into(),
    );
    let base = "http://127.0.0.1:8080/v1";
    for (name, url) in [
        ("openai", base),
        ("", base),
        ("lab", "http://example.org?key=oops"),
        ("lab", "https://a:b@example.org"),
        ("lab", "file:///tmp/local"),
    ] {
        assert!(OpenResponsesClient::new(name, url).is_err());
    }
    let lab = client(base);
    assert!(lab.lower(&request).is_err());
    let lab = lab.with_model("gpt-5.4", [Feature::Images]);
    // Open Responses has no file_id field, even on the same deployment.
    assert!(lab.lower(&request).is_err());
    let other = OpenResponsesClient::new("other", base)
        .unwrap()
        .with_model("gpt-5.4", [Feature::Images]);
    assert!(other.lower(&request).is_err());
    request.items[0].item.content[1] = ImageBlock {
        source: MediaSource::Url {
            url: "https://example.org/image.png".into(),
        },
    }
    .into();
    assert_eq!(
        body(&lab.lower(&request).unwrap())["input"][0]["content"][1]["image_url"],
        "https://example.org/image.png"
    );
    request.items[0].item.role = Role::System;
    assert!(lab.lower(&request).is_err());
}

#[test]
fn openai_only_reasoning_efforts_are_rejected_even_for_reasoning_models() {
    let client = client("http://127.0.0.1:8080").with_model("gpt-5.4", [Feature::Reasoning]);
    let mut request = question();
    for effort in [ReasoningEffort::Minimal, ReasoningEffort::Max] {
        request.reasoning = Some(ReasoningControls {
            effort: Some(effort),
            ..ReasoningControls::default()
        });
        assert!(client.lower(&request).is_err());
    }
    request.reasoning.as_mut().unwrap().effort = Some(ReasoningEffort::High);
    assert_eq!(
        body(&client.lower(&request).unwrap())["reasoning"]["effort"],
        "high"
    );
}

#[tokio::test]
async fn tool_round_and_original_only_native_replay_use_the_registered_namespace() {
    let server = MockServer::start().await;
    let base = format!("{}/v1/", server.uri());
    let lab = client(&base).with_model("gpt-5.4", [Feature::Reasoning]);
    let mut request = question();
    request.preamble.tools.push(ToolDefinition::function(
        "tool",
        "find",
        "Find",
        json!({"type":"object"}),
    ));
    let frozen = lab.lower(&request).unwrap();
    assert_eq!(
        body(&frozen)["include"],
        json!(["reasoning.encrypted_content"])
    );
    let items = json!([
        {"type":"reasoning","id":"r","summary":[],"encrypted_content":"private","status":"completed"},
        {"type":"lab:extra","id":"x","value":"private"},
        {"type":"function_call","id":"f","call_id":"call_0","name":"find","arguments":"{\"name\":\"a\"}","status":"completed"}
    ]);
    let frames = [
        json!({"type":"response.created","response":{"id":"one"}}),
        json!({"type":"lab:event","key":"value"}),
        json!({"type":"response.completed","response":{"id":"one","output":items,"usage":{"input_tokens":4,"output_tokens":2}}}),
    ].map(|frame| format!("data: {frame}\n\n")).concat();
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer fixture-key"))
        .and(body_bytes(frozen.body.to_vec()))
        .respond_with(ResponseTemplate::new(200).set_body_raw(frames, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let response = send(
        &lab,
        frozen,
        Credentials::ApiKey(Secret::new("fixture-key")),
    )
    .await
    .unwrap();
    assert_eq!(response.stop, Some(StopReason::ToolUse));
    assert_eq!(response.usage.total_input_tokens(), BilledTokens::new(4));
    assert_eq!(response.passthrough[0].provider.as_str(), "lab");
    let ContentBlock::Reasoning(reasoning) = &response.blocks[0] else {
        panic!("missing reasoning")
    };
    assert_eq!(reasoning.native.as_ref().unwrap().provider.as_str(), "lab");
    assert_eq!(
        response.blocks[1].binding().unwrap().provider.as_str(),
        "lab"
    );
    let answer = Item::assistant(response.blocks);
    assert_eq!(
        answer.tool_calls().next().unwrap().arguments,
        json!({"name":"a"})
    );
    request
        .items
        .push(RequestItem::new("answer", answer.clone()));
    request.items.push(RequestItem::new(
        "file",
        Item::user(vec![
            ToolResultBlock::new("call_0", vec![ContentBlock::text("a.txt")]).into(),
        ]),
    ));
    let next = lab.lower(&request).unwrap();
    let wire = body(&next);
    assert_eq!(wire["input"][1], items[0]);
    assert_eq!(wire["input"][2], items[1]);
    assert_eq!(wire["input"][4]["call_id"], "call_0");
    assert_eq!(wire["input"][4]["type"], "function_call_output");
    let other = OpenResponsesClient::new("other", &base)
        .unwrap()
        .with_model("gpt-5.4", [Feature::Reasoning]);
    let foreign = other.lower(&request).unwrap();
    assert!(!body(&foreign).to_string().contains("private"));
    assert_eq!(
        foreign
            .transformations
            .iter()
            .filter(|change| change.change == Change::OmittedBound)
            .count(),
        2
    );
    request.items[1] = RequestItem::copy("copied", answer);
    assert!(
        !body(&lab.lower(&request).unwrap())
            .to_string()
            .contains("private")
    );
}

#[tokio::test]
async fn nested_wire_errors_cancellation_and_misrouted_requests_do_not_retry() {
    let server = MockServer::start().await;
    let client = client(&server.uri());
    let mut request = client.lower(&question()).unwrap();
    let frame = json!({"type":"error","sequence_number":0,"error":{"type":"invalid_request_error","message":"invalid input","code":"invalid_type","param":"input"}});
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(format!("data: {frame}\n\n"), "text/event-stream"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let err = send(&client, request.clone(), Credentials::None)
        .await
        .unwrap_err();
    assert_eq!(err.detail().unwrap().code.as_deref(), Some("invalid_type"));
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        client
            .stream(request.clone(), Credentials::None, cancel)
            .next()
            .await,
        Some(Err(ProviderError::Cancelled))
    ));
    request.adapter = verona_provider_openai::lower::adapter_info();
    assert!(matches!(
        send(&client, request, Credentials::None).await,
        Err(ProviderError::InvalidRequest(_))
    ));
}

#[path = "open_responses/acceptance.rs"]
mod acceptance;
#[path = "open_responses/state.rs"]
mod state;

#[tokio::test]
async fn phase_tagged_history_preserves_native_boundaries_without_duplicating_visible_text() {
    let server = MockServer::start().await;
    let lab = client(&server.uri());
    let mut request = question();
    let output =
        [("commentary", "Looking."), ("final_answer", "Found it.")].map(|(phase, text)| {
            json!({"type":"message", "role":"assistant", "phase":phase, "status":"completed",
            "content":[{"type":"output_text","text":text,"annotations":[]}]})
        });
    let frames = [
        json!({"type":"response.created","response":{"id":"one"}}),
        json!({"type":"response.completed","response":{"id":"one","output":output}}),
    ]
    .map(|frame| format!("data: {frame}\n\n"))
    .concat();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(frames, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let answer = send(&lab, lab.lower(&request).unwrap(), Credentials::None)
        .await
        .unwrap();
    let labeled = |phase: &str, text: &str| -> ContentBlock {
        TextBlock {
            native: Some(NativePayload {
                provider: "lab".into(),
                value: json!({"phase":phase}),
            }),
            ..TextBlock::new(text)
        }
        .into()
    };
    assert_eq!(
        answer.blocks,
        [
            labeled("commentary", "Looking."),
            labeled("final_answer", "Found it.")
        ]
    );
    // The engine sends the blocks back, each in a message with its phase.
    let mut next = request.clone();
    next.items
        .push(RequestItem::new("answer", Item::assistant(answer.blocks)));
    let wire = body(&lab.lower(&next).unwrap());
    let sent = |phase: &str, text: &str| {
        json!({"type":"message","role":"assistant","phase":phase,
            "content":[{"type":"output_text","text":text}]})
    };
    assert_eq!(
        wire["input"].as_array().unwrap()[1..],
        [
            sent("commentary", "Looking."),
            sent("final_answer", "Found it.")
        ]
    );
    // A host can still replay the original messages instead.
    assert_eq!(answer.passthrough.len(), 1);
    let terminal = &answer.passthrough[0];
    assert_eq!(terminal.provider.as_str(), "lab");
    let parts = terminal.data["response"]["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            OpaqueBlock {
                provider: terminal.provider.clone(),
                binding: Some(ProviderBinding::provider(terminal.provider.clone())),
                raw: item.clone(),
            }
            .into()
        })
        .collect();
    request
        .items
        .push(RequestItem::new("answer", Item::assistant(parts)));
    let wire = body(&lab.lower(&request).unwrap());
    assert_eq!(&wire["input"].as_array().unwrap()[1..], &output);
}

proptest::proptest! {
    #[test]
    fn unicode_history_preserves_content_role_and_source(
        history in proptest::collection::vec((0..3u8, ".{1,48}"), 1..10),
    ) {
        let lab = client("http://127.0.0.1:8080");
        let mut request = CanonicalRequest::new("local");
        for (i, (kind, text)) in history.iter().enumerate() {
            let role = [Role::User, Role::Assistant, Role::System][usize::from(*kind)];
            request.items.push(RequestItem::new(format!("m{i}"), Item::text(role, text)));
        }
        let lowered = lab.lower(&request).expect("portable history");
        proptest::prop_assert_eq!(lowered.unaccounted_sources(&request).len(), 0);
        let wire = body(&lowered);
        let items = wire["input"].as_array().expect("input array");
        proptest::prop_assert_eq!(items.len(), history.len());
        for ((kind, text), item) in history.iter().zip(items) {
            let (role, part) = match kind {
                0 => ("user", "input_text"),
                1 => ("assistant", "output_text"),
                _ => ("system", "input_text"),
            };
            proptest::prop_assert_eq!(&item["role"], role);
            proptest::prop_assert_eq!(&item["content"][0]["text"], text.as_str());
            proptest::prop_assert_eq!(&item["content"][0]["type"], part);
        }
    }
}

#[tokio::test]
async fn a_redirect_never_receives_the_key_or_the_conversation() {
    let key = Credentials::ApiKey(Secret::new("fixture-key"));
    verona_testkit::redirect::refused_by_adapter(client, &question(), &key).await;
}
