//! Recorded session usage for catalog pricing (#160).

use std::collections::BTreeSet;

use verona_catalog::usage::{InvocationUsage, SessionUsage};
use verona_model::{
    apply::Payload, control::ConfigLayer, event::JournalEvent, id::ObjectRef,
    invocation::InvocationRecord, state::SessionState,
};
use verona_provider::event::DecodedResponse;
use verona_store::objects::ObjectStore;
use verona_types::ModelId;

use super::transcript::{frozen_identity, read_object};
use super::{ApiError, SessionReader};
use crate::r#loop::FailureRecord;
use crate::retry::TransportOutcome;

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
        Ok(self.recorded_usage()?.0)
    }

    /// Returns usage and the content address of its session's effective
    /// catalog at one journal frontier. Read this object with [`Self::object`]
    /// and decode it with [`verona_catalog::model::Catalog::thaw`]. Older
    /// sessions can lack this version.
    ///
    /// # Errors
    ///
    /// When the journal or one of its referenced objects cannot be read.
    pub fn usage_and_catalog_version(&self) -> Result<(SessionUsage, Option<ObjectRef>), ApiError> {
        let (usage, state) = self.recorded_usage()?;
        let mut version = None;
        for layer in state.config.applied() {
            if layer.config.layer == ConfigLayer::Invocation {
                let values = read_object(self.objects.as_ref(), layer.config.values_ref)?;
                if let Some(reference) = crate::controls::loop_catalog_ref(values)? {
                    version = Some(reference);
                }
            }
        }
        Ok((usage, version))
    }

    fn recorded_usage(&self) -> Result<(SessionUsage, SessionState), ApiError> {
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
            session.invocations.insert(
                record.invocation_id(),
                invocation_usage(self.objects.as_ref(), record)?,
            );
        }
        Ok((session, state))
    }
}

pub(crate) fn invocation_usage(
    store: &dyn ObjectStore,
    record: &InvocationRecord,
) -> Result<InvocationUsage, ApiError> {
    let (frozen, role, provider) = frozen_identity(store, &record.input)?;
    let response = recorded_response(store, record)?.unwrap_or_default();
    Ok(InvocationUsage {
        role,
        provider,
        model: response.model.map_or(frozen.config.model, ModelId::from),
        usage: response.usage,
    })
}

fn recorded_response(
    store: &dyn ObjectStore,
    record: &InvocationRecord,
) -> Result<Option<DecodedResponse>, ApiError> {
    // Invalid optional calibration evidence does not invalidate an observed
    // response or its billable usage.
    #[derive(serde::Deserialize)]
    struct Observed {
        outcome: TransportOutcome,
    }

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
    let observed: Observed = read_object(store, *last)?;
    match observed.outcome {
        TransportOutcome::Succeeded { output_ref } => read_object(store, output_ref).map(Some),
        TransportOutcome::GaveUp { error_ref, .. }
        | TransportOutcome::RetryScheduled { error_ref, .. } => {
            Ok(read_object::<FailureRecord>(store, error_ref)?.partial)
        }
    }
}
