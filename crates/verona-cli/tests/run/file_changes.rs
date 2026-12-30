//! File-change feedback through the real CLI and the next provider request (#174).
use super::{
    Fixture, Mock, MockServer, ResponseTemplate, Value, json, method, response, response_with,
};

#[tokio::test]
async fn external_edit_is_reported_once_and_a_stale_write_is_refused() {
    let server = MockServer::start().await;
    let fixture = Fixture::new();
    let file = fixture.root.join("watched.txt");
    std::fs::write(&file, "original bytes").expect("file");
    let target = file.clone();
    Mock::given(method("POST"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = req.body_json().expect("Messages request");
            let history = body["messages"].to_string();
            let next = if !history.contains("read-watch") {
                Some(("read-watch", "read", json!({"path":"watched.txt"})))
            } else if !history.contains("write-watch") {
                std::fs::write(&target, "external replacement").expect("outside edit");
                Some((
                    "write-watch",
                    "write",
                    json!({"path":"watched.txt","content":"unexpected overwrite"}),
                ))
            } else {
                None
            };
            let data = next.map_or_else(response, |(id, name, args)| {
                response_with(
                    &json!({"type":"tool_use","id":id,"name":name,"input":{}}),
                    &json!({"type":"input_json_delta","partial_json":args.to_string()}),
                    "tool_use",
                )
            });
            ResponseTemplate::new(200).set_body_raw(data, "text/event-stream")
        })
        .expect(3)
        .mount(&server)
        .await;
    let out = fixture
        .command(&server.uri())
        .args([
            "--permission-mode",
            "accept-edits",
            "Read and update watched.txt.",
        ])
        .output()
        .await
        .expect("run CLI");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "external replacement"
    );
    let capture = server.received_requests().await.expect("captured requests");
    let last: Value = capture[2].body_json().expect("follow-up request");
    let text = last["messages"].to_string();
    assert_eq!(text.matches("was modified").count(), 1, "{text}");
    assert!(
        text.contains("watched.txt") && text.contains("original bytes"),
        "{text}"
    );
    assert!(!text.contains("external replacement"), "{text}");
}
