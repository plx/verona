//! Context revisions, checkpoints, and transition triggers (spec 5.1, 8.6).
//! Owned by #86.
//!
//! A context revision is one selected path through an epoch's entry tree. It
//! records two predecessor relationships that must never share a field:
//!
//! - `previous_head`: the revision selected immediately before. This is the
//!   reflog: where the head has been.
//! - `basis`: the last retained entry the new context was built on. This is
//!   the parent relationship: what the state was built on.
//!
//! They coincide in an ordinary append and differ during a fold or rewind.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::id::{CheckpointId, EntryId, EpochId, RevisionId};
use crate::refs::EventRef;

/// One selected path through the entry tree (spec 5.1).
///
/// Both predecessor fields are derivable from the journal while a session
/// has one head. They are recorded so that each transition is
/// self-describing, so the handler can check `previous_head` against the
/// expected head, and so forks can be added later without a format change.
/// They are checks, not second authorities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRevision {
    /// This revision's identity.
    pub id: RevisionId,
    /// The epoch whose entry tree the path runs through.
    pub epoch_id: EpochId,
    /// The selected head entry. `None` is the empty sequence of the epoch.
    pub head: Option<EntryId>,
    /// The revision selected immediately before this transition. `None` for
    /// the first revision of a session.
    pub previous_head: Option<RevisionId>,
    /// The last retained entry the new context was built on. `None` when
    /// nothing was retained.
    pub basis: Option<EntryId>,
    /// The entries this transition added, in order.
    pub added: Vec<EntryId>,
    /// The event that committed the transition.
    pub defined_by: EventRef,
}

impl ContextRevision {
    /// Checks the shape the spec derives `head` and `basis` from (spec 5.1):
    /// with entries added, the head is the last one added; with none added,
    /// the head is the basis. Added entries are distinct.
    ///
    /// This checks the record alone. Whether `basis` is the parent of the
    /// first added entry, and whether it is a legal cut, needs the entry tree
    /// and is the transition validator's job.
    ///
    /// # Errors
    ///
    /// Returns the first [`RevisionShapeError`] found.
    pub fn check_shape(&self) -> Result<(), RevisionShapeError> {
        let expected_head = self.added.last().copied().or(self.basis);
        if self.head != expected_head {
            return Err(RevisionShapeError::HeadMismatch {
                head: self.head,
                expected: expected_head,
            });
        }
        let mut seen = HashSet::with_capacity(self.added.len());
        for entry in &self.added {
            if !seen.insert(entry) || Some(*entry) == self.basis {
                return Err(RevisionShapeError::DuplicateEntry(*entry));
            }
        }
        Ok(())
    }

    /// Whether the transition extended the previous head without cutting
    /// back, given the head of the revision it replaced (spec 5.2).
    #[must_use]
    pub fn extends(&self, previous_head_entry: Option<EntryId>) -> bool {
        self.basis == previous_head_entry
    }
}

/// Why a [`ContextRevision`] is not internally consistent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RevisionShapeError {
    /// The head is not the last added entry, or, with nothing added, not the
    /// basis.
    #[error("revision head {head:?} should be {expected:?}")]
    HeadMismatch {
        /// The recorded head.
        head: Option<EntryId>,
        /// The head the added entries and basis imply.
        expected: Option<EntryId>,
    },
    /// An entry appears twice among the added entries, or is both the basis
    /// and an added entry. Entry ids are unique within a revision.
    #[error("entry {0} appears twice in one revision")]
    DuplicateEntry(EntryId),
}

/// A named, legal cut in a context (spec 5.1).
///
/// A checkpoint is a handle to a legal cut, not a timestamp, a message
/// ordinal, or an executable continuation. A labeled checkpoint with no
/// other obligation is the lightest form of scope: a breadcrumb that marks a
/// place it may later make sense to fold back to (spec 6.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCheckpoint {
    /// This checkpoint's identity.
    pub id: CheckpointId,
    /// The epoch whose entry tree holds the cut.
    pub epoch_id: EpochId,
    /// The cut falls after this entry. `None` is the start of the epoch.
    pub after: Option<EntryId>,
    /// A short description, shown when the harness offers the cut (spec 4.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The event that recorded the checkpoint.
    pub defined_by: EventRef,
}

/// What prompted a transition (spec 8.6).
///
/// A policy can move the judgment of when to fold to the harness by recording
/// a trigger on each transition. Transitions (#97), fold and rewind (#103),
/// and rebuilds (#241) all record one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trigger {
    /// What kind of moment prompted the transition. An open set.
    pub kind: TriggerKind,
    /// The events that show the trigger fired.
    pub evidence: Vec<EventRef>,
}

/// The kind of a [`Trigger`] (spec 8.6). An open set: a kind this version
/// does not know is kept as written.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum TriggerKind {
    /// A failed call followed by a corrected one.
    CorrectedCall,
    /// A plan item was completed.
    PlanItemDone,
    /// An attempt finished.
    AttemptFinished,
    /// Context pressure (spec 10.1).
    Pressure,
    /// The session went idle.
    Idle,
    /// The user or model asked for the transition directly.
    Manual,
    /// A kind this version does not know, kept as written.
    Other(String),
}

impl TriggerKind {
    /// The kind as written in the journal.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::CorrectedCall => "corrected_call",
            Self::PlanItemDone => "plan_item_done",
            Self::AttemptFinished => "attempt_finished",
            Self::Pressure => "pressure",
            Self::Idle => "idle",
            Self::Manual => "manual",
            Self::Other(kind) => kind,
        }
    }
}

impl From<String> for TriggerKind {
    fn from(kind: String) -> Self {
        match kind.as_str() {
            "corrected_call" => Self::CorrectedCall,
            "plan_item_done" => Self::PlanItemDone,
            "attempt_finished" => Self::AttemptFinished,
            "pressure" => Self::Pressure,
            "idle" => Self::Idle,
            "manual" => Self::Manual,
            _ => Self::Other(kind),
        }
    }
}

impl From<TriggerKind> for String {
    fn from(kind: TriggerKind) -> Self {
        match kind {
            TriggerKind::Other(kind) => kind,
            known => known.as_str().to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const SES: &str = "ses_00000000000070008000000000000001";
    const EVT: &str = "evt_00000000000070008000000000000002";
    const EPO: &str = "epo_00000000000070008000000000000003";
    const REV: &str = "rev_00000000000070008000000000000004";
    const REV_PREV: &str = "rev_00000000000070008000000000000005";
    const CHK: &str = "chk_00000000000070008000000000000006";
    const E1: &str = "ent_00000000000070008000000000000011";
    const E2: &str = "ent_00000000000070008000000000000012";
    const E3: &str = "ent_00000000000070008000000000000013";

    fn defined_by() -> Value {
        json!({ "session_id": SES, "event_id": EVT })
    }

    #[expect(clippy::needless_pass_by_value, reason = "reads better at call sites")]
    fn revision(head: Value, previous: Value, basis: Value, added: &[&str]) -> Value {
        json!({
            "id": REV,
            "epoch_id": EPO,
            "head": head,
            "previous_head": previous,
            "basis": basis,
            "added": added,
            "defined_by": defined_by(),
        })
    }

    fn round_trip(value: &Value) -> ContextRevision {
        let revision: ContextRevision = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(&serde_json::to_value(&revision).unwrap(), value);
        revision
    }

    fn entry(id: &str) -> EntryId {
        id.parse().unwrap()
    }

    #[test]
    fn revision_round_trips_and_checks_shape() {
        // An ordinary append: basis is the previous head.
        let append = round_trip(&revision(json!(E3), json!(REV_PREV), json!(E1), &[E2, E3]));
        assert_eq!(append.check_shape(), Ok(()));
        assert!(append.extends(Some(entry(E1))));

        // A rewind with nothing added: the head is the basis.
        let rewind = round_trip(&revision(json!(E1), json!(REV_PREV), json!(E1), &[]));
        assert_eq!(rewind.check_shape(), Ok(()));
        assert!(!rewind.extends(Some(entry(E3))));

        // The empty sequence of a fresh epoch.
        let empty = round_trip(&revision(Value::Null, Value::Null, Value::Null, &[]));
        assert_eq!(empty.check_shape(), Ok(()));
        assert!(empty.extends(None));

        // A fresh epoch's first entries: nothing retained.
        let first = round_trip(&revision(json!(E2), Value::Null, Value::Null, &[E1, E2]));
        assert_eq!(first.check_shape(), Ok(()));
    }

    #[test]
    fn inconsistent_revisions_are_reported() {
        let wrong_head = round_trip(&revision(json!(E2), json!(REV_PREV), json!(E1), &[E2, E3]));
        assert_eq!(
            wrong_head.check_shape(),
            Err(RevisionShapeError::HeadMismatch {
                head: Some(entry(E2)),
                expected: Some(entry(E3)),
            })
        );

        let duplicate = round_trip(&revision(
            json!(E2),
            json!(REV_PREV),
            json!(E1),
            &[E2, E3, E2],
        ));
        assert_eq!(
            duplicate.check_shape(),
            Err(RevisionShapeError::DuplicateEntry(entry(E2)))
        );

        let basis_again = round_trip(&revision(json!(E1), json!(REV_PREV), json!(E1), &[E1]));
        assert_eq!(
            basis_again.check_shape(),
            Err(RevisionShapeError::DuplicateEntry(entry(E1)))
        );
    }

    #[test]
    fn checkpoint_round_trips() {
        for value in [
            json!({
                "id": CHK,
                "epoch_id": EPO,
                "after": E2,
                "label": "before the refactor",
                "defined_by": defined_by(),
            }),
            json!({ "id": CHK, "epoch_id": EPO, "after": null, "defined_by": defined_by() }),
        ] {
            let checkpoint: ContextCheckpoint = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(&checkpoint).unwrap(), value);
        }
    }

    #[test]
    fn trigger_kinds_round_trip_and_keep_unknown_values() {
        for (text, kind) in [
            ("corrected_call", TriggerKind::CorrectedCall),
            ("plan_item_done", TriggerKind::PlanItemDone),
            ("attempt_finished", TriggerKind::AttemptFinished),
            ("pressure", TriggerKind::Pressure),
            ("idle", TriggerKind::Idle),
            ("manual", TriggerKind::Manual),
            ("tests_green", TriggerKind::Other("tests_green".to_owned())),
        ] {
            let value = json!({ "kind": text, "evidence": [defined_by()] });
            let trigger: Trigger = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(trigger.kind, kind);
            assert_eq!(trigger.kind.as_str(), text);
            assert_eq!(serde_json::to_value(&trigger).unwrap(), value);
        }
    }
}
