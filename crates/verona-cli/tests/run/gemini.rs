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

fn google(project: &Fixture, server: &MockServer, subcommand: &str) -> Command {
    let mut cmd = project.subcommand(&server.uri(), subcommand);
    cmd.env_remove("ANTHROPIC_API_KEY")
        .env("GEMINI_API_KEY", "local-gemini-only")
        .env("GEMINI_BASE_URL", format!("{}/v1beta", server.uri()));
    cmd
}

fn parts(body: &Value) -> Vec<&Value> {
    body["contents"]
        .as_array()
        .expect("Gemini history")
        .iter()
        .flat_map(|item| item["parts"].as_array().expect("Gemini parts"))
        .collect()
}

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
        .expect(3)
        .mount(&server)
        .await;
    let project = Fixture::new();
    std::fs::write(project.0.join("greeting.txt"), "a local greeting").unwrap();
    let result = google(&project, &server, "run")
        .args(["Read greeting.txt.", "--output-format", "text"])
        .output()
        .await
        .unwrap();
    let out = String::from_utf8_lossy(&result.stdout);
    let diagnostics = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{diagnostics}");
    assert!(out.contains("Hello, Vérona!"), "{out}");
    assert!(!out.contains("local-gemini-only") && !diagnostics.contains("local-gemini-only"));

    // Reopen the journal in a new process. Both the signed function and
    // the signature on the final empty text part must stay in place.
    let next = google(&project, &server, "sessions")
        .args([
            "resume",
            "--latest",
            "--prompt",
            "Repeat the greeting.",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        next.status.success(),
        "{}",
        String::from_utf8_lossy(&next.stderr)
    );
    let summary: Value = serde_json::from_slice(&next.stdout).unwrap();
    assert_eq!(summary["text"], "Hello, Vérona!");
    let sent = server.received_requests().await.unwrap();
    let second: Value = sent[1].body_json().unwrap();
    let resumed: Value = sent[2].body_json().unwrap();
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
    let history = parts(&second);
    let call = history
        .iter()
        .find(|part| part["functionCall"]["name"] == "read")
        .unwrap();
    assert_eq!(call["functionCall"]["id"], "read-01");
    assert_eq!(call["thoughtSignature"], "c2lnbmF0dXJlLTE=");
    let reply = history
        .iter()
        .find(|part| part["functionResponse"]["id"] == "read-01")
        .unwrap();
    assert!(
        reply["functionResponse"]["response"]
            .to_string()
            .contains("a local greeting")
    );
    let reopened = parts(&resumed);
    assert!(reopened.contains(call) && reopened.contains(reply));
    assert!(reopened.contains(&&json!({"text":"","thoughtSignature":"c2lnbmF0dXJlLTI="})));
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
