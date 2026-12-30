//! The entries a committed attempt covered (#1026, spec 4.7, 5.1, 8.2, 8.6).
//!
//! A fold records its bounds. For an inline attempt, derive the resume point
//! on the path selected just before closure. A succession moves the marker
//! and retains the original resume point.

use crate::entry::ContextEntry;
use crate::id::{AttemptId, EntryId};
use crate::state::SessionState;
use crate::tree::StackError;

/// The ordered entries in a committed attempt's `(after, through]` region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoveredRegion {
    /// A retroactive fold excludes any tail copied after its result.
    Fold(Vec<EntryId>),
    /// An inline attempt includes its opening and any succession markers.
    Scope(Vec<EntryId>),
}

/// A broken link in the recorded context or a request for an open attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RegionError {
    /// No attempt has this id.
    #[error("scope result has no attempt")]
    MissingAttempt,
    /// The epoch's entry tree is absent.
    #[error("missing entry tree")]
    MissingTree,
    /// A fold names an unknown end entry.
    #[error("missing end of fold")]
    MissingFoldEnd,
    /// The attempt has no closure yet.
    #[error("missing scope closure")]
    MissingClosure,
    /// The closing event or its previous head has no revision.
    #[error("missing revision before scope closure")]
    MissingRevision,
    /// The previous head does not name a path in its epoch.
    #[error("missing path before scope closure")]
    MissingPath,
    /// The markers cannot derive a valid stack.
    #[error(transparent)]
    Stack(#[from] StackError),
    /// The attempt was absent from the stack before its closure.
    #[error("missing attempt before closure")]
    MissingMarker,
    /// The lower bound is absent from the covered path.
    #[error("missing start of scope region")]
    MissingStart,
    /// The retained prefix does not belong to this path.
    #[error("scope region is outside its path")]
    OutsidePath,
}

impl SessionState {
    /// Resolve a committed fold or closure on its original branch and epoch.
    ///
    /// # Errors
    ///
    /// Returns [`RegionError`] if an attempt, revision, path or marker is missing.
    pub fn covered_region(&self, id: AttemptId) -> Result<CoveredRegion, RegionError> {
        let attempt = self.attempts.get(id).ok_or(RegionError::MissingAttempt)?;
        if self.context.tree().is_none() {
            return Err(RegionError::MissingTree);
        }
        let (path, after) = if let Some(range) = &attempt.covers {
            let end = range.through.entry_id;
            let path = self
                .context
                .tree_containing(end)
                .and_then(|tree| tree.path_to(Some(end)))
                .ok_or(RegionError::MissingFoldEnd)?;
            (path, Some(range.after.entry_id))
        } else {
            let closure = self
                .context
                .closure(id)
                .ok_or(RegionError::MissingClosure)?;
            let previous = self
                .context
                .revisions()
                .find(|revision| revision.defined_by == closure.defined_by)
                .and_then(|revision| revision.previous_head)
                .and_then(|id| self.context.revision(id))
                .ok_or(RegionError::MissingRevision)?;
            let path = self
                .context
                .epoch_tree(previous.epoch_id)
                .ok_or(RegionError::MissingTree)?
                .path_to(previous.head)
                .ok_or(RegionError::MissingPath)?;
            let after = path
                .stack()?
                .find(id)
                .ok_or(RegionError::MissingMarker)?
                .resume_point;
            (path, after)
        };
        let prefix = path
            .prefix_through(after)
            .ok_or(RegionError::MissingStart)?;
        let entries = path
            .after(&prefix)
            .ok_or(RegionError::OutsidePath)?
            .into_iter()
            .map(ContextEntry::id)
            .collect();
        Ok(if attempt.covers.is_some() {
            CoveredRegion::Fold(entries)
        } else {
            CoveredRegion::Scope(entries)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{CoveredRegion, RegionError};
    use crate::apply::Payload;
    use crate::epoch::{Epoch, EpochReason};
    use crate::fold::harness::{Session, obj, ses};
    use crate::id::IdGen;
    use crate::scope::ClosureDisposition;

    #[test]
    fn a_close_keeps_its_original_path_across_rebuild_and_replay() {
        let mut s = Session::new();
        s.work(1);
        let id = s.enter("task");
        s.work(2);
        let region = CoveredRegion::Scope(s.live()[1..].to_vec());
        s.finish(ClosureDisposition::Completed);
        assert_eq!(s.state.covered_region(id).unwrap(), region);
        s.commit(Payload::EpochStarted(Epoch {
            id: s.ids.next_id(),
            session_id: ses(),
            reason: EpochReason::Rebuild,
            preamble_ref: obj("fresh preamble"),
            rebuilt_from: s.head(),
            defined_by: s.next_at(),
        }))
        .unwrap();
        s.work(1);
        assert_eq!(s.state.covered_region(id).unwrap(), region);
        assert_eq!(s.replay().covered_region(id).unwrap(), region);
    }

    #[test]
    fn broken_links_identify_the_missing_step() {
        let mut s = Session::new();
        let before = s.work(1)[0];
        assert_eq!(
            s.state.covered_region(s.ids.next_id()),
            Err(RegionError::MissingAttempt)
        );
        let id = s.enter("task");
        assert_eq!(s.state.covered_region(id), Err(RegionError::MissingClosure));
        let previous = s.head().unwrap();
        s.finish(ClosureDisposition::Completed);
        let mut state = s.state;
        state.context.revisions.get_mut(&previous).unwrap().head = Some(before);
        assert_eq!(state.covered_region(id), Err(RegionError::MissingMarker));
        state.context.revisions.get_mut(&previous).unwrap().head = Some(s.ids.next_id());
        assert_eq!(state.covered_region(id), Err(RegionError::MissingPath));
        state.context.revisions.remove(&previous);
        assert_eq!(state.covered_region(id), Err(RegionError::MissingRevision));
    }
}
