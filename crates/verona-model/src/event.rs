//! The session event envelope and the event kind vocabulary (spec 3.2, 3.3).
//! Owned by #86.
//!
//! Every fact in a session journal is a [`SessionEvent`]: an envelope that
//! says which session, in what order, who, and why, around a payload typed
//! for the event's kind. The envelope is generic over its payload, as the
//! spec writes it. The typed payload for each kind belongs to the module
//! that owns the record, and the full payload enum is assembled by the
//! reducer (#95), which implements [`EventPayload`] for it.
//!
//! # Reading a newer journal
//!
//! A journal written by a newer version can hold kinds this version does not
//! know, known kinds at a newer schema version, and envelope fields added
//! later. None of these is an error, and none is lost:
//!
//! - [`EventKind::Other`] keeps an unknown kind as written.
//! - [`RawEvent`] is the envelope with its payload left as JSON. It reads any
//!   event and writes the same fields and values back.
//! - [`JournalEvent`] is the closed enum with a raw fallback (spec 19): a
//!   typed event when this version reads the kind at that schema version,
//!   and the raw event otherwise.
//! - [`SessionEvent::unknown_fields`] keeps envelope fields this version does
//!   not know, in typed and raw events alike.
//!
//! # The stored form
//!
//! A journal row holds the whole event, envelope and data together, as one
//! JSON object (spec 3.2). The columns a store keeps beside it are an index
//! copied from that object: [`EventColumns`]. [`RawEvent::to_stored`] builds
//! both from one value, and [`RawEvent::from_stored`] reads a row back and
//! treats any column that disagrees with the stored event as a corrupt row.
//! The stored-form helpers come from #368.
//!
//! ```
//! use verona_model::event::{EventFamily, EventKind, RawEvent};
//!
//! let line = r#"{
//!     "id": "evt_00000000000070008000000000000002",
//!     "session_id": "ses_00000000000070008000000000000001",
//!     "seq": 7,
//!     "recorded_at": 1765400000000,
//!     "kind": "session.archived",
//!     "schema_version": 1,
//!     "actor": { "type": "harness" },
//!     "caused_by": [],
//!     "data": { "reason": "idle" }
//! }"#;
//! let event: RawEvent = serde_json::from_str(line).unwrap();
//! assert!(!event.kind.is_known());
//! assert_eq!(event.kind.family(), Some(EventFamily::Session));
//! let written = serde_json::to_value(&event).unwrap();
//! assert_eq!(written, serde_json::from_str::<serde_json::Value>(line).unwrap());
//! ```

use std::convert::Infallible;
use std::fmt;
use std::str::FromStr;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use verona_types::error::ErrorChain;

use crate::id::{
    AttemptId, CommandId, EventId, InvocationId, ObjectRef, OperationId, PolicyId, Seq, SessionId,
};
use crate::refs::{ActorRef, EventRef, Timestamp};

/// An immutable inventory observation, independent of what was sent in a
/// particular invocation (spec 3.5, #232).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecorded {
    /// Stable source key, such as `mcp:notes`.
    pub source: String,
    /// The new immutable object, published before the event.
    pub snapshot_ref: ObjectRef,
    /// The observation this one replaces in the same session, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_ref: Option<ObjectRef>,
}

/// A recorded observation or committed harness action (spec 3.2).
///
/// `T` is the payload: a versioned, typed record for the event's kind. A
/// generic envelope does not imply that arbitrary JSON should control the
/// harness; [`RawEvent`] exists to read and preserve, not to apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEvent<T> {
    /// This event's identity.
    pub id: EventId,
    /// The session whose journal holds the event.
    pub session_id: SessionId,
    /// The session sequence number, assigned at local commit. History is
    /// ordered by this, never by time or id.
    pub seq: Seq,
    /// When the event was committed.
    pub recorded_at: Timestamp,
    /// When the producer says it happened, if that is useful.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_at: Option<Timestamp>,
    /// What kind of event this is. Selects the payload type.
    pub kind: EventKind,
    /// The schema version of the payload for this kind.
    pub schema_version: u32,
    /// Who did it.
    pub actor: ActorRef,
    /// The events that caused this one, possibly in other sessions.
    pub caused_by: Vec<EventRef>,
    /// What the event is attributed to inside the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<Attribution>,
    /// The submitted command this event answers. Deduplicates a command that
    /// is submitted twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_id: Option<CommandId>,
    /// The payload.
    pub data: T,
    /// Envelope fields this version does not know, kept as read so that an
    /// event from a newer version is written back unchanged.
    #[serde(flatten)]
    pub unknown_fields: Map<String, Value>,
}

/// An event with its payload left as JSON (spec 3.2, 19).
///
/// Reads any event, whatever its kind or schema version, and writes the same
/// fields and values back. Use it to store, copy, and display events. Use
/// [`JournalEvent`] to apply them.
pub type RawEvent = SessionEvent<Value>;

impl<T> SessionEvent<T> {
    /// A reference to this event, for `caused_by`, `defined_by`, and source
    /// references.
    #[must_use]
    pub const fn event_ref(&self) -> EventRef {
        EventRef {
            session_id: self.session_id,
            event_id: self.id,
        }
    }

    /// The same envelope with its payload replaced by `f(data)`.
    pub fn map_data<U>(self, f: impl FnOnce(T) -> U) -> SessionEvent<U> {
        match self.try_map_data(|data| Ok::<U, Infallible>(f(data))) {
            Ok(event) => event,
            Err(never) => match never {},
        }
    }

    /// The same envelope with its payload replaced by `f(data)`, or the
    /// error `f` returns.
    ///
    /// # Errors
    ///
    /// Returns the error from `f`.
    pub fn try_map_data<U, E>(
        self,
        f: impl FnOnce(T) -> Result<U, E>,
    ) -> Result<SessionEvent<U>, E> {
        let SessionEvent {
            id,
            session_id,
            seq,
            recorded_at,
            occurred_at,
            kind,
            schema_version,
            actor,
            caused_by,
            attribution,
            command_id,
            data,
            unknown_fields,
        } = self;
        Ok(SessionEvent {
            id,
            session_id,
            seq,
            recorded_at,
            occurred_at,
            kind,
            schema_version,
            actor,
            caused_by,
            attribution,
            command_id,
            data: f(data)?,
            unknown_fields,
        })
    }
}

impl<T: Serialize> SessionEvent<T> {
    /// This event with its payload as JSON.
    ///
    /// # Errors
    ///
    /// Returns an error if the payload does not serialize.
    pub fn to_raw(&self) -> Result<RawEvent, serde_json::Error> {
        let data = serde_json::to_value(&self.data)?;
        Ok(SessionEvent {
            id: self.id,
            session_id: self.session_id,
            seq: self.seq,
            recorded_at: self.recorded_at,
            occurred_at: self.occurred_at,
            kind: self.kind.clone(),
            schema_version: self.schema_version,
            actor: self.actor.clone(),
            caused_by: self.caused_by.clone(),
            attribution: self.attribution.clone(),
            command_id: self.command_id,
            data,
            unknown_fields: self.unknown_fields.clone(),
        })
    }
}

impl RawEvent {
    /// Reads the payload as `T`, whatever the kind says.
    ///
    /// Prefer [`JournalEvent::from_raw`], which checks the kind and schema
    /// version first.
    ///
    /// # Errors
    ///
    /// Returns an error if the payload does not deserialize as `T`.
    pub fn decode<T: DeserializeOwned>(self) -> Result<SessionEvent<T>, serde_json::Error> {
        self.try_map_data(serde_json::from_value)
    }
}

/// What an event is attributed to inside its session (spec 3.2).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Attribution {
    /// The attempt the event belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<AttemptId>,
    /// The model inference that produced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<InvocationId>,
    /// The operation that produced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<OperationId>,
    /// The policy that made or informed the decision the event records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_id: Option<PolicyId>,
}

/// Defines [`EventKind`] and [`EventFamily`] from one table.
macro_rules! event_vocabulary {
    (
        families { $( $(#[doc = $fdoc:literal])+ $family:ident = $prefix:literal, )+ }
        kinds { $( $(#[doc = $kdoc:literal])+ $kind:ident = $name:literal, )+ }
    ) => {
        /// A family of event kinds (spec 3.3). An event's family is the part
        /// of its kind before the first `.`, so an unknown kind from a newer
        /// version still has a family when its prefix is known.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum EventFamily {
            $( $(#[doc = $fdoc])+ $family, )+
        }

        impl EventFamily {
            /// Every family, in table order.
            pub const ALL: &'static [Self] = &[$(Self::$family),+];

            /// The prefix its kinds start with, without the `.`.
            #[must_use]
            pub const fn prefix(self) -> &'static str {
                match self {
                    $( Self::$family => $prefix, )+
                }
            }

            /// The family with this prefix, if there is one.
            #[must_use]
            pub fn from_prefix(prefix: &str) -> Option<Self> {
                match prefix {
                    $( $prefix => Some(Self::$family), )+
                    _ => None,
                }
            }
        }

        /// The kind of an event: which payload type its `data` has (spec 3.2,
        /// 3.3).
        ///
        /// A closed set of the kinds this version knows, with
        /// [`EventKind::Other`] for a kind from a newer version. Kinds are
        /// written `<family>.<what happened>`, such as `session.created`.
        #[derive(Clone, PartialEq, Eq, Hash)]
        pub enum EventKind {
            $( $(#[doc = $kdoc])+ $kind, )+
            /// A kind this version does not know, kept as written.
            Other(UnknownKind),
        }

        impl EventKind {
            /// The text of every kind this version knows, in table order.
            pub const KNOWN: &'static [&'static str] = &[$($name),+];

            /// The kind as written in the journal.
            #[must_use]
            pub fn as_str(&self) -> &str {
                match self {
                    $( Self::$kind => $name, )+
                    Self::Other(kind) => kind.as_str(),
                }
            }

            /// The kind with this text. A kind this version does not know
            /// becomes [`EventKind::Other`].
            #[must_use]
            pub fn parse(kind: &str) -> Self {
                match kind {
                    $( $name => Self::$kind, )+
                    other => Self::Other(UnknownKind(other.to_owned())),
                }
            }
        }
    };
}

event_vocabulary! {
    families {
        /// Session creation, project assignment, resumption, sealing,
        /// continuation, and renaming (spec 3.1, 3.7, 3.8).
        Session = "session",
        /// Configuration applied from a layer (spec 3.1).
        Config = "config",
        /// Policies selected (spec 17).
        Policy = "policy",
        /// Permission, grant, cancellation, budget, and other session-control
        /// changes (spec 12.1).
        Control = "control",
        /// User or cross-session message receipt, sending, and disposition
        /// (spec 12.3, 14.2).
        Message = "message",
        /// Epochs started, with their preamble (spec 4.3).
        Epoch = "epoch",
        /// Catalog, skill-listing, instruction, or rule snapshots (spec 3.5).
        Snapshot = "snapshot",
        /// Model input prepared, dispatch, and model output (spec 13).
        Invocation = "invocation",
        /// Tool, script, and background operations (spec 12.2).
        Operation = "operation",
        /// Lifecycle proposals and their verdicts (spec 7).
        Proposal = "proposal",
        /// Signals raised and resolved (spec 8.3).
        Signal = "signal",
        /// Context transitions and pressure (spec 5, 10.1).
        Context = "context",
        /// Notes (spec 9.5).
        Note = "note",
        /// Exports (spec 9.5).
        Export = "export",
        /// Artifacts (spec 3.3).
        Artifact = "artifact",
        /// Learned-rule candidates (spec 11.3).
        Rule = "rule",
        /// Relationships between records (spec 9.5).
        Relationship = "relationship",
        /// Workspace and runtime state references (spec 8.7).
        Workspace = "workspace",
    }
    kinds {
        /// The session was created. Carries identity and nothing else
        /// (spec 3.1, 3.8).
        SessionCreated = "session.created",
        /// The parent reserved a child session (spec 3.8).
        SessionChildStarted = "session.child_started",
        /// The child linked its creation to the parent (spec 3.8).
        SessionChildOf = "session.child_of",
        /// The session was assigned to a project (spec 3.7, 3.8).
        SessionProjectAssigned = "session.project_assigned",
        /// The session was resumed (spec 3.1, 3.8).
        SessionResumed = "session.resumed",
        /// The session was sealed. No event follows it (spec 3.8, 10.4).
        SessionSealed = "session.sealed",
        /// The session continues from a predecessor (spec 3.8, 10.4).
        SessionContinuedFrom = "session.continued_from",
        /// The session was renamed (spec 3.8).
        SessionRenamed = "session.renamed",
        /// Configuration from one layer was applied (spec 3.1).
        ConfigApplied = "config.applied",
        /// The session's policies were selected (spec 17).
        PolicySelected = "policy.selected",
        /// A session control, such as the permission mode or a budget,
        /// changed (spec 12.1).
        ControlChanged = "control.changed",
        /// A grant was given (spec 12.1).
        ControlGrantGiven = "control.grant_given",
        /// A grant was revoked or expired (spec 12.1).
        ControlGrantRevoked = "control.grant_revoked",
        /// The user or a client asked to cancel the current work, or a named
        /// attempt or invocation (spec 12.1).
        ControlCancellationRequested = "control.cancellation_requested",
        /// A user or cross-session message was received (spec 12.3).
        MessageReceived = "message.received",
        /// A message was sent to another session or a client (spec 14.2).
        MessageSent = "message.sent",
        /// A received message was given a disposition (spec 4.6, 12.3).
        MessageDispositionRecorded = "message.disposition_recorded",
        /// An epoch started, with its preamble (spec 4.3).
        EpochStarted = "epoch.started",
        /// A catalog, skill-listing, instruction, or rule snapshot was
        /// recorded (spec 3.5).
        SnapshotRecorded = "snapshot.recorded",
        /// A model input was prepared and frozen (spec 13.1).
        InvocationPrepared = "invocation.prepared",
        /// A prepared input was dispatched to a provider (spec 13).
        InvocationDispatched = "invocation.dispatched",
        /// Model output was received (spec 13).
        InvocationCompleted = "invocation.completed",
        /// An invocation failed (spec 13).
        InvocationFailed = "invocation.failed",
        /// A tool or script operation was requested (spec 12.2).
        OperationRequested = "operation.requested",
        /// An operation is known to be running (spec 12.2).
        OperationStarted = "operation.started",
        /// An operation completed (spec 12.2).
        OperationCompleted = "operation.completed",
        /// An operation failed (spec 12.2).
        OperationFailed = "operation.failed",
        /// Cancellation of an operation was requested (spec 12.2).
        OperationCancellationRequested = "operation.cancellation_requested",
        /// An operation was confirmed cancelled (spec 12.2).
        OperationCancelled = "operation.cancelled",
        /// The harness cannot tell what happened to an operation, for
        /// example after a crash. It stays outstanding (spec 12.2).
        OperationOutcomeUnknown = "operation.outcome_unknown",
        /// An operation was transferred to another anchor (spec 12.2).
        OperationTransferred = "operation.transferred",
        /// The receiving session adopted an operation from a donor session (spec 12.2).
        OperationAdopted = "operation.adopted",
        /// A lifecycle proposal was recorded (spec 7).
        ProposalRecorded = "proposal.recorded",
        /// A verdict on a proposal was recorded (spec 7).
        ProposalVerdictRecorded = "proposal.verdict_recorded",
        /// A signal was raised (spec 8.3).
        SignalRaised = "signal.raised",
        /// A signal was resolved to a receiving attempt (spec 8.3).
        SignalResolved = "signal.resolved",
        /// A context transition was committed. Its payload names the
        /// semantic operation, such as `scope.enter` or `context.fold`
        /// (spec 3.3, 5).
        ContextTransitionCommitted = "context.transition_committed",
        /// Context pressure was measured (spec 10.1).
        ContextPressureMeasured = "context.pressure_measured",
        /// A note was recorded (spec 9.5).
        NoteRecorded = "note.recorded",
        /// An export was recorded (spec 9.5).
        ExportRecorded = "export.recorded",
        /// An artifact was recorded (spec 3.3).
        ArtifactRecorded = "artifact.recorded",
        /// A learned-rule candidate was recorded (spec 11.3).
        RuleCandidateRecorded = "rule.candidate_recorded",
        /// A candidate was confirmed in the session that learned it (spec 11.3).
        RulePromoted = "rule.promoted",
        /// A relationship between records was recorded (spec 9.5).
        RelationshipRecorded = "relationship.recorded",
        /// A workspace or runtime state reference was recorded (spec 8.7).
        WorkspaceRefRecorded = "workspace.ref_recorded",
    }
}

impl EventKind {
    /// Whether this version knows the kind.
    #[must_use]
    pub const fn is_known(&self) -> bool {
        !matches!(self, Self::Other(_))
    }

    /// The kind's family: the part before the first `.`, if it names a
    /// family. Works for unknown kinds too.
    #[must_use]
    pub fn family(&self) -> Option<EventFamily> {
        let kind = self.as_str();
        let prefix = kind.split_once('.').map_or(kind, |(prefix, _)| prefix);
        EventFamily::from_prefix(prefix)
    }
}

impl fmt::Display for EventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for EventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl FromStr for EventKind {
    type Err = Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::parse(s))
    }
}

impl From<&str> for EventKind {
    fn from(kind: &str) -> Self {
        Self::parse(kind)
    }
}

impl Serialize for EventKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EventKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let kind = String::deserialize(deserializer)?;
        Ok(Self::parse(&kind))
    }
}

/// An event kind this version does not know.
///
/// Only [`EventKind::parse`] makes one, so it never holds the text of a
/// known kind, and a kind always has exactly one representation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UnknownKind(String);

impl UnknownKind {
    /// The kind as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A typed payload for the event kinds this version reads.
///
/// The reducer (#95) implements this for the enum of every typed payload.
/// [`JournalEvent`] uses it to decide, per event, between a typed event and
/// the raw fallback.
pub trait EventPayload: Sized {
    /// The newest schema version this version reads for `kind`, or `None`
    /// if the payload type does not cover `kind`.
    fn schema_version(kind: &EventKind) -> Option<u32>;

    /// Reads the payload of an event of `kind` at `schema_version`, which is
    /// no newer than [`Self::schema_version`] for that kind.
    ///
    /// # Errors
    ///
    /// Returns an error if `data` is not a valid payload for the kind.
    fn decode(
        kind: &EventKind,
        schema_version: u32,
        data: Value,
    ) -> Result<Self, serde_json::Error>;

    /// Writes the payload as JSON, in the shape of the newest schema version
    /// for its kind: the one [`Self::schema_version`] returns.
    ///
    /// # Errors
    ///
    /// Returns an error if the payload does not serialize.
    fn encode(&self) -> Result<Value, serde_json::Error>;
}

/// An event as read from a journal: typed when this version reads its kind
/// at its schema version, raw otherwise (spec 19).
///
/// Both forms write back the same fields and values they were read from, so
/// a journal from a newer version can be read, copied, and preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalEvent<P> {
    /// An event this version reads, with its typed payload.
    Known(SessionEvent<P>),
    /// An event of a kind this version does not know, or at a newer schema
    /// version than it reads, kept as written.
    Raw(RawEvent),
}

impl<P: EventPayload> JournalEvent<P> {
    /// Types `raw` if this version reads its kind at its schema version, and
    /// keeps it raw otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError`] if the kind and schema version are ones this
    /// version reads but the payload is not valid for them. That is damage,
    /// not a newer journal.
    pub fn from_raw(raw: RawEvent) -> Result<Self, DecodeError> {
        match P::schema_version(&raw.kind) {
            Some(supported) if raw.schema_version <= supported => {
                let kind = raw.kind.clone();
                let schema_version = raw.schema_version;
                raw.try_map_data(|data| P::decode(&kind, schema_version, data))
                    .map(Self::Known)
                    .map_err(|source| DecodeError {
                        kind,
                        schema_version,
                        source,
                    })
            }
            _ => Ok(Self::Raw(raw)),
        }
    }

    /// The event with its payload as JSON.
    ///
    /// A typed event read at an older schema version is written in the
    /// newest shape, so its `schema_version` becomes the newest version this
    /// version reads for the kind. The written event reads back the same.
    ///
    /// # Errors
    ///
    /// Returns an error if a typed payload does not serialize.
    pub fn to_raw(&self) -> Result<RawEvent, serde_json::Error> {
        match self {
            Self::Known(event) => {
                let data = event.data.encode()?;
                let schema_version = P::schema_version(&event.kind).unwrap_or(event.schema_version);
                Ok(SessionEvent {
                    id: event.id,
                    session_id: event.session_id,
                    seq: event.seq,
                    recorded_at: event.recorded_at,
                    occurred_at: event.occurred_at,
                    kind: event.kind.clone(),
                    schema_version,
                    actor: event.actor.clone(),
                    caused_by: event.caused_by.clone(),
                    attribution: event.attribution.clone(),
                    command_id: event.command_id,
                    data,
                    unknown_fields: event.unknown_fields.clone(),
                })
            }
            Self::Raw(raw) => Ok(raw.clone()),
        }
    }

    /// The event's kind.
    #[must_use]
    pub const fn kind(&self) -> &EventKind {
        match self {
            Self::Known(event) => &event.kind,
            Self::Raw(raw) => &raw.kind,
        }
    }

    /// A reference to the event.
    #[must_use]
    pub const fn event_ref(&self) -> EventRef {
        match self {
            Self::Known(event) => event.event_ref(),
            Self::Raw(raw) => raw.event_ref(),
        }
    }
}

impl<P: EventPayload> Serialize for JournalEvent<P> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Raw(raw) => raw.serialize(serializer),
            Self::Known(_) => self
                .to_raw()
                .map_err(serde::ser::Error::custom)?
                .serialize(serializer),
        }
    }
}

impl<'de, P: EventPayload> Deserialize<'de> for JournalEvent<P> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawEvent::deserialize(deserializer)?;
        // `custom` keeps only `Display`, and `DecodeError`'s message leaves
        // out its source, so write the whole chain into the message.
        Self::from_raw(raw).map_err(|error| serde::de::Error::custom(ErrorChain::new(&error)))
    }
}

/// A known event whose payload is not valid for its kind and schema version.
#[derive(Debug, thiserror::Error)]
#[error("invalid `{kind}` payload at schema version {schema_version}")]
pub struct DecodeError {
    /// The event's kind.
    pub kind: EventKind,
    /// The event's schema version.
    pub schema_version: u32,
    /// What was wrong with the payload.
    #[source]
    pub source: serde_json::Error,
}

/// The columns a journal row keeps beside its stored event (spec 3.2).
///
/// They are an index over the stored event, copied from it so that a store
/// can order, find, and route events without decoding them. The stored
/// event is the authority: a column that disagrees with it marks the row as
/// corrupt.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EventColumns {
    /// The session whose journal holds the event.
    pub session_id: SessionId,
    /// The event's sequence number.
    pub seq: Seq,
    /// The event's id.
    pub id: EventId,
    /// The event's kind.
    pub kind: EventKind,
    /// The schema version of the event's payload.
    pub schema_version: u32,
    /// When the event was committed.
    pub recorded_at: Timestamp,
}

impl EventColumns {
    /// The columns for `event`, copied from its envelope.
    #[must_use]
    pub fn of<T>(event: &SessionEvent<T>) -> Self {
        Self {
            session_id: event.session_id,
            seq: event.seq,
            id: event.id,
            kind: event.kind.clone(),
            schema_version: event.schema_version,
            recorded_at: event.recorded_at,
        }
    }

    /// Checks that every column equals the same field of `event`.
    ///
    /// # Errors
    ///
    /// Returns [`StoredFormError::ColumnMismatch`] for the first column that
    /// disagrees, in the order the fields are declared.
    pub fn check<T>(&self, event: &SessionEvent<T>) -> Result<(), StoredFormError> {
        let mismatch = |column: EventColumn, in_column: String, in_event: String| {
            Err(StoredFormError::ColumnMismatch {
                column,
                in_column,
                in_event,
            })
        };
        if self.session_id != event.session_id {
            return mismatch(
                EventColumn::SessionId,
                self.session_id.to_string(),
                event.session_id.to_string(),
            );
        }
        if self.seq != event.seq {
            return mismatch(
                EventColumn::Seq,
                self.seq.to_string(),
                event.seq.to_string(),
            );
        }
        if self.id != event.id {
            return mismatch(EventColumn::Id, self.id.to_string(), event.id.to_string());
        }
        if self.kind != event.kind {
            return mismatch(
                EventColumn::Kind,
                self.kind.to_string(),
                event.kind.to_string(),
            );
        }
        if self.schema_version != event.schema_version {
            return mismatch(
                EventColumn::SchemaVersion,
                self.schema_version.to_string(),
                event.schema_version.to_string(),
            );
        }
        if self.recorded_at != event.recorded_at {
            return mismatch(
                EventColumn::RecordedAt,
                self.recorded_at.as_millis().to_string(),
                event.recorded_at.as_millis().to_string(),
            );
        }
        Ok(())
    }
}

/// One of the [`EventColumns`], named in a [`StoredFormError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventColumn {
    /// [`EventColumns::session_id`].
    SessionId,
    /// [`EventColumns::seq`].
    Seq,
    /// [`EventColumns::id`].
    Id,
    /// [`EventColumns::kind`].
    Kind,
    /// [`EventColumns::schema_version`].
    SchemaVersion,
    /// [`EventColumns::recorded_at`].
    RecordedAt,
}

impl EventColumn {
    /// The column's name, which is also the envelope field it copies.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionId => "session_id",
            Self::Seq => "seq",
            Self::Id => "id",
            Self::Kind => "kind",
            Self::SchemaVersion => "schema_version",
            Self::RecordedAt => "recorded_at",
        }
    }
}

impl fmt::Display for EventColumn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A journal row as a store writes it (spec 3.2): the index columns and the
/// stored event, built from the same value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvent {
    /// The index columns, copied from the event.
    pub columns: EventColumns,
    /// The whole event, envelope and data, encoded as one JSON object.
    pub bytes: Vec<u8>,
}

/// Why a journal row could not be read (spec 3.2).
#[derive(Debug, thiserror::Error)]
pub enum StoredFormError {
    /// The stored bytes are not an event.
    #[error("corrupt row: the stored event does not read")]
    Malformed(#[source] serde_json::Error),
    /// A column disagrees with the stored event, so the row is corrupt.
    #[error(
        "corrupt row: column `{column}` holds {in_column}, but the stored event has {in_event}"
    )]
    ColumnMismatch {
        /// The column that disagrees.
        column: EventColumn,
        /// Its value in the column.
        in_column: String,
        /// Its value in the stored event.
        in_event: String,
    },
    /// The row is consistent, but its kind and schema version are ones this
    /// version reads and the payload is not valid for them.
    #[error(transparent)]
    Decode(#[from] DecodeError),
}

impl StoredFormError {
    /// True when the row disagrees with itself or does not read as an
    /// event: the row is damaged, whatever reads it. A [`Self::Decode`]
    /// error is a valid event with an invalid payload for its kind.
    #[must_use]
    pub const fn is_corrupt_row(&self) -> bool {
        matches!(self, Self::Malformed(_) | Self::ColumnMismatch { .. })
    }
}

impl RawEvent {
    /// The journal row for this event: its index columns, and the whole
    /// event encoded as one JSON object (spec 3.2).
    ///
    /// The columns and the stored event come from the same value, so they
    /// always agree.
    ///
    /// ```
    /// use verona_model::event::RawEvent;
    ///
    /// let line = r#"{"id":"evt_00000000000070008000000000000002","session_id":"ses_00000000000070008000000000000001","seq":7,"recorded_at":1765400000000,"kind":"session.renamed","schema_version":1,"actor":{"type":"user"},"caused_by":[],"data":{"title":"Fix the build"}}"#;
    /// let event: RawEvent = serde_json::from_str(line).unwrap();
    /// let row = event.to_stored().unwrap();
    /// assert_eq!(row.columns.seq.get(), 7);
    /// assert_eq!(row.columns.kind.as_str(), "session.renamed");
    /// assert_eq!(RawEvent::from_stored(&row.columns, &row.bytes).unwrap(), event);
    ///
    /// let mut wrong = row.columns.clone();
    /// wrong.seq = verona_model::id::Seq::new(8);
    /// assert!(RawEvent::from_stored(&wrong, &row.bytes).unwrap_err().is_corrupt_row());
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if the event does not serialize.
    pub fn to_stored(&self) -> Result<StoredEvent, serde_json::Error> {
        Ok(StoredEvent {
            columns: EventColumns::of(self),
            bytes: serde_json::to_vec(self)?,
        })
    }

    /// Reads a journal row back: decodes the stored event and checks that
    /// every column the caller read equals the stored event's (spec 3.2).
    ///
    /// # Errors
    ///
    /// Returns [`StoredFormError::Malformed`] if the bytes are not an event,
    /// and [`StoredFormError::ColumnMismatch`] if a column disagrees with
    /// the stored event. Either way the row is corrupt.
    pub fn from_stored(columns: &EventColumns, bytes: &[u8]) -> Result<Self, StoredFormError> {
        let event: Self = serde_json::from_slice(bytes).map_err(StoredFormError::Malformed)?;
        columns.check(&event)?;
        Ok(event)
    }
}

impl<P: EventPayload> JournalEvent<P> {
    /// The journal row for this event. See [`RawEvent::to_stored`].
    ///
    /// A typed event read at an older schema version is stored in the
    /// newest shape, as [`JournalEvent::to_raw`] writes it.
    ///
    /// # Errors
    ///
    /// Returns an error if the event does not serialize.
    pub fn to_stored(&self) -> Result<StoredEvent, serde_json::Error> {
        self.to_raw()?.to_stored()
    }

    /// Reads a journal row back, typed when this version reads its kind at
    /// its schema version. See [`RawEvent::from_stored`].
    ///
    /// # Errors
    ///
    /// Returns a corrupt-row error as [`RawEvent::from_stored`] does, or
    /// [`StoredFormError::Decode`] if the payload is not valid for its kind.
    pub fn from_stored(columns: &EventColumns, bytes: &[u8]) -> Result<Self, StoredFormError> {
        let raw = RawEvent::from_stored(columns, bytes)?;
        Ok(Self::from_raw(raw)?)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use serde_json::json;

    use super::*;

    const SES: &str = "ses_00000000000070008000000000000001";
    const EVT: &str = "evt_00000000000070008000000000000002";
    const CAUSE: &str = "evt_00000000000070008000000000000003";
    const ATT: &str = "att_00000000000070008000000000000004";
    const CMD: &str = "cmd_00000000000070008000000000000005";

    /// A stand-in for the reducer's payload enum: reads `session.created` at
    /// schema version 1 and `session.renamed` at versions 1 and 2.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    enum TestPayload {
        Renamed { title: String },
        Created {},
    }

    impl EventPayload for TestPayload {
        fn schema_version(kind: &EventKind) -> Option<u32> {
            match kind {
                EventKind::SessionCreated => Some(1),
                EventKind::SessionRenamed => Some(2),
                _ => None,
            }
        }

        fn decode(
            kind: &EventKind,
            schema_version: u32,
            data: Value,
        ) -> Result<Self, serde_json::Error> {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Created {}
            #[derive(Deserialize)]
            struct RenamedV1 {
                name: String,
            }
            #[derive(Deserialize)]
            struct RenamedV2 {
                title: String,
            }
            match (kind, schema_version) {
                (EventKind::SessionRenamed, 1) => {
                    serde_json::from_value(data).map(|v: RenamedV1| Self::Renamed { title: v.name })
                }
                (EventKind::SessionRenamed, _) => serde_json::from_value(data)
                    .map(|v: RenamedV2| Self::Renamed { title: v.title }),
                _ => serde_json::from_value(data).map(|Created {}| Self::Created {}),
            }
        }

        fn encode(&self) -> Result<Value, serde_json::Error> {
            serde_json::to_value(self)
        }
    }

    #[expect(clippy::needless_pass_by_value, reason = "reads better at call sites")]
    fn event(kind: &str, schema_version: u32, data: Value) -> Value {
        json!({
            "id": EVT,
            "session_id": SES,
            "seq": 7,
            "recorded_at": 1_765_400_000_000_i64,
            "kind": kind,
            "schema_version": schema_version,
            "actor": { "type": "user" },
            "caused_by": [{ "session_id": SES, "event_id": CAUSE }],
            "data": data,
        })
    }

    fn read(value: &Value) -> JournalEvent<TestPayload> {
        serde_json::from_value(value.clone()).unwrap()
    }

    #[test]
    fn known_event_round_trips_typed() {
        let mut value = event("session.renamed", 2, json!({ "title": "Fix the build" }));
        value["occurred_at"] = json!(1_765_399_999_000_i64);
        value["attribution"] = json!({ "attempt_id": ATT, "policy_id": "pol_review.default@3" });
        value["command_id"] = json!(CMD);
        let event = read(&value);
        let JournalEvent::Known(typed) = &event else {
            panic!("expected a typed event, got {event:?}");
        };
        assert_eq!(
            typed.data,
            TestPayload::Renamed {
                title: "Fix the build".to_owned()
            }
        );
        assert_eq!(typed.seq, Seq::new(7));
        assert_eq!(typed.event_ref().event_id.to_string(), EVT);
        assert_eq!(
            typed.attribution.as_ref().and_then(|a| a.attempt_id),
            Some(ATT.parse().unwrap())
        );
        assert_eq!(serde_json::to_value(&event).unwrap(), value);
    }

    #[test]
    fn older_schema_version_is_read() {
        let value = event("session.renamed", 1, json!({ "name": "Old form" }));
        let event = read(&value);
        let JournalEvent::Known(typed) = &event else {
            panic!("expected a typed event");
        };
        assert_eq!(
            typed.data,
            TestPayload::Renamed {
                title: "Old form".to_owned()
            }
        );

        // Written back in the newest shape, with the newest version, so the
        // copy reads back the same.
        let written = serde_json::to_value(&event).unwrap();
        assert_eq!(written["schema_version"], json!(2));
        assert_eq!(written["data"], json!({ "title": "Old form" }));
        let JournalEvent::Known(again) = read(&written) else {
            panic!("expected a typed event");
        };
        assert_eq!(again.data, typed.data);
    }

    #[test]
    fn unknown_kind_is_preserved_through_the_fallback() {
        let value = event(
            "session.archived",
            1,
            json!({ "reason": "idle", "nested": { "list": [1, 2.5, null, "x"] } }),
        );
        let event = read(&value);
        let JournalEvent::Raw(raw) = &event else {
            panic!("expected the raw fallback, got {event:?}");
        };
        assert!(!raw.kind.is_known());
        assert_eq!(raw.kind.as_str(), "session.archived");
        assert_eq!(raw.kind.family(), Some(EventFamily::Session));
        assert_eq!(serde_json::to_value(&event).unwrap(), value);

        // Through text as well as through values.
        let text = serde_json::to_string(&value).unwrap();
        let again: JournalEvent<TestPayload> = serde_json::from_str(&text).unwrap();
        let written: Value = serde_json::from_str(&serde_json::to_string(&again).unwrap()).unwrap();
        assert_eq!(written, value);
    }

    #[test]
    fn unknown_kind_in_an_unknown_family_is_preserved() {
        let value = event("telepathy.received", 3, json!(["anything"]));
        let event = read(&value);
        assert!(matches!(&event, JournalEvent::Raw(raw) if raw.kind.family().is_none()));
        assert_eq!(serde_json::to_value(&event).unwrap(), value);
    }

    #[test]
    fn newer_schema_version_is_preserved_through_the_fallback() {
        let value = event(
            "session.renamed",
            3,
            json!({ "title": { "text": "new shape" } }),
        );
        let event = read(&value);
        assert!(matches!(&event, JournalEvent::Raw(raw) if raw.kind == EventKind::SessionRenamed));
        assert_eq!(serde_json::to_value(&event).unwrap(), value);
    }

    #[test]
    fn unknown_envelope_fields_and_actors_are_preserved() {
        let mut value = event("session.created", 1, json!({}));
        value["trace"] = json!({ "span": "abc" });
        value["actor"] = json!({ "type": "oracle", "certainty": 0.5 });
        let event = read(&value);
        let JournalEvent::Known(typed) = &event else {
            panic!("expected a typed event, got {event:?}");
        };
        assert_eq!(
            typed.unknown_fields.get("trace"),
            Some(&json!({ "span": "abc" }))
        );
        assert!(matches!(typed.actor, ActorRef::Unknown(_)));
        assert_eq!(serde_json::to_value(&event).unwrap(), value);

        let raw: RawEvent = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(&raw).unwrap(), value);
    }

    #[test]
    fn invalid_payload_of_a_known_kind_is_an_error() {
        let value = event("session.created", 1, json!({ "unexpected": true }));
        let err = serde_json::from_value::<JournalEvent<TestPayload>>(value.clone()).unwrap_err();
        assert!(err.to_string().contains("session.created"), "{err}");

        let raw: RawEvent = serde_json::from_value(value).unwrap();
        let err = JournalEvent::<TestPayload>::from_raw(raw).unwrap_err();
        assert_eq!(err.kind, EventKind::SessionCreated);
        assert_eq!(err.schema_version, 1);
    }

    /// `serde::de::Error::custom` keeps only a message, so the payload's own
    /// error must be in it: a missing field or a wrong type is named once,
    /// after the layer that names the event.
    #[test]
    fn a_deserialized_invalid_payload_names_what_is_wrong() {
        for (data, detail) in [
            (json!({}), "missing field `title`"),
            (
                json!({ "title": 5 }),
                "invalid type: integer `5`, expected a string",
            ),
        ] {
            let value = event("session.renamed", 2, data);
            let err = serde_json::from_value::<JournalEvent<TestPayload>>(value).unwrap_err();
            let message = err.to_string();
            assert!(
                message.starts_with("invalid `session.renamed` payload at schema version 2: "),
                "{message}"
            );
            assert_eq!(message.matches(detail).count(), 1, "{message}");
        }
    }

    #[test]
    fn raw_and_typed_convert_both_ways() {
        let value = event("session.renamed", 2, json!({ "title": "t" }));
        let raw: RawEvent = serde_json::from_value(value.clone()).unwrap();
        let typed: SessionEvent<TestPayload> = raw.clone().decode().unwrap();
        assert_eq!(typed.to_raw().unwrap(), raw);
        assert!(raw.clone().decode::<u32>().is_err());

        let mapped = typed.map_data(|_| 5_u8);
        assert_eq!(mapped.data, 5);
        let failed: Result<SessionEvent<u8>, &str> = mapped.clone().try_map_data(|_| Err("no"));
        assert_eq!(failed.unwrap_err(), "no");
        let ok: Result<SessionEvent<u16>, &str> = mapped.try_map_data(|d| Ok(u16::from(d) * 2));
        assert_eq!(ok.unwrap().data, 10);
    }

    #[test]
    fn missing_required_envelope_fields_are_rejected() {
        for field in [
            "id",
            "session_id",
            "seq",
            "recorded_at",
            "kind",
            "schema_version",
            "actor",
            "caused_by",
            "data",
        ] {
            let mut value = event("session.created", 1, json!({}));
            value.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<RawEvent>(value).is_err(),
                "an event without `{field}` was read"
            );
        }
    }

    #[test]
    fn vocabulary_is_consistent() {
        let mut seen = HashSet::new();
        for &text in EventKind::KNOWN {
            assert!(seen.insert(text), "duplicate kind {text}");
            let kind = EventKind::parse(text);
            assert!(kind.is_known(), "{text} parsed as unknown");
            assert_eq!(kind.as_str(), text);
            assert_eq!(kind.to_string(), text);
            assert!(kind.family().is_some(), "{text} has no family");
            assert_eq!(serde_json::to_value(&kind).unwrap(), json!(text));
            assert_eq!(
                serde_json::from_value::<EventKind>(json!(text)).unwrap(),
                kind
            );
        }
        for family in EventFamily::ALL {
            assert_eq!(EventFamily::from_prefix(family.prefix()), Some(*family));
            assert!(
                EventKind::KNOWN
                    .iter()
                    .any(|k| EventKind::parse(k).family() == Some(*family)),
                "{family:?} has no kinds"
            );
        }
        assert_eq!("session.created".parse(), Ok(EventKind::SessionCreated));
        assert_eq!(EventKind::from("x"), EventKind::parse("x"));
        assert_eq!(EventKind::parse("x").family(), None);
    }

    /// Changes one column of a row.
    type Corrupt = fn(&mut EventColumns, SessionId, EventId);

    fn raw_event(value: &Value) -> RawEvent {
        serde_json::from_value(value.clone()).unwrap()
    }

    #[test]
    fn stored_form_is_the_whole_event_as_one_object() {
        let mut value = event(
            "session.archived",
            1,
            json!({ "reason": "idle", "nested": [1, 2.5, null] }),
        );
        value["occurred_at"] = json!(1_765_399_999_000_i64);
        value["envelope_v2"] = json!({ "trace": "abc" });
        let raw = raw_event(&value);

        let row = raw.to_stored().unwrap();
        assert_eq!(row.columns, EventColumns::of(&raw));
        assert_eq!(row.columns.session_id.to_string(), SES);
        assert_eq!(row.columns.id.to_string(), EVT);
        assert_eq!(row.columns.seq, Seq::new(7));
        assert_eq!(row.columns.kind, EventKind::parse("session.archived"));
        assert_eq!(row.columns.schema_version, 1);
        assert_eq!(
            row.columns.recorded_at,
            Timestamp::from_millis(1_765_400_000_000)
        );

        // The stored bytes are the event itself, envelope and data together,
        // unknown envelope fields included: exporting needs no reassembly.
        let stored: Value = serde_json::from_slice(&row.bytes).unwrap();
        assert_eq!(stored, value);

        let back = RawEvent::from_stored(&row.columns, &row.bytes).unwrap();
        assert_eq!(back, raw);
    }

    #[test]
    fn a_row_whose_columns_disagree_with_its_event_is_corrupt() {
        let raw = raw_event(&event("session.renamed", 2, json!({ "title": "T" })));
        let row = raw.to_stored().unwrap();

        let other_session: SessionId = "ses_00000000000070008000000000000009".parse().unwrap();
        let other_event: EventId = "evt_00000000000070008000000000000009".parse().unwrap();
        let cases: [(EventColumn, Corrupt); 6] = [
            (EventColumn::SessionId, |c, s, _| c.session_id = s),
            (EventColumn::Seq, |c, _, _| c.seq = Seq::new(8)),
            (EventColumn::Id, |c, _, e| c.id = e),
            (EventColumn::Kind, |c, _, _| {
                c.kind = EventKind::SessionCreated;
            }),
            (EventColumn::SchemaVersion, |c, _, _| c.schema_version = 1),
            (EventColumn::RecordedAt, |c, _, _| {
                c.recorded_at = Timestamp::from_millis(1);
            }),
        ];
        for (column, corrupt) in cases {
            let mut columns = row.columns.clone();
            corrupt(&mut columns, other_session, other_event);
            let error = RawEvent::from_stored(&columns, &row.bytes).unwrap_err();
            assert!(error.is_corrupt_row(), "{column}: {error}");
            match &error {
                StoredFormError::ColumnMismatch { column: found, .. } => {
                    assert_eq!(*found, column);
                }
                other => panic!("expected a column mismatch, got {other:?}"),
            }
            assert!(error.to_string().contains(column.as_str()), "{error}");
            assert!(JournalEvent::<TestPayload>::from_stored(&columns, &row.bytes).is_err());
        }

        let error = RawEvent::from_stored(&row.columns, b"{\"id\": 1}").unwrap_err();
        assert!(matches!(error, StoredFormError::Malformed(_)));
        assert!(error.is_corrupt_row());
    }

    #[test]
    fn typed_events_store_and_read_back() {
        let value = event("session.renamed", 1, json!({ "name": "Old form" }));
        let typed = read(&value);
        let row = typed.to_stored().unwrap();
        // Stored in the newest shape, and the columns say so.
        assert_eq!(row.columns.schema_version, 2);
        let back = JournalEvent::<TestPayload>::from_stored(&row.columns, &row.bytes).unwrap();
        let JournalEvent::Known(back) = back else {
            panic!("expected a typed event");
        };
        assert_eq!(
            back.data,
            TestPayload::Renamed {
                title: "Old form".to_owned()
            }
        );

        // A consistent row with an invalid payload is a decode error, not a
        // corrupt row.
        let bad = raw_event(&event("session.renamed", 2, json!({ "title": 5 })));
        let row = bad.to_stored().unwrap();
        let error = JournalEvent::<TestPayload>::from_stored(&row.columns, &row.bytes).unwrap_err();
        assert!(matches!(error, StoredFormError::Decode(_)));
        assert!(!error.is_corrupt_row());
    }
}
