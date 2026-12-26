//! Agent Client Protocol v1 adapter for a configured Verona project (#287).

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

mod events;
mod mcp;
mod prompt;

mod wire;

use async_trait::async_trait;
use futures::StreamExt;
pub use mcp::McpServers;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, atomic::AtomicBool},
};
use verona_model::id::{IdGen, InvocationId, RevisionId, Seq, SessionId, SystemIdGen};
use verona_protocol::{
    command::{ClientCommand, ClientCommandId, Command, InputPart},
    event::{ErrorInfo, ErrorKind},
    wire::{FeedItem, Subscribe, Subscription, WireEngine, WireSession},
};
use verona_types::{AbsolutePath, RoleId};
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
    mcp_servers: Option<Vec<Value>>,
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
    /// Open with session-local MCP servers after checking checkout trust.
    /// Hosts must explicitly opt in to launching editor-supplied executables.
    ///
    /// # Errors
    /// Returns a rejection if launch is not permitted or the session cannot open.
    async fn open_with_mcp(
        &self,
        _command: ClientCommand,
        _cwd: &AbsolutePath,
        _servers: &McpServers,
    ) -> std::result::Result<Self::Session, ErrorInfo> {
        Err(ErrorInfo::new(
            ErrorKind::InvalidCommand,
            "this host does not accept client MCP servers",
        ))
    }

    /// Reads the durable frontier and selected context revision together.
    /// A host that replays the journal for this does so on a blocking thread,
    /// because the connection's tasks share the runtime's workers.
    ///
    /// # Errors
    ///
    /// Returns a journal error when the session cannot be read.
    async fn position(&self, session: &Self::Session) -> std::result::Result<Position, ErrorInfo>;

    /// Replays a finite snapshot of events strictly after the supplied cursor.
    /// Like [`Self::position`], this reads the journal on a blocking thread.
    ///
    /// # Errors
    ///
    /// Returns a read error if the history is unavailable.
    async fn history(
        &self,
        request: Subscribe,
    ) -> std::result::Result<Subscription<Self::Session>, ErrorInfo>;

    /// Reports whether an invocation produces internal text. Called at its
    /// recorded start, before any text is shown, for both live and loaded turns.
    /// Hosts without internal invocations can use the default. A host that
    /// replays the journal for this does so on a blocking thread.
    ///
    /// # Errors
    ///
    /// Returns a read error if the recorded input cannot be inspected.
    async fn internal_output(
        &self,
        _session: &Self::Session,
        _through: Seq,
        _invocation: InvocationId,
        _role: &RoleId,
    ) -> std::result::Result<bool, ErrorInfo> {
        Ok(false)
    }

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
    servers: McpServers,
    active_prompt: Arc<Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
}

struct Project<H: SessionHost> {
    host: Arc<H>,
    cwd: AbsolutePath,
    initialized: AtomicBool,
    loads: tokio::sync::Mutex<()>,
    sessions: Mutex<BTreeMap<SessionId, Arc<Attached<H::Session>>>>,
}

/// Serves one newline-delimited ACP v1 connection to a single configured project.
///
/// # Errors
///
/// Returns an I/O error if the workspace or connection is unavailable.
pub async fn serve_stdio<H: SessionHost>(host: Arc<H>, cwd: &Path) -> std::io::Result<()> {
    let cwd = cwd.canonicalize()?;
    let project = Arc::new(Project {
        host,
        cwd: cwd.try_into().map_err(std::io::Error::other)?,
        initialized: AtomicBool::new(false),
        loads: tokio::sync::Mutex::new(()),
        sessions: Mutex::new(BTreeMap::new()),
    });
    wire::serve(project, tokio::io::stdin(), tokio::io::stdout()).await
}

impl<H: SessionHost> Project<H> {
    async fn open_session(&self, request: Open, load: bool, peer: &Peer) -> Result<Value> {
        // A relative path, and one that leads nowhere, is not the workspace
        // either. The editor gets one answer for all of them.
        let served = AbsolutePath::try_from(request.cwd)
            .ok()
            .and_then(|cwd| cwd.as_path().canonicalize().ok());
        if served.as_deref() != Some(self.cwd.as_path()) {
            return Err(invalid(
                "session cwd must match the configured Verona workspace",
            ));
        }
        if !request.additional_directories.is_empty() || request.system_prompt.is_some() {
            return Err(invalid(
                "this host accepts sessions with its configured working directory and system prompt",
            ));
        }
        let servers = McpServers::parse(request.mcp_servers.unwrap_or_default())?;
        // Serialize loads so two requests cannot race to install different
        // executables for the same durable session.
        let _guard = if load {
            Some(self.loads.lock().await)
        } else {
            None
        };
        let action = if load {
            let session = session_id(
                request
                    .session_id
                    .as_deref()
                    .ok_or_else(|| invalid("missing sessionId"))?,
            )?;
            Command::ResumeSession { session }
        } else {
            Command::StartSession {
                cwd: Some(self.cwd.clone()),
                controls: vec![],
            }
        };
        let attached = action.session().and_then(|id| {
            self.sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&id)
                .cloned()
        });
        if attached
            .as_ref()
            .is_some_and(|active| active.servers != servers)
        {
            return Err(invalid(
                "cannot change client MCP servers on an attached session",
            ));
        }
        let handle = if attached.is_none() && !servers.is_empty() {
            self.host
                .open_with_mcp(command(action), &self.cwd, &servers)
                .await
                .map_err(engine_error)?
        } else {
            self.host
                .open(command(action))
                .await
                .map_err(|r| engine_error(r.error))?
        };
        let id = handle.id();
        if load {
            let mut events = events::Events::default();
            self.replay(peer, &handle, &mut events, true).await?;
            let position = self.host.position(&handle).await.map_err(engine_error)?;
            send_revision(peer, id, position.revision).await?;
        }
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(id)
            .or_insert_with(|| {
                Arc::new(Attached {
                    handle,
                    servers,
                    active_prompt: Arc::default(),
                })
            });
        Ok(if load {
            json!({})
        } else {
            json!({"sessionId":id})
        })
    }

    fn get(&self, id: &str) -> Result<Arc<Attached<H::Session>>> {
        let id = session_id(id)?;
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
            .ok_or_else(|| Error::new(-32002, "session is not attached to this client"))
    }

    async fn replay(
        &self,
        peer: &Peer,
        session: &H::Session,
        events: &mut events::Events,
        history: bool,
    ) -> Result<()> {
        let mut feed = self
            .host
            .history(Subscribe {
                session: session.id(),
                after: events.after,
            })
            .await
            .map_err(engine_error)?
            .feed;
        while let Some(item) = feed.next().await {
            if let FeedItem::Event(event) = item.map_err(engine_error)? {
                self.publish(peer, session, events, &event, history).await?;
            }
        }
        Ok(())
    }

    async fn publish(
        &self,
        peer: &Peer,
        session: &H::Session,
        events: &mut events::Events,
        event: &verona_protocol::event::ClientEvent,
        history: bool,
    ) -> Result<()> {
        let updates = events
            .map(
                event,
                self.cwd.as_path(),
                history,
                async |seq, invocation, role| {
                    self.host
                        .internal_output(session, seq, invocation, role)
                        .await
                },
            )
            .await
            .map_err(engine_error)?;
        for update in updates {
            peer.update(session.id(), update).await?;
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
    #[expect(
        clippy::map_err_ignore,
        reason = "the id's error repeats the text that the editor sent"
    )]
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
    ClientCommand::new(acp_command_id(), action)
}
/// A fresh client command id for a command that this adapter submits: `acp/`
/// and the text of a generated `verona_model::id::CommandId`.
fn acp_command_id() -> ClientCommandId {
    let id: verona_model::id::CommandId = SystemIdGen.next_id();
    ClientCommandId::new(format!("acp/{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_acp_command_id_is_its_prefix_and_a_fresh_model_command_id() {
        let ids = [acp_command_id(), acp_command_id()];
        for id in &ids {
            let text = id.as_str().strip_prefix("acp/").expect("the prefix");
            assert!(text.parse::<verona_model::id::CommandId>().is_ok());
        }
        assert_ne!(ids[0], ids[1]);
    }
}
