//! Journaled checkpoint definitions and workspace observations (#262).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{WorkspaceCheckpoint, WorkspaceRef};
use crate::{
    apply::ApplyError,
    id::{CheckpointId, EpochId, ObjectRef, WorkspaceRefId},
    refs::EventRef,
    revision::ContextCheckpoint,
    tree::Path,
};

/// A checkpoint definition, an observation at another boundary, or both.
/// Even a failed capture can define a context checkpoint (spec 8.7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRefRecorded {
    /// Cut selected by the host, absent for a standalone observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<ContextCheckpoint>,
    /// Original observation, including its source event when reused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_ref: Option<WorkspaceRef>,
    /// Opaque, immutable descriptor for explicit restore. The tree identity
    /// alone does not describe which paths were outside a capture's coverage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_ref: Option<ObjectRef>,
}

/// Immutable workspace evidence retained across context changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceHistory {
    checkpoints: BTreeMap<CheckpointId, WorkspaceCheckpoint>,
    observations: BTreeMap<WorkspaceRefId, (WorkspaceRef, ObjectRef)>,
    sources: BTreeSet<EventRef>,
}

impl WorkspaceHistory {
    /// All recorded cuts in checkpoint ID order, including earlier epochs.
    pub fn checkpoints(&self) -> impl ExactSizeIterator<Item = &WorkspaceCheckpoint> {
        self.checkpoints.values()
    }

    /// Look up a checkpoint by its original identity, even after a rewind.
    #[must_use]
    pub fn checkpoint(&self, id: CheckpointId) -> Option<&WorkspaceCheckpoint> {
        self.checkpoints.get(&id)
    }

    /// The immutable descriptor belonging to this exact observation.
    #[must_use]
    pub fn snapshot(&self, reference: &WorkspaceRef) -> Option<ObjectRef> {
        let (original, snapshot) = self.observations.get(&reference.id)?;
        (original == reference).then_some(*snapshot)
    }

    /// Whether this source could contribute workspace paths to a notice.
    #[must_use]
    pub fn observed_at(&self, event: EventRef) -> bool {
        self.sources.contains(&event)
    }

    pub(crate) fn record(
        &mut self,
        record: &WorkspaceRefRecorded,
        at: EventRef,
        epoch: Option<EpochId>,
        live: Option<&Path>,
    ) -> Result<(), ApplyError> {
        let Some(live) = live else {
            return Err(ApplyError::InvalidWorkspace("no active epoch"));
        };
        if let Some(cut) = &record.checkpoint
            && (cut.defined_by != at
                || Some(cut.epoch_id) != epoch
                || live.prefix_through(cut.after).is_none()
                || self.checkpoints.contains_key(&cut.id))
        {
            return Err(ApplyError::InvalidWorkspace(
                "invalid or duplicate checkpoint",
            ));
        }
        match (&record.workspace_ref, record.snapshot_ref) {
            (Some(reference), Some(snapshot)) if reference.taken_at == at => {
                if !reference.usable() || self.observations.contains_key(&reference.id) {
                    return Err(ApplyError::InvalidWorkspace(
                        "invalid or duplicate observation",
                    ));
                }
                self.observations
                    .insert(reference.id, (reference.clone(), snapshot));
                self.sources.insert(at);
            }
            (Some(reference), Some(snapshot))
                if record.checkpoint.is_some() && self.snapshot(reference) == Some(snapshot) => {}
            (None, None) if record.checkpoint.is_some() => {}
            _ => return Err(ApplyError::InvalidWorkspace("unbound observation")),
        }
        if let Some(checkpoint) = &record.checkpoint {
            self.checkpoints.insert(
                checkpoint.id,
                WorkspaceCheckpoint {
                    checkpoint: checkpoint.clone(),
                    workspace_ref: record.workspace_ref.clone(),
                },
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fold::harness::{id, obj, ses};
    use proptest::prelude::*;

    fn event(n: u128) -> EventRef {
        EventRef {
            session_id: ses(),
            event_id: id(n),
        }
    }

    proptest! {
        #[test]
        fn reuse_preserves_the_original_observation_and_rejections_are_atomic(
            cases in prop::collection::vec(0_u8..=8, 1..32),
        ) {
            let epoch = id(2);
            let path = Path::empty(epoch);
            let mut history = WorkspaceHistory::default();
            let original = WorkspaceRef {
                id: id(3), kind: "git_tree".into(), reference: "one".into(),
                skipped_ref: Some(obj("omitted")), taken_at: event(4),
            };
            let recorded = WorkspaceRefRecorded {
                checkpoint: None,
                workspace_ref: Some(original.clone()),
                snapshot_ref: Some(obj("first")),
            };
            history.record(&recorded, event(4), Some(epoch), Some(&path)).unwrap();
            for (i, case) in cases.into_iter().enumerate() {
                let at = event(10 + i as u128);
                let mut cut = ContextCheckpoint {
                    id: id(100 + i as u128), epoch_id: epoch, after: None, label: None, defined_by: at,
                };
                let mut reference = original.clone();
                let mut descriptor = recorded.snapshot_ref;
                match case {
                    1 => cut.epoch_id = id(8),
                    2 => cut.after = Some(id(9)),
                    3 => cut.defined_by = event(8),
                    4 => reference.reference = "other".into(),
                    5 => reference.taken_at = at,
                    6 => reference.skipped_ref = None,
                    7 => descriptor = None,
                    8 => descriptor = Some(obj("other")),
                    _ => {}
                }
                let payload = WorkspaceRefRecorded {
                    checkpoint: Some(cut.clone()),
                    workspace_ref: Some(reference),
                    snapshot_ref: descriptor,
                };
                let before = history.clone();
                let applied = history.record(&payload, at, Some(epoch), Some(&path));
                prop_assert_eq!(applied.is_ok(), case == 0);
                if case == 0 {
                    let saved = history.checkpoint(cut.id).unwrap();
                    prop_assert_eq!(saved.workspace_ref.as_ref(), Some(&original));
                    let after = history.clone();
                    prop_assert!(history.record(&payload, at, Some(epoch), Some(&path)).is_err());
                    prop_assert_eq!(&history, &after);
                } else {
                    prop_assert_eq!(&history, &before);
                }
                prop_assert_eq!(history.snapshot(&original), recorded.snapshot_ref);
            }
        }
    }
}
