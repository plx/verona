//! A session that a server resumes lowers against the catalog it recorded (#799).

use super::{DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, start_client, timeout};
use serde_json::{Value, json};
use wiremock::matchers::path;

#[tokio::test(flavor = "multi_thread")]
async fn a_server_lowers_a_resumed_session_against_its_recorded_catalog() {
    let fixture = Fixture::new();
    let models = MockServer::start().await;
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(super::super::responses_reply(&json!({
            "type":"message","id":"msg_fixture","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"Done.","annotations":[]}]
        })))
        .expect(2)
        .mount(&provider)
        .await;
    let openai = |subcommand: &str| {
        let mut command = fixture.subcommand("http://127.0.0.1:1", subcommand);
        command
            .env_remove("ANTHROPIC_API_KEY")
            .env("OPENAI_API_KEY", "fixture-openai-key")
            .env("OPENAI_BASE_URL", format!("{}/v1", provider.uri()));
        command
    };
    // The bundled snapshot describes gpt-4.1 as a nonreasoning model, and the
    // session records that catalog.
    let run = openai("run")
        .args(["--model", "gpt-4.1", "--output-format", "json", "hello"])
        .output()
        .await
        .unwrap();
    succeeded(&run);
    let session = serde_json::from_slice::<Value>(&run.stdout).unwrap()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    // A refresh marks it as a reasoning model, so the server starts with a
    // catalog that disagrees with the session's.
    let mut feed: Value = serde_json::from_str(verona_catalog::snapshot::SNAPSHOT_JSON).unwrap();
    feed["openai"]["models"]["gpt-4.1"]["reasoning"] = json!(true);
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feed))
        .expect(1)
        .mount(&models)
        .await;
    let refresh = openai("models")
        .args(["refresh", "--json", "--source", &models.uri()])
        .output()
        .await
        .unwrap();
    succeeded(&refresh);
    let after = super::super::session_events(&fixture, &session)
        .last()
        .expect("recorded run")
        .seq
        .get();

    let mut command = openai("serve");
    command.arg("--stdio");
    let (mut child, mut client) = start_client(&mut command);
    client.initialize().await;
    client
        .send(
            2,
            "session/resume_session",
            json!({"command_id":"resume","session":session}),
        )
        .await;
    client.until(|n| n["id"] == 2).await;
    client
        .send(
            3,
            "session/subscribe",
            json!({"session":session,"after":after}),
        )
        .await;
    client.until(|n| n["id"] == 3).await;
    client
        .send(
            4,
            "session/send_message",
            json!({"command_id":"ask","session":session,
                "content":[{"kind":"text","text":"Again."}]}),
        )
        .await;
    client
        .until(|n| n["params"]["event"]["type"] == "invocation_finished")
        .await;
    drop(client);
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let requests = provider.received_requests().await.unwrap();
    let [first, resumed] = &requests[..] else {
        panic!("expected two OpenAI requests, got {}", requests.len());
    };
    for request in [first, resumed] {
        let body: Value = request.body_json().unwrap();
        assert_eq!(body["model"], "gpt-4.1");
        // The recorded catalog says gpt-4.1 has no reasoning, so neither
        // request asks for encrypted reasoning.
        assert_eq!(body["include"], Value::Null, "{body}");
    }
}

fn succeeded(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
