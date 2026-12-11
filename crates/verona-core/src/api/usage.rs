//! Recorded session usage for catalog pricing (#160).

use std::collections::BTreeSet;

use verona_catalog::usage::{InvocationUsage, SessionUsage};
use verona_model::{apply::Payload, event::JournalEvent, invocation::InvocationRecord};
use verona_provider::event::DecodedResponse;
use verona_store::objects::ObjectStore;

use super::transcript::{frozen_identity, read_object};
use super::{ApiError, SessionReader};
use crate::r#loop::FailureRecord;
use crate::retry::{TransportAttempt, TransportOutcome};

impl SessionReader {
    /// Collects observed token usage for invocation, session, role and run
    /// accounting. Reads the same frozen state for an active or reopened
    /// session. Repeated reads never accumulate a second charge.
    ///
    /// Prepared inputs without a dispatch intent are excluded. Once dispatch
    /// was intended, a missing response or missing usage remains unknown.
    /// In-flight stream previews are reflected once their counters are
    /// recorded in a response or partial failure. Price the result with the
    /// catalog snapshot and overrides appropriate for this run.
    ///
    /// # Errors
    ///
    /// When the journal, a referenced object, or its encoding cannot be read.
    pub fn usage(&self) -> Result<SessionUsage, ApiError> {
        let mut session = SessionUsage::default();
        let mut dispatched = BTreeSet::new();
        let state = self.state_observing(|event| {
            if let JournalEvent::Known(event) = event
                && let Payload::InvocationDispatched(step) = &event.data
            {
                dispatched.insert(step.invocation_id);
            }
        })?;
        for record in state.invocations.records() {
            // A prepared-only input can later be marked failed by recovery.
            if !dispatched.contains(&record.invocation_id()) && !record.model_received() {
                continue;
            }
            let (frozen, role, provider) = frozen_identity(self.objects.as_ref(), &record.input)?;
            let response = recorded_response(self.objects.as_ref(), record)?.unwrap_or_default();
            session.invocations.insert(
                record.invocation_id(),
                InvocationUsage {
                    role,
                    provider,
                    model: response
                        .model
                        .unwrap_or_else(|| frozen.config.model.to_string()),
                    usage: response.usage,
                },
            );
        }
        Ok(session)
    }
}

fn recorded_response(
    store: &dyn ObjectStore,
    record: &InvocationRecord,
) -> Result<Option<DecodedResponse>, ApiError> {
    if let Some(reference) = record.output_ref {
        return read_object(store, reference).map(Some);
    }
    if let Some(reference) = record.error_ref {
        return Ok(read_object::<FailureRecord>(store, reference)?.partial);
    }
    // Observing transport and committing its terminal invocation fact are
    // separate journal appends. A reader can see the former without the latter.
    // Once a response starts, the retry policy cannot resend that invocation.
    let Some(last) = record.transport_attempts.last() else {
        return Ok(None);
    };
    let observed: TransportAttempt = read_object(store, *last)?;
    match observed.outcome {
        TransportOutcome::Succeeded { output_ref } => read_object(store, output_ref).map(Some),
        TransportOutcome::GaveUp { error_ref, .. }
        | TransportOutcome::RetryScheduled { error_ref, .. } => {
            Ok(read_object::<FailureRecord>(store, error_ref)?.partial)
        }
    }
}
