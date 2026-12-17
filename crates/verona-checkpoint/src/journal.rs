//! Bridge between private Git trees and recorded workspace evidence (#262).
//!
//! The session object store retains a small descriptor and any size omissions.
//! File contents and the names of excluded files stay in the project database.

use anyhow::{Context, Result, ensure};
use verona_model::{
    id::{ObjectRef, WorkspaceRefId},
    refs::EventRef,
    workspace::{Workspace, WorkspaceHistory, WorkspaceRef},
};
use verona_store::objects::{Digest, ObjectStore};
use verona_types::MediaType;

use crate::snapshot::{CheckpointStore, Snapshot};

const KIND: &str = "git_tree";

/// A single observation boundary. Supply a fresh ID and the current journal
/// projection. A newly captured reference can be compared before its event
/// is committed, so the observation and rewind can be appended atomically.
pub struct Evidence<'a> {
    files: &'a dyn CheckpointStore,
    objects: &'a dyn ObjectStore,
    history: &'a WorkspaceHistory,
    id: WorkspaceRefId,
    captured: Option<(WorkspaceRef, ObjectRef)>,
    capture_error: Option<anyhow::Error>,
}

impl std::fmt::Debug for Evidence<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Evidence")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl<'a> Evidence<'a> {
    /// Bind the host's workspace backend to this session's evidence.
    #[must_use]
    pub const fn new(
        files: &'a dyn CheckpointStore,
        objects: &'a dyn ObjectStore,
        history: &'a WorkspaceHistory,
        id: WorkspaceRefId,
    ) -> Self {
        Self {
            files,
            objects,
            history,
            id,
            captured: None,
            capture_error: None,
        }
    }

    /// Why the latest capture attempt failed, if it did. [`Workspace::capture`]
    /// then returns `None` and no reference is recorded, so log this cause.
    #[must_use]
    pub const fn capture_error(&self) -> Option<&anyhow::Error> {
        self.capture_error.as_ref()
    }

    /// Immutable descriptor to record alongside a fresh or reused reference.
    #[must_use]
    pub fn descriptor(&self, reference: &WorkspaceRef) -> Option<ObjectRef> {
        self.captured
            .as_ref()
            .filter(|(r, _)| r == reference)
            .map(|(_, object)| *object)
            .or_else(|| self.history.snapshot(reference))
    }

    fn put(&self, bytes: &[u8]) -> Result<ObjectRef> {
        let stored = self
            .objects
            .put(&MediaType::JSON, bytes)
            .context("storing workspace evidence")?;
        Ok(ObjectRef::from_digest(*stored.meta.digest.as_bytes()))
    }

    fn capture_files(&self, at: EventRef) -> Result<(WorkspaceRef, ObjectRef)> {
        let snapshot = self.files.snapshot()?;
        let skipped_ref = skipped_object(&snapshot)?
            .map(|bytes| self.put(&bytes))
            .transpose()?;
        let descriptor = self.put(&serde_json::to_vec(&snapshot)?)?;
        let reference = WorkspaceRef {
            id: self.id,
            kind: KIND.into(),
            reference: snapshot.tree,
            skipped_ref,
            taken_at: at,
        };
        Ok((reference, descriptor))
    }

    fn read(&self, object: ObjectRef) -> Result<Vec<u8>> {
        Ok(self
            .objects
            .get(&Digest::from_bytes(*object.digest()))?
            .bytes)
    }

    fn snapshot(&self, reference: &WorkspaceRef) -> Result<Snapshot> {
        let descriptor = self
            .descriptor(reference)
            .context("workspace observation unavailable")?;
        let snapshot: Snapshot = serde_json::from_slice(&self.read(descriptor)?)?;
        let skipped = skipped_object(&snapshot)?;
        ensure!(
            reference.kind == KIND
                && reference.reference == snapshot.tree
                && reference.skipped_ref == skipped.as_deref().map(ObjectRef::of),
            "workspace descriptor does not match observation"
        );
        Ok(snapshot)
    }
}

impl Workspace for Evidence<'_> {
    fn capture(&mut self, at: EventRef) -> Option<WorkspaceRef> {
        if self.captured.is_none() {
            match self.capture_files(at) {
                Ok(captured) => {
                    self.captured = Some(captured);
                    self.capture_error = None;
                }
                Err(error) => self.capture_error = Some(error),
            }
        }
        self.captured
            .as_ref()
            .filter(|(r, _)| r.taken_at == at)
            .map(|(r, _)| r.clone())
    }

    fn changed_paths(&self, before: &WorkspaceRef, now: &WorkspaceRef) -> Option<Vec<String>> {
        let from = self.snapshot(before).ok()?;
        let to = self.snapshot(now).ok()?;
        let changed = self.files.changed_paths(&from, &to).ok()?;
        // These names only describe drift. A name that is not UTF-8 is shown
        // with replacement characters rather than hiding every other change.
        Some(
            changed
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        )
    }

    fn skipped_paths(&self, object: ObjectRef) -> Option<Vec<String>> {
        serde_json::from_slice(&self.read(object).ok()?).ok()
    }
}

/// The separate object named by `skipped_ref`, which hosts read as display
/// strings. It is lossy for names that are not UTF-8. The descriptor keeps
/// them exactly, so restoration never depends on this list.
fn skipped_object(snapshot: &Snapshot) -> Result<Option<Vec<u8>>> {
    if snapshot.skipped.is_empty() {
        return Ok(None);
    }
    let names: Vec<_> = snapshot
        .skipped
        .iter()
        .map(|path| path.to_string_lossy())
        .collect();
    Ok(Some(serde_json::to_vec(&names)?))
}

/// Restore only a previously committed observation. Call after the host has
/// authorized the operation and durably recorded that it started. The host
/// must retain exclusive workspace access until recording its outcome.
///
/// # Errors
/// Fails if the descriptor cannot be recovered, the observation is not in
/// the session, or the backend cannot restore the tree.
pub fn restore(
    files: &dyn CheckpointStore,
    objects: &dyn ObjectStore,
    history: &WorkspaceHistory,
    reference: &WorkspaceRef,
) -> Result<()> {
    let evidence = Evidence::new(files, objects, history, reference.id);
    files.restore(&evidence.snapshot(reference)?)
}
