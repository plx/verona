//! Epochs: a fixed preamble and one entry tree (spec 4.3). Owned by #86.
//!
//! An epoch is a period with a fixed preamble and one entry tree. The
//! preamble is the part of a request that precedes the sequence: system
//! instructions, the capability index, and the declared tool set. Anything
//! the model should learn after the epoch starts is added as an entry
//! ([`crate::entry`]). A change that cannot be expressed as an entry, such as
//! replacing the system instructions, starts a new epoch.

use serde::{Deserialize, Serialize};

use crate::id::{EpochId, ObjectRef, RevisionId, SessionId};
use crate::refs::EventRef;

/// A period with a fixed preamble and one entry tree (spec 4.3).
///
/// Every entry of an epoch belongs to one tree rooted at the epoch's first
/// entry (spec 4.2). Provider-bound content is replayed only within the epoch
/// that produced it (spec 4.5), so starting an epoch never replays bound
/// content from the previous one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Epoch {
    /// This epoch's identity.
    pub id: EpochId,
    /// The session the epoch belongs to.
    pub session_id: SessionId,
    /// The preamble: system instructions, capability index, and declared
    /// tool set. Fixed for the life of the epoch.
    pub preamble_ref: ObjectRef,
    /// Why the epoch started.
    pub reason: EpochReason,
    /// The revision of the previous epoch that this one was rebuilt from,
    /// when it was rebuilt (spec 10.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuilt_from: Option<RevisionId>,
    /// The event that started the epoch.
    pub defined_by: EventRef,
}

/// Why an epoch started (spec 4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpochReason {
    /// The first epoch of a new session.
    SessionStart,
    /// A rebuild replaced the whole sequence, for example to relieve context
    /// pressure (spec 10.3).
    Rebuild,
    /// The preamble changed in a way that cannot be expressed as an entry,
    /// such as replacing the system instructions.
    PreambleChange,
    /// The first epoch of a successor session (spec 10.4).
    Handoff,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SES: &str = "ses_00000000000070008000000000000001";
    const EVT: &str = "evt_00000000000070008000000000000002";
    const EPO: &str = "epo_00000000000070008000000000000003";
    const REV: &str = "rev_00000000000070008000000000000004";

    fn digest() -> String {
        ObjectRef::of(b"preamble").to_string()
    }

    #[test]
    fn epoch_round_trips() {
        for (reason, rebuilt_from) in [
            ("session_start", None),
            ("rebuild", Some(REV)),
            ("preamble_change", None),
            ("handoff", None),
        ] {
            let mut value = json!({
                "id": EPO,
                "session_id": SES,
                "preamble_ref": digest(),
                "reason": reason,
                "defined_by": { "session_id": SES, "event_id": EVT },
            });
            if let Some(rev) = rebuilt_from {
                value["rebuilt_from"] = json!(rev);
            }
            let epoch: Epoch = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(epoch.rebuilt_from.is_some(), rebuilt_from.is_some());
            assert_eq!(serde_json::to_value(&epoch).unwrap(), value);
        }
    }

    #[test]
    fn unknown_reason_is_rejected() {
        let value = json!({
            "id": EPO,
            "session_id": SES,
            "preamble_ref": digest(),
            "reason": "whim",
            "defined_by": { "session_id": SES, "event_id": EVT },
        });
        assert!(serde_json::from_value::<Epoch>(value).is_err());
    }
}
