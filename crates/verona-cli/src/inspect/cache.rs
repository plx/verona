//! Read cache evidence from completed Messages requests in the selected session (#244).

use super::{
    FrozenModelConfig, InvocationId, Path, Result, SessionId, StoreOptions, Write, object,
    open_read_only, session_events, session_file, write_json,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use verona_model::{
    apply::Payload,
    event::JournalEvent,
    invocation::{InvocationInput, InvocationProgress},
};
use verona_provider::event::Usage;
use verona_provider_anthropic::cache::CacheHistory;
use verona_types::time::Timestamp;

#[derive(Deserialize)]
struct Output {
    usage: Usage,
}

pub(super) fn show(
    out: &mut impl Write,
    as_json: bool,
    project: &Path,
    session: SessionId,
    objects: &Path,
) -> Result<()> {
    let conn = open_read_only(
        &project.join(session_file(&session)),
        &StoreOptions::default(),
    )?;
    let events = session_events(&conn, &session)?;
    let mut requests = BTreeMap::<InvocationId, (InvocationInput, Timestamp)>::new();
    let mut history = CacheHistory::default();
    let mut reports = Vec::new();
    for raw in events {
        let JournalEvent::Known(event) = raw else {
            continue;
        };
        match event.data {
            Payload::InvocationPrepared(input)
                if input.adapter_id == verona_provider_anthropic::lower::PROVIDER =>
            {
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
                let body: Value =
                    serde_json::from_slice(&object(objects, input.request_ref)?.bytes)?;
                let response: Output = serde_json::from_slice(&object(objects, output_ref)?.bytes)?;
                let frozen: FrozenModelConfig =
                    serde_json::from_slice(&object(objects, input.model_config_ref)?.bytes)?;
                let provider = if let Some(reference) = frozen.role_resolution_ref {
                    let resolved: verona_core::roles::RecordedResolution =
                        serde_json::from_slice(&object(objects, reference)?.bytes)?;
                    resolved.provider
                } else {
                    verona_core::roles::primary_provider(&input.adapter_id)
                };
                let namespace = serde_json::to_string(&(provider, &frozen.headers))?;
                let report = history.observe(&namespace, &body, &response.usage, sent);
                if as_json {
                    reports.push(json!({"invocation":step.invocation_id,"model":body["model"],"cache":report}));
                } else {
                    writeln!(
                        out,
                        "{} {:?}   read {}   created {}",
                        step.invocation_id,
                        report.status,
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
