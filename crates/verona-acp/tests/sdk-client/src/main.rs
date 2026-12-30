//! A pinned official ACP v1 editor client for the binary conformance test (#287).
#![expect(
    clippy::disallowed_methods,
    reason = "the client starts verona as an editor does and links no Verona crate"
)]
use agent_client_protocol::{
    Agent, ByteStreams, Client, RequestCancellation,
    schema::ProtocolVersion,
    v1::{ConnectionTo, schema as acp},
};
use std::{
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

#[derive(Default)]
struct Transcript {
    pending: Option<acp::ToolCallId>,
    approved: bool,
    completed: bool,
    text: String,
    // Set for a turn whose dialog the editor leaves open while it cancels.
    withdraw: Option<Withdraw>,
}

struct Withdraw {
    cancellation: Option<RequestCancellation>,
    answered: Option<oneshot::Sender<()>>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let binary = std::env::args_os().nth(1).expect("Verona binary");
    let fixture = std::env::args().nth(2).expect("MCP fixture");
    let python = std::env::args().nth(3).expect("Python interpreter");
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
            async move |request: acp::RequestPermissionRequest,
                        responder,
                        connection: ConnectionTo<Agent>| {
                let mut seen = permissions.lock().unwrap();
                let Some(withdraw) = seen.withdraw.as_mut() else {
                    return responder.respond(seen.approve(request));
                };
                // Cancel the turn without answering. Verona stops waiting for
                // this dialog, so it withdraws the request with `$/cancel_request`.
                let cancellation = responder.cancellation();
                withdraw.cancellation = Some(cancellation.clone());
                let answered = withdraw.answered.take().expect("one open dialog");
                connection.send_notification(acp::CancelNotification::new(request.session_id))?;
                connection.spawn(async move {
                    cancellation.cancelled().await;
                    // ACP still expects an answer, which Verona ignores.
                    responder.respond(acp::RequestPermissionResponse::new(
                        acp::RequestPermissionOutcome::Cancelled,
                    ))?;
                    let _ = answered.send(());
                    Ok(())
                })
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
                    python,
                    fixture,
                    "legacy".into(),
                    "literal argument with spaces".into(),
                ])
                .env(vec![acp::EnvVariable::new(
                    "EDITOR_FIXTURE",
                    "editor-only-value",
                )]);
            let open = || {
                acp::NewSessionRequest::new(cwd.clone())
                    .mcp_servers(vec![acp::McpServer::Stdio(server.clone())])
            };
            let write = |session| {
                acp::PromptRequest::new(
                    session,
                    vec![acp::ContentBlock::Text(acp::TextContent::new(
                        "Write hello.txt.",
                    ))],
                )
            };
            let opened = peer.send_request(open()).block_task().await?;
            let result = peer
                .send_request(write(opened.session_id))
                .block_task()
                .await?;
            assert_eq!(result.stop_reason, acp::StopReason::EndTurn);
            {
                let seen = transcript.lock().unwrap();
                assert!(seen.completed);
                assert_eq!(seen.text.matches("Hello.").count(), 1);
            }

            let (answered, late) = oneshot::channel();
            transcript.lock().unwrap().withdraw = Some(Withdraw {
                cancellation: None,
                answered: Some(answered),
            });
            let reopened = peer.send_request(open()).block_task().await?;
            let result = peer
                .send_request(write(reopened.session_id))
                .block_task()
                .await?;
            assert_eq!(result.stop_reason, acp::StopReason::Cancelled);
            // Verona sends `$/cancel_request` before the prompt reply, and the
            // SDK handles incoming messages in order.
            let withdrawn = transcript
                .lock()
                .unwrap()
                .withdraw
                .take()
                .expect("second turn");
            assert!(withdrawn.cancellation.expect("open dialog").is_cancelled());
            late.await.expect("late answer");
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
