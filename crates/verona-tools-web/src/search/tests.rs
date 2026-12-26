//! Native selection, privacy boundaries and bounded API search (#204).
use super::*;
use proptest::prelude::*;
use verona_provider::{http::ProxyConfig, request::ToolDefinition};
use verona_tools::context::test_operation_id;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path, query_param},
};

fn tool(endpoint: String) -> WebSearch {
    WebSearch::build(
        Settings {
            hosted: true,
            searxng_url: Some(endpoint.try_into().unwrap()),
        },
        HttpConfig {
            proxy: ProxyConfig::Disabled,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap()
}

#[test]
fn a_client_that_cannot_be_built_says_why() {
    let config = HttpConfig {
        user_agent: "private\nagent".into(),
        ..HttpConfig::default()
    };
    let settings = Settings {
        hosted: false,
        searxng_url: Some("https://example.org/private".parse().unwrap()),
    };
    let error = WebSearch::build(settings, config).unwrap_err().to_string();
    assert_eq!(
        error,
        "Could not configure web search transport: invalid HTTP client configuration: builder error: failed to parse header value"
    );
}

#[test]
fn frozen_search_registration_keeps_the_original_endpoint_array() {
    let hosted = WebSearch::configured(Settings {
        hosted: true,
        searxng_url: None,
    })
    .unwrap()
    .unwrap()
    .registration();
    let endpoint = tool("https://EXAMPLE.org:443/search".into()).registration();
    for (registration, frozen) in [
        (hosted, r#"{"hosted":true,"endpoint":null}"#),
        (
            endpoint,
            concat!(
                r#"{"hosted":true,"endpoint":[122,148,80,226,26,147,146,134,125,183,52,255,24,126,123,22,"#,
                "159,203,241,119,85,140,187,31,204,196,8,216,146,23,137,181]}"
            ),
        ),
    ] {
        assert_eq!(serde_json::to_string(&registration).unwrap(), frozen);
        assert_eq!(
            serde_json::from_str::<Registration>(frozen).unwrap(),
            registration
        );
    }
    assert_eq!(
        endpoint,
        tool("https://example.org/search".into()).registration()
    );
    for invalid in [vec![0; 31], vec![0; 33], vec![256; 32], vec![-1; 32]] {
        assert!(
            serde_json::from_value::<Registration>(json!({"hosted":true,"endpoint":invalid}))
                .is_err()
        );
    }
}

#[test]
fn only_supported_adapters_with_a_surviving_approved_tool_offer_native_search() {
    let registration = tool("https://example.org/search".into()).registration();
    assert!(
        !serde_json::to_string(&registration)
            .unwrap()
            .contains("example.org")
    );
    for (provider, model, expected) in [
        ("openai", "gpt-5.4-2026-03-05", Some("web_search")),
        ("openai", "gpt-6.3-astra", Some("web_search")),
        ("openai", "gpt-5.4-20-alias", None),
        (
            "anthropic",
            "claude-haiku-4-5-20251001",
            Some("web_search_20250305"),
        ),
        ("anthropic", "claude-opus-5-6", Some("web_search_20250305")),
        (
            "anthropic",
            "claude-sonnet-5-6",
            Some("web_search_20250305"),
        ),
        ("anthropic", "claude-fable-5", Some("web_search_20250305")),
        ("anthropic", "claude-fable-5-1", Some("web_search_20250305")),
        ("anthropic", "claude-fable-5-2", Some("web_search_20250305")),
        (
            "anthropic",
            "claude-mythos-preview",
            Some("web_search_20250305"),
        ),
        ("anthropic", "claude-mythos-5", Some("web_search_20250305")),
        (
            "anthropic",
            "claude-mythos-5-1",
            Some("web_search_20250305"),
        ),
        (
            "anthropic",
            "claude-mythos-5-2",
            Some("web_search_20250305"),
        ),
        // The Claude API has retired these.
        ("anthropic", "claude-sonnet-4-5", None),
        ("anthropic", "claude-sonnet-4-5-20250929", None),
        ("anthropic", "claude-opus-4-1", None),
        ("anthropic", "claude-opus-4-1-20250805", None),
        ("anthropic", "claude-opus-4", None),
        ("anthropic", "claude-opus-4-20250514", None),
        ("anthropic", "claude-sonnet-4", None),
        ("anthropic", "claude-sonnet-4-20250514", None),
        // Only a base id, alone or dated, is accepted.
        ("anthropic", "anthropic/claude-haiku-4-5", None),
        ("anthropic", "us.anthropic.claude-haiku-4-5", None),
        ("anthropic", "claude-haiku-4-5@20251001", None),
        ("anthropic", "claude-haiku-4-5-latest", None),
        ("anthropic", "claude-haiku-4-5-20251001-v1:0", None),
        ("openai", "claude-haiku-4-5", None),
        ("bedrock", "claude-haiku-4-5", None),
        ("vertex", "claude-haiku-4-5", None),
        ("azure.r.d", "gpt-5.4", None),
        ("chat", "gpt-5.4", None),
        ("anthropic", "unknown", None),
    ] {
        let adapter = AdapterId::new(provider);
        let mut request = CanonicalRequest::new(model);
        registration.select(&mut request, &adapter, true);
        assert_eq!(request.preamble.tools, Vec::<ToolDefinition>::new());
        let function = ToolDefinition::function("original", "web_search", "Search", json!({}));
        request.preamble.tools.push(function.clone());
        registration.select(&mut request, &adapter, false);
        assert_eq!(request.preamble.tools, std::slice::from_ref(&function));
        registration.select(&mut request, &adapter, true);
        assert_eq!(request.preamble.tools.len(), 1);
        let selected = &request.preamble.tools[0];
        assert_eq!(selected.source, function.source);
        if let Some(expected) = expected {
            let ToolSpec::Native {
                provider,
                definition,
                ..
            } = &selected.spec
            else {
                panic!("native search")
            };
            assert_eq!(provider.as_str(), adapter.as_str());
            assert_eq!(definition["type"], expected);
        } else {
            assert_eq!(*selected, function);
        }
    }
    assert!(!responses_search("gpt-5", Some(ReasoningEffort::Minimal)));
}

#[tokio::test]
async fn only_the_host_selects_a_destination() {
    assert!(
        WebSearch::configured(Settings::default())
            .unwrap()
            .is_none()
    );
    let native = WebSearch::configured(Settings {
        hosted: true,
        ..Default::default()
    })
    .unwrap()
    .unwrap();
    let mut request = CanonicalRequest::new("unsupported");
    request.preamble.tools.push(ToolDefinition::function(
        "source",
        "web_search",
        "Search",
        json!({}),
    ));
    native
        .registration()
        .select(&mut request, &ANTHROPIC_ADAPTER, true);
    assert_eq!(request.preamble.tools, Vec::<ToolDefinition>::new());
    assert!(
        native
            .call(
                &ToolContext::new(test_operation_id(1)),
                json!({"query":"docs"})
            )
            .await
            .is_err()
    );
}

#[test]
fn search_roots_are_checked_when_the_host_settings_are_read() {
    let settings =
        |url: &str| serde_json::from_value::<Settings>(json!({"hosted":true,"searxng_url":url}));
    for accepted in [
        "http://LOCALHOST/search",
        "http://127.0.0.2/search",
        "http://[::1]:8080/search",
        "https://example.org/search",
    ] {
        assert!(
            WebSearch::configured(settings(accepted).unwrap())
                .unwrap()
                .is_some()
        );
    }
    for invalid in [
        "file:///search",
        "http://example.com/search",
        "https://user:secret@example.com/search",
        "https://example.org/?key=secret",
        "https://example.org/#fragment",
        "https://*.example.org/search",
        "https://example..org/search",
        "https://example.org/\tsearch",
        &format!("https://example.org/{}", "a".repeat(8192)),
    ] {
        let err = settings(invalid).unwrap_err();
        assert!(!err.to_string().contains("secret"));
    }
}

#[tokio::test]
async fn only_one_escaped_query_reaches_the_configured_service() {
    let api = MockServer::start().await;
    let query = "A+B &format=html #文";
    Mock::given(method("GET")).and(path("/search"))
        .and(query_param("q", query)).and(query_param("format","json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results":[
            {"title":"Bad","url":"data:private"},
            {"url":"https://docs.example.org/","title":"Rust","content":"Read the book","extra":"private"}
        ]}))).expect(1).mount(&api).await;
    let web = tool(format!("{}/search", api.uri()));
    let ctx = ToolContext::new(test_operation_id(1));
    for args in [
        json!({"query":" "}),
        json!({"query":"a".repeat(513)}),
        json!({"query":"Hi","url":"https://other.example/"}),
    ] {
        assert!(matches!(
            web.call(&ctx, args).await,
            Err(ToolError::InvalidArguments { .. })
        ));
    }
    let result = web.call(&ctx, json!({"query":query})).await.unwrap();
    assert_eq!(
        result.structured,
        Some(json!({"trusted":false,"source":"web_search","results":[
            {"title":"Rust","url":"https://docs.example.org/","snippet":"Read the book"}
        ]}))
    );
    assert!(result.joined_text().contains("Untrusted web search"));
    assert!(!result.joined_text().contains("private"));
    ctx.cancellation().cancel();
    assert_eq!(
        web.call(&ctx, json!({"query":query})).await,
        Err(ToolError::Cancelled)
    );
}

#[tokio::test]
async fn an_invalid_query_names_the_character_limit() {
    let web = tool("https://search.example.org/search".to_owned());
    for query in [" ".to_owned(), "x".repeat(MAX_QUERY_CHARS + 1)] {
        let error = web
            .call(
                &ToolContext::new(test_operation_id(1)),
                json!({"query":query}),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid arguments: Expected only a nonempty query of up to 512 characters without \
             control characters."
        );
    }
}

#[tokio::test]
async fn failed_redirected_or_oversized_responses_do_not_disclose_the_body_or_query() {
    let api = MockServer::start().await;
    let other = MockServer::start().await;
    for (name, response) in [
        (
            "redirect",
            ResponseTemplate::new(302).insert_header("Location", other.uri()),
        ),
        (
            "error",
            ResponseTemplate::new(403).set_body_string("private"),
        ),
        (
            "invalid",
            ResponseTemplate::new(200).set_body_string("private"),
        ),
        (
            "large",
            ResponseTemplate::new(200)
                .set_body_string(" ".repeat(MAX_BODY_BYTES) + r#"{"results":[]}"#),
        ),
    ] {
        Mock::given(path(format!("/{name}")))
            .respond_with(response)
            .expect(1)
            .mount(&api)
            .await;
        let web = tool(format!("{}/{name}", api.uri()));
        let error = web
            .call(
                &ToolContext::new(test_operation_id(1)),
                json!({"query":"private"}),
            )
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("private"));
        if name == "large" {
            assert_eq!(error.to_string(), "Search response exceeds 1 MiB.");
        }
    }
    assert!(other.received_requests().await.unwrap().is_empty());
}

proptest! {
    #[test]
    fn limits_preserve_unicode_prefixes(s in ".{1,60}") {
        let long = format!("{}{}", "a".repeat(254),s.repeat(1 + 770 / s.len()));
        let item = json!({"title":long,"url":"https://example.org/","content":long});
        let bytes = serde_json::to_vec(&json!({"results":vec![item;10]})).unwrap();
        let data = results(&bytes).unwrap().structured.unwrap();
        let items = data["results"].as_array().unwrap();
        prop_assert_eq!(items.len(), MAX_RESULTS);
        for (field, limit) in [("title",256),("snippet",1024)] {
            let out = items[0][field].as_str().unwrap();
            prop_assert!(out.len() <= limit && long.starts_with(out));
        }
    }
}
