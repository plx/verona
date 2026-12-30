//! Domain permission checks before any network activity through the actual CLI (#177).

use super::{Fixture, Mock, MockServer, ResponseTemplate, method, path, response, response_with};
use serde_json::{Value, json};
use std::{
    fs,
    sync::atomic::{AtomicUsize, Ordering},
};

#[tokio::test]
async fn domain_rules_stop_denied_requests_and_label_the_approved_page() {
    let page = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/article"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<nav>Menu</nav><article><h1>Reference</h1><p>Keep <b>evidence</b>.</p></article>",
            "text/html",
        ))
        .expect(1)
        .mount(&page)
        .await;
    let provider = MockServer::start().await;
    let url = format!("{}/article", page.uri());
    let step = AtomicUsize::new(0);
    Mock::given(method("POST")).and(path("/v1/messages")).respond_with(move |_:&wiremock::Request| {
        let turn = step.fetch_add(1, Ordering::SeqCst);
        let stream = if turn.is_multiple_of(2) {
            response_with(
                &json!({"type":"tool_use","name":"web_fetch","id":format!("fetch-{turn}"),"input":{}}),
                &json!({"type":"input_json_delta","partial_json":json!({"url":url}).to_string()}),
                "tool_use",
            )
        } else {
            response()
        };
        ResponseTemplate::new(200).set_body_raw(stream,"text/event-stream")
    }).expect(6).mount(&provider).await;
    let fixture = Fixture::new();
    let dir = fixture.root.join("home/config");
    fs::create_dir_all(&dir).expect("private config");
    for (effect, domain, allowed) in [
        ("deny", "127.0.0.1", false),
        ("allow", "example.org", false),
        ("allow", "127.0.0.1", true),
    ] {
        let broad = if effect == "deny" {
            "[[permissions.rules]]\neffect='allow'\ntool={name='web_fetch'}\n"
        } else {
            ""
        };
        fs::write(dir.join("config.toml"), format!(
            "{broad}[[permissions.rules]]\neffect='{effect}'\ntool={{name='web_fetch'}}\nargs=[{{domain='{domain}'}}]\n"
        )).expect("write domain policy");
        let output = fixture.run(&provider.uri(), "json").await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let calls = provider.received_requests().await.expect("requests");
        let request: Value = calls
            .last()
            .expect("follow-up")
            .body_json()
            .expect("request JSON");
        let content = request["messages"]
            .as_array()
            .expect("messages")
            .last()
            .expect("results")["content"]
            .to_string();
        assert_eq!(
            page.received_requests()
                .await
                .expect("fetch attempts")
                .len(),
            usize::from(allowed)
        );
        if allowed {
            assert!(
                content.contains("Untrusted web content from 127.0.0.1"),
                "{content}"
            );
            assert!(
                content.contains("# Reference") && content.contains("**evidence**"),
                "{content}"
            );
            assert!(!content.contains("Menu"));
        } else {
            assert!(content.contains("Permission denied"), "{content}");
        }
    }
}
