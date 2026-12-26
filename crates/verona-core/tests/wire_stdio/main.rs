//! A scripted engine is a separate OS process, speaking Verona on its pipes (#286).

// This target runs without the libtest harness, so cfg(test) is off and
// clippy's allow-expect-in-tests does not reach it.
#![expect(
    clippy::expect_used,
    reason = "a failed setup step or protocol read fails this test process"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "the test reruns this binary as the engine's server process"
)]

use std::{path::Path, process::Stdio, sync::Arc, time::Duration};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
};
use verona_core::{
    api::{Engine, EngineBuilder},
    r#loop::{LoopConfig, LoopSetup},
    prepare::{ModelConfig, RequestPreamble},
};
use verona_model::session::{ProjectBasis, SessionProjectAssigned};
use verona_prompt::system::SystemPrompt;
use verona_provider::adapter::Credentials;
use verona_store::{catalog::ModelIndexer, layout::ProjectStore};
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
use verona_tools::{
    context::ToolContext,
    registry::{ToolOrigin, ToolRegistry},
    result::{ToolError, ToolResult},
    tool::Tool,
};

struct ExampleTool;
#[async_trait]
impl Tool for ExampleTool {
    fn name(&self) -> &'static str {
        "example"
    }
    fn description(&self) -> &'static str {
        "A fixture operation that needs an approval."
    }
    fn meta(&self) -> verona_tools::meta::ToolMeta {
        verona_tools::meta::ToolMeta::conservative()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object"})
    }
    async fn call(&self, _: &ToolContext, _: Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text("approved example"))
    }
}

fn engine(dir: &Path) -> Engine {
    let script = Script::new()
        .turn(Turn::new().tool_call("fixture-call", "example", json!({})))
        .turn(Turn::new().text("wire complete"));
    let mut tools = ToolRegistry::new();
    tools
        .register(ToolOrigin::Builtin, Arc::new(ExampleTool))
        .expect("register tool");
    let setup = LoopSetup {
        adapter: Arc::new(ScriptedProvider::new(script)),
        credentials: Credentials::None,
        preamble: RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &tools),
        tools: Arc::new(tools),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("scripted")),
    };
    let setup = setup.with_scope_tools().expect("register lifecycle tools");
    let mut commands = verona_commands::registry::Registry::new();
    let path = dir.join("queued.md");
    let definition = "---\ndescription: A fixture command\nresult_contract: {type: string}\n---\nReturn a fixture result.";
    commands
        .register_file(verona_commands::discover::LocatedCommand {
            command: verona_commands::command::Command::parse(&path, definition)
                .expect("parse contracted command"),
            path,
            origin: verona_commands::discover::Origin::Project,
        })
        .expect("register contracted command");
    EngineBuilder::new(
        Arc::new(ProjectStore::open(dir, Arc::new(ModelIndexer)).expect("project store")),
        SessionProjectAssigned {
            project_id: "wire".into(),
            basis: ProjectBasis::Declared,
            working_directory: None,
            source: None,
        },
        setup,
    )
    .with_commands(commands)
    .interactive_approvals()
    .build()
}

async fn peer(dir: &Path) {
    verona_protocol::wire::serve_stdio(&engine(dir))
        .await
        .expect("serve real pipes");
}

struct Client {
    server: Child,
    input: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    seen: Vec<Value>,
}

impl Client {
    fn new(dir: &Path) -> Self {
        let mut server = Command::new(std::env::current_exe().expect("test executable"))
            .arg("--wire-test-peer")
            .arg(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("launch scripted engine");
        let input = server.stdin.take().expect("child stdin");
        let lines = BufReader::new(server.stdout.take().expect("child stdout")).lines();
        Self {
            server,
            input,
            lines,
            seen: vec![],
        }
    }

    async fn send(&mut self, id: i32, method: &str, params: Value) {
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        self.input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("write request");
    }

    async fn reply(&mut self, id: i32) -> Value {
        let line = self.until(|line| line["id"] == id).await;
        assert!(line.get("error").is_none(), "{line}");
        line["result"].clone()
    }

    async fn call(&mut self, id: i32, method: &str, params: Value) -> Value {
        self.send(id, method, params).await;
        self.reply(id).await
    }

    async fn next(&mut self) -> Value {
        let line = self
            .lines
            .next_line()
            .await
            .expect("read reply")
            .expect("engine closed before reply");
        serde_json::from_str(&line).expect("one JSON frame per line")
    }

    async fn until(&mut self, predicate: impl Fn(&Value) -> bool) -> Value {
        loop {
            if let Some(found) = self.seen.iter().find(|v| predicate(v)) {
                return found.clone();
            }
            let line = self.next().await;
            self.seen.push(line);
        }
    }

    async fn initialize(&mut self) {
        let result = self.call(-1, "initialize", json!({"version":1,"capabilities":["live_previews","pending_approvals","future_feature"]})).await;
        assert_eq!(
            result["capabilities"],
            json!(["live_previews", "pending_approvals"])
        );
    }

    async fn close(mut self) {
        drop(self.input);
        assert!(self.server.wait().await.expect("wait for peer").success());
    }
}

async fn scenario() {
    let dir = tempfile::tempdir().expect("project directory");
    let mut client = Client::new(dir.path());
    client.initialize().await;
    let opened = client
        .call(2, "session/start_session", json!({"command_id":"start/1"}))
        .await;
    let session = &opened["session"];
    client
        .call(3, "session/subscribe", json!({"session":session}))
        .await;
    let message = json!({"command_id":"prompt/1","session":session,"content":[{"kind":"text","text":"run example"}]});
    client
        .call(4, "session/send_message", message.clone())
        .await;
    let question = client
        .until(|n| {
            n["method"] == "session/approvals" && n["params"]["pending"][0]["tool"] == "example"
        })
        .await;
    let approval = &question["params"]["pending"][0]["approval"];
    client.call(5,"session/answer_approval",json!({"command_id":"approve/1","session":session,"approval":approval,"answer":{"kind":"allow_once"}})).await;
    let finished = |n: &Value| {
        n["method"] == "session/event"
            && n["params"]["event"]["type"] == "invocation_finished"
            && n["params"]["event"]["output"]
                .to_string()
                .contains("wire complete")
    };
    let final_event = client.until(finished).await;
    assert!(
        client
            .seen
            .iter()
            .any(|n| n["params"]["event"]["type"] == "text_delta")
    );
    let receipt = client
        .seen
        .iter()
        .find(|n| n["params"]["command"] == "prompt/1")
        .expect("correlated message receipt");
    let cursor = receipt["params"]["seq"].as_u64().expect("durable sequence");
    client.close().await;

    let mut second = Client::new(dir.path());
    second.initialize().await;
    // Replay without creating a new writer or appending a resume receipt.
    second
        .call(
            9,
            "session/subscribe",
            json!({"session":session,"after":cursor}),
        )
        .await;
    second
        .until(|n| n["method"] == "session/subscription_closed")
        .await;
    assert!(second.seen.contains(&final_event));
    assert!(
        second
            .seen
            .iter()
            .all(|n| n["params"]["event"]["type"] != "session_resumed")
    );
    second.seen.clear();
    second
        .call(
            6,
            "session/resume_session",
            json!({"command_id":"resume/1","session":session}),
        )
        .await;
    second.call(7, "session/send_message", message).await;
    second
        .call(
            8,
            "session/subscribe",
            json!({"session":session,"after":cursor}),
        )
        .await;
    assert_eq!(second.until(finished).await, final_event);
    second.until(|n| n["params"]["command"] == "resume/1").await;
    let events = second
        .seen
        .iter()
        .filter(|n| n["method"] == "session/event");
    let mut previous = cursor;
    for event in events {
        let seq = event["params"]["seq"]
            .as_u64()
            .expect("only durable events replay");
        assert!(seq > previous);
        assert_ne!(event["params"]["command"], "prompt/1");
        previous = seq;
    }
    second.close().await;
}

async fn a_pending_contracted_command_allows_approval_on_the_same_connection() {
    let dir = tempfile::tempdir().expect("project directory");
    let mut client = Client::new(dir.path());
    client.initialize().await;
    let opened = client
        .call(2, "session/start_session", json!({"command_id":"open"}))
        .await;
    let session = &opened["session"];
    client
        .call(3, "session/subscribe", json!({"session":session}))
        .await;
    client.call(4,"session/send_message",json!({"command_id":"turn","session":session,"content":[{"kind":"text","text":"run example"}]})).await;
    client
        .send(
            5,
            "session/invoke_command",
            json!({"command_id":"queued","session":session,"name":"queued"}),
        )
        .await;
    let question = client
        .until(|n| {
            n["method"] == "session/approvals" && n["params"]["pending"][0]["tool"] == "example"
        })
        .await;
    assert!(
        !client.seen.iter().any(|n| n["id"] == 5),
        "the contracted command needs an idle turn"
    );
    let approval = &question["params"]["pending"][0]["approval"];
    client.call(6,"session/answer_approval",json!({"command_id":"answer","session":session,"approval":approval,"answer":{"kind":"allow_once"}})).await;
    assert_eq!(client.reply(5).await["session"], *session);
    client.close().await;
}

async fn reconnect_during_approval() {
    use futures::StreamExt;
    use verona_protocol::{
        command::{ApprovalAnswer, ClientCommand, Command as Action, InputPart},
        wire::{FeedItem, Subscribe, WireEngine},
    };
    let dir = tempfile::tempdir().expect("project directory");
    let engine = engine(dir.path());
    let original = engine
        .open(ClientCommand::new(
            "start",
            Action::StartSession {
                cwd: None,
                controls: vec![],
            },
        ))
        .await
        .expect("create session");
    let session = original.id();
    let mut pending = original.approvals();
    original
        .submit(ClientCommand::new(
            "prompt",
            Action::SendMessage {
                session,
                content: vec![InputPart::text("run the example")],
            },
        ))
        .await
        .expect("receive prompt");
    pending
        .wait_for(|questions| !questions.is_empty())
        .await
        .expect("wait for approval");
    drop(pending);
    let head = original.reader().head().expect("journal head");
    drop(original);
    let mut subscribed = engine
        .subscribe(
            Subscribe {
                session,
                after: head,
            },
            true,
        )
        .await
        .expect("reattach to waiting writer");
    let handle = subscribed.active.expect("active writer");
    assert_eq!(handle.reader().head().expect("journal head"), head);
    #[expect(
        clippy::panic,
        reason = "another answer fails this test process, which clippy does not see as a test"
    )]
    let Some(Ok(FeedItem::Approvals(snapshot))) = subscribed.feed.next().await else {
        panic!("reconnected client should receive the already pending question");
    };
    let approval = snapshot
        .pending
        .first()
        .expect("pending approval")
        .approval
        .clone();
    handle
        .submit(ClientCommand::new(
            "allow",
            Action::AnswerApproval {
                session,
                approval,
                answer: ApprovalAnswer::AllowOnce,
            },
        ))
        .await
        .expect("answer pending approval");
    handle.wait_idle().await.expect("finish the turn");
    assert!(handle.reader().head().expect("advanced journal") > head);
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("--wire-test-peer")) {
        peer(Path::new(&args.next().expect("fixture directory"))).await;
    } else {
        tokio::time::timeout(Duration::from_secs(30), async {
            scenario().await;
            reconnect_during_approval().await;
            a_pending_contracted_command_allows_approval_on_the_same_connection().await;
        })
        .await
        .expect("stdio integration timed out");
    }
}
