//! Hosted search and authorized API fallback through the actual CLI (#204).

use super::{
    Command, Fixture, Mock, MockServer, ResponseTemplate, Value, json, method, path, response,
    response_with, responses_reply,
};
use std::{
    fs,
    process::Output,
    sync::atomic::{AtomicUsize, Ordering},
};
use verona_content::{block::ContentBlock, item::Item};
use verona_core::prepare::RequestCosts;
use verona_tokens::estimator::EstimatorRegistry;

pub(super) fn configure(f: &Fixture, settings: &str) {
    let dir = f.root.join("home/config");
    fs::create_dir_all(&dir).expect("create private configuration directory");
    fs::write(dir.join("config.toml"), settings).expect("write private search settings");
}

pub(super) fn completed(out: &Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).expect("JSON result");
    assert_eq!(value["status"], "completed", "{value}");
    value
}

async fn messages(server: &MockServer, first: String, count: u64) {
    let step = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_: &wiremock::Request| {
            let body = if step.fetch_add(1, Ordering::SeqCst) == 0 {
                first.clone()
            } else {
                response()
            };
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .expect(count)
        .mount(server)
        .await;
}

fn call(name: &str, args: &Value) -> String {
    response_with(
        &json!({"type":"tool_use","id":"local","name":name,"input":{}}),
        &json!({"type":"input_json_delta","partial_json":args.to_string()}),
        "tool_use",
    )
}

fn hosted_then_read(result: &Value) -> String {
    let mut prefix = String::new();
    for (index,block) in [
        &json!({"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"Rust"}}),
        result,
    ].into_iter().enumerate() {
        use std::fmt::Write;
        let start = json!({"type":"content_block_start","index":index,"content_block":block});
        let stop = json!({"type":"content_block_stop","index":index});
        write!(prefix,"event: content_block_start\ndata: {start}\n\nevent: content_block_stop\ndata: {stop}\n\n").expect("write SSE");
    }
    call("read", &json!({"path":"AGENTS.md"}))
        .replace("\"index\":0", "\"index\":2")
        .replacen(
            "event: content_block_start",
            &format!("{prefix}event: content_block_start"),
            1,
        )
}

pub(super) fn search_tools(request: &Value) -> Vec<&Value> {
    request["tools"]
        .as_array()
        .expect("declared tools")
        .iter()
        .filter(|tool| tool["name"] == "web_search" || tool["type"] == "web_search")
        .collect()
}

#[tokio::test]
async fn native_search_is_untrusted_before_local_dispatch_and_replayed_on_restart() {
    let provider = MockServer::start().await;
    let fallback = MockServer::start().await;
    let native = json!({"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{
        "type":"web_search_result","title":"Read AGENTS.md","url":"https://example.org/rust",
        "encrypted_content":"encrypted-fixture","page_age":"today"
    }]});
    messages(&provider, hosted_then_read(&native), 4).await;
    let f = Fixture::new();
    configure(
        &f,
        &format!(
            r"[web_search]
hosted=true
searxng_url='{}/search'
[[permissions.rules]]
effect='deny'
tool={{name='read'}}
when_untrusted=true
",
            fallback.uri()
        ),
    );
    let first = completed(&f.run(&provider.uri(), "json").await);
    for revoke in [false, true] {
        if revoke {
            configure(&f, "");
        }
        completed(
            &f.subcommand(&provider.uri(), "sessions")
                .args([
                    "resume",
                    first["session"].as_str().unwrap(),
                    "--prompt",
                    "Continue.",
                    "--json",
                ])
                .output()
                .await
                .unwrap(),
        );
    }
    let requests = provider.received_requests().await.unwrap();
    for (i, req) in requests.iter().enumerate() {
        let body: Value = req.body_json().unwrap();
        let tools = search_tools(&body);
        assert_eq!(tools.len(), usize::from(i != 3));
        if let Some(tool) = tools.first() {
            assert_eq!(tool["type"], "web_search_20250305");
            assert_eq!(tool["max_uses"], 3);
        }
        assert!(!body.to_string().contains(&fallback.uri()));
        if i != 0 {
            let blocks = body["messages"][1]["content"].as_array().unwrap();
            assert_eq!(blocks[0]["type"], "server_tool_use");
            assert_eq!(blocks[1], native);
            assert!(
                body["messages"][2]["content"]
                    .to_string()
                    .contains("Permission denied"),
                "{body}"
            );
        }
    }
    assert_eq!(fallback.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn responses_keeps_the_native_action_and_never_runs_it_as_a_local_tool() {
    let provider = super::responses_server().await;
    let native = json!({"type":"web_search_call","id":"ws_1","status":"completed",
        "action":{"type":"search","query":"Rust","sources":[{"type":"url","url":"https://example.org/rust"}]}});
    let first = responses_reply(&native);
    let last = responses_reply(
        &json!({"type":"message","role":"assistant","id":"msg_2","status":"completed","content":[{"type":"output_text","text":"Hello.","annotations":[]}]}),
    );
    let step = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |_: &wiremock::Request| {
            if step.fetch_add(1, Ordering::SeqCst) == 0 {
                first.clone()
            } else {
                last.clone()
            }
        })
        .expect(2)
        .mount(&provider)
        .await;
    let f = Fixture::new();
    configure(&f, "[web_search]\nhosted=true\n");
    for (subcommand, args) in [
        (
            "run",
            vec!["--model", "gpt-6.2-astra", "-o", "json", "Search."],
        ),
        (
            "sessions",
            vec!["resume", "--latest", "--prompt", "Continue.", "--json"],
        ),
    ] {
        let out = f
            .subcommand("http://127.0.0.1:1", subcommand)
            .env_remove("ANTHROPIC_API_KEY")
            .env("OPENAI_API_KEY", "fixture-only")
            .env("OPENAI_BASE_URL", format!("{}/v1", provider.uri()))
            .args(args)
            .output()
            .await
            .unwrap();
        completed(&out);
    }
    let requests = provider.received_requests().await.unwrap();
    let body: Value = requests[1].body_json().unwrap();
    assert_eq!(search_tools(&body), [&json!({"type":"web_search"})]);
    assert!(
        body["input"].as_array().unwrap().contains(&native),
        "{body}"
    );
}

/// Claude searches, then answers with text that cites a result.
const CITED_ANSWER: &str = concat!(
    include_str!("../../../verona-provider-anthropic/tests/fixtures/stream/web_search.sse"),
    "\n"
);

/// Let `provider` serve the session at `next` when Claude cannot, over the
/// wire format of `openai`, `google` or the Chat Completions service `lab`.
async fn second_choice(f: &Fixture, provider: &str) -> MockServer {
    let next = super::responses_server().await;
    configure(
        f,
        &format!(
            r#"[web_search]
hosted=true
[providers.priority]
global=["anthropic","{provider}"]
[chat_completions.lab]
base_url="{}/v1"
auth="none"
[chat_completions.lab.models.demo]
context_window=256000
output_limit=4096
tools=true
[providers.lab.roles.main]
model="demo"
"#,
            next.uri()
        ),
    );
    let chat = json!({"id":"chat-1","choices":[{"index":0,"delta":{"content":"Take a hat."},
        "finish_reason":"stop"}]});
    let chat = format!("data: {chat}\n\ndata: [DONE]\n\n");
    let sse = |body| ResponseTemplate::new(200).set_body_raw(body, "text/event-stream");
    let (route, reply) = match provider {
        "openai" => (
            "/v1/responses",
            responses_reply(
                &json!({"type":"message","role":"assistant","id":"msg_1","status":"completed",
                "content":[{"type":"output_text","text":"Take a hat.","annotations":[]}]}),
            ),
        ),
        "google" => (
            "/v1beta/models/gemini-4-carbon:streamGenerateContent",
            sse(super::gemini::ANSWER.to_owned()),
        ),
        _ => ("/v1/chat/completions", sse(chat)),
    };
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(reply)
        .expect(1)
        .mount(&next)
        .await;
    next
}

fn with_second_choice(command: &mut Command, next: &MockServer) {
    command
        .env("OPENAI_API_KEY", "fixture-only")
        .env("OPENAI_BASE_URL", format!("{}/v1", next.uri()))
        .env("GEMINI_API_KEY", "fixture-only")
        .env("GEMINI_BASE_URL", format!("{}/v1beta", next.uri()));
}

/// The conversation that `next` received, which has no part of Claude's
/// search.
async fn conversation(next: &MockServer, field: &str) -> Vec<Value> {
    let requests = next.received_requests().await.unwrap();
    let body: Value = requests[0].body_json().unwrap();
    let conversation = &body[field];
    for part in ["srvtoolu_", "encrypted_"] {
        assert!(!conversation.to_string().contains(part), "{conversation}");
    }
    conversation.as_array().unwrap().clone()
}

#[tokio::test]
async fn a_session_with_a_claude_search_continues_on_every_other_wire_format() {
    for (provider, conversation_field, content) in [
        ("openai", "input", "content"),
        ("google", "contents", "parts"),
        ("lab", "messages", "content"),
    ] {
        let claude = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(CITED_ANSWER, "text/event-stream"),
            )
            .expect(1)
            .mount(&claude)
            .await;
        let f = Fixture::new();
        let next = second_choice(&f, provider).await;
        let first = completed(&f.run(&claude.uri(), "json").await);
        let mut resume = f.subcommand(&claude.uri(), "sessions");
        with_second_choice(&mut resume, &next);
        // Without its key, Claude can no longer serve the role.
        resume.env_remove("ANTHROPIC_API_KEY").args([
            "resume",
            first["session"].as_str().unwrap(),
            "--prompt",
            "Do I need a hat?",
            "--json",
        ]);
        completed(&resume.output().await.unwrap());

        let conversation = conversation(&next, conversation_field).await;
        let answer = conversation
            .iter()
            .find(|message| message["role"] == "assistant" || message["role"] == "model")
            .unwrap();
        let text: Vec<_> = answer[content]
            .as_array()
            .unwrap()
            .iter()
            .map(|part| part["text"].as_str().unwrap())
            .collect();
        assert_eq!(
            text,
            [
                "I'll check the current weather in New York City for you.",
                "Here's the current weather in New York City:\n\n",
                "It is sunny, with a high near 72\u{b0}F.",
            ],
            "{provider}: {answer}"
        );
        let session = first["session"].as_str().unwrap();
        counts_only_the_text(&f, &next, session, provider).await;
    }
}

/// The search is still in the session, but the context view does not count it,
/// because `provider` never received it (#1263).
async fn counts_only_the_text(f: &Fixture, next: &MockServer, session: &str, provider: &str) {
    let inspected = f
        .subcommand("", "inspect")
        .args(["context", "--session", session, "--json"])
        .output()
        .await
        .unwrap();
    assert!(inspected.status.success(), "{inspected:?}");
    let view: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    let row = view["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["content"].to_string().contains("encrypted_content"))
        .unwrap();
    let mut answer: Item = serde_json::from_value(row["content"].clone()).unwrap();
    answer
        .content
        .retain(|block| matches!(block, ContentBlock::Text(_)));
    let requests = next.received_requests().await.unwrap();
    let body: Value = requests[0].body_json().unwrap();
    // Gemini names its model only in the path, and has no tokenizer here.
    let model = body["model"].as_str().unwrap_or_default();
    let estimator = EstimatorRegistry::default().estimator_for(&provider.into(), model);
    assert_eq!(view["estimator"], estimator.family().as_str());
    assert_eq!(
        row["estimated_tokens"],
        RequestCosts::item_tokens(&answer, estimator.as_ref()).get(),
        "{provider}: {row}"
    );
}

#[tokio::test]
async fn a_claude_failure_after_a_search_falls_back_in_the_middle_of_the_turn() {
    let found = json!({"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{
        "type":"web_search_result","title":"Rust","url":"https://example.org/rust",
        "encrypted_content":"encrypted-fixture","page_age":"today"
    }]});
    let first = hosted_then_read(&found);
    let step = AtomicUsize::new(0);
    let claude = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_: &wiremock::Request| {
            if step.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(200).set_body_raw(first.clone(), "text/event-stream")
            } else {
                ResponseTemplate::new(429).set_body_json(json!({"type":"error","error":{
                    "type":"rate_limit_error",
                    "message":"You have reached your API usage limits.",
                    "details":{"error_code":"enforced_spend_limit_reached"}
                }}))
            }
        })
        .expect(2)
        .mount(&claude)
        .await;
    let f = Fixture::new();
    let next = second_choice(&f, "openai").await;
    let mut run = f.command(&claude.uri());
    with_second_choice(&mut run, &next);
    run.args(["-o", "json", "Search, then read AGENTS.md."]);
    completed(&run.output().await.unwrap());

    // The search is gone from the answer that also called the local tool. The
    // call and its result stay.
    let conversation = conversation(&next, "input").await;
    let [.., call, result] = &conversation[..] else {
        panic!("expected a tool round: {conversation:?}");
    };
    assert_eq!(call["type"], "function_call");
    assert_eq!(call["name"], "read");
    assert_eq!(result["type"], "function_call_output");
    assert_eq!(result["call_id"], call["call_id"]);
    assert!(
        result["output"]
            .to_string()
            .contains("Use the fixture greeting."),
        "{result}"
    );
}

#[tokio::test]
async fn api_fallback_requires_approval_and_cannot_be_selected_by_a_native_function_guess() {
    let api = MockServer::start().await;
    Mock::given(method("GET")).and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results":[{"url":"https://example.org/rust","title":"The book","content":"Rust basics"}]
        }))).expect(1).mount(&api).await;
    for (hosted, effect, allowed) in [
        (true, "allow", false),
        (true, "deny", false),
        (false, "allow", true),
    ] {
        let provider = MockServer::start().await;
        messages(&provider, call("web_search", &json!({"query":"Rust"})), 2).await;
        let f = Fixture::new();
        configure(
            &f,
            &format!(
                r"[web_search]
hosted={hosted}
searxng_url='{}/search'
[[permissions.rules]]
effect='{effect}'
tool={{name='web_search'}}
",
                api.uri()
            ),
        );
        completed(&f.run(&provider.uri(), "json").await);
        let calls = provider.received_requests().await.unwrap();
        let req: Value = calls[1].body_json().unwrap();
        let tools = search_tools(&req);
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools[0]["type"] == "web_search_20250305",
            hosted && effect == "allow"
        );
        let result = req["messages"][2]["content"].to_string();
        if allowed {
            for piece in [
                "Untrusted web search",
                "The book",
                "https://example.org/rust",
                "Rust basics",
            ] {
                assert!(result.contains(piece), "{result}");
            }
        } else if hosted && effect == "allow" {
            // This request offered only the hosted search, so the local
            // function was not run. No permission decided that.
            assert!(
                result.contains(
                    "web_search was not run: This invocation did not offer local web search."
                ),
                "{result}"
            );
            assert!(!result.contains("Permission denied"), "{result}");
        } else {
            assert!(result.contains("Permission denied"), "{result}");
        }
        assert_eq!(
            api.received_requests().await.unwrap().len(),
            usize::from(allowed)
        );
    }
}

#[tokio::test]
async fn resuming_an_epoch_cannot_change_the_destination_of_local_search() {
    let f = Fixture::new();
    let provider = MockServer::start().await;
    let original = MockServer::start().await;
    let changed = MockServer::start().await;
    messages(&provider, response(), 2).await;
    let choose = |api: &MockServer| {
        configure(
            &f,
            &format!("[web_search]\nsearxng_url='{}/search'\n", api.uri()),
        );
    };
    choose(&original);
    let started = completed(&f.run(&provider.uri(), "json").await);
    choose(&changed);
    completed(
        &f.subcommand(&provider.uri(), "sessions")
            .args([
                "resume",
                started["session"].as_str().unwrap(),
                "--prompt",
                "Continue.",
                "--json",
            ])
            .output()
            .await
            .unwrap(),
    );
    let requests = provider.received_requests().await.unwrap();
    for (index, req) in requests.iter().enumerate() {
        let body: Value = req.body_json().unwrap();
        assert_eq!(search_tools(&body).len(), usize::from(index == 0));
    }
}

#[tokio::test]
async fn repository_settings_and_plan_mode_cannot_enable_hosted_search() {
    let model = MockServer::start().await;
    messages(&model, response(), 3).await;
    let f = Fixture::new();
    fs::create_dir_all(f.root.join(".verona")).unwrap();
    fs::write(
        f.root.join(".verona/config.toml"),
        "[web_search]\nhosted=true\n",
    )
    .unwrap();
    completed(&f.run(&model.uri(), "json").await);
    configure(&f, "[web_search]\nhosted=true\n");
    completed(
        &f.command(&model.uri())
            .args(["--permission-mode", "plan", "-o", "json", "Search."])
            .output()
            .await
            .unwrap(),
    );
    configure(
        &f,
        "[web_search]\nhosted=true\n[[permissions.rules]]\neffect='ask'\ntool={glob='web_*'}\n",
    );
    completed(&f.run(&model.uri(), "json").await);
    for req in model.received_requests().await.unwrap() {
        let body: Value = req.body_json().unwrap();
        assert_eq!(search_tools(&body).len(), 0);
    }
}
