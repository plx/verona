//! Bridge between private Git trees and recorded workspace evidence (#262).
//!
//! The session object store retains a small descriptor and any size omissions.
//! File contents and the names of excluded files stay in the project database.

use anyhow::{Context, Result, ensure};
use serde::Serialize;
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
        }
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

    fn put(&self, value: &impl Serialize) -> Result<ObjectRef> {
        let bytes = serde_json::to_vec(value)?;
        let stored = self.objects.put(&MediaType::JSON, &bytes)?;
        Ok(ObjectRef::from_digest(*stored.meta.digest.as_bytes()))
    }

    fn capture_files(&self, at: EventRef) -> Result<(WorkspaceRef, ObjectRef)> {
        let snapshot = self.files.snapshot()?;
        let skipped_ref = (!snapshot.skipped.is_empty())
            .then(|| self.put(&snapshot.skipped))
            .transpose()?;
        let descriptor = self.put(&snapshot)?;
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
        let skipped = (!snapshot.skipped.is_empty())
            .then(|| serde_json::to_vec(&snapshot.skipped))
            .transpose()?;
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
            self.captured = self.capture_files(at).ok();
        }
        self.captured
            .as_ref()
            .filter(|(r, _)| r.taken_at == at)
            .map(|(r, _)| r.clone())
    }

    fn changed_paths(&self, before: &WorkspaceRef, now: &WorkspaceRef) -> Option<Vec<String>> {
        let from = self.snapshot(before).ok()?;
        let to = self.snapshot(now).ok()?;
        self.files
            .changed_paths(&from, &to)
            .ok()?
            .into_iter()
            .map(|path| path.into_os_string().into_string().ok())
            .collect()
    }

    fn skipped_paths(&self, object: ObjectRef) -> Option<Vec<String>> {
        serde_json::from_slice(&self.read(object).ok()?).ok()
    }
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
