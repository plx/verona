//! Journaled workspace checkpoints and explicit file restore (#262).
//!
//! A host owns one [`Checkpoints`] per live session and workspace. On restart
//! open the same project database and start with an empty cache. Journal
//! replay projects the evidence without running a capture or a restore.

use serde_json::json;
use verona_checkpoint::{
    journal::{self, Evidence},
    snapshot::CheckpointStore,
};
use verona_model::{
    apply::Payload,
    cut::{CutError, LegalCut},
    id::{CheckpointId, OperationId, RevisionId},
    operation::{OperationRecord, OperationSettled, OperationStarted},
    refs::{ActorRef, EventRef},
    revision::ContextCheckpoint,
    rewind::Rewind,
    transition::TransitionError,
    workspace::{Tracker, WorkspaceCheckpoint, WorkspaceRef, WorkspaceRefRecorded},
};
use verona_types::MediaType;

use crate::{
    scope_tools::materialize::StoreMaterializer,
    session::{EventDraft, Session, SessionError},
};

/// Errors from the host checkpoint API. Capture failure alone is best effort.
#[derive(Debug, thiserror::Error)]
#[expect(clippy::error_impl_error, reason = "renamed by #790")]
pub enum Error {
    /// Journal, immutable storage or concurrent writer failure.
    #[error(transparent)]
    Session(#[from] SessionError),
    /// The selected path does not end at a legal boundary.
    #[error(transparent)]
    Cut(#[from] CutError),
    /// The session cannot accept this rewind.
    #[error(transparent)]
    Transition(#[from] TransitionError),
    /// No matching definition in this session.
    #[error("expected a checkpoint recorded in this session")]
    UnknownCheckpoint,
    /// The operation was recorded as failed. Some files may have changed.
    #[error("file restore {operation} failed: {reason}")]
    Restore {
        /// Recorded operation.
        operation: OperationId,
        /// Explanation for the host.
        reason: String,
    },
    /// Files may have changed but settlement could not be committed. Reconcile
    /// the outstanding operation before deciding whether to try again.
    #[error("could not record the outcome of file restore {operation}")]
    Unsettled {
        /// Operation committed before attempting file changes.
        operation: OperationId,
        /// Journal or object storage error.
        source: SessionError,
    },
}

#[derive(Clone, Debug, Default)]
struct Cache {
    tracker: Tracker,
    settled: Option<usize>,
}

struct Observation<'a> {
    cache: Cache,
    evidence: Evidence<'a>,
    reference: Option<WorkspaceRef>,
    at: EventRef,
}

impl Observation<'_> {
    fn draft(&self, checkpoint: Option<ContextCheckpoint>) -> EventDraft {
        let snapshot_ref = self
            .reference
            .as_ref()
            .and_then(|r| self.evidence.descriptor(r));
        EventDraft::new(
            self.at.event_id,
            ActorRef::Harness,
            Payload::WorkspaceRefRecorded(WorkspaceRefRecorded {
                checkpoint,
                workspace_ref: self.reference.clone(),
                snapshot_ref,
            }),
        )
    }
}

// A backend may attach arbitrary paths or command output to its error.
// Preserve typed distinctions without interpreting or printing that text.
#[derive(verona_log::Loggable)]
enum CaptureFailure {
    Io(std::io::ErrorKind),
    ObjectStore,
    Encoding,
    Snapshot,
}

/// Explicit host operations bound to one project's file backend.
#[derive(Debug)]
pub struct Checkpoints<S> {
    files: S,
    cache: Cache,
}

impl<S: CheckpointStore> Checkpoints<S> {
    /// Start observing a live workspace. Earlier checkpoints remain available
    /// through the supplied session's journal projection.
    #[must_use]
    pub fn new(files: S) -> Self {
        Self {
            files,
            cache: Cache::default(),
        }
    }

    /// Invalidate after edits outside the journal, including interrupted
    /// writes. Journaled operations and explicit restores do this automatically.
    pub fn files_may_have_changed(&mut self) {
        self.cache.tracker.files_may_have_changed();
    }

    fn observe<'a>(&'a self, session: &'a Session) -> Observation<'a> {
        let state = session.state();
        let at = session.event_ref(session.next_id());
        let mut evidence = Evidence::new(
            &self.files,
            session.store(),
            &state.workspace,
            session.next_id(),
        );
        // Treat any operation as a potential edit. Never reuse an observation
        // across a running or uncertain operation, even when the count is stable.
        let settled = state
            .operations
            .outstanding()
            .next()
            .is_none()
            .then(|| state.operations.records().count());
        let mut cache = self.cache.clone();
        if settled.is_none() || cache.settled != settled {
            cache.tracker.files_may_have_changed();
        }
        cache.settled = settled;
        let reference = cache.tracker.observe(&mut evidence, at);
        if let Some(error) = evidence.capture_error() {
            // The journal records only that the reference is missing.
            verona_log::warn!("workspace capture failed; recording no workspace reference";
                operation = public!("capture", "Fixed workspace operation"),
                failure = if let Some(io) = error.downcast_ref::<std::io::Error>() {
                    CaptureFailure::Io(io.kind())
                } else if error.is::<verona_store::objects::ObjectError>() {
                    CaptureFailure::ObjectStore
                } else if error.is::<serde_json::Error>() {
                    CaptureFailure::Encoding
                } else {
                    CaptureFailure::Snapshot
                }
            );
        }
        Observation {
            cache,
            evidence,
            reference,
            at,
        }
    }

    /// Record the current legal cut and any available workspace reference.
    /// Look up earlier definitions via `session.state().workspace.checkpoint(id)`.
    ///
    /// # Errors
    /// Rejects an unavailable or invalid cut, or a failed journal append.
    pub fn checkpoint(
        &mut self,
        session: &mut Session,
        label: Option<String>,
    ) -> Result<WorkspaceCheckpoint, Error> {
        let state = session.state();
        let live = state.context.head().ok_or(TransitionError::NoEpoch)?;
        let tree = state.context.tree().ok_or(TransitionError::NoEpoch)?;
        let after = live.head_id();
        let rules = StoreMaterializer::new(session.store())
            .with_state(state)
            .cut_rules();
        LegalCut::validate(tree, live, after, Vec::new(), &rules)?;
        let observation = self.observe(session);
        let checkpoint = ContextCheckpoint {
            id: session.next_id(),
            epoch_id: state.epoch_id.ok_or(TransitionError::NoEpoch)?,
            after,
            label,
            defined_by: observation.at,
        };
        let draft = observation.draft(Some(checkpoint.clone()));
        let Observation {
            cache, reference, ..
        } = observation;
        session.commit(vec![draft])?;
        self.cache = cache;
        Ok(WorkspaceCheckpoint {
            checkpoint,
            workspace_ref: reference,
        })
    }

    /// Validate an accepted rewind command, compare workspace evidence and
    /// atomically append the fresh observation and transition. No file edits.
    ///
    /// # Errors
    /// Rejects an unknown or stale cut and journal or content storage failures.
    pub fn rewind(&mut self, session: &mut Session, command: Rewind) -> Result<RevisionId, Error> {
        let state = session.state();
        let checkpoint = command
            .checkpoint
            .and_then(|id| state.workspace.checkpoint(id))
            .ok_or(Error::UnknownCheckpoint)?;
        let observation = self.observe(session);
        let rules = StoreMaterializer::new(session.store())
            .with_state(state)
            .cut_rules();
        let event = command.defined_by;
        let revision = command.revision_id;
        let (command, notice) = checkpoint.prepare_rewind(
            state,
            command,
            observation.reference.as_ref(),
            &observation.evidence,
            &session.env().ids.as_ref(),
        )?;
        if let Some(bytes) = notice {
            session.put(&MediaType::JSON, &bytes)?;
        }
        let transition =
            verona_model::rewind::rewind(state, command, &rules, &session.env().ids.as_ref())?;
        let mut drafts = Vec::new();
        if observation
            .reference
            .as_ref()
            .is_some_and(|r| r.taken_at == observation.at)
        {
            drafts.push(observation.draft(None));
        }
        drafts.push(
            EventDraft::new(
                event.event_id,
                ActorRef::Harness,
                Payload::ContextTransitionCommitted(Box::new(transition)),
            )
            .caused_by(checkpoint.checkpoint.defined_by),
        );
        let cache = observation.cache;
        session.commit(drafts)?;
        self.cache = cache;
        Ok(revision)
    }

    /// Explicitly restore a recorded checkpoint's files. Authorize this at
    /// the host and serialize workspace writers before calling. The request
    /// and start commit before filesystem effects. This never changes context.
    ///
    /// # Errors
    /// Returns an error for a missing checkpoint, failed restore or journal
    /// failure. Never blindly retry an [`Error::Unsettled`] operation.
    pub fn restore(
        &mut self,
        session: &mut Session,
        id: CheckpointId,
    ) -> Result<OperationId, Error> {
        let checkpoint = session
            .state()
            .workspace
            .checkpoint(id)
            .ok_or(Error::UnknownCheckpoint)?;
        let reference = checkpoint.workspace_ref.clone();
        let request = session.put_json(&json!({
            "kind": "workspace.restore", "checkpoint":id,
            "workspace_ref":reference.as_ref().map(|r| r.id),
        }))?;
        let operation = session.next_id();
        let attempt = session.state().context.stack()?.top().map(|f| f.attempt_id);
        let record = OperationRecord::requested(operation, session.id(), attempt, None, request);
        let requested = session.event_ref(session.next_id());
        let started = session.event_ref(session.next_id());
        session.commit(vec![
            EventDraft::new(
                requested.event_id,
                ActorRef::Harness,
                Payload::OperationRequested(record),
            )
            .caused_by(checkpoint.checkpoint.defined_by),
            EventDraft::new(
                started.event_id,
                ActorRef::Harness,
                Payload::OperationStarted(OperationStarted {
                    operation_id: operation,
                }),
            )
            .caused_by(requested),
        ])?;
        self.files_may_have_changed();
        let outcome = match reference.as_ref() {
            None => Err("workspace capture unavailable".to_owned()),
            Some(reference) => journal::restore(
                &self.files,
                session.store(),
                &session.state().workspace,
                reference,
            )
            .map_err(|error| format!("{error:#}")),
        };
        // Keep machine-readable failures in the journal. Backend messages
        // can contain private local paths, so only the caller gets details.
        let failure = outcome.as_ref().err().map(|_| {
            if reference.is_some() {
                "restore_failed"
            } else {
                "capture_unavailable"
            }
        });
        settle(session, operation, id, started, failure)
            .map_err(|source| Error::Unsettled { operation, source })?;
        outcome.map_err(|reason| Error::Restore { operation, reason })?;
        Ok(operation)
    }
}

fn settle(
    session: &mut Session,
    operation: OperationId,
    checkpoint: CheckpointId,
    started: EventRef,
    failure: Option<&str>,
) -> Result<(), SessionError> {
    let restored = failure.is_none();
    let result = session.put_json(&json!({
        "kind": "workspace.restore", "checkpoint": checkpoint,
        "restored": restored, "failure": failure,
    }))?;
    let settled = OperationSettled {
        operation_id: operation,
        result_ref: Some(result),
    };
    let payload = if restored {
        Payload::OperationCompleted(settled)
    } else {
        Payload::OperationFailed(settled)
    };
    session.commit(vec![
        EventDraft::new(session.next_id(), ActorRef::Harness, payload).caused_by(started),
    ])?;
    Ok(())
}

#[cfg(test)]
mod tests;
