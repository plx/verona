//! Discovery exercises the loopback API with deterministic metadata (#197).

use super::*;

async fn metadata(server: &MockServer, target: &str, payload: Value) {
    Mock::given(method("GET"))
        .and(path(target))
        .respond_with(ResponseTemplate::new(200).set_body_json(payload))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn discovery_uses_allocated_windows_without_loading_models() {
    let endpoint = MockServer::start().await;
    let url = format!("{}/v1/", endpoint.uri());
    metadata(
        &endpoint,
        "/api/ps",
        json!({"models":[
            {"name":"other","model":"running:2b","context_length":4096},
            {"name":"cloud","remote_host":"https://example.invalid"},
            {"name":"alias","remote_model":"remote:1b"},
            {"name":"fallback"}
        ]}),
    )
    .await;
    let running = Ollama.discover(&url).await.unwrap();
    assert_eq!(running.len(), 2);
    assert_eq!(running[0].id, "fallback");
    assert_eq!(running[0].context_window, None);
    assert_eq!(running[0].suggested_output_limit, None);
    assert_eq!(running[1].id, "running:2b");
    assert_eq!(running[1].context_window, Some(4096));
    assert_eq!(running[1].suggested_output_limit, Some(1024));

    metadata(
        &endpoint,
        "/api/v1/models",
        json!({"models":[
            {"key":"small","type":"llm","max_context_length":65536,"loaded_instances":[
                {"id":"llm:2","config":{"context_length":8192}},
                {"id":"llm:1","config":{"context_length":2048}}]},
            {"key":"idle","type":"llm","max_context_length":65536,"loaded_instances":[]},
            {"key":"embedding","type":"embedding","loaded_instances":[]}
        ]}),
    )
    .await;
    let studio = LmStudio.discover(&url).await.unwrap();
    assert_eq!(studio.len(), 3);
    assert_eq!((&*studio[0].id, studio[0].context_window), ("idle", None));
    assert_eq!(
        (&*studio[1].id, studio[1].context_window),
        ("llm:1", Some(2048))
    );
    assert_eq!(
        (&*studio[2].id, studio[2].context_window),
        ("llm:2", Some(8192))
    );

    metadata(
        &endpoint,
        "/v1/models",
        json!({"data":[
            {"id":"org/tiny","max_model_len":32768}
        ]}),
    )
    .await;
    let vllm = Vllm.discover(&url).await.unwrap();
    assert_eq!(vllm[0].id, "org/tiny");
    assert_eq!(vllm[0].context_window, Some(32768));
    assert_eq!(vllm[0].suggested_output_limit, Some(4096));
    for req in endpoint.received_requests().await.unwrap() {
        assert_eq!(req.body, Vec::<u8>::new());
        assert!(!req.headers.contains_key("authorization"));
    }
}

#[tokio::test]
async fn llama_cpp_only_associates_slot_properties_with_a_single_model() {
    for router in [true, false] {
        let endpoint = MockServer::start().await;
        let url = format!("{}/v1", endpoint.uri());
        let mut rows = vec![json!({"id":"a","meta":{"n_ctx_train":65536}})];
        if router {
            rows.push(json!({"id":"b"}));
        } else {
            metadata(
                &endpoint,
                "/props",
                json!({"default_generation_settings":{"n_ctx":1024}}),
            )
            .await;
        }
        metadata(&endpoint, "/v1/models", json!({"data":rows})).await;
        let discovered = LlamaCpp.discover(&url).await.unwrap();
        assert_eq!(discovered.len(), rows.len());
        assert_eq!(discovered[0].context_window, (!router).then_some(1024));
        assert_eq!(
            endpoint.received_requests().await.unwrap().len(),
            if router { 1 } else { 2 }
        );
    }
}

#[tokio::test]
async fn bad_metadata_does_not_yield_partial_or_ambiguous_results() {
    for bad in [
        json!({}),
        json!({"data":[{"id":"a"},{"id":"a","max_model_len":128}]}),
        json!({"data":[{"id":"a"},{"id":"b","max_model_len":1}]}),
        json!({"data":[{"id":"a\njunk"}]}),
        json!({"data":[{"id":""}]}),
        json!({"data":[{"id":"a","max_model_len":"256"}]}),
    ] {
        let endpoint = MockServer::start().await;
        metadata(&endpoint, "/v1/models", bad).await;
        assert!(matches!(
            Vllm.discover(&format!("{}/v1", endpoint.uri())).await,
            Err(DiscoveryError::Invalid)
        ));
    }
}

#[tokio::test]
async fn profiles_stay_on_loopback_and_discovery_bounds_responses() {
    for url in [
        "http:///127.0.0.1/v1",
        "https://example.org/v1",
        "http://127.0.0.1/api",
        "http://localhost.evil.invalid/v1",
        "http://user@localhost/v1",
        "http://localhost/v1?q",
        "http://[::1]/v1#fragment",
    ] {
        assert!(Ollama.client("local", url).is_err());
        assert!(matches!(
            Ollama.discover(url).await,
            Err(DiscoveryError::Endpoint(_))
        ));
    }
    for url in [
        "http://[::1]:8080/v1",
        "http://localhost:8080/v1",
        "http://127.1.2.3/v1",
        "https://127.0.0.2/v1",
    ] {
        assert!(Ollama.client("local", url).is_ok());
    }
    let endpoint = MockServer::start().await;
    let url = format!("{}/v1", endpoint.uri());
    Mock::given(path("/api/ps"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/rejected", endpoint.uri())),
        )
        .expect(1)
        .mount(&endpoint)
        .await;
    let refused = Ollama.discover(&url).await.unwrap_err();
    assert_eq!(
        ErrorChain::new(&refused).to_string(),
        "local model discovery failed while requesting metadata: HTTP 302 Found"
    );
    assert_eq!(endpoint.received_requests().await.unwrap().len(), 1);
    metadata(
        &endpoint,
        "/v1/models",
        json!({"data":[],"extra":"a".repeat(1024*1024)}),
    )
    .await;
    assert!(matches!(
        Vllm.discover(&url).await,
        Err(DiscoveryError::TooLarge)
    ));
}

#[tokio::test]
async fn a_failed_discovery_says_why_without_the_url_or_the_servers_text() {
    let endpoint = MockServer::start().await;
    Mock::given(path("/api/ps"))
        .respond_with(ResponseTemplate::new(503).set_body_string("private text"))
        .mount(&endpoint)
        .await;
    let answered = format!("{}/v1", endpoint.uri());
    // Nothing listens on a port that was just released.
    let free = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let closed = format!("http://{}/v1", free.local_addr().expect("address"));
    drop(free);
    for (url, reason) in [
        (answered, "HTTP 503 Service Unavailable"),
        (closed, "connection refused"),
    ] {
        let error = Ollama.discover(&url).await.unwrap_err();
        assert_eq!(
            ErrorChain::new(&error).to_string(),
            format!("local model discovery failed while requesting metadata: {reason}")
        );
        assert!(!format!("{error:?}").contains("private"), "{error:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_discovery_that_gets_no_answer_says_so() {
    // The kernel accepts the connection, and nothing answers on it.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/v1", silent.local_addr().expect("address"));
    let error = Ollama.discover(&url).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "local model discovery failed while requesting metadata: the server did not answer in time"
    );
}

#[tokio::test]
async fn a_discovery_whose_connection_drops_says_so() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/v1", listener.local_addr().expect("address"));
    let closing = tokio::task::spawn_blocking(move || drop(listener.accept().expect("accept")));
    let error = Ollama.discover(&url).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "local model discovery failed while requesting metadata: the connection failed"
    );
    closing.await.expect("close the connection");
}

proptest! {
    #[test]
    fn output_reservation_preserves_input_space(window: u64) {
        if let Some(output) = suggested_output_limit(window) {
            prop_assert!(output > 0 && output < window && output <= 4096);
            prop_assert_eq!(output, (window/4).clamp(1,4096));
        } else {
            prop_assert!(window < 2);
        }
    }
}
