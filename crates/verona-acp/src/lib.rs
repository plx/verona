//! Agent Client Protocol v1 adapter for a configured Verona project (#287).

mod events;
mod prompt;

mod wire;

use async_trait::async_trait;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use verona_model::id::{IdGen, RevisionId, Seq, SessionId, SystemIdGen};
use verona_protocol::{
    command::{ClientCommand, Command, InputPart},
    event::{ErrorInfo, ErrorKind},
    wire::{FeedItem, Subscribe, Subscription, WireEngine, WireSession},
};
use wire::{Error, Peer, Result};

/// ACP's terminal outcome for a complete prompt turn.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model finished its response.
    EndTurn,
    /// The client interrupted the turn.
    Cancelled,
    /// The engine exhausted its turn iteration or execution budget.
    MaxTurnRequests,
    /// The model exhausted its output or context allowance.
    MaxTokens,
    /// The provider refused the request.
    Refusal,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Open {
    cwd: PathBuf,
    #[serde(default)]
    mcp_servers: Vec<Value>,
    #[serde(default)]
    additional_directories: Vec<PathBuf>,
    system_prompt: Option<Value>,
    session_id: Option<String>,
}

/// The journal and selected context revision at a single read frontier.
#[derive(Debug, Clone, Copy)]
pub struct Position {
    /// Last durable sequence observed.
    pub after: Seq,
    /// Current context revision when the session has one.
    pub revision: Option<RevisionId>,
}

/// Project services needed alongside the session command and event interface.
#[async_trait]
pub trait SessionHost: WireEngine + 'static {
    /// Reads the durable frontier and selected context revision together.
    ///
    /// # Errors
    ///
    /// Returns a journal error when the session cannot be read.
    fn position(&self, session: &Self::Session) -> std::result::Result<Position, ErrorInfo>;

    /// Replays a finite snapshot of events strictly after the supplied cursor.
    ///
    /// # Errors
    ///
    /// Returns a read error if the history is unavailable.
    fn history(
        &self,
        request: Subscribe,
    ) -> std::result::Result<Subscription<Self::Session>, ErrorInfo>;

    /// Resolves prompt attachments and durably accepts the message. Returns false
    /// when the client cancels during preparation, before the message is submitted.
    ///
    /// # Errors
    ///
    /// Returns an attachment or writer error when the prompt cannot be accepted.
    async fn accept_prompt(
        &self,
        session: &Self::Session,
        parts: Vec<InputPart>,
        cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> std::result::Result<bool, ErrorInfo>;

    /// Waits for the entire turn, including any tool calls and later invocations.
    ///
    /// # Errors
    ///
    /// Returns the engine's error when the turn fails.
    async fn wait_turn(
        &self,
        session: &Self::Session,
    ) -> std::result::Result<StopReason, ErrorInfo>;
}

struct Attached<S> {
    handle: S,
    active_prompt: Arc<Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
}

struct Project<H: SessionHost> {
    host: Arc<H>,
    cwd: PathBuf,
    initialized: AtomicBool,
    sessions: Mutex<BTreeMap<SessionId, Arc<Attached<H::Session>>>>,
}

/// Serves one newline-delimited ACP v1 connection to a single configured project.
///
/// # Errors
///
/// Returns an I/O error if the workspace or connection is unavailable.
pub async fn serve_stdio<H: SessionHost>(host: Arc<H>, cwd: &Path) -> std::io::Result<()> {
    let project = Arc::new(Project {
        host,
        cwd: cwd.canonicalize()?,
        initialized: AtomicBool::new(false),
        sessions: Mutex::new(BTreeMap::new()),
    });
    wire::serve(project, tokio::io::stdin(), tokio::io::stdout()).await
}

impl<H: SessionHost> Project<H> {
    fn new_session(&self, request: &Open) -> Result<Value> {
        self.validate_open(
            &request.cwd,
            !request.mcp_servers.is_empty(),
            !request.additional_directories.is_empty(),
            request.system_prompt.is_some(),
        )?;
        let handle = self
            .host
            .open(command(Command::StartSession {
                cwd: Some(self.cwd.clone()),
                controls: vec![],
            }))
            .map_err(|r| engine_error(r.error))?;
        let id = handle.id();
        self.attach(handle);
        Ok(json!({"sessionId":id}))
    }

    async fn load_session(&self, request: Open, peer: &Peer) -> Result<Value> {
        self.validate_open(
            &request.cwd,
            !request.mcp_servers.is_empty(),
            !request.additional_directories.is_empty(),
            request.system_prompt.is_some(),
        )?;
        let id = session_id(
            request
                .session_id
                .as_deref()
                .ok_or_else(|| invalid("missing sessionId"))?,
        )?;
        let handle = self
            .host
            .open(command(Command::ResumeSession { session: id }))
            .map_err(|r| engine_error(r.error))?;
        let mut events = events::Events::default();
        self.replay(peer, id, &mut events, true).await?;
        let position = self.host.position(&handle).map_err(engine_error)?;
        send_revision(peer, id, position.revision).await?;
        self.attach(handle);
        Ok(json!({}))
    }

    fn validate_open(
        &self,
        cwd: &Path,
        mcp: bool,
        extra_dirs: bool,
        system_prompt: bool,
    ) -> Result<()> {
        if !self.initialized.load(Ordering::Acquire) {
            return Err(invalid("initialize the connection first"));
        }
        if !cwd.is_absolute() || cwd.canonicalize().ok().as_ref() != Some(&self.cwd) {
            return Err(invalid(
                "session cwd must match the configured Verona workspace",
            ));
        }
        if mcp || extra_dirs || system_prompt {
            return Err(invalid(
                "this host accepts sessions with its configured tools, working directory and system prompt",
            ));
        }
        Ok(())
    }

    fn attach(&self, handle: H::Session) {
        self.sessions
            .lock()
            .expect("session handles")
            .entry(handle.id())
            .or_insert_with(|| {
                Arc::new(Attached {
                    handle,
                    active_prompt: Arc::default(),
                })
            });
    }

    fn get(&self, id: &str) -> Result<Arc<Attached<H::Session>>> {
        let id = session_id(id)?;
        self.sessions
            .lock()
            .expect("session handles")
            .get(&id)
            .cloned()
            .ok_or_else(|| Error::new(-32002, "session is not attached to this client"))
    }

    async fn replay(
        &self,
        peer: &Peer,
        id: SessionId,
        events: &mut events::Events,
        history: bool,
    ) -> Result<()> {
        let mut feed = self
            .host
            .history(Subscribe {
                session: id,
                after: events.after,
            })
            .map_err(engine_error)?
            .feed;
        while let Some(item) = feed.next().await {
            if let FeedItem::Event(event) = item.map_err(engine_error)? {
                self.publish(peer, id, events, &event, history).await?;
            }
        }
        Ok(())
    }

    async fn publish(
        &self,
        peer: &Peer,
        id: SessionId,
        events: &mut events::Events,
        event: &verona_protocol::event::ClientEvent,
        history: bool,
    ) -> Result<()> {
        for update in events.map(event, &self.cwd, history) {
            peer.update(id, update).await?;
        }
        Ok(())
    }
}

async fn send_revision(peer: &Peer, id: SessionId, revision: Option<RevisionId>) -> Result<()> {
    if let Some(current) = revision {
        peer.update(
            id,
            events::assistant(&format!("Current context revision: {current}\n")),
        )
        .await?;
    }
    Ok(())
}

fn session_id(id: &str) -> Result<SessionId> {
    id.parse().map_err(|_| invalid("invalid Verona session ID"))
}
fn invalid(message: impl Into<String>) -> Error {
    Error::new(-32602, message)
}
fn engine_error(error: ErrorInfo) -> Error {
    let code = match error.kind {
        ErrorKind::InvalidCommand => -32602,
        ErrorKind::UnknownSession => -32002,
        ErrorKind::Auth => -32000,
        _ => -32603,
    };
    Error::new(code, error.message)
}
fn command(action: Command) -> ClientCommand {
    let id = SystemIdGen.next_id::<verona_model::id::CommandId>();
    ClientCommand::new(format!("acp/{id}"), action)
}
