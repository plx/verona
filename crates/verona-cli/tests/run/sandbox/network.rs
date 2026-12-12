//! Domain approvals use the existing interactive client and expire after one call (#239).

use super::{
    DEADLINE, Mock, MockServer, ResponseTemplate, method, response, start_client, timeout,
};
use crate::{
    response_with,
    sandbox::{enabled, fixture},
};
use serde_json::{Value, json};
use std::fs;

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker"]
async fn bypass_still_needs_a_separate_answer_for_each_requested_domain() {
    let f = fixture(&format!(
        "{}\n[sandbox.network]\n'docs.example'='ask'\n",
        enabled()
    ));
    let directory = f.0.join("project");
    fs::write(
        directory.join("access"),
        r#"test -n "$VERONA_PROXY" && printf x >> calls"#,
    )
    .unwrap();
    let model = MockServer::start().await;
    Mock::given(method("POST")).respond_with(|request: &wiremock::Request| {
        let body: Value = request.body_json().unwrap();
        let round = body["messages"].as_array().unwrap().len();
        let event = if round <= 3 {
            let args = json!({"command":"/bin/sh access", "egress":"docs.example"});
            response_with(
                &json!({"type":"tool_use","id":format!("cmd-{round}"),"name":"shell","input":{}}),
                &json!({"type":"input_json_delta","partial_json":args.to_string()}),
                "tool_use",
            )
        } else {
            response()
        };
        ResponseTemplate::new(200).set_body_raw(event, "text/event-stream")
    }).expect(3).mount(&model).await;
    let mut command = f.subcommand(&model.uri(), "serve");
    command
        .current_dir(&directory)
        .args(["--stdio", "-c", "permissions.default_mode=bypass"]);
    let (mut child, mut client) = start_client(&mut command);
    let session = client.prompt().await;
    let mut previous = Value::Null;
    for i in 0..2 {
        let frame = client
            .until(|n| n["params"]["pending"][0].is_object())
            .await;
        let question = &frame["params"]["pending"][0];
        assert_eq!(question["tool"], "shell");
        let summary = question["summary"].as_str().unwrap();
        assert!(
            summary.contains("docs.example") && summary.contains("/bin/sh access"),
            "{summary}"
        );
        assert!(question["suggested_rule"].is_null());
        assert_ne!(question["approval"], previous);
        previous = question["approval"].clone();
        let answer = if i == 0 {
            assert!(!directory.join("calls").exists());
            json!({"kind":"allow_once"})
        } else {
            assert_eq!(fs::read(directory.join("calls")).unwrap(), b"x");
            json!({"kind":"deny","message":"access ended"})
        };
        client.send(5+i, "session/answer_approval", json!({
            "session":session,"command_id":format!("review-{i}"),"approval":previous,"answer":answer
        })).await;
    }
    client
        .until(|n| {
            n["params"]["event"]["type"] == "invocation_finished"
                && n["params"]["event"]["output"]
                    .to_string()
                    .contains("Hello.")
        })
        .await;
    drop(client);
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert_eq!(fs::read(directory.join("calls")).unwrap(), b"x");
    let requests = model.received_requests().await.unwrap();
    let first: Value = requests[0].body_json().unwrap();
    let shell = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "shell")
        .unwrap();
    assert_eq!(
        shell["input_schema"]["properties"]["egress"]["type"],
        "string"
    );
    let last: Value = requests[2].body_json().unwrap();
    assert!(last["messages"].to_string().contains("access ended"));
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker"]
async fn a_control_change_invalidates_an_unanswered_network_request() {
    let f = fixture(&format!(
        "{}\n[sandbox.network]\n'docs.example'='ask'\n",
        enabled()
    ));
    let directory = f.0.join("project");
    let model =
        crate::sandbox::provider(json!({"command":"touch unexpected","egress":"docs.example"}))
            .await;
    let mut command = f.subcommand(&model.uri(), "serve");
    command.current_dir(&directory).arg("--stdio");
    let (mut child, mut client) = start_client(&mut command);
    let session = client.prompt().await;
    let frame = client
        .until(|n| n["params"]["pending"][0].is_object())
        .await;
    let approval = &frame["params"]["pending"][0]["approval"];
    for (seq, mode) in [(5, "plan"), (6, "default")] {
        client
            .send(
                seq,
                "session/set_control",
                json!({
                    "session":session,"command_id":format!("mode-{seq}"),
                    "control":{"kind":"permission_mode","mode":mode}
                }),
            )
            .await;
        client.until(|frame| frame["id"] == seq).await;
    }
    client.send(7, "session/answer_approval",json!({
        "session":session,"command_id":"review","approval":approval,"answer":{"kind":"allow_once"}
    })).await;
    client
        .until(|n| {
            n["params"]["event"]["type"] == "invocation_finished"
                && n["params"]["event"]["output"]
                    .to_string()
                    .contains("Hello.")
        })
        .await;
    drop(client);
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(!directory.join("unexpected").exists());
    let requests = model.received_requests().await.unwrap();
    let last: Value = requests.last().unwrap().body_json().unwrap();
    assert!(last["messages"].to_string().contains("controls changed"));
}
