//! A native PDF selected by the headless read tool reaches the following Messages request (#227).
use base64::prelude::{BASE64_STANDARD, Engine as _};

use super::{
    Fixture, Mock, MockServer, ResponseTemplate, Value, json, method, response, response_with,
};

#[tokio::test]
async fn read_sends_only_the_requested_pdf_page_as_a_document() {
    let server = MockServer::start().await;
    let fixture = Fixture::new();
    std::fs::write(
        fixture.0.join("notes.pdf"),
        include_bytes!("../../../verona-tools-fs/tests/fixtures/three-pages.pdf"),
    )
    .expect("write fixture");
    let parts = read_result(
        &server,
        &fixture,
        json!({"path":"notes.pdf","offset":2,"limit":1}),
    )
    .await;
    assert_eq!(parts[0]["text"], "PDF pages 2–2 of 3.");
    assert_eq!(parts[1]["type"], "document");
    assert_eq!(parts[1]["source"]["media_type"], "application/pdf");
    let pdf = parts[1]["source"]["data"].as_str().expect("inline PDF");
    let bytes = BASE64_STANDARD.decode(pdf).expect("native PDF bytes");
    let objects = String::from_utf8_lossy(&bytes);
    assert!(objects.contains("ABCDEF>"), "selected page image");
    assert!(!objects.contains("DECADE>"), "omitted page image");
    assert!(!objects.contains("private omitted form contents"));
    assert_eq!(
        verona_tools_fs::documents::extract_pdf_text(pdf)
            .unwrap()
            .trim(),
        "second page text"
    );
}

async fn read_result(server: &MockServer, fixture: &Fixture, arguments: Value) -> Vec<Value> {
    Mock::given(method("POST"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = req.body_json().expect("Messages request");
            let data = if body["messages"].to_string().contains("document-call") {
                response()
            } else {
                response_with(
                    &json!({"type":"tool_use","id":"document-call","name":"read","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":arguments.to_string()}),
                    "tool_use",
                )
            };
            ResponseTemplate::new(200).set_body_raw(data, "text/event-stream")
        })
        .expect(2)
        .mount(server)
        .await;
    let out = fixture
        .command(&server.uri())
        .arg("Read the requested document.")
        .output()
        .await
        .expect("run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let captured = server.received_requests().await.expect("requests");
    let body: Value = captured[1].body_json().expect("follow-up");
    let messages = body["messages"].as_array().expect("messages");
    let result = messages
        .iter()
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == "document-call")
        .expect("native tool result");
    result["content"].as_array().expect("mixed result").clone()
}

#[tokio::test]
async fn notebook_image_budget_keeps_the_following_messages_request_valid() {
    let fixture = Fixture::new();
    let server = MockServer::start().await;
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
    let displays = vec![
        json!({"output_type":"display_data","data":{"image/png":png,"text/plain":"figure"}});
        101
    ];
    let notebook = json!({"nbformat":4,"cells":[
        {"cell_type":"code","source":"draw()","outputs":displays},
        {"cell_type":"raw","source":"the final cell"}
    ]});
    std::fs::write(fixture.0.join("plots.ipynb"), notebook.to_string()).unwrap();
    let parts = read_result(&server, &fixture, json!({"path":"plots.ipynb"})).await;
    assert_eq!(parts.iter().filter(|p| p["type"] == "image").count(), 20);
    let text = parts
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect::<String>();
    assert!(text.contains("81 notebook image outputs omitted"), "{text}");
    assert!(text.contains("the final cell"), "{text}");
    assert_eq!(text.matches("figure").count(), 81);
}
