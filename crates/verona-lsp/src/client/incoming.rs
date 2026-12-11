//! Server requests, progress tokens and diagnostic publications (#148).

use std::collections::{HashMap, HashSet};

use async_lsp::{AnyNotification, AnyRequest, ErrorCode, ResponseError};
use lsp_types::{
    ConfigurationParams, ProgressToken, PublishDiagnosticsParams, Uri,
    WorkDoneProgressCreateParams, WorkspaceFolder,
};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;

use super::{Connection, Error};

#[derive(Debug)]
pub(super) struct Activity {
    pub changed: Instant,
    pub active: HashSet<ProgressToken>,
    pub diagnostics: HashMap<Uri, PublishDiagnosticsParams>,
    pub versions: HashMap<Uri, i32>,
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
    pub(super) fn edited(&mut self, uri: &Uri, version: i32) {
        self.changed = Instant::now();
        self.versions.insert(uri.clone(), version);
        if self
            .diagnostics
            .get(uri)
            .is_some_and(|p| p.version != Some(version))
        {
            self.diagnostics.remove(uri);
        }
    }
}

pub(super) async fn dispatch(
    connection: &Connection,
    activity: &watch::Sender<Activity>,
    folders: &[WorkspaceFolder],
    settings: &Value,
    message: Value,
) -> Result<(), Error> {
    if message.get("method").is_none() {
        return connection.deliver(&message);
    }
    if message.get("id").is_none() {
        let notification: AnyNotification = serde_json::from_value(message)?;
        match notification.method.as_str() {
            "textDocument/publishDiagnostics" => {
                let p: PublishDiagnosticsParams = serde_json::from_value(notification.params)?;
                activity.send_if_modified(|a| {
                    if let (Some(version), Some(current)) = (p.version, a.versions.get(&p.uri))
                        && version < *current
                    {
                        return false;
                    }
                    a.changed = Instant::now();
                    a.diagnostics.insert(p.uri.clone(), p);
                    true
                });
            }
            "$/progress" => {
                // Partial-result progress also uses this notification, but has no work token lifecycle.
                let params = notification.params;
                if let Some(kind @ ("begin" | "end" | "report")) = params["value"]["kind"].as_str()
                {
                    let token: ProgressToken = serde_json::from_value(params["token"].clone())?;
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
        return Ok(());
    }
    let request: AnyRequest = serde_json::from_value(message)?;
    let result = answer(&request, activity, folders, settings);
    let reply = match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":request.id,"result":result}),
        Err(error) => json!({"jsonrpc":"2.0","id":request.id,"error":error}),
    };
    connection.reply(reply).await
}

fn answer(
    request: &AnyRequest,
    activity: &watch::Sender<Activity>,
    folders: &[WorkspaceFolder],
    settings: &Value,
) -> Result<Value, ResponseError> {
    let invalid =
        |e: serde_json::Error| ResponseError::new(ErrorCode::INVALID_PARAMS, e.to_string());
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
