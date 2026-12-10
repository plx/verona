//! Context entries and retention classes (spec 4.1, 4.2, 4.5, 4.6). Owned by
//! #86.
//!
//! A context entry is one occurrence of content or structure in a context.
//! Entries form a tree per epoch: every entry has exactly one parent, which is
//! `None` for the first entry of its epoch, and a context is the path from the
//! epoch's root to a selected head (spec 4.2). Entries never move and are
//! never edited. To show the same content at a different position, a new
//! entry references the same content object and lists the original in
//! `derived_from`; such an entry is a *copy*.
//!
//! # Provider-bound content
//!
//! Whether a block is provider-bound is a property of the content, recorded by
//! `verona_content::block`, not of the entry. The entry contributes the two
//! facts the replay rule needs (spec 4.5): its epoch, and whether it is a copy
//! ([`EntryBase::is_copy`]). A copy never replays bound content.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::id::{AttemptId, EntryId, EpochId, ObjectRef, OutcomeId, ProjectionId, ProtocolGroupId};
use crate::refs::{EntryRef, EventRef, SourceRef};

/// The fields every context entry has (spec 4.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryBase {
    /// This entry's identity. Unique within any one revision.
    pub id: EntryId,
    /// The epoch whose entry tree holds this entry.
    pub epoch_id: EpochId,
    /// The entry this one was created after. `None` for the first entry of
    /// its epoch (spec 4.2).
    pub parent: Option<EntryId>,
    /// How long the entry stays in the live context (spec 4.6).
    pub retention: Retention,
    /// The entries this one copies. Empty for an original entry (spec 4.2).
    pub derived_from: Vec<EntryRef>,
    /// The event whose transition created the entry.
    pub defined_by: EventRef,
}

impl EntryBase {
    /// Whether this entry is the first of its epoch: the root of the epoch's
    /// entry tree.
    #[must_use]
    pub const fn is_root(&self) -> bool {
        self.parent.is_none()
    }

    /// Whether this entry is a copy of other entries (spec 4.2). A copy never
    /// replays provider-bound content (spec 4.5).
    #[must_use]
    pub fn is_copy(&self) -> bool {
        !self.derived_from.is_empty()
    }
}

/// One occurrence of content or structure in a context (spec 4.1).
///
/// The JSON form is the [`EntryBase`] fields and the [`EntryBody`] fields side
/// by side in one object, with the body's `kind` tag, as the spec writes
/// `EntryBase & (...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextEntry {
    /// The fields every entry has.
    #[serde(flatten)]
    pub base: EntryBase,
    /// What kind of entry this is, and its kind-specific fields.
    #[serde(flatten)]
    pub body: EntryBody,
}

impl ContextEntry {
    /// The entry's identity.
    #[must_use]
    pub const fn id(&self) -> EntryId {
        self.base.id
    }

    /// The entry's kind, as written in its `kind` tag.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        self.body.kind()
    }
}

/// The kind of a context entry and its kind-specific fields (spec 4.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntryBody {
    /// Model-visible content: text, multimodal content, structured tool
    /// observations, or a bundle of native provider blocks.
    Content {
        /// The immutable content object. The same object may be referenced
        /// by more than one entry.
        content_ref: ObjectRef,
        /// Where the content came from. A carried copy keeps the original
        /// event here, so a client can show both positions (spec 4.6).
        source_refs: Vec<SourceRef>,
        /// The attempt that produced the content, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_attempt_id: Option<AttemptId>,
        /// The protocol group the content belongs to, such as a tool call
        /// and its results, which a legal cut must not divide (spec 4.4).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol_group_id: Option<ProtocolGroupId>,
    },
    /// Adds or removes a tool, manual, skill, or rule (spec 11).
    Capability {
        /// Whether the capability is added or removed.
        action: CapabilityAction,
        /// The capability.
        capability_ref: ObjectRef,
    },
    /// Opens an attempt. Host-controlled structure with no model-visible
    /// tokens by default.
    ScopeOpen {
        /// The attempt that opens.
        attempt_id: AttemptId,
    },
    /// Replaces the top attempt with a successor in place (spec 4.7, 8.4).
    /// Host-controlled structure with no model-visible tokens by default.
    ScopeSuccession {
        /// The attempt being replaced. It must be on the derived stack.
        from_attempt_id: AttemptId,
        /// The attempt that replaces it.
        to_attempt_id: AttemptId,
    },
    /// Shows one projection of a closed attempt's outcome in place of the
    /// attempt's region (spec 9).
    ScopeResult {
        /// The closed attempt this result stands for.
        represented_attempt_id: AttemptId,
        /// The attempt's outcome.
        outcome_id: OutcomeId,
        /// The projection of the outcome that is shown.
        projection_id: ProjectionId,
    },
}

impl EntryBody {
    /// The kind, as written in the `kind` tag.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Content { .. } => "content",
            Self::Capability { .. } => "capability",
            Self::ScopeOpen { .. } => "scope_open",
            Self::ScopeSuccession { .. } => "scope_succession",
            Self::ScopeResult { .. } => "scope_result",
        }
    }

    /// Whether this is host-controlled scope structure: an opening or a
    /// succession marker. The model can request a scope operation, but it
    /// cannot create these by writing text that resembles one (spec 4.1).
    #[must_use]
    pub const fn is_scope_marker(&self) -> bool {
        matches!(self, Self::ScopeOpen { .. } | Self::ScopeSuccession { .. })
    }
}

/// Whether a capability entry adds or removes its capability (spec 4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityAction {
    /// The capability becomes available from this entry on.
    Add,
    /// The capability is no longer available from this entry on.
    Remove,
}

/// How long an entry stays in the live context (spec 4.6).
///
/// Most entries belong to the work around them and leave when that region is
/// folded or rewound. An anchored entry must be carried, or given a recorded
/// disposition, while its anchor is open. A rederivable entry may leave,
/// because its trigger will add it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(tag = "class", rename_all = "snake_case")]
pub enum Retention {
    /// Leaves with its region. The default, and the default for everything
    /// the session's own model loop produces.
    #[default]
    Region,
    /// Carried, or given a disposition, while the anchor is open. The default
    /// for entries from outside the model loop: user messages, messages from
    /// other agents, and harness notices, which are anchored to the session.
    Anchored {
        /// What must close before the entry may leave without a carry or a
        /// disposition.
        anchor: Anchor,
    },
    /// May leave. Added again when its trigger fires. Whether it is already
    /// present is tested against the live context, never against history.
    Rederivable {
        /// The trigger that adds the entry again.
        trigger_ref: ObjectRef,
    },
}

impl Retention {
    /// Anchored to the session: the common case of anchored retention.
    pub const SESSION: Self = Self::Anchored {
        anchor: Anchor::Session,
    };

    /// Anchored to an open attempt.
    #[must_use]
    pub const fn anchored_to(attempt: AttemptId) -> Self {
        Self::Anchored {
            anchor: Anchor::Attempt(attempt),
        }
    }

    /// The anchor, if the entry is anchored.
    #[must_use]
    pub const fn anchor(&self) -> Option<Anchor> {
        match self {
            Self::Anchored { anchor } => Some(*anchor),
            Self::Region | Self::Rederivable { .. } => None,
        }
    }
}

/// What an anchored entry is anchored to (spec 4.6).
///
/// The JSON form is the string `"session"` or an attempt id, as the spec
/// writes `"session" | AttemptId`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Anchor {
    /// The session. The entry is carried for the rest of the session.
    Session,
    /// An open attempt, possibly above the one the entry landed in. The
    /// entry is carried while the attempt is open and leaves with its region.
    Attempt(AttemptId),
}

impl Anchor {
    const SESSION: &'static str = "session";
}

impl fmt::Display for Anchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session => f.write_str(Self::SESSION),
            Self::Attempt(attempt) => fmt::Display::fmt(attempt, f),
        }
    }
}

impl fmt::Debug for Anchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Serialize for Anchor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Anchor {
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

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const SES: &str = "ses_00000000000070008000000000000001";
    const EVT: &str = "evt_00000000000070008000000000000002";
    const EPO: &str = "epo_00000000000070008000000000000003";
    const ENT: &str = "ent_00000000000070008000000000000004";
    const ENT_PARENT: &str = "ent_00000000000070008000000000000005";
    const ATT: &str = "att_00000000000070008000000000000006";
    const ATT_NEXT: &str = "att_00000000000070008000000000000007";
    const OUT: &str = "out_00000000000070008000000000000008";
    const PRJ: &str = "prj_00000000000070008000000000000009";

    fn digest(bytes: &[u8]) -> String {
        ObjectRef::of(bytes).to_string()
    }

    /// An entry's JSON form with the given body fields.
    fn entry(body: &Value) -> Value {
        let mut value = json!({
            "id": ENT,
            "epoch_id": EPO,
            "parent": ENT_PARENT,
            "retention": { "class": "region" },
            "derived_from": [],
            "defined_by": { "session_id": SES, "event_id": EVT },
        });
        for (k, v) in body.as_object().unwrap() {
            value[k] = v.clone();
        }
        value
    }

    fn round_trip(value: &Value) -> ContextEntry {
        let entry: ContextEntry = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(&serde_json::to_value(&entry).unwrap(), value);
        entry
    }

    #[test]
    fn every_entry_kind_round_trips() {
        let bodies = [
            json!({
                "kind": "content",
                "content_ref": digest(b"hello"),
                "source_refs": [
                    { "type": "event", "event": { "session_id": SES, "event_id": EVT } },
                ],
                "origin_attempt_id": ATT,
            }),
            json!({ "kind": "content", "content_ref": digest(b"bare"), "source_refs": [] }),
            json!({ "kind": "capability", "action": "add", "capability_ref": digest(b"tool") }),
            json!({ "kind": "capability", "action": "remove", "capability_ref": digest(b"tool") }),
            json!({ "kind": "scope_open", "attempt_id": ATT }),
            json!({
                "kind": "scope_succession",
                "from_attempt_id": ATT,
                "to_attempt_id": ATT_NEXT,
            }),
            json!({
                "kind": "scope_result",
                "represented_attempt_id": ATT,
                "outcome_id": OUT,
                "projection_id": PRJ,
            }),
        ];
        for body in &bodies {
            let entry = round_trip(&entry(body));
            assert_eq!(entry.kind(), body["kind"].as_str().unwrap());
            assert_eq!(entry.id().to_string(), ENT);
        }
    }

    #[test]
    fn scope_markers_are_structure() {
        let open = round_trip(&entry(&json!({ "kind": "scope_open", "attempt_id": ATT })));
        assert!(open.body.is_scope_marker());
        let content = round_trip(&entry(
            &json!({ "kind": "content", "content_ref": digest(b"x"), "source_refs": [] }),
        ));
        assert!(!content.body.is_scope_marker());
    }

    #[test]
    fn root_and_copy() {
        let mut value = entry(&json!({ "kind": "scope_open", "attempt_id": ATT }));
        value["parent"] = Value::Null;
        value["derived_from"] = json!([{ "session_id": SES, "entry_id": ENT_PARENT }]);
        let copy = round_trip(&value);
        assert!(copy.base.is_root());
        assert!(copy.base.is_copy());

        let original = round_trip(&entry(&json!({ "kind": "scope_open", "attempt_id": ATT })));
        assert!(!original.base.is_root());
        assert!(!original.base.is_copy());
    }

    #[test]
    fn retention_classes_round_trip() {
        for (value, expected) in [
            (json!({ "class": "region" }), Retention::Region),
            (
                json!({ "class": "anchored", "anchor": "session" }),
                Retention::SESSION,
            ),
            (
                json!({ "class": "anchored", "anchor": ATT }),
                Retention::anchored_to(ATT.parse().unwrap()),
            ),
            (
                json!({ "class": "rederivable", "trigger_ref": digest(b"rule") }),
                Retention::Rederivable {
                    trigger_ref: ObjectRef::of(b"rule"),
                },
            ),
        ] {
            let retention: Retention = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(retention, expected);
            assert_eq!(serde_json::to_value(retention).unwrap(), value);
        }
        assert_eq!(Retention::default(), Retention::Region);
        assert_eq!(Retention::SESSION.anchor(), Some(Anchor::Session));
        assert_eq!(Retention::Region.anchor(), None);
    }

    #[test]
    fn bad_retention_is_rejected() {
        for value in [
            json!({ "class": "anchored", "anchor": "scp_00000000000070008000000000000006" }),
            json!({ "class": "anchored", "anchor": "Session" }),
            json!({ "class": "anchored" }),
            json!({ "class": "forever" }),
        ] {
            assert!(
                serde_json::from_value::<Retention>(value.clone()).is_err(),
                "{value} parsed"
            );
        }
    }

    #[test]
    fn unknown_entry_kind_is_rejected() {
        let value = entry(&json!({ "kind": "overlay", "content_ref": digest(b"x") }));
        assert!(serde_json::from_value::<ContextEntry>(value).is_err());
    }
}
