//! Read cache evidence from completed Messages requests in the selected session (#244).

use super::{
    FrozenModelConfig, InvocationId, ProjectDataPaths, Result, SessionId, Write, labels, object,
    read_events, write_json,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use verona_core::prepare::RequestKind;
use verona_model::{
    apply::Payload,
    event::JournalEvent,
    invocation::{InvocationInput, InvocationProgress, WireDialect},
};
use verona_provider::event::Usage;
use verona_provider_anthropic::cache::CacheHistory;
use verona_types::time::Timestamp;

#[derive(Deserialize)]
struct Output {
    usage: Usage,
}

/// Whether the request was lowered as an Anthropic Messages request, by any
/// adapter. An input recorded before inputs carried their dialect counts
/// only when the built-in Anthropic adapter prepared it.
fn speaks_messages(input: &InvocationInput) -> bool {
    match input.wire_dialect {
        Some(dialect) => dialect == WireDialect::Messages,
        None => input.adapter_id == *verona_types::ANTHROPIC_ADAPTER,
    }
}

pub(super) fn show(
    out: &mut impl Write,
    as_json: bool,
    project: &ProjectDataPaths,
    session: SessionId,
) -> Result<()> {
    let events = read_events(project, session)?;
    let mut requests = BTreeMap::<InvocationId, (InvocationInput, Timestamp)>::new();
    // The harness's own requests never share a prefix with the conversation. A
    // comparison across kinds would report changes that never happened, and
    // forget the prefix that the provider still holds.
    let mut histories = BTreeMap::<RequestKind, CacheHistory>::new();
    let mut reports = Vec::new();
    for raw in events {
        let JournalEvent::Known(event) = raw else {
            continue;
        };
        match event.data {
            Payload::InvocationPrepared(input) if speaks_messages(&input) => {
                requests.insert(input.invocation_id, (input, event.recorded_at));
            }
            Payload::InvocationDispatched(step)
                if matches!(step.progress, InvocationProgress::DispatchIntended) =>
            {
                if let Some((_, sent)) = requests.get_mut(&step.invocation_id) {
                    *sent = event.recorded_at;
                }
            }
            Payload::InvocationCompleted(step) => {
                let Some((input, sent)) = requests.remove(&step.invocation_id) else {
                    continue;
                };
                let InvocationProgress::OutputReceived { output_ref } = step.progress else {
                    continue;
                };
                let mut body: Value =
                    serde_json::from_slice(&object(project, input.request_ref)?.bytes)?;
                let response: Output = serde_json::from_slice(&object(project, output_ref)?.bytes)?;
                let frozen: FrozenModelConfig =
                    serde_json::from_slice(&object(project, input.model_config_ref)?.bytes)?;
                let provider = if let Some(reference) = frozen.role_resolution_ref {
                    let resolved: verona_core::roles::RecordedResolution =
                        serde_json::from_slice(&object(project, reference)?.bytes)?;
                    resolved.provider
                } else {
                    verona_core::roles::primary_provider(&input.adapter_id)
                };
                // Bedrock and Vertex name the model in the URL, not in the body.
                // The comparison and the report both read it from the body.
                if let Some(fields) = body.as_object_mut() {
                    fields
                        .entry("model")
                        .or_insert_with(|| json!(frozen.config.model));
                }
                // Bedrock also takes the beta flags in the body. Elsewhere they
                // are a header.
                let namespace =
                    serde_json::to_string(&(provider, &frozen.headers, &body["anthropic_beta"]))?;
                let history = histories.entry(RequestKind::of(&input)).or_default();
                let report = history.observe(&namespace, &body, &response.usage, sent);
                if as_json {
                    reports.push(json!({"invocation":step.invocation_id,"model":body["model"],"cache":report}));
                } else {
                    writeln!(
                        out,
                        "{} {}   read {}   created {}",
                        step.invocation_id,
                        labels::cache(report.status),
                        report
                            .read_tokens
                            .map_or_else(|| "unknown".into(), |n| n.to_string()),
                        report
                            .creation_tokens
                            .map_or_else(|| "unknown".into(), |n| n.to_string())
                    )?;
                    if let Some(end) = report.expected_through {
                        writeln!(out, "  Expected reuse through {end}")?;
                    }
                    if let Some(pointer) = report.first_difference {
                        writeln!(out, "  First difference at {pointer}")?;
                    }
                    if report.possible_silent_invalidator {
                        writeln!(
                            out,
                            "  Possible cache invalidation after {} consecutive expected misses",
                            report.consecutive_misses
                        )?;
                    }
                }
            }
            Payload::InvocationFailed(step) => {
                requests.remove(&step.invocation_id);
            }
            _ => (),
        }
    }
    if as_json {
        write_json(out, &json!({"session":session,"invocations":reports}))?;
    }
    Ok(())
}
