//! Official Open Responses stateful acceptance cases (#586).

use std::{env, process::Stdio, time::Duration};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use verona_content::{
    block::{ContentBlock, ToolResultBlock},
    item::{Item, Role},
};
use verona_provider::{
    event::DecodedResponse,
    request::{CanonicalRequest, RequestItem},
};
use verona_provider_compat::responses::Conversation;

use super::{conversation, drain, extend};

fn text(input: &Value) -> &str {
    input
        .as_str()
        .or_else(|| input["content"].as_str())
        .or_else(|| input["content"][0]["text"].as_str())
        .expect("fixture text")
}

fn canonical(model: &str, body: &Value) -> CanonicalRequest {
    let mut request = CanonicalRequest::new(model);
    let input = &body["input"];
    let items = input
        .as_array()
        .map_or(std::slice::from_ref(input), Vec::as_slice);
    for (index, item) in items.iter().enumerate() {
        let role = if item["role"] == "assistant" {
            Role::Assistant
        } else {
            Role::User
        };
        request.items.push(RequestItem::new(
            format!("q{index}"),
            Item::text(role, text(item)),
        ));
    }
    if let Some(key) = body.get("prompt_cache_key") {
        request
            .extras
            .entry("lab".into())
            .or_default()
            .insert("prompt_cache_key".into(), key.clone());
    }
    request
}

async fn send(
    chain: &mut Conversation,
    request: &CanonicalRequest,
    source: &str,
) -> DecodedResponse {
    let turn = chain.turn(request, source).expect("prepare");
    assert_eq!(turn.lowered().unaccounted_sources(request).len(), 0);
    let response = drain(turn, CancellationToken::new()).await.expect("decode");
    assert!(response.is_complete());
    assert_eq!(response.blocks, vec![ContentBlock::text("OK")]);
    response
}

async fn companion(case: &Value) {
    let id = case["id"].as_str().expect("case");
    let port = u16::try_from(case["port"].as_u64().expect("port")).expect("loopback port");
    let model = case["model"].as_str().expect("model");
    let bodies = &case["requests"];
    let mut chain = conversation(&format!("http://127.0.0.1:{port}"), model);
    let mut request = canonical(model, &bodies[0]);
    if id == "compact-missing-model" {
        assert!(bodies[0].get("model").is_none());
        request.model = "".into();
        assert!(chain.compact(&request).is_err());
        return;
    }
    if matches!(id, "compact-response" | "websocket-compact-new-chain") {
        let compaction = chain.compact(&request).expect("compact");
        assert_eq!(compaction.lowered().unaccounted_sources(&request).len(), 0);
        let result = compaction
            .send(CancellationToken::new())
            .await
            .expect("receipt");
        assert_eq!(result.output()[0]["encrypted_content"], "opaque");
        if id == "websocket-compact-new-chain" {
            let input = bodies[1]["input"]
                .as_array()
                .expect("new chain")
                .last()
                .expect("prompt");
            request.items.push(RequestItem::new(
                "next",
                Item::text(Role::User, text(input)),
            ));
            send(&mut chain, &request, "reply").await;
        }
        return;
    }
    let response = send(&mut chain, &request, "first").await;
    match id {
        "websocket-response" => return,
        "websocket-sequential-responses" => request = canonical(model, &bodies[1]),
        "websocket-continuation" => {
            extend(&mut request, "first", response, text(&bodies[1]["input"]));
        }
        "websocket-reconnect-store-false-recovery" => {
            chain.disconnect();
            extend(
                &mut request,
                "first",
                response,
                text(&bodies[2]["input"][0]),
            );
        }
        "websocket-previous-response-not-found" | "websocket-failed-continuation-evicts-cache" => {
            extend(&mut request, "first", response, "follow up");
            let expected = if id == "websocket-previous-response-not-found" {
                "previous_response_not_found"
            } else {
                // The upstream negative sends a tool result with no call.
                // Canonical validation must refuse it before dispatch.
                let mut invalid = request.clone();
                let call = bodies[1]["input"][0]["call_id"]
                    .as_str()
                    .expect("unknown call");
                let block = ToolResultBlock::new(call, vec![ContentBlock::text("unknown")]);
                invalid.items.last_mut().expect("result").item =
                    Item::new(Role::User, vec![block.into()]);
                assert!(chain.turn(&invalid, "reply").is_err());
                "invalid_request_error"
            };
            let turn = chain.turn(&request, "reply").expect("valid request");
            let error = drain(turn, CancellationToken::new())
                .await
                .expect_err("failed continuation");
            assert_eq!(
                error.detail().expect("detail").code.as_deref(),
                Some(expected)
            );
        }
        _ => panic!("unexpected case {id}"),
    }
    send(&mut chain, &request, "reply").await;
}

async fn run() {
    let upstream =
        env::var_os("OPEN_RESPONSES_SOURCE").expect("see docs/testing/open-responses.md");
    let mut suite = Command::new("bun")
        .env_clear()
        .env("PATH", env::var_os("PATH").expect("path"))
        .args([
            "--no-install",
            "--no-env-file",
            "tests/open_responses/state/server.ts",
        ])
        .arg(upstream)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("Bun");
    let mut cases = BufReader::new(suite.stdout.take().expect("suite output")).lines();
    let mut replies = suite.stdin.take().expect("suite input");
    let mut count = 0;
    while let Some(line) = cases.next_line().await.expect("case") {
        let case: Value = serde_json::from_str(&line).expect("case JSON");
        companion(&case).await;
        let id = case["id"].as_str().expect("id");
        replies
            .write_all(format!("{id}\n").as_bytes())
            .await
            .expect("confirm");
        count += 1;
    }
    assert!(suite.wait().await.expect("suite").success());
    assert_eq!(count, 9);
}

#[tokio::test]
#[ignore = "requires Bun and the pinned Open Responses checkout"]
async fn official_stateful_acceptance() {
    timeout(Duration::from_secs(90), run())
        .await
        .expect("suite timed out");
}
