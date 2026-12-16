//! Shared reference types for the model records. Owned by #353.
//!
//! Records throughout the spec point at events, entries, actors, and
//! sources. Spec 3.2 declares the reference types once, and this module is
//! their one definition in code. The record modules use these types and do
//! not define their own.
//!
//! | Type | Points at |
//! | --- | --- |
//! | [`Timestamp`] | A moment, for display and diagnosis only |
//! | [`EventRef`] | An event in some session's journal |
//! | [`EntryRef`] | A context entry in some session |
//! | [`NoteRef`] | A note in some session |
//! | [`ExportRef`] | A durable artifact or runtime capability an outcome exports |
//! | [`ActorRef`] | Who did something: the user, a model, the harness, and so on |
//! | [`SourceRef`] | What a piece of content or a record was derived from |
//!
//! # Open sets
//!
//! [`ActorRef`] and [`SourceRef`] are open sets. A journal written by a newer
//! version may hold a variant this version does not know. Such a variant is
//! read into `Unknown` and written back with every field it had, the same way
//! an event of an unknown kind is kept:
//!
//! ```
//! use verona_model::refs::ActorRef;
//!
//! let written = serde_json::json!({"type": "scheduler", "job": "nightly"});
//! let actor: ActorRef = serde_json::from_value(written.clone()).unwrap();
//! assert!(matches!(&actor, ActorRef::Unknown(u) if u.type_name() == "scheduler"));
//! assert_eq!(serde_json::to_value(&actor).unwrap(), written);
//! ```
//!
//! A known variant that is malformed is an error, not an unknown variant:
//!
//! ```
//! use verona_model::refs::ActorRef;
//!
//! // `command` requires `template_ref`.
//! assert!(serde_json::from_str::<ActorRef>(r#"{"type":"command"}"#).is_err());
//! ```

#![expect(
    clippy::same_name_method,
    reason = "serde's remote = \"Self\" derive gives ActorRef and SourceRef inherent serialize and deserialize methods, which their trait impls wrap to keep unknown variants; the derive emits them outside any item an attribute here could mark"
)]

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::id::{
    EntryId, EventId, ExportId, InvocationId, MessageId, NoteId, ObjectRef, OperationId, SessionId,
};

/// A moment in time, as milliseconds since the Unix epoch in UTC (spec 3.2).
///
/// Timestamps help with display, duration, and diagnosis. They never decide
/// event order or context membership (spec 2); the session sequence number
/// does that.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(i64);

impl Timestamp {
    /// Builds a timestamp from milliseconds since the Unix epoch.
    #[must_use]
    pub const fn from_millis(millis: i64) -> Self {
        Self(millis)
    }

    /// Milliseconds since the Unix epoch.
    #[must_use]
    pub const fn as_millis(self) -> i64 {
        self.0
    }
}

/// A reference to an event in a session's journal (spec 3.2).
///
/// Every record names the event that defined it with one of these, and the
/// envelope's `caused_by` is a list of them. The session is part of the
/// reference because a cause can sit in another session's journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EventRef {
    /// The session whose journal holds the event.
    pub session_id: SessionId,
    /// The event.
    pub event_id: EventId,
}

/// A reference to a context entry (spec 3.2, 4.1).
///
/// The session is part of the reference because a copy can derive from an
/// entry in a predecessor session (spec 10.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EntryRef {
    /// The session whose journal defines the entry.
    pub session_id: SessionId,
    /// The entry.
    pub entry_id: EntryId,
}

/// A reference to a note (spec 3.2, 9.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NoteRef {
    /// The session whose journal defines the note.
    pub session_id: SessionId,
    /// The note.
    pub note_id: NoteId,
}

/// A durable artifact or defined runtime capability that an outcome exports
/// (spec 3.2, 9.5).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExportRef {
    /// The export's identity.
    pub id: ExportId,
    /// What kind of thing is exported, such as `script`, `tool_manifest`,
    /// `dataset`, or `runtime_object`. An open set.
    pub kind: String,
    /// The descriptor, which states the export's dependencies and lifetime.
    pub descriptor_ref: ObjectRef,
}

impl ExportRef {
    /// Session-owned, private decision evidence (#255). Only the harness can
    /// produce these records. A model can pick any open export kind, so the
    /// kind alone does not establish provenance.
    pub const DECISION_DATASET: &'static str = "verona.decision.v1";
}

/// A variant of an open set that this version does not know (spec 3.2).
///
/// It keeps the whole JSON object it was read from and writes the same
/// fields and values back. Key order is not part of the object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownVariant {
    type_name: String,
    value: Value,
}

impl UnknownVariant {
    /// The value of the object's `type` field.
    #[must_use]
    pub fn type_name(&self) -> &str {
        &self.type_name
    }

    /// The whole object as it was read, including its `type` field.
    #[must_use]
    pub fn as_value(&self) -> &Value {
        &self.value
    }
}

/// Splits a value of an open set into a known variant's JSON or an
/// [`UnknownVariant`], by its `type` field.
fn split_open_set<E: serde::de::Error>(
    value: Value,
    known: &[&str],
    what: &'static str,
) -> Result<Result<Value, UnknownVariant>, E> {
    let Some(type_name) = value
        .as_object()
        .and_then(|object| object.get("type"))
        .and_then(Value::as_str)
    else {
        return Err(E::custom(format_args!(
            "expected {what} as an object with a string `type` field"
        )));
    };
    if known.contains(&type_name) {
        Ok(Ok(value))
    } else {
        Ok(Err(UnknownVariant {
            type_name: type_name.to_owned(),
            value,
        }))
    }
}

/// Who did something (spec 3.2).
///
/// The event envelope names the actor behind every event, and records name
/// who set a goal, made a proposal, decided a verdict, resolved a signal,
/// authored a projection, checked a contract, or gave a grant.
///
/// A policy that made or informed a decision is named by the `policy_id`
/// beside the actor, not inside it.
///
/// This is an open set. See the [module docs](self#open-sets).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
pub enum ActorRef {
    /// The person using the harness.
    User,
    /// The session's model, or a reviewing model.
    Model {
        /// The inference that produced the action, when there is one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invocation_id: Option<InvocationId>,
    },
    /// The engine, or a host rule it applies.
    Harness,
    /// A command or other template (spec 11.4).
    Command {
        /// The template.
        template_ref: ObjectRef,
    },
    /// Another session: a parent, a child, or a peer.
    Session {
        /// That session.
        session_id: SessionId,
    },
    /// A hook, a client, or another outside party.
    External {
        /// A name for the party, chosen by whoever records it.
        name: String,
    },
    /// A variant from a newer version, kept as it was read.
    #[serde(skip)]
    Unknown(UnknownVariant),
}

impl ActorRef {
    /// The `type` values this version knows.
    const KNOWN: &'static [&'static str] =
        &["user", "model", "harness", "command", "session", "external"];
}

impl Serialize for ActorRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unknown(unknown) => unknown.value.serialize(serializer),
            known => Self::serialize(known, serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ActorRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        match split_open_set(value, Self::KNOWN, "an actor")? {
            Ok(known) => Self::deserialize(known).map_err(D::Error::custom),
            Err(unknown) => Ok(Self::Unknown(unknown)),
        }
    }
}

/// What a piece of content or a record was derived from (spec 3.2).
///
/// Content entries, outcomes, notes, applied configuration, and invocation
/// inputs all carry source references, so a reader can follow any of them
/// back to the events and objects it came from.
///
/// This is an open set. See the [module docs](self#open-sets).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
pub enum SourceRef {
    /// A journal event, such as received model output or a received message.
    Event {
        /// The event.
        event: EventRef,
    },
    /// A context entry.
    Entry {
        /// The entry.
        entry: EntryRef,
    },
    /// An immutable content object.
    Object {
        /// The object.
        object: ObjectRef,
    },
    /// A tool call, script, background job, or other execution.
    Operation {
        /// The operation.
        operation_id: OperationId,
    },
    /// A user, client, or cross-session message.
    Message {
        /// The message.
        message_id: MessageId,
    },
    /// A model inference.
    Invocation {
        /// The invocation.
        invocation_id: InvocationId,
    },
    /// A whole session, such as a predecessor session.
    Session {
        /// The session.
        session_id: SessionId,
    },
    /// Something outside the journal: a file path, URL, or command.
    External {
        /// Where it was read from.
        locator: String,
        /// The digest of what was read, when it was captured.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<ObjectRef>,
    },
    /// A variant from a newer version, kept as it was read.
    #[serde(skip)]
    Unknown(UnknownVariant),
}

impl SourceRef {
    /// The `type` values this version knows.
    const KNOWN: &'static [&'static str] = &[
        "event",
        "entry",
        "object",
        "operation",
        "message",
        "invocation",
        "session",
        "external",
    ];
}

impl Serialize for SourceRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unknown(unknown) => unknown.value.serialize(serializer),
            known => Self::serialize(known, serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SourceRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        match split_open_set(value, Self::KNOWN, "a source")? {
            Ok(known) => Self::deserialize(known).map_err(D::Error::custom),
            Err(unknown) => Ok(Self::Unknown(unknown)),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::de::DeserializeOwned;
    use serde_json::json;

    use super::*;
    use crate::id::{IdGen, SequentialIdGen};

    /// Checks that `value` serializes to `expected` and reads back equal.
    fn round_trip<T>(value: &T, expected: &Value)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        assert_eq!(&serde_json::to_value(value).unwrap(), expected);
        assert_eq!(
            &serde_json::from_value::<T>(expected.clone()).unwrap(),
            value
        );
    }

    #[test]
    fn timestamp_is_a_bare_number() {
        let at = Timestamp::from_millis(1_765_000_000_000);
        assert_eq!(at.as_millis(), 1_765_000_000_000);
        round_trip(&at, &json!(1_765_000_000_000_i64));
        assert!(Timestamp::from_millis(1) < Timestamp::from_millis(2));
    }

    #[test]
    fn plain_references_round_trip() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();

        let event_id: EventId = ids.next_id();
        round_trip(
            &EventRef {
                session_id,
                event_id,
            },
            &json!({"session_id": session_id.to_string(), "event_id": event_id.to_string()}),
        );

        let entry_id: EntryId = ids.next_id();
        round_trip(
            &EntryRef {
                session_id,
                entry_id,
            },
            &json!({"session_id": session_id.to_string(), "entry_id": entry_id.to_string()}),
        );

        let note_id: NoteId = ids.next_id();
        round_trip(
            &NoteRef {
                session_id,
                note_id,
            },
            &json!({"session_id": session_id.to_string(), "note_id": note_id.to_string()}),
        );

        let id: ExportId = ids.next_id();
        let descriptor_ref = ObjectRef::from_digest([7; 32]);
        round_trip(
            &ExportRef {
                id,
                kind: "script".to_owned(),
                descriptor_ref,
            },
            &json!({
                "id": id.to_string(),
                "kind": "script",
                "descriptor_ref": descriptor_ref.to_string(),
            }),
        );
    }

    #[test]
    fn every_known_actor_round_trips() {
        let ids = SequentialIdGen::new();
        let invocation_id: InvocationId = ids.next_id();
        let session_id: SessionId = ids.next_id();
        let template_ref = ObjectRef::from_digest([1; 32]);

        let cases = [
            (ActorRef::User, json!({"type": "user"})),
            (
                ActorRef::Model {
                    invocation_id: Some(invocation_id),
                },
                json!({"type": "model", "invocation_id": invocation_id.to_string()}),
            ),
            (
                ActorRef::Model {
                    invocation_id: None,
                },
                json!({"type": "model"}),
            ),
            (ActorRef::Harness, json!({"type": "harness"})),
            (
                ActorRef::Command { template_ref },
                json!({"type": "command", "template_ref": template_ref.to_string()}),
            ),
            (
                ActorRef::Session { session_id },
                json!({"type": "session", "session_id": session_id.to_string()}),
            ),
            (
                ActorRef::External {
                    name: "pre-commit hook".to_owned(),
                },
                json!({"type": "external", "name": "pre-commit hook"}),
            ),
        ];
        let mut seen = std::collections::BTreeSet::new();
        for (actor, expected) in &cases {
            round_trip(actor, expected);
            let type_name = expected["type"].as_str().unwrap();
            assert!(ActorRef::KNOWN.contains(&type_name), "{type_name}");
            seen.insert(type_name);
        }
        // Every name in KNOWN has a case above, so the list and the enum
        // cannot drift apart unnoticed.
        assert_eq!(seen.len(), ActorRef::KNOWN.len());
    }

    #[test]
    fn every_known_source_round_trips() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        let event_id: EventId = ids.next_id();
        let entry_id: EntryId = ids.next_id();
        let operation_id: OperationId = ids.next_id();
        let message_id: MessageId = ids.next_id();
        let invocation_id: InvocationId = ids.next_id();
        let object = ObjectRef::from_digest([2; 32]);

        let cases = [
            (
                SourceRef::Event {
                    event: EventRef {
                        session_id,
                        event_id,
                    },
                },
                json!({"type": "event", "event": {
                    "session_id": session_id.to_string(),
                    "event_id": event_id.to_string(),
                }}),
            ),
            (
                SourceRef::Entry {
                    entry: EntryRef {
                        session_id,
                        entry_id,
                    },
                },
                json!({"type": "entry", "entry": {
                    "session_id": session_id.to_string(),
                    "entry_id": entry_id.to_string(),
                }}),
            ),
            (
                SourceRef::Object { object },
                json!({"type": "object", "object": object.to_string()}),
            ),
            (
                SourceRef::Operation { operation_id },
                json!({"type": "operation", "operation_id": operation_id.to_string()}),
            ),
            (
                SourceRef::Message { message_id },
                json!({"type": "message", "message_id": message_id.to_string()}),
            ),
            (
                SourceRef::Invocation { invocation_id },
                json!({"type": "invocation", "invocation_id": invocation_id.to_string()}),
            ),
            (
                SourceRef::Session { session_id },
                json!({"type": "session", "session_id": session_id.to_string()}),
            ),
            (
                SourceRef::External {
                    locator: "AGENTS.md".to_owned(),
                    digest: Some(object),
                },
                json!({"type": "external", "locator": "AGENTS.md", "digest": object.to_string()}),
            ),
            (
                SourceRef::External {
                    locator: "https://example.com/doc".to_owned(),
                    digest: None,
                },
                json!({"type": "external", "locator": "https://example.com/doc"}),
            ),
        ];
        let mut seen = std::collections::BTreeSet::new();
        for (source, expected) in &cases {
            round_trip(source, expected);
            let type_name = expected["type"].as_str().unwrap();
            assert!(SourceRef::KNOWN.contains(&type_name), "{type_name}");
            seen.insert(type_name);
        }
        assert_eq!(seen.len(), SourceRef::KNOWN.len());
    }

    #[test]
    fn an_unknown_variant_is_preserved() {
        let actor = json!({"type": "scheduler", "job": "nightly", "nested": {"n": [1, 2]}});
        let read: ActorRef = serde_json::from_value(actor.clone()).unwrap();
        let ActorRef::Unknown(unknown) = &read else {
            panic!("expected an unknown variant, got {read:?}");
        };
        assert_eq!(unknown.type_name(), "scheduler");
        assert_eq!(unknown.as_value(), &actor);
        assert_eq!(serde_json::to_value(&read).unwrap(), actor);

        let source = json!({"type": "workspace", "ref": "abc"});
        let read: SourceRef = serde_json::from_value(source.clone()).unwrap();
        assert!(matches!(&read, SourceRef::Unknown(u) if u.type_name() == "workspace"));
        assert_eq!(serde_json::to_value(&read).unwrap(), source);
    }

    #[test]
    fn a_malformed_known_variant_is_an_error() {
        for bad in [
            json!({"type": "command"}),
            json!({"type": "session", "session_id": "not-an-id"}),
            json!({"type": "external"}),
        ] {
            assert!(
                serde_json::from_value::<ActorRef>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        for bad in [
            json!({"type": "event"}),
            json!({"type": "object", "object": "sha256:00"}),
            json!({"type": "external", "digest": null}),
        ] {
            assert!(
                serde_json::from_value::<SourceRef>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_value_without_a_type_is_an_error() {
        for bad in [
            json!("user"),
            json!({}),
            json!({"type": 3}),
            json!(null),
            json!([{"type": "user"}]),
        ] {
            assert!(
                serde_json::from_value::<ActorRef>(bad.clone()).is_err(),
                "{bad}"
            );
            assert!(
                serde_json::from_value::<SourceRef>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }
}
