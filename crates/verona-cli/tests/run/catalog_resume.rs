//! A session that a server resumes lowers against the catalog it recorded (#799, #913).

use super::{
    DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, response, start_client, timeout,
};
use serde_json::{Value, json};
use tokio::process::Command;
use wiremock::matchers::path;

// A 1x1 PNG.
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";

async fn openai_server() -> MockServer {
    let provider = super::super::responses_server().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(super::super::responses_reply(&json!({
            "type":"message","id":"msg_fixture","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"Done.","annotations":[]}]
        })))
        .expect(2)
        .mount(&provider)
        .await;
    provider
}

fn openai(fixture: &Fixture, provider: &MockServer, subcommand: &str) -> Command {
    let mut command = fixture.subcommand("http://127.0.0.1:1", subcommand);
    command
        .env_remove("ANTHROPIC_API_KEY")
        .env("OPENAI_API_KEY", "fixture-openai-key")
        .env("OPENAI_BASE_URL", format!("{}/v1", provider.uri()));
    command
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_lowers_a_resumed_session_against_its_recorded_catalog() {
    let fixture = Fixture::new();
    let models = MockServer::start().await;
    let provider = openai_server().await;
    let command = |cmd: &str| openai(&fixture, &provider, cmd);
    // The bundled snapshot describes gpt-4.1 as a nonreasoning model, and the
    // session records that catalog.
    let run = command("run")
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
    refresh(command("models"), &models, feed).await;
    resume_and_send(
        &fixture,
        command("serve"),
        &session,
        json!([{"kind":"text","text":"Again."}]),
        1,
    )
    .await;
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

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_openai_session_keeps_its_image_support() {
    let fixture = Fixture::new();
    let provider = openai_server().await;
    let body = recorded_image(&fixture, &provider, "openai", "gpt-4.1", |cmd| {
        openai(&fixture, &provider, cmd)
    })
    .await;
    assert_eq!(body["model"], "gpt-4.1");
    assert!(body["input"].as_array().unwrap().iter().any(|item| {
        item["content"].as_array().is_some_and(|parts| {
            parts.iter().any(|part| {
                part["type"] == "input_image"
                    && part["image_url"] == format!("data:image/png;base64,{PNG}")
            })
        })
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_checks_a_resumed_sessions_images_against_its_recorded_catalog() {
    let fixture = Fixture::new();
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(2)
        .mount(&provider)
        .await;
    let body = recorded_image(
        &fixture,
        &provider,
        "anthropic",
        "claude-haiku-4-5",
        |cmd| fixture.subcommand(&provider.uri(), cmd),
    )
    .await;
    assert_eq!(body["model"], "claude-haiku-4-5");
    // The recorded catalog still lists image input, so the image is sent.
    let images = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(|block| block["type"] == "image")
        .map(|block| &block["source"])
        .collect::<Vec<_>>();
    assert_eq!(
        images,
        [&json!({"type":"base64","media_type":"image/png","data":PNG})],
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_gemini_session_keeps_its_image_support() {
    use super::super::gemini;
    let fixture = Fixture::new();
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-4-carbon:streamGenerateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(gemini::ANSWER, "text/event-stream"))
        .expect(2)
        .mount(&provider)
        .await;
    let body = recorded_image(&fixture, &provider, "google", "gemini-4-carbon", |cmd| {
        gemini::google(&fixture, &provider, cmd)
    })
    .await;
    assert!(
        gemini::parts(&body)
            .iter()
            .any(|part| part["inlineData"] == json!({"mimeType":"image/png","data":PNG}))
    );
}

/// Record the bundled model, then withdraw image input. A fresh process
/// must refuse the image before dispatch, while a server starting with that
/// same refresh must still send it on the original session.
async fn recorded_image(
    fixture: &Fixture,
    provider: &MockServer,
    provider_key: &str,
    model_id: &str,
    command: impl Fn(&str) -> Command,
) -> Value {
    use base64::prelude::{BASE64_STANDARD, Engine as _};
    let run = command("run")
        .args(["--model", model_id, "--output-format", "json", "hello"])
        .output()
        .await
        .unwrap();
    succeeded(&run);
    let session = serde_json::from_slice::<Value>(&run.stdout).unwrap()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut feed: Value = serde_json::from_str(verona_catalog::snapshot::SNAPSHOT_JSON).unwrap();
    feed[provider_key]["models"][model_id]["modalities"]["input"] = json!(["text", "pdf"]);
    refresh(command("models"), &MockServer::start().await, feed).await;
    std::fs::write(
        fixture.root.join("pixel.png"),
        BASE64_STANDARD.decode(PNG).unwrap(),
    )
    .unwrap();
    let fresh = command("run")
        .args(["--model", model_id, "--attach", "pixel.png", "Describe it."])
        .output()
        .await
        .unwrap();
    assert!(
        !fresh.status.success(),
        "a fresh session sent the unsupported image"
    );
    assert_eq!(provider.received_requests().await.unwrap().len(), 1);
    resume_and_send(
        fixture,
        command("serve"),
        &session,
        json!([
            {"kind":"text","text":"Describe it."},
            {"kind":"image","media_type":"image/png","data":PNG},
        ]),
        1,
    )
    .await;
    let requests = provider.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    requests[1].body_json().unwrap()
}

/// Replaces the cached catalog with `feed`, served from `models`.
pub(crate) async fn refresh(mut command: Command, models: &MockServer, feed: Value) {
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feed))
        .expect(1)
        .mount(models)
        .await;
    let refresh = command
        .args(["refresh", "--json", "--source", &models.uri()])
        .output()
        .await
        .expect("run verona models refresh");
    succeeded(&refresh);
}

/// Has `verona serve` resume `session`, send it `content` and finish the
/// turn that follows. The turn ends with the last of `answers` replies that
/// call no tool. The others are refused.
pub(super) async fn resume_and_send(
    fixture: &Fixture,
    mut command: Command,
    session: &str,
    content: Value,
    mut answers: usize,
) {
    let after = super::super::session_events(fixture, session)
        .last()
        .expect("recorded run")
        .seq
        .get();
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
            json!({"command_id":"ask","session":session,"content":content}),
        )
        .await;
    client
        .until(|n| {
            let event = &n["params"]["event"];
            if event["type"] == "invocation_finished"
                && event["outcome"]["stop"]["kind"] != "tool_use"
            {
                answers -= 1;
            }
            answers == 0
        })
        .await;
    drop(client);
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .expect("verona serve exits")
            .expect("wait for verona serve")
            .success()
    );
}

fn succeeded(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
