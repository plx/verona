//! A live CLI client receives its session plan without depending on model prose (#178).

use super::{
    Fixture, Mock, MockServer, ResponseTemplate, Value, json, method, response, response_with,
};
use verona_protocol::event::{ClientEvent, Durable, Rendering};

#[tokio::test]
async fn a_plan_update_and_read_reach_the_client_as_rendered_tool_results() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(|request: &wiremock::Request| {
        let body: Value = request.body_json().unwrap();
        let returns = body["messages"].as_array().unwrap().iter().flat_map(|m| m["content"].as_array().into_iter().flatten()).filter(|b| b["type"]=="tool_result").count();
        let reply = match returns {
            0 | 1 => {
                let args = if returns == 0 {json!({"items":[{"text":"Check the fixture","status":"in_progress"}]})} else {json!({})};
                response_with(&json!({"type":"tool_use","id":format!("plan-{returns}"),"name":"update_plan","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":args.to_string()}),"tool_use")
            }
            _ => response(),
        };
        ResponseTemplate::new(200).set_body_raw(reply,"text/event-stream")
    }).expect(3).mount(&server).await;
    let fixture = Fixture::new();
    let result = fixture
        .command(&server.uri())
        .args(["--output-format", "stream-json", "Maintain the plan."])
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let outputs: Vec<_> = std::str::from_utf8(&result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<ClientEvent>(line).unwrap())
        .filter_map(|event| match event {
            ClientEvent::Durable(row) => match row.event {
                Durable::ToolCallFinished { result, .. } => Some(result),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(outputs.len(), 2);
    for output in outputs {
        assert_eq!(
            output.structured.unwrap()["items"][0]["status"],
            "in_progress"
        );
        assert!(
            matches!(output.rendering,Some(Rendering::Text{text}) if text=="[in progress] Check the fixture")
        );
    }
}
