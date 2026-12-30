//! Bridge between private Git trees and recorded workspace evidence (#262).
//!
//! The session object store retains a small descriptor and any size omissions.
//! File contents and the names of excluded files stay in the project database.
//!
//! A rewind notice shows the changed and skipped paths to the model, so the
//! host says which of them it may see (#1374). A checkpoint can hold a file that
//! is hidden now: its own ignore files apply only at the workspace root, and a
//! person can change them after a capture.

use std::cell::OnceCell;

use verona_model::{
    id::{ObjectRef, WorkspaceRefId},
    refs::EventRef,
    workspace::{Workspace, WorkspaceHistory, WorkspaceRef},
};
use verona_store::objects::{ObjectError, ObjectStore};
use verona_types::MediaType;

use crate::snapshot::{CheckpointError, CheckpointPath, CheckpointStore, Snapshot};

const KIND: &str = "git_tree";

/// Why workspace evidence could not be captured, read or restored.
#[derive(Debug, thiserror::Error)]
pub enum EvidenceError {
    /// The workspace backend failed.
    #[error(transparent)]
    Files(#[from] CheckpointError),
    /// A descriptor could not be saved in the session's object store.
    #[error("storing workspace evidence")]
    Store(#[source] ObjectError),
    /// A descriptor could not be read from the session's object store.
    #[error("reading workspace evidence")]
    Read(#[source] ObjectError),
    /// A descriptor could not be written or read as JSON.
    #[error("encoding or decoding workspace evidence")]
    Encoding(#[from] serde_json::Error),
    /// The session records no descriptor for the reference.
    #[error("workspace observation unavailable")]
    Unavailable,
    /// The descriptor describes another capture than the reference.
    #[error("workspace descriptor does not match observation")]
    Mismatch,
    /// An ignore file that might hide a path from the model cannot be read, so
    /// nobody can tell which paths it may see.
    #[error("reading the ignore file `{file}`: {problem}")]
    IgnoreFile {
        /// The ignore file.
        file: String,
        /// What is wrong with it. It quotes nothing in the file.
        problem: String,
    },
}

/// Which workspace paths the model may see. The host answers with the filter
/// that its file tools have, or with a function.
pub trait VisiblePaths {
    /// Whether the model may see this path now.
    ///
    /// # Errors
    /// Fails if nobody can tell, with [`EvidenceError::IgnoreFile`] for an
    /// ignore file that cannot be read.
    fn shows(&self, path: &CheckpointPath) -> Result<bool, EvidenceError>;
}

impl<F: Fn(&CheckpointPath) -> Result<bool, EvidenceError>> VisiblePaths for F {
    fn shows(&self, path: &CheckpointPath) -> Result<bool, EvidenceError> {
        self(path)
    }
}

/// A single observation boundary. Supply a fresh ID and the current journal
/// projection. A newly captured reference can be compared before its event
/// is committed, so the observation and rewind can be appended atomically.
pub struct Evidence<'a> {
    files: &'a dyn CheckpointStore,
    objects: &'a dyn ObjectStore,
    history: &'a WorkspaceHistory,
    id: WorkspaceRefId,
    visible: &'a dyn VisiblePaths,
    captured: Option<(WorkspaceRef, ObjectRef)>,
    capture_error: Option<EvidenceError>,
    paths_error: OnceCell<EvidenceError>,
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
    ///
    /// The path lists leave out each path that is not `visible` to the model,
    /// and are unavailable if nobody can tell.
    #[must_use]
    pub const fn new(
        files: &'a dyn CheckpointStore,
        objects: &'a dyn ObjectStore,
        history: &'a WorkspaceHistory,
        id: WorkspaceRefId,
        visible: &'a dyn VisiblePaths,
    ) -> Self {
        Self {
            files,
            objects,
            history,
            id,
            visible,
            captured: None,
            capture_error: None,
            paths_error: OnceCell::new(),
        }
    }

    /// Why the latest capture attempt failed, if it did. [`Workspace::capture`]
    /// then returns `None` and no reference is recorded, so log this cause.
    #[must_use]
    pub const fn capture_error(&self) -> Option<&EvidenceError> {
        self.capture_error.as_ref()
    }

    /// Why [`Workspace::changed_paths`] or [`Workspace::skipped_paths`] first
    /// returned `None`, if one did (#791). A rewind notice then leaves out
    /// those paths, so log this cause. A later failure is not kept.
    #[must_use]
    pub fn paths_error(&self) -> Option<&EvidenceError> {
        self.paths_error.get()
    }

    /// The paths, or `None` with the failure left for [`Self::paths_error`].
    fn paths(&self, result: Result<Vec<String>, EvidenceError>) -> Option<Vec<String>> {
        match result {
            Ok(paths) => Some(paths),
            Err(error) => {
                self.paths_error.get_or_init(|| error);
                None
            }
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

    fn put(&self, bytes: &[u8]) -> Result<ObjectRef, EvidenceError> {
        let stored = self
            .objects
            .put(&MediaType::JSON, bytes)
            .map_err(EvidenceError::Store)?;
        Ok(stored.meta.object_ref())
    }

    fn capture_files(&self, at: EventRef) -> Result<(WorkspaceRef, ObjectRef), EvidenceError> {
        let snapshot = self.files.snapshot()?;
        let skipped_ref = skipped_object(&snapshot)?
            .map(|bytes| self.put(&bytes))
            .transpose()?;
        let descriptor = self.put(&serde_json::to_vec(&snapshot)?)?;
        let reference = WorkspaceRef {
            id: self.id,
            kind: KIND.into(),
            reference: snapshot.tree.to_string(),
            skipped_ref,
            taken_at: at,
        };
        Ok((reference, descriptor))
    }

    fn read(&self, object: ObjectRef) -> Result<Vec<u8>, EvidenceError> {
        let object = self
            .objects
            .get(object.as_digest())
            .map_err(EvidenceError::Read)?;
        Ok(object.bytes)
    }

    fn snapshot(&self, reference: &WorkspaceRef) -> Result<Snapshot, EvidenceError> {
        let descriptor = self
            .descriptor(reference)
            .ok_or(EvidenceError::Unavailable)?;
        let snapshot: Snapshot = serde_json::from_slice(&self.read(descriptor)?)?;
        let skipped = skipped_object(&snapshot)?;
        let matches = reference.kind == KIND
            && reference.reference == snapshot.tree.to_string()
            && reference.skipped_ref == skipped.as_deref().map(ObjectRef::of);
        if matches {
            Ok(snapshot)
        } else {
            Err(EvidenceError::Mismatch)
        }
    }

    fn changed(
        &self,
        before: &WorkspaceRef,
        now: &WorkspaceRef,
    ) -> Result<Vec<String>, EvidenceError> {
        let from = self.snapshot(before)?;
        let to = self.snapshot(now)?;
        self.shown(&self.files.changed_paths(&from, &to)?)
    }

    /// The descriptor has the exact names, and an ignore file might match only
    /// those. The object in `skipped_ref` has them for display.
    fn skipped(&self, observation: &WorkspaceRef) -> Result<Vec<String>, EvidenceError> {
        self.shown(&self.snapshot(observation)?.skipped)
    }

    /// The names of those paths that the model may see.
    fn shown(&self, paths: &[CheckpointPath]) -> Result<Vec<String>, EvidenceError> {
        let mut names = Vec::new();
        for path in paths {
            if self.visible.shows(path)? {
                // These names only describe drift. A name that is not UTF-8 is
                // shown with replacement characters rather than hiding every
                // other change.
                names.push(path.to_string_lossy().into_owned());
            }
        }
        Ok(names)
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
        self.paths(self.changed(before, now))
    }

    fn skipped_paths(&self, observation: &WorkspaceRef) -> Option<Vec<String>> {
        self.paths(self.skipped(observation))
    }
}

/// The separate object named by `skipped_ref`, which hosts read as display
/// strings. It is lossy for names that are not UTF-8. The descriptor keeps
/// them exactly, so restoration never depends on this list.
fn skipped_object(snapshot: &Snapshot) -> Result<Option<Vec<u8>>, serde_json::Error> {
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
) -> Result<(), EvidenceError> {
    // A restore shows no path to the model.
    let visible = |_: &CheckpointPath| Ok(false);
    let evidence = Evidence::new(files, objects, history, reference.id, &visible);
    Ok(files.restore(&evidence.snapshot(reference)?)?)
}
