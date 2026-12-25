//! Typed LSP requests and the projection of visible results (#213).

use lsp_types::{
    CallHierarchyItem, CodeActionOrCommand, DocumentChangeOperation, DocumentChanges,
    GotoDefinitionResponse, Location, OneOf, Range, TextEdit, Uri, WorkspaceEdit,
    WorkspaceSymbolResponse, request,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use verona_tools::result::ToolError;

use super::{
    Arguments, Operation, Scope,
    positions::{self, span},
    too_many, unavailable,
};
use crate::client::Client;
use crate::position::diagnostic_intersects;

const LIMIT: usize = 200;

async fn ask<R: request::Request>(client: &Client, params: Value) -> Result<R::Result, ToolError> {
    let params = typed(params)?;
    client.request::<R>(params).await.map_err(unavailable)
}

fn typed<T: DeserializeOwned>(params: Value) -> Result<T, ToolError> {
    serde_json::from_value(params)
        .map_err(|error| ToolError::failed_with_cause("Invalid LSP request.", error))
}

pub(super) async fn run(
    client: &Client,
    args: &Arguments,
    scope: &Scope,
    uri: Uri,
    text: &str,
) -> Result<Value, ToolError> {
    let document = json!({"uri":uri});
    match args.operation {
        Operation::DocumentSymbols => {
            let symbols = positions::outline(client, &uri).await?;
            return Ok(list(symbols.into_iter(), |s| {
                Some(json!({"name":s.name,"kind":s.kind,"range":span(s.range)}))
            }));
        }
        Operation::WorkspaceSymbols => return workspace(client, scope, args).await,
        Operation::Formatting => {
            let edits = ask::<request::Formatting>(
                client,
                json!({
                    "textDocument":document,"options":{"tabSize":4,"insertSpaces":true}
                }),
            )
            .await?
            .unwrap_or_default();
            let edits = scope
                .project(move |scope| text_edits(scope, &uri, edits))
                .await?;
            return Ok(json!({"edits":edits}));
        }
        _ => {}
    }
    let range = positions::resolve(client, args, &uri, text).await?;
    let mut params = json!({"textDocument":document,"position":range.start});
    match args.operation {
        Operation::Definition => {
            let values = match ask::<request::GotoDefinition>(client, params).await? {
                None => Vec::new(),
                Some(GotoDefinitionResponse::Scalar(location)) => vec![location],
                Some(GotoDefinitionResponse::Array(locations)) => locations,
                Some(GotoDefinitionResponse::Link(links)) => links
                    .into_iter()
                    .map(|link| Location::new(link.target_uri, link.target_selection_range))
                    .collect(),
            };
            locations(scope, values).await
        }
        Operation::References => {
            params["context"] = json!({"includeDeclaration":true});
            let references = ask::<request::References>(client, params)
                .await?
                .unwrap_or_default();
            locations(scope, references).await
        }
        Operation::Hover => {
            let hover = ask::<request::HoverRequest>(client, params).await?;
            Ok(json!({"contents":hover.map(|h|h.contents)}))
        }
        Operation::IncomingCalls | Operation::OutgoingCalls => {
            hierarchy(client, scope, params, args.operation).await
        }
        Operation::Rename => {
            params["newName"] = json!(args.new_name);
            let proposal = ask::<request::Rename>(client, params)
                .await?
                .unwrap_or_default();
            let edits = scope.project(move |scope| preview(scope, proposal)).await?;
            Ok(json!({"edits":edits}))
        }
        Operation::CodeActions => actions(client, scope, &uri, range).await,
        #[expect(
            clippy::unreachable,
            reason = "the first match of this function returns for each of these"
        )]
        Operation::DocumentSymbols | Operation::WorkspaceSymbols | Operation::Formatting => {
            unreachable!("position-free request")
        }
    }
}

fn list<T>(
    values: impl ExactSizeIterator<Item = T>,
    project: impl FnMut(T) -> Option<Value>,
) -> Value {
    // Bound filesystem checks too, including when every returned URI is outside policy.
    let truncated = values.len() > LIMIT;
    let rows: Vec<_> = values.take(LIMIT).filter_map(project).collect();
    json!({"items":rows,"truncated":truncated})
}

async fn locations(scope: &Scope, locations: Vec<Location>) -> Result<Value, ToolError> {
    let project = move |scope: &Scope| {
        Ok(list(locations.into_iter(), |loc| {
            Some(json!({
                "path":scope.visible(&loc.uri)?,"range":span(loc.range)
            }))
        }))
    };
    scope.project(project).await
}

async fn workspace(client: &Client, scope: &Scope, args: &Arguments) -> Result<Value, ToolError> {
    let result =
        ask::<request::WorkspaceSymbolRequest>(client, json!({"query":args.symbol})).await?;
    let project = move |scope: &Scope| {
        Ok(match result {
            Some(WorkspaceSymbolResponse::Flat(entries)) => list(entries.into_iter(), |s| {
                Some(json!({
                    "name":s.name,"kind":s.kind,"path":scope.visible(&s.location.uri)?,"range":span(s.location.range)
                }))
            }),
            Some(WorkspaceSymbolResponse::Nested(entries)) => list(entries.into_iter(), |s| {
                let (uri, range) = match s.location {
                    OneOf::Left(loc) => (loc.uri, Some(span(loc.range))),
                    OneOf::Right(loc) => (loc.uri, None),
                };
                Some(json!({"name":s.name,"kind":s.kind,"path":scope.visible(&uri)?,"range":range}))
            }),
            None => json!({"items":[],"truncated":false}),
        })
    };
    scope.project(project).await
}

async fn hierarchy(
    client: &Client,
    scope: &Scope,
    params: Value,
    operation: Operation,
) -> Result<Value, ToolError> {
    let items = ask::<request::CallHierarchyPrepare>(client, params)
        .await?
        .unwrap_or_default();
    let unavailable =
        || ToolError::failed("The server did not return a unique accessible call hierarchy item.");
    let prepared = match items.as_slice() {
        [] => return Ok(json!({"items":[],"truncated":false})),
        [item] => item,
        _ => return Err(unavailable()),
    };
    let uri = prepared.uri.clone();
    let prepared_path = scope
        .project(move |scope| scope.visible(&uri).ok_or_else(unavailable))
        .await?;
    let params = json!({"item":prepared});
    let incoming = operation == Operation::IncomingCalls;
    let calls: Vec<(CallHierarchyItem, Vec<Range>)> = if incoming {
        let entries = ask::<request::CallHierarchyIncomingCalls>(client, params).await?;
        let entries = entries.unwrap_or_default().into_iter();
        entries.map(|e| (e.from, e.from_ranges)).collect()
    } else {
        let entries = ask::<request::CallHierarchyOutgoingCalls>(client, params).await?;
        let entries = entries.unwrap_or_default().into_iter();
        entries.map(|e| (e.to, e.from_ranges)).collect()
    };
    let project = move |scope: &Scope| {
        Ok(list(calls.into_iter(), |(item, sites)| {
            let path = scope.visible(&item.uri)?;
            // LSP fromRanges always use the caller's document. For outgoing
            // calls that is the prepared item, which can differ from the query.
            let caller = if incoming { &path } else { &prepared_path };
            Some(json!({
                "path":path, "name":item.name, "range":span(item.selection_range),
                "caller_path":caller, "call_sites_truncated":sites.len() > LIMIT,
                "call_sites":sites.into_iter().take(LIMIT).map(span).collect::<Vec<_>>()
            }))
        }))
    };
    scope.project(project).await
}

async fn actions(
    client: &Client,
    scope: &Scope,
    uri: &Uri,
    range: Range,
) -> Result<Value, ToolError> {
    let diagnostics: Vec<_> = client
        .diagnostics(uri)
        .into_iter()
        .flat_map(|p| p.diagnostics)
        .filter(|d| diagnostic_intersects(range, d.range))
        .take(LIMIT)
        .collect();
    let result = ask::<request::CodeActionRequest>(
        client,
        json!({
            "textDocument":{"uri":uri}, "range":range,
            "context":{"diagnostics":diagnostics,"triggerKind":1}
        }),
    )
    .await?
    .unwrap_or_default();
    let project = move |scope: &Scope| {
        Ok(list(result.into_iter(), |entry| match entry {
            CodeActionOrCommand::Command(command) => {
                Some(json!({"title":command.title,"requires_command":true}))
            }
            CodeActionOrCommand::CodeAction(action) => {
                // Leave out an action whose edits cannot be previewed in full and
                // keep the rest of the list. Its edits touch a file the model may
                // not read, create, rename or delete a file, or exceed the preview
                // limits. The model can use a proposal only by repeating its edits
                // with its own editing tools, so a title without complete edits
                // gives it nothing to apply, and a partial preview could describe
                // a broken change. Asking again would not change the outcome.
                let edits = action
                    .edit
                    .map(|edit| preview(scope, edit))
                    .transpose()
                    .ok()?;
                Some(
                    json!({"title":action.title,"kind":action.kind,"edits":edits,
                "requires_command":action.command.is_some(),"disabled":action.disabled.is_some()}),
                )
            }
        }))
    };
    scope.project(project).await
}

fn text_edits(scope: &Scope, uri: &Uri, edits: Vec<TextEdit>) -> Result<Vec<Value>, ToolError> {
    let path = scope.visible(uri).ok_or_else(|| {
        ToolError::permission_denied("The proposed change includes an inaccessible document.")
    })?;
    if edits.len() > LIMIT {
        return Err(too_many());
    }
    Ok(edits
        .into_iter()
        .map(|e| json!({"path":path,"range":span(e.range),"new_text":e.new_text}))
        .collect())
}

// A partially filtered rename could describe an invalid refactor. Require
// every proposed edit to target a readable file, or withhold the proposal.
fn preview(scope: &Scope, proposal: WorkspaceEdit) -> Result<Vec<Value>, ToolError> {
    let mut result = Vec::new();
    if let Some(changes) = proposal.document_changes {
        let documents = match changes {
            DocumentChanges::Edits(documents) => documents,
            DocumentChanges::Operations(ops) => ops
                .into_iter()
                .map(|op| match op {
                    DocumentChangeOperation::Edit(edit) => Ok(edit),
                    DocumentChangeOperation::Op(_) => {
                        Err(ToolError::failed("Cannot preview resource operations."))
                    }
                })
                .collect::<Result<Vec<_>, _>>()?,
        };
        if documents.len() > LIMIT {
            return Err(too_many());
        }
        for doc in documents {
            let edits = doc
                .edits
                .into_iter()
                .map(|edit| match edit {
                    OneOf::Left(edit) => edit,
                    OneOf::Right(annotated) => annotated.text_edit,
                })
                .collect();
            result.extend(text_edits(scope, &doc.text_document.uri, edits)?);
            if result.len() > LIMIT {
                return Err(too_many());
            }
        }
    } else if let Some(changes) = proposal.changes {
        if changes.len() > LIMIT {
            return Err(too_many());
        }
        let mut changes: Vec<_> = changes.into_iter().collect();
        changes.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        for (uri, edits) in changes {
            result.extend(text_edits(scope, &uri, edits)?);
            if result.len() > LIMIT {
                return Err(too_many());
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use verona_tools::result::ToolResult;

    use super::*;

    #[test]
    fn a_request_that_cannot_be_built_keeps_the_cause_and_shows_a_fixed_text() {
        let error = typed::<Range>(json!("private detail")).unwrap_err();
        let source = error.source().expect("serde's error");
        assert!(source.is::<serde_json::Error>(), "{source:?}");
        assert_eq!(
            error.into_result(),
            ToolResult::error("Invalid LSP request.")
        );
    }
}
