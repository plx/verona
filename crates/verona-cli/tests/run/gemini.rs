//! Select Google from the host and replay a full read round through the CLI (#158).

use super::*;

const READ: &str = concat!(
    include_str!("../../../verona-provider-compat/tests/fixtures/gemini/read.sse"),
    "\n"
);
const ANSWER: &str = concat!(
    include_str!("../../../verona-provider-compat/tests/fixtures/gemini/answer.sse"),
    "\n"
);

#[tokio::test]
async fn google_role_returns_the_file_and_original_signature_to_gemini() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-4-carbon:streamGenerateContent"))
        .and(header("x-goog-api-key", "local-gemini-only"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = request.body_json().expect("native JSON");
            let stream = if body["contents"].to_string().contains("functionResponse") {
                ANSWER
            } else {
                READ
            };
            ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
        })
        .expect(2)
        .mount(&server)
        .await;
    let project = Fixture::new();
    std::fs::write(project.0.join("greeting.txt"), "a local greeting").unwrap();
    let result = project
        .command(&server.uri())
        .env_remove("ANTHROPIC_API_KEY")
        .env("GEMINI_API_KEY", "local-gemini-only")
        .env("GEMINI_BASE_URL", format!("{}/v1beta", server.uri()))
        .args(["Read greeting.txt.", "--output-format", "text"])
        .output()
        .await
        .unwrap();
    let out = String::from_utf8_lossy(&result.stdout);
    let diagnostics = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{diagnostics}");
    assert!(out.contains("Hello, Vérona!"), "{out}");
    assert!(!out.contains("local-gemini-only") && !diagnostics.contains("local-gemini-only"));
    let sent = server.received_requests().await.unwrap();
    let second: Value = sent[1].body_json().unwrap();
    assert_eq!(
        second["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "high"
    );
    assert!(
        second["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "read")
    );
    let parts: Vec<_> = second["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| item["parts"].as_array().unwrap())
        .collect();
    let call = parts
        .iter()
        .find(|part| part["functionCall"]["name"] == "read")
        .unwrap();
    assert_eq!(call["functionCall"]["id"], "read-01");
    assert_eq!(call["thoughtSignature"], "c2lnbmF0dXJlLTE=");
    let reply = parts
        .iter()
        .find(|part| part["functionResponse"]["id"] == "read-01")
        .unwrap();
    assert!(
        reply["functionResponse"]["response"]
            .to_string()
            .contains("a local greeting")
    );
}

#[tokio::test]
async fn google_role_inspection_stays_offline_and_rejects_invalid_roots() {
    let server = MockServer::start().await;
    let project = Fixture::new();
    for (base, code) in [
        (server.uri(), 0),
        ("https://bad-root.test/v1beta?key=bogus".into(), 1),
    ] {
        let result = project
            .subcommand(&server.uri(), "models")
            .env("GEMINI_API_KEY", "local-gemini-only")
            .env("GEMINI_BASE_URL", base)
            .args([
                "resolve",
                "main",
                "--explain",
                "--json",
                "-c",
                "providers.priority.global=['google']",
            ])
            .output()
            .await
            .unwrap();
        let out = String::from_utf8_lossy(&result.stdout);
        assert_eq!(result.status.code(), Some(code), "{out}");
        assert!(!out.contains("local-gemini-only") && !out.contains("bogus"));
        let body: Value = serde_json::from_slice(&result.stdout).unwrap();
        if code == 0 {
            assert_eq!(body["provider"], "google");
            assert_eq!(body["model"], "gemini-4-carbon");
        } else {
            assert!(body["error"].is_string());
            assert!(out.contains("invalid google transport settings"));
        }
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}
