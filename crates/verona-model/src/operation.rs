//! Stub owned by #88: Records: controls, grants, operations, messages, invocations, policies.
//!
//! [`OperationDisposition`] was added ahead of the rest by #353, because the
//! attempt closure and unwind records of #87 need it. Everything else in
//! this file belongs to #88.

use serde::{Deserialize, Serialize};

use crate::id::{AttemptId, OperationId, SessionId};

/// What happens to one operation when the attempt it is anchored to closes
/// or is unwound (spec 12.2).
///
/// Closing an attempt requires one of these for each outstanding operation
/// anchored to it, recorded on the closure (spec 6.1) or on the unwind step
/// (spec 8.3). Retaining or transferring an operation moves its anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OperationDisposition {
    /// The operation being settled.
    pub operation_id: OperationId,
    /// What was decided for it.
    pub disposition: OperationDispositionKind,
    /// Who the operation is anchored to from now on, when it is retained or
    /// transferred to a new owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_owner: Option<OperationOwner>,
}

/// The choices for an operation at its anchor's closure (spec 12.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationDispositionKind {
    /// The operation keeps running and its result is kept when it arrives.
    Retained,
    /// The closure waited for the operation to finish.
    Awaited,
    /// Cancellation was requested. The operation may still report a result.
    CancellationRequested,
    /// The operation now belongs to another attempt or session.
    Transferred,
}

/// The new owner of a retained or transferred operation (spec 12.2).
///
/// The text form is the owner's id, so the prefix says which kind it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OperationOwner {
    /// An attempt in this session.
    Attempt(AttemptId),
    /// A session: this one, or another that took the operation over.
    Session(SessionId),
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::id::{IdGen, SequentialIdGen};

    #[test]
    fn disposition_round_trips_with_each_owner_kind() {
        let ids = SequentialIdGen::new();
        let operation_id: OperationId = ids.next_id();
        let attempt: AttemptId = ids.next_id();
        let session: SessionId = ids.next_id();

        for (owner, text) in [
            (OperationOwner::Attempt(attempt), attempt.to_string()),
            (OperationOwner::Session(session), session.to_string()),
        ] {
            let disposition = OperationDisposition {
                operation_id,
                disposition: OperationDispositionKind::Transferred,
                new_owner: Some(owner),
            };
            let value = serde_json::to_value(disposition).unwrap();
            assert_eq!(
                value,
                json!({
                    "operation_id": operation_id.to_string(),
                    "disposition": "transferred",
                    "new_owner": text,
                })
            );
            assert_eq!(
                serde_json::from_value::<OperationDisposition>(value).unwrap(),
                disposition
            );
        }
    }

    #[test]
    fn disposition_without_an_owner_omits_the_field() {
        let ids = SequentialIdGen::new();
        let disposition = OperationDisposition {
            operation_id: ids.next_id(),
            disposition: OperationDispositionKind::CancellationRequested,
            new_owner: None,
        };
        let value = serde_json::to_value(disposition).unwrap();
        assert_eq!(value["disposition"], "cancellation_requested");
        assert!(value.get("new_owner").is_none());
        assert_eq!(
            serde_json::from_value::<OperationDisposition>(value).unwrap(),
            disposition
        );
    }

    #[test]
    fn every_disposition_kind_has_its_spec_name() {
        for (kind, name) in [
            (OperationDispositionKind::Retained, "retained"),
            (OperationDispositionKind::Awaited, "awaited"),
            (
                OperationDispositionKind::CancellationRequested,
                "cancellation_requested",
            ),
            (OperationDispositionKind::Transferred, "transferred"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(name));
            assert_eq!(
                serde_json::from_value::<OperationDispositionKind>(json!(name)).unwrap(),
                kind
            );
        }
    }

    #[test]
    fn an_owner_that_is_neither_an_attempt_nor_a_session_is_rejected() {
        let ids = SequentialIdGen::new();
        let scope: crate::id::ScopeId = ids.next_id();
        assert!(serde_json::from_value::<OperationOwner>(json!(scope.to_string())).is_err());
    }
}
