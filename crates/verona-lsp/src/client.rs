//! A session with one language-server process (#148).

use std::collections::HashMap;
use std::fmt;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_lsp::ResponseError;
use lsp_types::{
    ClientCapabilities, InitializeParams, InitializedParams, Position, PublishDiagnosticsParams,
    ServerCapabilities, TextDocumentSyncCapability, TextDocumentSyncKind, Uri, WorkspaceFolder,
    notification::Notification, request::Request,
};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::BufReader;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_util::task::AbortOnDropHandle;
use verona_exec::process::{ChildWrapper, CommandWrap};

use crate::position::document_end;
use crate::transport::{Connection, read_frame, write_frames};
use crate::uri::FileKey;
mod incoming;
use incoming::Activity;

/// Settings supplied by the host to one server.
#[derive(Clone)]
pub struct ClientOptions {
    /// Workspace folders reported at initialization and on request.
    pub folders: Vec<WorkspaceFolder>,
    /// JSON configuration returned for `workspace/configuration` requests.
    pub settings: Value,
    /// Deadline for each request, settling operation and process shutdown.
    pub timeout: Duration,
}

/// Leaves out `settings`, which can hold a token.
impl fmt::Debug for ClientOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientOptions")
            .field("folders", &self.folders)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            folders: Vec::new(),
            settings: Value::Null,
            timeout: Duration::from_secs(30),
        }
    }
}

/// Failure to run the process, exchange a message or synchronize a document.
#[derive(Debug, Error)]
pub enum ClientError {
    /// Process or pipe I/O failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A message could not be encoded or decoded.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// The server returned a JSON-RPC error response.
    #[error(transparent)]
    Response(#[from] ResponseError),
    /// The language server disconnected. The source says why, and is absent
    /// when there was no connection to begin with.
    #[error("language server disconnected")]
    Closed(#[source] Option<Arc<CloseReason>>),
    /// The outbound queue is full.
    #[error("language server message queue is full")]
    Busy,
    /// A protocol operation exceeded the configured deadline.
    #[error("language server timed out during {0}")]
    Timeout(&'static str),
    /// The server or caller violated the protocol.
    #[error("{0}")]
    Protocol(&'static str),
    /// The last diagnostics that the server published for the document do not
    /// decode. The connection is still open.
    #[error("could not decode the diagnostics that the server published")]
    Diagnostics(#[source] Arc<serde_json::Error>),
}

/// The first failure that ended the connection to a server.
///
/// Every request it interrupts, and every later call that fails because the
/// connection is closed, returns it as the source of [`ClientError::Closed`].
#[derive(Debug, Error)]
pub enum CloseReason {
    /// The server closed its output, between messages or inside one. A server
    /// that exits also ends the connection this way.
    #[error("the server closed its output")]
    OutputClosed,
    /// The server broke the framing or JSON-RPC rules, so nobody knows which
    /// request the message answers, if any.
    #[error("{0}")]
    Protocol(&'static str),
    /// The server sent a message that is not JSON, so nobody knows which
    /// request it answers, if any. JSON that does not decode as the message it
    /// should be costs only that message.
    #[error("could not decode a message from the server")]
    Decode(#[from] serde_json::Error),
    /// Reading the server's output failed.
    #[error("could not read the server's output")]
    Read(#[source] std::io::Error),
    /// Writing to the server's input failed.
    #[error("could not write to the server's input")]
    Write(#[source] std::io::Error),
}

impl CloseReason {
    /// Whether the server ended the connection by sending something that
    /// breaks the protocol, rather than by exiting or losing a pipe.
    #[must_use]
    pub fn broke_protocol(&self) -> bool {
        match self {
            Self::Protocol(_) | Self::Decode(_) => true,
            Self::OutputClosed | Self::Read(_) | Self::Write(_) => false,
        }
    }
}

/// An initialized stdio session. Dropping it kills the server's process
/// tree. Call [`Self::shutdown`] to request a graceful exit.
#[derive(Debug)]
pub struct Client {
    connection: Arc<Connection>,
    activity: watch::Sender<Activity>,
    child: Box<dyn ChildWrapper>,
    // Held so that dropping the client aborts the reader and writer.
    _tasks: [AbortOnDropHandle<()>; 2],
    limit: Duration,
    capabilities: ServerCapabilities,
    documents: HashMap<FileKey, String>,
    // Sequence shared across documents so reopened URIs never reuse a version.
    last_version: i32,
}

impl Client {
    /// Spawn a host-configured executable with piped stdin and stdout, and perform
    /// the initialize/initialized handshake. The server inherits stderr.
    ///
    /// Build `command` with [`verona_exec::process::long_lived_command`], which
    /// removes credential variables from its environment and starts the server
    /// in its own process tree, so that dropping the client also stops the
    /// processes the server started.
    ///
    /// # Errors
    ///
    /// Returns a process, transport or protocol error if initialization fails.
    pub async fn spawn(
        mut command: CommandWrap,
        options: ClientOptions,
    ) -> Result<Self, ClientError> {
        command
            .command_mut()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn()?;
        let stdin = child
            .stdin()
            .take()
            .ok_or(ClientError::Protocol("missing server stdin"))?;
        let stdout = child
            .stdout()
            .take()
            .ok_or(ClientError::Protocol("missing server stdout"))?;
        let (connection, mut outgoing) = Connection::new();
        let (activity, _) = watch::channel(Activity::default());
        let tx = Arc::clone(&connection);
        let status = activity.clone();
        #[expect(clippy::disallowed_methods, reason = "held in an AbortOnDropHandle")]
        let writer = tokio::spawn(async move {
            // `tx` keeps the queue open, so only a failed write ends this task.
            // Record the failure before dropping `outgoing`, so that a sender
            // that finds the queue closed also finds the reason.
            if let Err(error) = write_frames(stdin, &mut outgoing).await {
                tx.close(CloseReason::Write(error));
                status.send_modify(|a| a.closed = true);
            }
        });
        let rx = Arc::clone(&connection);
        let status = activity.clone();
        let folders = options.folders.clone();
        #[expect(clippy::disallowed_methods, reason = "held in an AbortOnDropHandle")]
        let reader = tokio::spawn(async move {
            let mut input = BufReader::new(stdout);
            let reason = loop {
                let message = match read_frame(&mut input).await {
                    Ok(message) => message,
                    Err(reason) => break reason,
                };
                if let Err(reason) =
                    incoming::dispatch(&rx, &status, &folders, &options.settings, message).await
                {
                    break reason;
                }
            };
            rx.close(reason);
            status.send_modify(|a| a.closed = true);
        });
        let mut client = Self {
            connection,
            activity,
            child,
            _tasks: [
                AbortOnDropHandle::new(reader),
                AbortOnDropHandle::new(writer),
            ],
            limit: options.timeout,
            capabilities: ServerCapabilities::default(),
            documents: HashMap::new(),
            last_version: 0,
        };
        let capabilities: ClientCapabilities = serde_json::from_value(json!({
            "workspace":{"configuration":true,"workspaceFolders":true},
            "window":{"workDoneProgress":true},
            "general":{"positionEncodings":["utf-16"]},
            "textDocument":{
                "publishDiagnostics":{"versionSupport":true},
                "documentSymbol":{"hierarchicalDocumentSymbolSupport":true},
                "definition":{"linkSupport":true},
                "callHierarchy":{"dynamicRegistration":false},
                "codeAction":{"codeActionLiteralSupport":{"codeActionKind":{"valueSet":[
                    "", "quickfix", "refactor", "source"
                ]}}}
            }
        }))?;
        let params: InitializeParams = serde_json::from_value(json!({
            "processId":std::process::id(), "clientInfo":{"name":"verona"},
            "rootUri":options.folders.first().map(|f| &f.uri), "capabilities":capabilities,
            "workspaceFolders":options.folders
        }))?;
        client.capabilities = client
            .request::<lsp_types::request::Initialize>(params)
            .await?
            .capabilities;
        if client
            .capabilities
            .position_encoding
            .as_ref()
            .is_some_and(|e| *e != lsp_types::PositionEncodingKind::UTF16)
        {
            return Err(ClientError::Protocol(
                "server selected an unsupported position encoding",
            ));
        }
        client.notify::<lsp_types::notification::Initialized>(InitializedParams {})?;
        Ok(client)
    }

    /// Whether either stdio task has observed a disconnect.
    #[must_use]
    pub fn disconnected(&self) -> bool {
        self.connection.is_closed()
    }

    /// Capabilities returned by the server's initialize response.
    #[must_use]
    pub fn capabilities(&self) -> &ServerCapabilities {
        &self.capabilities
    }

    /// Route a typed request. Dropping the future or exceeding its deadline
    /// cancels the pending request and signals its ID to the server.
    ///
    /// # Errors
    ///
    /// Reports transport, timeout, decoding and server response errors.
    pub async fn request<R: Request>(&self, params: R::Params) -> Result<R::Result, ClientError> {
        self.connection.request::<R>(params, self.limit).await
    }

    /// Queue a typed protocol notification.
    ///
    /// # Errors
    ///
    /// Reports a disconnected or busy transport or an encoding failure.
    pub fn notify<N: Notification>(&self, params: N::Params) -> Result<(), ClientError> {
        self.connection
            .notify(N::METHOD, serde_json::to_value(params)?)
    }

    fn sync_options(&self) -> (bool, TextDocumentSyncKind) {
        match &self.capabilities.text_document_sync {
            Some(TextDocumentSyncCapability::Kind(kind)) => {
                (*kind != TextDocumentSyncKind::NONE, *kind)
            }
            Some(TextDocumentSyncCapability::Options(options)) => (
                options.open_close.unwrap_or(false),
                options.change.unwrap_or(TextDocumentSyncKind::NONE),
            ),
            None => (false, TextDocumentSyncKind::NONE),
        }
    }

    /// Open a document at a fresh version and notify a server that supports opens.
    ///
    /// # Errors
    ///
    /// Fails for a duplicate open, an exhausted version range or an unavailable transport.
    pub fn open(&mut self, uri: &Uri, language_id: &str, text: String) -> Result<(), ClientError> {
        let file = FileKey::from(uri);
        if self.documents.contains_key(&file) {
            return Err(ClientError::Protocol("document is already open"));
        }
        let version = self.next_version()?;
        let params = self.sync_options().0.then(
            || json!({"textDocument":{"uri":uri,"languageId":language_id,"version":version,"text":text}}),
        );
        self.update_activity("textDocument/didOpen", params, |a| a.edited(&file, version))?;
        self.last_version = version;
        self.documents.insert(file, text);
        Ok(())
    }

    // A restarted server may have more buffers to restore than the bounded
    // writer queue can hold at once. Wait for the writer before retrying.
    pub(super) async fn reopen(
        &mut self,
        uri: &Uri,
        language: &str,
        text: &str,
    ) -> Result<(), ClientError> {
        loop {
            match self.open(uri, language, text.to_owned()) {
                Err(ClientError::Busy) => self.connection.writable().await?,
                result => return result,
            }
        }
    }

    /// Replace an open document and advance its version. Incremental servers
    /// receive a range covering the previous text, measured in UTF-16.
    ///
    /// # Errors
    ///
    /// Fails for unopened documents, a server without change support, an
    /// exhausted version/position range or an unavailable transport.
    pub fn replace(&mut self, uri: &Uri, text: String) -> Result<(), ClientError> {
        let (_, sync) = self.sync_options();
        let file = FileKey::from(uri);
        let doc = self
            .documents
            .get(&file)
            .ok_or(ClientError::Protocol("document is not open"))?;
        let version = self.next_version()?;
        let change = match sync {
            TextDocumentSyncKind::INCREMENTAL => {
                let end = document_end(doc)
                    .ok_or(ClientError::Protocol("document position exceeds u32"))?;
                json!({"range":{"start":Position::new(0,0),"end":end},"text":text})
            }
            TextDocumentSyncKind::FULL => json!({"text":text}),
            _ => {
                return Err(ClientError::Protocol(
                    "server does not accept document changes",
                ));
            }
        };
        let params =
            json!({"textDocument":{"uri":uri,"version":version},"contentChanges":[change]});
        self.update_activity("textDocument/didChange", Some(params), |a| {
            a.edited(&file, version);
        })?;
        self.last_version = version;
        self.documents.insert(file, text);
        Ok(())
    }

    /// Close a tracked document and remove its cached diagnostics.
    ///
    /// # Errors
    ///
    /// Reports an unopened document or an unavailable transport.
    pub fn close(&mut self, uri: &Uri) -> Result<(), ClientError> {
        let file = FileKey::from(uri);
        if !self.documents.contains_key(&file) {
            return Err(ClientError::Protocol("document is not open"));
        }
        let params = self
            .sync_options()
            .0
            .then(|| json!({"textDocument":{"uri":uri}}));
        self.update_activity("textDocument/didClose", params, |a| {
            a.versions.remove(&file);
            a.diagnostics.remove(&file);
            a.changed = Instant::now();
        })?;
        self.documents.remove(&file);
        Ok(())
    }

    fn next_version(&self) -> Result<i32, ClientError> {
        self.last_version
            .checked_add(1)
            .ok_or(ClientError::Protocol("document version exhausted"))
    }

    // Hold the same activity write lock used by the incoming diagnostics
    // handler across queue admission and invalidation. A fast reply cannot
    // be erased after the fact, and a failed send preserves the old state.
    fn update_activity(
        &self,
        method: &str,
        params: Option<Value>,
        update: impl FnOnce(&mut Activity),
    ) -> Result<(), ClientError> {
        let mut sent = Ok(());
        self.activity.send_if_modified(|activity| {
            if activity.closed {
                sent = Err(self.connection.closed());
                return false;
            }
            if let Some(params) = params {
                sent = self.connection.notify(method, params);
            }
            if sent.is_err() {
                return false;
            }
            update(activity);
            true
        });
        sent
    }

    /// Most recent diagnostics published for this document, or `None` if there
    /// are none or they do not decode. [`Self::wait_for_diagnostics`] tells
    /// these apart.
    #[must_use]
    pub fn diagnostics(&self, uri: &Uri) -> Option<PublishDiagnosticsParams> {
        let file = FileKey::from(uri);
        // Diagnostics that do not decode were logged when they came.
        self.activity.borrow().diagnostics.get(&file)?.clone().ok()
    }

    /// Wait for all reported work tokens to finish and for a quiet interval
    /// since the last document change, progress event or diagnostics publication.
    /// Servers choose when to announce work and publish diagnostics.
    ///
    /// # Errors
    ///
    /// Returns an error on disconnect or when the configured deadline expires.
    pub async fn wait_for_idle(&self, quiet: Duration) -> Result<(), ClientError> {
        self.settle(quiet, |_| Some(())).await
    }

    /// Wait for a diagnostic publication for this document and the completion
    /// of reported indexing work. A publication with zero diagnostics counts.
    ///
    /// # Errors
    ///
    /// Reports a disconnect or a timeout, including for servers that do not
    /// publish push diagnostics. If the last publication for this document does
    /// not decode, returns [`ClientError::Diagnostics`]. One whose URI does not
    /// decode may be for any document, so it does not end the wait.
    pub async fn wait_for_diagnostics(
        &self,
        uri: &Uri,
        quiet: Duration,
    ) -> Result<PublishDiagnosticsParams, ClientError> {
        let file = FileKey::from(uri);
        self.settle(quiet, |a| a.diagnostics.get(&file).cloned())
            .await?
            .map_err(ClientError::Diagnostics)
    }

    async fn settle<T: Send>(
        &self,
        quiet: Duration,
        ready: impl Fn(&Activity) -> Option<T> + Send + Sync,
    ) -> Result<T, ClientError> {
        let mut events = self.activity.subscribe();
        #[expect(
            clippy::map_err_ignore,
            reason = "a timeout's error says only that it passed, which Timeout says with what it was for"
        )]
        timeout(self.limit, async {
            loop {
                let deadline = {
                    let a = events.borrow_and_update();
                    if a.closed {
                        return Err(self.connection.closed());
                    }
                    let now = Instant::now();
                    if a.active.is_empty()
                        && now.duration_since(a.changed) >= quiet
                        && let Some(value) = ready(&a)
                    {
                        return Ok(value);
                    }
                    a.changed
                        .checked_add(quiet)
                        .filter(|at| a.active.is_empty() && *at > now)
                };
                #[expect(
                    clippy::map_err_ignore,
                    reason = "a closed channel's error says only that, and `closed` gives the reason that the connection recorded"
                )]
                if let Some(deadline) = deadline {
                    tokio::select! {
                        changed = events.changed() => changed.map_err(|_| self.connection.closed())?,
                        () = sleep_until(deadline) => {},
                    }
                } else {
                    events
                        .changed()
                        .await
                        .map_err(|_| self.connection.closed())?;
                }
            }
        })
        .await
        .map_err(|_| ClientError::Timeout("waiting for diagnostics and indexing"))?
    }

    /// Request shutdown, send exit, and reap the process.
    ///
    /// # Errors
    ///
    /// Fails on a transport error, a timeout or an unsuccessful server exit.
    pub async fn shutdown(mut self) -> Result<(), ClientError> {
        self.request::<lsp_types::request::Shutdown>(()).await?;
        self.notify::<lsp_types::notification::Exit>(())?;
        #[expect(
            clippy::map_err_ignore,
            reason = "a timeout's error says only that it passed, which Timeout says with what it was for"
        )]
        let status = timeout(self.limit, self.child.wait())
            .await
            .map_err(|_| ClientError::Timeout("exit"))??;
        if !status.success() {
            return Err(ClientError::Protocol(
                "language server exited unsuccessfully",
            ));
        }
        Ok(())
    }
}
