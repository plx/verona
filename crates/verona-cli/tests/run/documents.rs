//! A native PDF selected by the headless read tool reaches the following Messages request (#227).
use base64::prelude::{BASE64_STANDARD, Engine as _};

use super::{
    Fixture, Mock, MockServer, ResponseTemplate, Value, json, method, response, response_with,
};

fn observed_parts(result: &Value) -> Vec<Value> {
    let (notice, parts) = result["content"]
        .as_array()
        .expect("result content array")
        .split_first()
        .expect("tool observation notice");
    assert_eq!(
        notice,
        &json!({"type":"text","text":verona_permissions::provenance::TOOL_NOTICE})
    );
    parts.to_vec()
}

#[tokio::test]
async fn read_sends_only_the_requested_pdf_page_as_a_document() {
    let server = MockServer::start().await;
    let fixture = Fixture::new();
    std::fs::write(
        fixture.root.join("notes.pdf"),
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

#[tokio::test]
async fn a_pdf_with_an_embedded_credential_is_withheld_from_the_journal_and_next_request() {
    let server = MockServer::start().await;
    let fixture = Fixture::new();
    let original = include_bytes!("../../../verona-tools-fs/tests/fixtures/three-pages.pdf");
    let mut bytes = original.to_vec();
    let text = b"second page text";
    let offset = bytes
        .windows(text.len())
        .position(|window| window == text)
        .unwrap();
    bytes[offset..offset + text.len()].copy_from_slice(b"fixture-only-key");
    std::fs::write(fixture.root.join("notes.pdf"), &bytes).unwrap();
    let parts = read_result(&server, &fixture, json!({"path":"notes.pdf"})).await;
    assert_eq!(parts[1]["type"], "text");
    assert_eq!(parts[1]["text"], "[REDACTED]");
    let home = fixture.root.join("home");
    super::secret_output::assert_storage_scrubbed(&home, BASE64_STANDARD.encode(&bytes).as_bytes());
    super::secret_output::assert_storage_scrubbed(&home, b"fixture-only-key");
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
    observed_parts(result)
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
    std::fs::write(fixture.root.join("plots.ipynb"), notebook.to_string()).unwrap();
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

fn paginated_manual() -> Vec<u8> {
    use lopdf::{Dictionary, Document, Object, Stream, dictionary};
    let mut doc = Document::with_version("1.5");
    let parent = doc.new_object_id();
    let font =
        doc.add_object(dictionary! {"Type"=>"Font","Subtype"=>"Type1","BaseFont"=>"Helvetica"});
    let mut children = Vec::new();
    for page in 1..=101 {
        let body = format!("BT /F1 12 Tf (Manual page {page}.) Tj ET");
        let contents = doc.add_object(Stream::new(Dictionary::new(), body.into_bytes()));
        let id = doc.add_object(dictionary! {"Type"=>"Page","Parent"=>parent,"Contents"=>contents});
        children.push(Object::Reference(id));
    }
    doc.set_object(
        parent,
        dictionary! {"Type"=>"Pages","Count"=>101,"Kids"=>children,
        "Resources"=>dictionary!{"Font"=>dictionary!{"F1"=>font}},
        "MediaBox"=>vec![0.into(),0.into(),300.into(),300.into()]},
    );
    let root = doc.add_object(dictionary! {"Type"=>"Catalog","Pages"=>parent});
    doc.trailer.set("Root", root);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("save generated manual");
    bytes
}

#[tokio::test]
async fn reading_101_pages_keeps_the_newest_window_native_on_a_200k_model() {
    let fixture = Fixture::new();
    let server = MockServer::start().await;
    std::fs::write(fixture.root.join("manual.pdf"), paginated_manual()).unwrap();
    Mock::given(method("POST"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = req.body_json().expect("Messages request");
            let messages = body["messages"].to_string();
            let next = if !messages.contains("first-window") {
                Some(("first-window", json!({"path":"manual.pdf"})))
            } else if !messages.contains("last-window") {
                Some(("last-window", json!({"path":"manual.pdf","offset":101})))
            } else {
                None
            };
            let sse = next.map_or_else(response, |(id, args)| {
                response_with(
                    &json!({"type":"tool_use","id":id,"name":"read","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":args.to_string()}),
                    "tool_use",
                )
            });
            ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
        })
        .expect(3)
        .mount(&server)
        .await;
    let out = fixture
        .command(&server.uri())
        .args(["--model", "claude-haiku-4-5", "Read every page."])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = server.received_requests().await.unwrap();
    let result = |index: usize, id: &str| {
        let body: Value = requests[index].body_json().unwrap();
        let result = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .find(|p| p["tool_use_id"] == id)
            .unwrap();
        observed_parts(result)
    };
    let first = result(1, "first-window");
    assert_eq!(first[1]["type"], "document");
    let final_first = result(2, "first-window");
    assert_eq!(final_first[1]["type"], "text");
    assert!(
        final_first[1]["text"]
            .as_str()
            .unwrap()
            .contains("Manual page 100.")
    );
    let last = result(2, "last-window");
    assert_eq!(last[1]["type"], "document");
    let data = last[1]["source"]["data"].as_str().unwrap();
    assert_eq!(
        verona_tools_fs::documents::extract_pdf_text(data)
            .unwrap()
            .trim(),
        "Manual page 101."
    );
}
