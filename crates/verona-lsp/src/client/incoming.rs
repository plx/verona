//! Server requests, progress tokens and diagnostic publications (#148).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_lsp::{AnyNotification, AnyRequest, ErrorCode, ResponseError};
use lsp_types::{
    ConfigurationParams, ProgressToken, PublishDiagnosticsParams, Uri,
    WorkDoneProgressCreateParams, WorkspaceFolder,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;

use super::{CloseReason, Connection};
use crate::uri::{self, FileKey};

/// What the server last published for a document, or why that does not decode.
pub(super) type Publication = Result<PublishDiagnosticsParams, Arc<serde_json::Error>>;

#[derive(Debug)]
pub(super) struct Activity {
    pub changed: Instant,
    pub active: HashSet<ProgressToken>,
    pub diagnostics: HashMap<FileKey, Publication>,
    pub versions: HashMap<FileKey, i32>,
    pub closed: bool,
}

impl Default for Activity {
    fn default() -> Self {
        Self {
            changed: Instant::now(),
            active: HashSet::new(),
            diagnostics: HashMap::new(),
            versions: HashMap::new(),
            closed: false,
        }
    }
}

impl Activity {
    pub(super) fn edited(&mut self, file: &FileKey, version: i32) {
        self.changed = Instant::now();
        self.versions.insert(file.clone(), version);
        self.diagnostics.remove(file);
    }
}

/// The kind of a message that does not decode, which is all that the log says
/// of it. The message and the decoding error can hold a URI or other text of
/// the server.
#[derive(verona_log::Loggable)]
enum Undecoded {
    Request,
    Notification,
    Progress,
    Diagnostics,
}

impl Undecoded {
    fn log(self) {
        verona_log::warn!("ignored a language server's message that does not decode"; kind = self);
    }
}

/// Handles one message. A message that does not decode is lost, and the
/// connection goes on (#1448). Only a failed write or a reply whose id is not
/// one that a request can have ends it.
pub(super) async fn dispatch(
    connection: &Connection,
    activity: &watch::Sender<Activity>,
    folders: &[WorkspaceFolder],
    settings: &Value,
    mut message: Value,
) -> Result<(), CloseReason> {
    uri::accept(&mut message);
    if message.get("method").is_none() {
        return connection.deliver(&message);
    }
    if message.get("id").is_none() {
        if let Err(kind) = notified(activity, message) {
            kind.log();
        }
        return Ok(());
    }
    let result = match AnyRequest::deserialize(&message) {
        Ok(request) => answer(&request, activity, folders, settings),
        // The server may wait for an answer, so say what is wrong.
        Err(error) => {
            Undecoded::Request.log();
            Err(ResponseError::new(
                ErrorCode::INVALID_REQUEST,
                error.to_string(),
            ))
        }
    };
    let id = &message["id"];
    let reply = match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => json!({"jsonrpc":"2.0","id":id,"error":error}),
    };
    connection.reply(reply).await
}

#[expect(
    clippy::map_err_ignore,
    reason = "a decoding error can quote the server's text, so the log says only the kind of message"
)]
fn decoded<T>(result: serde_json::Result<T>, kind: Undecoded) -> Result<T, Undecoded> {
    result.map_err(|_| kind)
}

fn notified(activity: &watch::Sender<Activity>, message: Value) -> Result<(), Undecoded> {
    let notification: AnyNotification =
        decoded(serde_json::from_value(message), Undecoded::Notification)?;
    let params = notification.params;
    match notification.method.as_str() {
        "textDocument/publishDiagnostics" => published(activity, &params)?,
        "$/progress" => {
            // Partial-result progress also uses this notification, but has no work token lifecycle.
            if let Some(kind @ ("begin" | "end" | "report")) = params["value"]["kind"].as_str() {
                let token = ProgressToken::deserialize(&params["token"]);
                let token = decoded(token, Undecoded::Progress)?;
                activity.send_modify(|a| {
                    a.changed = Instant::now();
                    if kind == "end" {
                        a.active.remove(&token);
                    } else {
                        a.active.insert(token);
                    }
                });
            }
        }
        _ => {}
    }
    Ok(())
}

/// Keeps a publication for its document. If the rest of it does not decode, the
/// error takes its place, so that a wait for the document fails with the cause
/// instead of at its deadline. If its URI does not decode, nobody knows which
/// document it was for, and every wait goes on.
fn published(activity: &watch::Sender<Activity>, params: &Value) -> Result<(), Undecoded> {
    let uri = decoded(Uri::deserialize(&params["uri"]), Undecoded::Diagnostics)?;
    let publication = PublishDiagnosticsParams::deserialize(params).map_err(Arc::new);
    let lost = publication.is_err();
    // If the version is what does not decode, nothing says that the publication
    // is an old one, as for one without a version.
    let version = i32::deserialize(&params["version"]).ok();
    let file = FileKey::from(&uri);
    activity.send_if_modified(|a| {
        if let (Some(version), Some(current)) = (version, a.versions.get(&file))
            && version < *current
        {
            return false;
        }
        a.changed = Instant::now();
        a.diagnostics.insert(file, publication);
        true
    });
    if lost {
        return Err(Undecoded::Diagnostics);
    }
    Ok(())
}

fn answer(
    request: &AnyRequest,
    activity: &watch::Sender<Activity>,
    folders: &[WorkspaceFolder],
    settings: &Value,
) -> Result<Value, ResponseError> {
    let invalid = |e: serde_json::Error| {
        Undecoded::Request.log();
        ResponseError::new(ErrorCode::INVALID_PARAMS, e.to_string())
    };
    match request.method.as_str() {
        "workspace/configuration" => {
            let params: ConfigurationParams =
                serde_json::from_value(request.params.clone()).map_err(invalid)?;
            Ok(Value::Array(
                params
                    .items
                    .iter()
                    .map(|i| {
                        i.section
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .map_or(Some(settings), |s| {
                                s.split('.').try_fold(settings, |v, k| v.get(k))
                            })
                            .cloned()
                            .unwrap_or(Value::Null)
                    })
                    .collect(),
            ))
        }
        "workspace/workspaceFolders" => Ok(json!(folders)),
        "window/workDoneProgress/create" => {
            let params: WorkDoneProgressCreateParams =
                serde_json::from_value(request.params.clone()).map_err(invalid)?;
            activity.send_modify(|a| {
                a.active.insert(params.token);
                a.changed = Instant::now();
            });
            Ok(Value::Null)
        }
        "window/showMessageRequest" => Ok(Value::Null),
        "workspace/applyEdit" => Ok(
            json!({"applied":false,"failureReason":"The client only observes language-server results."}),
        ),
        _ => Err(ResponseError::new(
            ErrorCode::METHOD_NOT_FOUND,
            format!("Unknown client request {}", request.method),
        )),
    }
}
