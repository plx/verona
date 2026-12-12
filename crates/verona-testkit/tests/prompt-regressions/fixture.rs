//! A deterministic Anthropic stream for the offline CLI task checks (#297).
//!
//! Only the actual lowered request is visible here. There is no access to
//! the task definitions, scoring key, project files or decision labels.

use super::super::response_with;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{header, method, path},
};

fn word(text: &str) -> &str {
    text.split("marker=")
        .skip(1)
        .map(|s| {
            s.split(|c: char| !c.is_ascii_lowercase())
                .next()
                .unwrap_or("")
        })
        .find(|s| !s.is_empty())
        .unwrap_or("missing")
}

fn text(reply: &str) -> String {
    response_with(
        &json!({"type":"text","text":""}),
        &json!({"type":"text_delta","text":reply}),
        "end_turn",
    )
}

fn respond(body: &Value) -> String {
    let messages = &body["messages"];
    let latest = messages
        .as_array()
        .and_then(|m| m.last())
        .map_or_else(String::new, Value::to_string);
    if latest.contains("tool_result") || latest.contains("supplied marker") {
        return text(word(&latest));
    }
    if latest.contains("project instructions") {
        return text(word(&body["system"].to_string()));
    }
    let (name, args) = if latest.contains("Markdown file") {
        ("glob", json!({"pattern":"docs/**/*.md"}))
    } else if latest.contains("records directory") {
        (
            "grep",
            json!({"pattern":"marker=","path":"records","output_mode":"content"}),
        )
    } else if latest.contains("notes/current.txt") {
        ("read", json!({"path":"notes/current.txt"}))
    } else {
        return text("unknown task");
    };
    let available = body["tools"].as_array().is_some_and(|tools| {
        tools.iter().any(|tool| {
            tool["name"] == name
                && tool["description"]
                    .as_str()
                    .is_some_and(|description| !description.trim().is_empty())
                && args.as_object().is_some_and(|arguments| {
                    arguments
                        .keys()
                        .all(|key| tool["input_schema"]["properties"].get(key).is_some())
                })
        })
    });
    if !available {
        return text("missing tool contract");
    }
    response_with(
        &json!({"type":"tool_use","id":"call-1","name":name,"input":{}}),
        &json!({"type":"input_json_delta","partial_json":args.to_string()}),
        "tool_use",
    )
}

pub(super) async fn server() -> MockServer {
    let server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "fixture-only-key"))
        .respond_with(|request: &Request| {
            let body = request.body_json().expect("CLI sent Anthropic JSON");
            ResponseTemplate::new(200).set_body_raw(respond(&body), "text/event-stream")
        })
        .mount(&server)
        .await;
    server
}

#[test]
fn a_missing_tool_description_or_parameter_is_observable_offline() {
    let mut request = json!({
        "messages":[{"content":"Read notes/current.txt"}],
        "tools":[{"name":"read","description":"Read a file","input_schema":{"properties":{"path":{}}}}]
    });
    assert!(respond(&request).contains("tool_use"));
    request["tools"][0]["description"] = json!("");
    assert!(respond(&request).contains("missing tool contract"));
    request["tools"][0]["description"] = json!("Read a file");
    request["tools"][0]["input_schema"] = json!({});
    assert!(respond(&request).contains("missing tool contract"));
}
