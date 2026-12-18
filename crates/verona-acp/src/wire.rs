//! ACP v1 JSON-RPC framing, prompt dispatch and client permission responses (#287).
use super::{Project, SessionHost, invalid};
use futures::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex, PoisonError},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::codec::{FramedRead, LinesCodec};
use verona_model::id::{CommandId, IdGen, SessionId, SystemIdGen};
use verona_protocol::wire::MAX_FRAME_LEN;

#[derive(Serialize)]
pub(super) struct Error {
    code: i32,
    message: String,
}
impl Error {
    pub(super) fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}
impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::new(-32603, value.to_string())
    }
}
impl From<serde_json::Error> for Error {
    fn from(value: serde_json::Error) -> Self {
        invalid(value.to_string())
    }
}
pub(super) type Result<T> = std::result::Result<T, Error>;

type Questions = Mutex<BTreeMap<String, oneshot::Sender<Value>>>;
#[derive(Clone)]
pub(super) struct Peer {
    output: mpsc::Sender<Vec<u8>>,
    questions: Arc<Questions>,
}

// An interrupted prompt drops its future while the dialog may still be open.
struct Question<'a> {
    id: String,
    questions: &'a Questions,
}
impl Drop for Question<'_> {
    fn drop(&mut self) {
        self.questions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

impl Peer {
    async fn write(&self, frame: &Value) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(frame)?;
        bytes.push(b'\n');
        self.output
            .send(bytes)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "ACP output closed"))
    }
    async fn reply(&self, id: Value, result: Result<Value>) -> io::Result<()> {
        let frame = match result {
            Ok(value) => json!({"jsonrpc":"2.0","id":id,"result":value}),
            Err(error) => json!({"jsonrpc":"2.0","id":id,"error":error}),
        };
        self.write(&frame).await
    }
    pub(super) async fn update(&self, id: SessionId, update: Value) -> io::Result<()> {
        self.write(&json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":id,"update":update}})).await
    }
    pub(super) async fn permission(&self, params: Value) -> io::Result<Value> {
        let question = Question {
            id: format!("permission/{}", SystemIdGen.next_id::<CommandId>()),
            questions: &self.questions,
        };
        let (tx, rx) = oneshot::channel();
        self.questions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(question.id.clone(), tx);
        self.write(&json!({"jsonrpc":"2.0","id":question.id,"method":"session/request_permission","params":params})).await?;
        rx.await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "permission connection closed"))
    }
    fn answer(&self, frame: &Value) {
        if let Some(id) = frame["id"].as_str()
            && let Some(tx) = self
                .questions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(id)
        {
            // Error and malformed replies fail closed in the approval adapter.
            let result = if frame.get("error").is_none() {
                frame["result"].clone()
            } else {
                Value::Null
            };
            let _ = tx.send(result);
        }
    }
}

pub(super) async fn serve<H: SessionHost>(
    project: Arc<Project<H>>,
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin + Send + 'static,
) -> io::Result<()> {
    let (frames, receiver) = mpsc::channel(32);
    let peer = Peer {
        output: frames,
        questions: Arc::default(),
    };
    tokio::try_join!(
        read_frames(project, input, peer),
        write_frames(output, receiver)
    )?;
    Ok(())
}

// A prompt may drop a pending permission future at any await. The connection
// writer owns each complete line once queued, including while stdout is slow.
async fn write_frames(
    mut output: impl AsyncWrite + Unpin,
    mut frames: mpsc::Receiver<Vec<u8>>,
) -> io::Result<()> {
    while let Some(frame) = frames.recv().await {
        output.write_all(&frame).await?;
        output.flush().await?;
    }
    Ok(())
}

async fn read_frames<H: SessionHost>(
    project: Arc<Project<H>>,
    input: impl AsyncRead + Unpin,
    peer: Peer,
) -> io::Result<()> {
    let mut lines = FramedRead::new(input, LinesCodec::new_with_max_length(MAX_FRAME_LEN));
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                result.map_err(io::Error::other)??;
            }
            line = lines.next() => {
                let Some(line) = line else { break };
                let line = line.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                match serde_json::from_str::<Value>(&line) {
                    Ok(frame) => dispatch(&project, &peer, &mut tasks, &frame).await?,
                    Err(error) => peer.reply(Value::Null, Err(Error::new(-32700, error.to_string()))).await?,
                }
            }
        }
    }
    tasks.shutdown().await;
    Ok(())
}

async fn dispatch<H: SessionHost>(
    project: &Arc<Project<H>>,
    peer: &Peer,
    tasks: &mut JoinSet<io::Result<()>>,
    frame: &Value,
) -> io::Result<()> {
    let id = frame.get("id");
    let invalid_frame = frame["jsonrpc"] != "2.0"
        || id.is_some_and(|v| !(v.is_i64() || v.is_u64() || v.is_string() || v.is_null()));
    if invalid_frame {
        return peer
            .reply(
                Value::Null,
                Err(Error::new(-32600, "invalid JSON-RPC request")),
            )
            .await;
    }
    let Some(method) = frame["method"].as_str() else {
        if frame.get("method").is_none()
            && id.is_some()
            && (frame.get("result").is_some() || frame.get("error").is_some())
        {
            peer.answer(frame);
            return Ok(());
        }
        return peer
            .reply(
                Value::Null,
                Err(Error::new(-32600, "invalid JSON-RPC request")),
            )
            .await;
    };
    let params = &frame["params"];
    if method == "session/cancel" && id.is_none() {
        if let Some(id) = params["sessionId"].as_str()
            && let Ok(session) = project.get(id)
            && let Some(cancelled) = session
                .active_prompt
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
        {
            cancelled.send_replace(true);
        }
        return Ok(());
    }
    let Some(id) = id else { return Ok(()) };
    if method == "session/prompt" {
        let turn = match serde_json::from_value(params.clone()) {
            Ok(request) => project.reserve_prompt(request),
            Err(error) => Err(error.into()),
        };
        match turn {
            Ok(turn) => {
                // Reserve the turn in receive order. Resolve attachments and run
                // the turn independently so this reader can keep dispatching.
                let (project, peer, id) = (Arc::clone(project), peer.clone(), id.clone());
                tasks.spawn(async move {
                    let result = project.finish_prompt(turn, &peer).await;
                    peer.reply(id, result).await
                });
            }
            Err(error) => peer.reply(id.clone(), Err(error)).await?,
        }
        return Ok(());
    }
    let result = match method {
        "initialize" if params["protocolVersion"].as_u64().is_none() => {
            Err(invalid("protocolVersion must be an integer"))
        }
        "initialize"
            if project
                .initialized
                .swap(true, std::sync::atomic::Ordering::AcqRel) =>
        {
            Err(invalid("connection is already initialized"))
        }
        "initialize" => Ok(
            json!({"protocolVersion":1,"agentInfo":{"name":"verona","version":env!("CARGO_PKG_VERSION")},"agentCapabilities":{"loadSession":true,"promptCapabilities":{"image":true}}}),
        ),
        "session/new" | "session/load" => {
            if !project
                .initialized
                .load(std::sync::atomic::Ordering::Acquire)
            {
                Err(invalid("initialize the connection first"))
            } else if let Ok(request) = serde_json::from_value(params.clone()) {
                // A slow handshake must not block permission replies or cancellation.
                let load = method == "session/load";
                let (project, peer, id) = (Arc::clone(project), peer.clone(), id.clone());
                tasks.spawn(async move {
                    let result = project.open_session(request, load, &peer).await;
                    peer.reply(id, result).await
                });
                return Ok(());
            } else {
                Err(invalid("invalid session parameters"))
            }
        }
        _ => Err(Error::new(-32601, "method not found")),
    };
    peer.reply(id.clone(), result).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Attached, McpServers, Position, StopReason};
    use std::{path::PathBuf, sync::atomic::AtomicBool, time::Duration};
    use tokio::io::AsyncReadExt;
    use verona_protocol::{
        command::{ClientCommand, InputPart},
        event::{ErrorInfo, ErrorKind, Rejection},
        wire::{Subscribe, Subscription, WireEngine, WireSession},
    };

    // A host whose journal reads never finish.
    struct Stalled;

    #[derive(Clone)]
    struct Session(SessionId);

    #[async_trait::async_trait]
    impl WireSession for Session {
        fn id(&self) -> SessionId {
            self.0
        }

        async fn submit(&self, _: ClientCommand) -> std::result::Result<(), Rejection> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl WireEngine for Stalled {
        type Session = Session;

        fn interactive_approvals(&self) -> bool {
            false
        }

        async fn open(&self, command: ClientCommand) -> std::result::Result<Session, Rejection> {
            let error = ErrorInfo::new(ErrorKind::InvalidCommand, "sessions are attached");
            Err(Rejection::new(command.id, None, error))
        }

        fn subscribe(
            &self,
            _: Subscribe,
            _: bool,
        ) -> std::result::Result<Subscription<Session>, ErrorInfo> {
            Ok(Subscription {
                active: None,
                feed: futures::stream::pending().boxed(),
            })
        }
    }

    #[async_trait::async_trait]
    impl SessionHost for Stalled {
        async fn position(&self, _: &Session) -> std::result::Result<Position, ErrorInfo> {
            std::future::pending().await
        }

        fn history(
            &self,
            request: Subscribe,
        ) -> std::result::Result<Subscription<Session>, ErrorInfo> {
            self.subscribe(request, false)
        }

        async fn accept_prompt(
            &self,
            _: &Session,
            _: Vec<InputPart>,
            _: tokio::sync::watch::Receiver<bool>,
        ) -> std::result::Result<bool, ErrorInfo> {
            Ok(false)
        }

        async fn wait_turn(&self, _: &Session) -> std::result::Result<StopReason, ErrorInfo> {
            Ok(StopReason::EndTurn)
        }
    }

    #[tokio::test]
    async fn a_prompt_reading_its_start_position_leaves_the_reader_dispatching() {
        let session = SystemIdGen.next_id::<SessionId>();
        let attached = Attached {
            handle: Session(session),
            servers: McpServers::default(),
            active_prompt: Arc::default(),
        };
        let project = Arc::new(Project {
            host: Arc::new(Stalled),
            cwd: PathBuf::from("/"),
            initialized: AtomicBool::new(true),
            loads: tokio::sync::Mutex::new(()),
            sessions: Mutex::new(BTreeMap::from([(session, Arc::new(attached))])),
        });
        let (mut client, input) = tokio::io::duplex(4096);
        let (output, replies) = tokio::io::duplex(4096);
        let server = tokio::spawn(serve(project, input, output));
        let prompt = json!({"jsonrpc":"2.0","id":1,"method":"session/prompt",
            "params":{"sessionId":session,"prompt":[{"type":"text","text":"hello"}]}});
        let other = json!({"jsonrpc":"2.0","id":2,"method":"session/unknown"});
        for frame in [prompt, other] {
            client
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
        }
        let mut replies = FramedRead::new(replies, LinesCodec::new());
        let reply = tokio::time::timeout(Duration::from_secs(5), replies.next())
            .await
            .expect("the reader answers while the prompt waits")
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["id"], 2);
        assert_eq!(reply["error"]["code"], -32601);
        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn withdrawing_a_permission_during_a_partial_write_preserves_both_frames() {
        let (output, mut input) = tokio::io::duplex(1);
        let (frames, receiver) = mpsc::channel(2);
        let peer = Peer {
            output: frames,
            questions: Arc::default(),
        };
        let writer = tokio::spawn(write_frames(output, receiver));
        let mut permission = Box::pin(peer.permission(json!({"question":"permission"})));
        assert!(futures::poll!(&mut permission).is_pending());
        let mut prefix = [0u8; 4];
        input.read_exact(&mut prefix).await.unwrap();
        drop(permission);
        peer.reply(json!(3), Ok(json!({"stopReason":"cancelled"})))
            .await
            .unwrap();
        drop(peer);
        let mut bytes = prefix.to_vec();
        input.read_to_end(&mut bytes).await.unwrap();
        writer.await.unwrap().unwrap();
        let decoded = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0]["method"], "session/request_permission");
        assert_eq!(decoded[1]["result"]["stopReason"], "cancelled");
    }
}
