//! Operation records: tools, scripts, and background jobs. Owned by #88.
//!
//! Spec 12.2: operations survive context changes. Every operation is
//! anchored to the session or to an attempt, and closing that attempt
//! requires a disposition for each of its outstanding operations. A late
//! result is recorded against the original operation; it does not reopen
//! the attempt that started it.
//!
//! [`OperationDisposition`] came first, from #353, because the attempt
//! closure and unwind records of #87 need it. The payloads of the operation
//! events ([`OperationStarted`], [`OperationSettled`],
//! [`OperationCancellationRequested`], [`OperationOutcomeUnknown`]) come
//! from #368. Cross-session transfer and adoption are owned by #515.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::id::{AttemptId, InvocationId, ObjectRef, OperationId, SessionId};
use crate::refs::EventRef;

/// Whose closure must settle an operation. Spec 12.2.
///
/// The spec writes it as `"session" | AttemptId`, and serde follows that:
/// the string `"session"` or the attempt's id.
///
/// ```
/// use verona_model::operation::OperationAnchor;
///
/// let json = serde_json::to_string(&OperationAnchor::Session).unwrap();
/// assert_eq!(json, r#""session""#);
/// assert_eq!(serde_json::from_str::<OperationAnchor>(&json).unwrap(), OperationAnchor::Session);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OperationAnchor {
    /// The session settles the operation. It outlives every attempt.
    Session,
    /// Closing this attempt requires a disposition for the operation.
    Attempt(AttemptId),
}

impl OperationAnchor {
    /// The text form of [`OperationAnchor::Session`].
    pub const SESSION: &'static str = "session";
}

impl fmt::Display for OperationAnchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session => f.write_str(Self::SESSION),
            Self::Attempt(id) => fmt::Display::fmt(id, f),
        }
    }
}

impl From<AttemptId> for OperationAnchor {
    fn from(id: AttemptId) -> Self {
        Self::Attempt(id)
    }
}

impl Serialize for OperationAnchor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for OperationAnchor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        if s == Self::SESSION {
            Ok(Self::Session)
        } else {
            s.parse()
                .map(Self::Attempt)
                .map_err(serde::de::Error::custom)
        }
    }
}

/// Where an operation's lifecycle stands, derived from its events. Spec
/// 12.2 and 3.3.
///
/// Requesting cancellation is not proof of cancellation, and an unknown
/// external-effect outcome is not a known failure, so each has its own
/// state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
    /// Requested, and not yet known to have started.
    Requested,
    /// Known to be running.
    Running,
    /// Cancellation was requested and has not been confirmed.
    CancellationRequested,
    /// Finished with a result.
    Completed,
    /// Finished with a known failure.
    Failed,
    /// Confirmed cancelled.
    Cancelled,
    /// The outcome is not known, for example after a crash while the
    /// operation was in flight. It may have had external effects.
    Unknown,
    /// Another session owns the operation. Its eventual outcome is recorded there.
    Transferred,
}

impl OperationState {
    /// True when the operation has a known end: completed, failed, or
    /// confirmed cancelled.
    #[must_use]
    pub const fn is_settled(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// True when closing the operation's anchor needs a disposition for it.
    ///
    /// An [`OperationState::Unknown`] operation is outstanding: its effects
    /// may still be happening, and only reconciliation settles it.
    #[must_use]
    pub const fn is_outstanding(self) -> bool {
        !self.is_settled() && !matches!(self, Self::Transferred)
    }
}

/// One tool call, script, background job, or other execution. Spec 12.2.
///
/// The record survives every context change: a fold, rewind, or unwind
/// never removes or reopens it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationRecord {
    /// The operation's identity.
    pub id: OperationId,
    /// The session that owns the operation.
    pub session_id: SessionId,
    /// The attempt that was on top when the operation started, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_attempt_id: Option<AttemptId>,
    /// The invocation whose output requested the operation, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_invocation_id: Option<InvocationId>,
    /// Whose closure must settle the operation. It defaults to the origin
    /// attempt and can be any attempt above it, or the session.
    pub anchor: OperationAnchor,
    /// The request, as an immutable object.
    pub request_ref: ObjectRef,
    /// The current state, derived from the operation's events.
    pub state: OperationState,
    /// The result, once there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_ref: Option<ObjectRef>,
}

impl OperationRecord {
    /// A newly requested operation anchored where the spec puts it by
    /// default: to the origin attempt, or to the session when there is none.
    #[must_use]
    pub const fn requested(
        id: OperationId,
        session_id: SessionId,
        origin_attempt_id: Option<AttemptId>,
        origin_invocation_id: Option<InvocationId>,
        request_ref: ObjectRef,
    ) -> Self {
        let anchor = match origin_attempt_id {
            Some(attempt) => OperationAnchor::Attempt(attempt),
            None => OperationAnchor::Session,
        };
        Self {
            id,
            session_id,
            origin_attempt_id,
            origin_invocation_id,
            anchor,
            request_ref,
            state: OperationState::Requested,
            result_ref: None,
        }
    }

    /// True when closing `attempt` must record a disposition for this
    /// operation: it is anchored to that attempt and still outstanding
    /// (invariant 18 in spec 18.1).
    ///
    /// Attempts below the anchor close freely while the operation runs.
    #[must_use]
    pub fn needs_disposition_on_close(&self, attempt: AttemptId) -> bool {
        self.anchor == OperationAnchor::Attempt(attempt) && self.state.is_outstanding()
    }
}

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

/// A transfer recorded by the donating session. The immutable snapshot
/// retains the actual outstanding state for adoption after a crash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationTransfer {
    /// Operation immediately before the donor relinquished ownership.
    pub operation: OperationRecord,
    /// Session named by the donor's disposition.
    pub recipient: SessionId,
    /// Donor's committed `operation.transferred` event.
    pub transferred_by: EventRef,
}

/// Payload of `operation.adopted` in the recipient (spec 12.2).
/// The envelope cites `transfer.transferred_by` in its causes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationAdopted {
    /// Evidence from the donor, including the original operation.
    #[serde(flatten)]
    pub transfer: OperationTransfer,
    /// Session or open attempt responsible for the adopted operation.
    pub anchor: OperationAnchor,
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

/// The payload of `operation.started`: the operation is known to be
/// running (spec 12.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationStarted {
    /// The operation.
    pub operation_id: OperationId,
}

/// The payload of the three settling events, `operation.completed`,
/// `operation.failed`, and `operation.cancelled`: the operation and its
/// result (spec 12.2).
///
/// A settled state is final, so a second settling event for the same
/// operation is an error. A late result is recorded against the original
/// operation. It does not reopen the attempt that started it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationSettled {
    /// The operation.
    pub operation_id: OperationId,
    /// The result, or for a failure the error, if there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_ref: Option<ObjectRef>,
}

/// The payload of `operation.cancellation_requested` (spec 12.2).
///
/// A request is not proof of cancellation. A request for a settled
/// operation changes nothing, and a result that arrives after a request
/// settles the operation as whatever the result says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationCancellationRequested {
    /// The operation.
    pub operation_id: OperationId,
}

/// The payload of `operation.outcome_unknown` (spec 12.2).
///
/// Recorded when the harness cannot tell what happened, for example when it
/// finds an operation in flight after a crash. The operation stays
/// outstanding until reconciliation records one of the three settling
/// events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationOutcomeUnknown {
    /// The operation.
    pub operation_id: OperationId,
    /// Why the outcome is not known, if the harness recorded a reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_ref: Option<ObjectRef>,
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

#[cfg(test)]
mod record_tests {
    use super::*;
    use crate::id::{IdGen, SequentialIdGen};

    fn round_trip<T>(value: &T) -> serde_json::Value
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_value(value).unwrap();
        let back: T = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(&back, value);
        json
    }

    #[test]
    fn anchor_serializes_as_the_spec_writes_it() {
        let ids = SequentialIdGen::new();
        let attempt: AttemptId = ids.next_id();
        assert_eq!(round_trip(&OperationAnchor::Session), "session");
        assert_eq!(
            round_trip(&OperationAnchor::Attempt(attempt)),
            attempt.to_string()
        );
        assert!(serde_json::from_str::<OperationAnchor>(r#""sessions""#).is_err());
        assert!(
            serde_json::from_str::<OperationAnchor>(r#""scp_00000000000070008000000000000000""#)
                .is_err()
        );
    }

    #[test]
    fn state_names_and_settlement() {
        let all = [
            (OperationState::Requested, "requested", false),
            (OperationState::Running, "running", false),
            (
                OperationState::CancellationRequested,
                "cancellation_requested",
                false,
            ),
            (OperationState::Completed, "completed", true),
            (OperationState::Failed, "failed", true),
            (OperationState::Cancelled, "cancelled", true),
            (OperationState::Unknown, "unknown", false),
        ];
        for (state, name, settled) in all {
            assert_eq!(round_trip(&state), name);
            assert_eq!(state.is_settled(), settled, "{name}");
            assert_eq!(state.is_outstanding(), !settled, "{name}");
        }
        assert_eq!(round_trip(&OperationState::Transferred), "transferred");
        assert!(!OperationState::Transferred.is_settled());
        assert!(!OperationState::Transferred.is_outstanding());
    }

    #[test]
    fn record_round_trips_and_defaults_its_anchor() {
        let ids = SequentialIdGen::new();
        let session: SessionId = ids.next_id();
        let attempt: AttemptId = ids.next_id();

        let mut op = OperationRecord::requested(
            ids.next_id(),
            session,
            Some(attempt),
            Some(ids.next_id()),
            ObjectRef::of(b"cargo build"),
        );
        assert_eq!(op.anchor, OperationAnchor::Attempt(attempt));
        round_trip(&op);

        op.state = OperationState::Completed;
        op.result_ref = Some(ObjectRef::of(b"ok"));
        round_trip(&op);

        let detached =
            OperationRecord::requested(ids.next_id(), session, None, None, ObjectRef::of(b"x"));
        assert_eq!(detached.anchor, OperationAnchor::Session);
        let json = round_trip(&detached);
        assert_eq!(json["anchor"], "session");
        assert!(json.get("origin_attempt_id").is_none());
        assert!(json.get("result_ref").is_none());
    }

    #[test]
    fn only_the_anchor_attempt_owes_a_disposition() {
        let ids = SequentialIdGen::new();
        let session: SessionId = ids.next_id();
        let strategy: AttemptId = ids.next_id();
        let discovery: AttemptId = ids.next_id();

        // A build started inside a discovery attempt, anchored to the
        // strategy above it (12.2).
        let mut build = OperationRecord::requested(
            ids.next_id(),
            session,
            Some(discovery),
            None,
            ObjectRef::of(b"cargo build"),
        );
        build.anchor = OperationAnchor::Attempt(strategy);
        build.state = OperationState::Running;

        assert!(!build.needs_disposition_on_close(discovery));
        assert!(build.needs_disposition_on_close(strategy));

        build.state = OperationState::Unknown;
        assert!(build.needs_disposition_on_close(strategy));

        build.state = OperationState::Failed;
        assert!(!build.needs_disposition_on_close(strategy));
    }

    #[test]
    fn lifecycle_payloads_round_trip() {
        let ids = SequentialIdGen::new();
        let operation_id: OperationId = ids.next_id();

        let started = round_trip(&OperationStarted { operation_id });
        assert_eq!(
            started,
            serde_json::json!({ "operation_id": operation_id.to_string() })
        );

        let settled = OperationSettled {
            operation_id,
            result_ref: Some(ObjectRef::of(b"ok")),
        };
        assert_eq!(
            round_trip(&settled)["result_ref"],
            ObjectRef::of(b"ok").to_string()
        );
        let bare = round_trip(&OperationSettled {
            operation_id,
            result_ref: None,
        });
        assert!(bare.get("result_ref").is_none());

        round_trip(&OperationCancellationRequested { operation_id });

        let unknown = OperationOutcomeUnknown {
            operation_id,
            reason_ref: Some(ObjectRef::of(b"crashed")),
        };
        assert_eq!(
            round_trip(&unknown)["reason_ref"],
            ObjectRef::of(b"crashed").to_string()
        );
        let unknown = round_trip(&OperationOutcomeUnknown {
            operation_id,
            reason_ref: None,
        });
        assert!(unknown.get("reason_ref").is_none());
    }
}
