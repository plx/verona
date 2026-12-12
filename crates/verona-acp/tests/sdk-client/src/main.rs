//! A pinned official ACP v1 editor client for the binary conformance test (#287).
use agent_client_protocol::{
    Agent, ByteStreams, Client,
    schema::ProtocolVersion,
    v1::{ConnectionTo, schema as acp},
};
use std::{
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

#[derive(Default)]
struct Transcript {
    pending: Option<acp::ToolCallId>,
    approved: bool,
    completed: bool,
    text: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let binary = std::env::args_os().nth(1).expect("Verona binary");
    let fixture = std::env::args().nth(2).expect("MCP fixture");
    let cwd = std::env::current_dir()?.canonicalize()?;
    let mut child = tokio::process::Command::new(binary)
        .args(["serve", "--acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let transport = ByteStreams::new(
        child.stdin.take().unwrap().compat_write(),
        child.stdout.take().unwrap().compat(),
    );
    let transcript = Arc::new(Mutex::new(Transcript::default()));
    let updates = transcript.clone();
    let permissions = transcript.clone();
    Client
        .v1()
        .on_receive_notification(
            async move |notification: acp::SessionNotification, _| {
                updates.lock().unwrap().record(notification.update);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: acp::RequestPermissionRequest, responder, _| {
                responder.respond(permissions.lock().unwrap().approve(request))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, async move |peer: ConnectionTo<Agent>| {
            let init = peer
                .send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            assert!(init.agent_capabilities.load_session);
            let relative = acp::NewSessionRequest::new(PathBuf::from("relative"));
            assert!(peer.send_request(relative).block_task().await.is_err());
            let server = acp::McpServerStdio::new("editor", "/usr/bin/env")
                .args(vec![
                    "python3".into(),
                    fixture,
                    "legacy".into(),
                    "literal argument with spaces".into(),
                ])
                .env(vec![acp::EnvVariable::new(
                    "EDITOR_FIXTURE",
                    "editor-only-value",
                )]);
            let opened = peer
                .send_request(
                    acp::NewSessionRequest::new(cwd)
                        .mcp_servers(vec![acp::McpServer::Stdio(server)]),
                )
                .block_task()
                .await?;
            let prompt = acp::PromptRequest::new(
                opened.session_id,
                vec![acp::ContentBlock::Text(acp::TextContent::new(
                    "Write hello.txt.",
                ))],
            );
            let result = peer.send_request(prompt).block_task().await?;
            assert_eq!(result.stop_reason, acp::StopReason::EndTurn);
            let seen = transcript.lock().unwrap();
            assert!(seen.completed);
            assert_eq!(seen.text.matches("Hello.").count(), 1);
            Ok(())
        })
        .await?;
    assert!(child.wait().await?.success());
    Ok(())
}

impl Transcript {
    fn record(&mut self, update: acp::SessionUpdate) {
        match update {
            acp::SessionUpdate::ToolCall(call) => {
                assert_eq!(call.status, acp::ToolCallStatus::Pending);
                self.pending = Some(call.tool_call_id);
            }
            acp::SessionUpdate::ToolCallUpdate(call)
                if call.fields.status == Some(acp::ToolCallStatus::Completed) =>
            {
                assert!(self.approved);
                assert_eq!(Some(call.tool_call_id), self.pending);
                let content = call.fields.content.expect("write result content");
                assert!(content.iter().any(|part| matches!(part, acp::ToolCallContent::Diff(diff) if diff.new_text == "hello\n")));
                self.completed = true;
            }
            acp::SessionUpdate::AgentMessageChunk(chunk) => {
                if let acp::ContentBlock::Text(block) = chunk.content {
                    self.text.push_str(&block.text);
                }
            }
            _ => {}
        }
    }

    fn approve(
        &mut self,
        request: acp::RequestPermissionRequest,
    ) -> acp::RequestPermissionResponse {
        assert_eq!(Some(request.tool_call.tool_call_id), self.pending);
        assert!(!std::path::Path::new("hello.txt").exists());
        let choice = request
            .options
            .into_iter()
            .find(|o| o.kind == acp::PermissionOptionKind::AllowOnce)
            .expect("one-time approval");
        self.approved = true;
        acp::RequestPermissionResponse::new(acp::RequestPermissionOutcome::Selected(
            acp::SelectedPermissionOutcome::new(choice.option_id),
        ))
    }
}
