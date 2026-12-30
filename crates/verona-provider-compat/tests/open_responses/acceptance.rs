//! Drive the pinned Open Responses suite through the public client (#221).
//! See docs/testing/open-responses.md for the external test prerequisite.

use std::{env, process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
};
use verona_content::{
    block::{ContentBlock, ImageBlock, MediaSource, OpaqueBlock, ProviderBinding},
    item::{Item, Role},
};
use verona_provider::{
    adapter::{Credentials, ProviderAdapter},
    event::StopReason,
    request::{CanonicalRequest, RequestItem, ToolDefinition},
};
use verona_provider_compat::responses::Feature;
use verona_types::secret::Secret;

use super::{client, send};

fn message(input: &Value) -> Item {
    let role = match input["role"].as_str().expect("message role") {
        "user" => Role::User,
        "system" => Role::System,
        "assistant" => Role::Assistant,
        other => panic!("unexpected role {other}"),
    };
    if input.get("phase").is_some() {
        // Phase-tagged history is native to the originating deployment.
        assert_eq!(role, Role::Assistant);
        return Item::assistant(vec![
            OpaqueBlock {
                provider: "lab".into(),
                binding: Some(ProviderBinding::provider("lab")),
                raw: input.clone(),
            }
            .into(),
        ]);
    }
    if let Some(text) = input["content"].as_str() {
        return Item::text(role, text);
    }
    let parts = input["content"]
        .as_array()
        .expect("message content")
        .iter()
        .map(|part| match part["type"].as_str().expect("part type") {
            "input_text" => ContentBlock::text(part["text"].as_str().expect("input text")),
            "input_image" => ImageBlock {
                source: MediaSource::Url {
                    url: part["image_url"].as_str().expect("image URL").into(),
                },
            }
            .into(),
            other => panic!("unexpected content {other}"),
        })
        .collect();
    Item::new(role, parts)
}

async fn exercise(case: &Value) -> Value {
    let port =
        u16::try_from(case["port"].as_u64().expect("loopback port")).expect("valid port number");
    let id = case["id"].as_u64().expect("case id");
    let input = &case["request"];
    let model = input["model"].as_str().expect("model name");
    let mut request = CanonicalRequest::new(model);
    for (i, item) in input["input"]
        .as_array()
        .expect("input items")
        .iter()
        .enumerate()
    {
        request
            .items
            .push(RequestItem::new(format!("turn-{i}"), message(item)));
    }
    for tool in input["tools"].as_array().into_iter().flatten() {
        let name = tool["name"].as_str().expect("function name");
        request.preamble.tools.push(ToolDefinition::function(
            name,
            name,
            tool["description"].as_str().expect("function description"),
            tool["parameters"].clone(),
        ));
    }
    let client =
        client(&format!("http://127.0.0.1:{port}/model/{id}")).with_model(model, [Feature::Images]);
    let lowered = client.lower(&request).expect("lower the suite request");
    assert_eq!(lowered.unaccounted_sources(&request).len(), 0);
    let result = send(
        &client,
        lowered,
        Credentials::ApiKey(Secret::new("fixture")),
    )
    .await
    .expect("decode the fixture response");
    match result.blocks.as_slice() {
        [ContentBlock::Text(text)] => {
            assert_eq!(result.stop, Some(StopReason::EndTurn));
            json!({"id":id, "text":text.text})
        }
        [ContentBlock::ToolCall(call)] => {
            assert_eq!(result.stop, Some(StopReason::ToolUse));
            json!({"id":id,"call_id":call.id,"name":call.name,"arguments":call.arguments})
        }
        blocks => panic!("unexpected decoded output {blocks:?}"),
    }
}

async fn run() {
    let upstream =
        env::var_os("OPEN_RESPONSES_SOURCE").expect("see docs/testing/open-responses.md");
    let mut suite = Command::new("bun")
        .env_clear()
        .env("PATH", env::var_os("PATH").expect("system path"))
        .args([
            "--no-install",
            "--no-env-file",
            "tests/open_responses/acceptance.ts",
        ])
        .arg(upstream)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("Bun with the pinned upstream dependencies");
    let mut cases = BufReader::new(suite.stdout.take().expect("suite stdout")).lines();
    let mut answers = suite.stdin.take().expect("suite stdin");
    let mut count = 0;
    while let Some(line) = cases.next_line().await.expect("read a case") {
        let case = serde_json::from_str(&line).expect("case JSON");
        let reply = exercise(&case).await;
        answers
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .expect("write the decoded answer");
        count += 1;
    }
    assert!(suite.wait().await.expect("wait for the suite").success());
    assert_eq!(count, 7, "seven requests plus one upstream schema fixture");
}

#[tokio::test]
#[ignore = "requires Bun and a pinned Open Responses checkout"]
async fn official_http_acceptance() {
    tokio::time::timeout(Duration::from_secs(90), run())
        .await
        .expect("suite timed out");
}
