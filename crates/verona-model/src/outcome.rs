//! Outcomes, projections, the fold ladder's rungs, notes, and exports
//! (spec 9.1, 9.2, 9.5). Owned by #87.
//!
//! An [`Outcome`] is the full record of what an attempt produced. A
//! `scope_result` entry shows one [`Projection`] of it, at one [`Rung`] of
//! the ladder. Coarsening a result means showing a different rung, not
//! summarizing the current one (spec 9.2). [`Note`]s describe reusable
//! discoveries and are indexed by their own identity. Exports are
//! [`ExportRef`]s, declared with the other shared references in
//! [`crate::refs`].
//!
//! Outcomes are immutable once recorded. A rendering produced later is a
//! new projection, and a note added after closure is a new linked record
//! (spec 9.5).

use std::borrow::Cow;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::id::{AttemptId, NoteId, ObjectRef, OutcomeId, ProjectionId, SignalId};
use crate::refs::{ActorRef, EntryRef, EventRef, ExportRef, NoteRef, SourceRef};

/// A level of detail on the fold ladder (spec 9.2).
///
/// Rungs are an open set of strings. A value this version does not know is
/// kept as it is. The associated constants are the four named rungs,
/// ordered from detailed to coarse in [`Rung::LADDER`].
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Rung(Cow<'static, str>);

impl Rung {
    /// The path that worked, as it happened, with the dead ends reduced to
    /// stated facts (spec 9.3).
    pub const TRACE: Self = Self(Cow::Borrowed("trace"));
    /// The result and the decisions the parent needs.
    pub const RESULT: Self = Self(Cow::Borrowed("result"));
    /// One line.
    pub const HEADLINE: Self = Self(Cow::Borrowed("headline"));
    /// That the work exists, and what can be retrieved from its archive.
    pub const STUB: Self = Self(Cow::Borrowed("stub"));

    /// The named rungs, from detailed to coarse.
    pub const LADDER: [Self; 4] = [Self::TRACE, Self::RESULT, Self::HEADLINE, Self::STUB];

    /// A rung with this name. Any string is accepted.
    #[must_use]
    pub fn new(rung: impl Into<String>) -> Self {
        Self(Cow::Owned(rung.into()))
    }

    /// The rung's name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The rung's position in [`Rung::LADDER`], where 0 is the most
    /// detailed, or `None` for a rung this version does not know.
    #[must_use]
    pub fn ladder_position(&self) -> Option<usize> {
        Self::LADDER.iter().position(|rung| rung == self)
    }
}

impl fmt::Debug for Rung {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for Rung {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for Rung {
    fn from(rung: &str) -> Self {
        Self::new(rung)
    }
}

impl From<String> for Rung {
    fn from(rung: String) -> Self {
        Self::new(rung)
    }
}

/// What a projection left out, so the lowered result can say so (spec 9.3,
/// "Leave a visible seam").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Elided {
    /// Entries removed.
    pub entries: u64,
    /// Failed operations removed.
    pub failed_operations: u64,
}

/// One rendering of an outcome at a given level of detail (spec 9.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Projection {
    /// The projection's id.
    pub id: ProjectionId,
    /// The rung this projection sits on.
    pub rung: Rung,
    /// Authored or rendered content, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_ref: Option<ObjectRef>,
    /// Trace rung: entries that really occurred, entered as copies
    /// (spec 9.3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_entries: Vec<EntryRef>,
    /// Trace rung: what did not work, and why (spec 9.3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stated_facts: Vec<NoteRef>,
    /// What was left out.
    pub elided: Elided,
    /// Who authored the projection. For a forced closure, the host
    /// (spec 9.4).
    pub authored_by: ActorRef,
    /// Whether it was authored with the full body in view. A projection
    /// written from another projection is not first-hand (spec 9.2).
    pub first_hand: bool,
    /// The event that recorded the projection.
    pub defined_by: EventRef,
}

/// Whether an outcome met its scope's contract (spec 9.1, 9.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContractResult {
    /// The contract was met.
    Met,
    /// The contract was not met.
    Unmet,
    /// The contract was waived.
    Waived,
}

/// The record of checking an outcome against its contract (spec 9.1, 9.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractCheck {
    /// The contract checked.
    pub contract_ref: ObjectRef,
    /// The result, including a waiver.
    pub result: ContractResult,
    /// Who checked it, or who granted the waiver.
    pub checked_by: ActorRef,
}

/// What an attempt produced (spec 9.1).
///
/// No field is mandatory: a narrative alone, a structured part alone, or
/// both are all valid outcomes. A contract may require more of a particular
/// scope. An outcome is richer than what is selected into context; its
/// projections are the renderings a `scope_result` entry can show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// The outcome's id.
    pub id: OutcomeId,
    /// The attempt that produced it.
    pub attempt_id: AttemptId,
    /// A free-form account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub narrative_ref: Option<ObjectRef>,
    /// Structured data, when a contract asks for it or the model offers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_ref: Option<ObjectRef>,
    /// Renderings at different rungs.
    #[serde(default)]
    pub projections: Vec<Projection>,
    /// Durable artifacts or defined runtime capabilities (spec 9.5).
    #[serde(default)]
    pub exports: Vec<ExportRef>,
    /// Notes recorded by the attempt (spec 9.5).
    #[serde(default)]
    pub notes: Vec<NoteRef>,
    /// Where the outcome's claims come from.
    #[serde(default)]
    pub source_refs: Vec<SourceRef>,
    /// The signal, when the outcome reports an unwind (spec 8.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_id: Option<SignalId>,
    /// The result of checking the scope's contract, if one was checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_check: Option<ContractCheck>,
    /// The template used to render the result, if any (spec 9.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_ref: Option<ObjectRef>,
    /// The event that recorded the outcome.
    pub defined_by: EventRef,
}

impl Outcome {
    /// The first projection on `rung`, if the outcome has one.
    #[must_use]
    pub fn projection(&self, rung: &Rung) -> Option<&Projection> {
        self.projections.iter().find(|p| &p.rung == rung)
    }

    /// The projections on named rungs, from detailed to coarse
    /// (spec 9.2). Projections on rungs this version does not know are
    /// left out.
    #[must_use]
    pub fn ladder(&self) -> Vec<&Projection> {
        let mut ladder: Vec<(usize, &Projection)> = self
            .projections
            .iter()
            .filter_map(|p| p.rung.ladder_position().map(|pos| (pos, p)))
            .collect();
        ladder.sort_by_key(|(pos, _)| *pos);
        ladder.into_iter().map(|(_, p)| p).collect()
    }

    /// The next projection coarser than `current` on the ladder, if any.
    ///
    /// Coarsening is selection: it picks another rung the attempt already
    /// wrote, and never summarizes the current one (spec 9.2). `None`
    /// means the only coarser form is a stub the host produces, or
    /// eviction.
    #[must_use]
    pub fn coarser_than(&self, current: &Rung) -> Option<&Projection> {
        let position = current.ladder_position()?;
        self.ladder()
            .into_iter()
            .find(|p| p.rung.ladder_position().is_some_and(|pos| pos > position))
    }
}

/// A reusable discovery, limitation, rejected alternative, or useful
/// artifact (spec 9.1, 9.5).
///
/// Notes may be emitted during work as well as at closure. They are indexed
/// by their own identity, with scope and ancestor metadata for filtering,
/// and are not copied into each ancestor's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// The note's id.
    pub id: NoteId,
    /// The note's text.
    pub text_ref: ObjectRef,
    /// Where the note's claims come from.
    #[serde(default)]
    pub source_refs: Vec<SourceRef>,
    /// Free-form metadata, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Map<String, serde_json::Value>>,
    /// The event that recorded the note.
    pub defined_by: EventRef,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::id::{EventId, IdGen, SequentialIdGen, SessionId};

    fn event_ref(ids: &SequentialIdGen) -> EventRef {
        let session_id: SessionId = ids.next_id();
        let event_id: EventId = ids.next_id();
        EventRef {
            session_id,
            event_id,
        }
    }

    fn round_trip<T>(value: &T) -> serde_json::Value
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + fmt::Debug,
    {
        let json = serde_json::to_value(value).expect("serialize");
        let back: T = serde_json::from_value(json.clone()).expect("deserialize");
        assert_eq!(&back, value);
        json
    }

    fn projection(ids: &SequentialIdGen, rung: Rung) -> Projection {
        Projection {
            id: ids.next_id(),
            rung,
            content_ref: Some(ObjectRef::of(b"rendered")),
            selected_entries: Vec::new(),
            stated_facts: Vec::new(),
            elided: Elided::default(),
            authored_by: ActorRef::Harness,
            first_hand: true,
            defined_by: event_ref(ids),
        }
    }

    fn outcome(ids: &SequentialIdGen, projections: Vec<Projection>) -> Outcome {
        Outcome {
            id: ids.next_id(),
            attempt_id: ids.next_id(),
            narrative_ref: None,
            structured_ref: None,
            projections,
            exports: Vec::new(),
            notes: Vec::new(),
            source_refs: Vec::new(),
            signal_id: None,
            contract_check: None,
            template_ref: None,
            defined_by: event_ref(ids),
        }
    }

    #[test]
    fn rung_keeps_unknown_values() {
        let known: Rung = serde_json::from_value(json!("headline")).expect("known rung");
        assert_eq!(known, Rung::HEADLINE);
        assert_eq!(known.ladder_position(), Some(2));

        let unknown: Rung = serde_json::from_value(json!("paragraph")).expect("unknown rung");
        assert_eq!(unknown.as_str(), "paragraph");
        assert_eq!(unknown.ladder_position(), None);
        assert_eq!(
            serde_json::to_value(&unknown).expect("serialize"),
            json!("paragraph")
        );
        assert_eq!(Rung::from("paragraph"), unknown);
        assert_eq!(unknown.to_string(), "paragraph");
    }

    #[test]
    fn trace_projection_round_trips() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        let trace = Projection {
            selected_entries: vec![EntryRef {
                session_id,
                entry_id: ids.next_id(),
            }],
            stated_facts: vec![NoteRef {
                session_id,
                note_id: ids.next_id(),
            }],
            elided: Elided {
                entries: 7,
                failed_operations: 2,
            },
            first_hand: false,
            ..projection(&ids, Rung::TRACE)
        };
        let json = round_trip(&trace);
        assert_eq!(json["rung"], json!("trace"));
        assert_eq!(
            json["elided"],
            json!({ "entries": 7, "failed_operations": 2 })
        );
    }

    #[test]
    fn an_outcome_needs_no_narrative_or_structured_part() {
        let ids = SequentialIdGen::new();
        let empty = outcome(&ids, Vec::new());
        let json = round_trip(&empty);
        assert!(json.get("narrative_ref").is_none());
        assert!(json.get("structured_ref").is_none());

        // A minimal record from a writer that omits the empty lists still
        // reads.
        let minimal = json!({
            "id": json["id"],
            "attempt_id": json["attempt_id"],
            "defined_by": json["defined_by"],
        });
        let read: Outcome = serde_json::from_value(minimal).expect("minimal outcome");
        assert_eq!(read, empty);
    }

    #[test]
    fn full_outcome_round_trips() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        let full = Outcome {
            narrative_ref: Some(ObjectRef::of(b"what happened")),
            structured_ref: Some(ObjectRef::of(b"{}")),
            exports: vec![ExportRef {
                id: ids.next_id(),
                kind: "script".into(),
                descriptor_ref: ObjectRef::of(b"descriptor"),
            }],
            notes: vec![NoteRef {
                session_id,
                note_id: ids.next_id(),
            }],
            source_refs: vec![SourceRef::Object {
                object: ObjectRef::of(b"source"),
            }],
            signal_id: Some(ids.next_id()),
            contract_check: Some(ContractCheck {
                contract_ref: ObjectRef::of(b"contract"),
                result: ContractResult::Waived,
                checked_by: ActorRef::User,
            }),
            template_ref: Some(ObjectRef::of(b"template")),
            ..outcome(
                &ids,
                vec![
                    projection(&ids, Rung::RESULT),
                    projection(&ids, Rung::HEADLINE),
                ],
            )
        };
        let json = round_trip(&full);
        assert_eq!(json["contract_check"]["result"], json!("waived"));
    }

    #[test]
    fn contract_results_serialize_as_the_spec_names_them() {
        for (result, text) in [
            (ContractResult::Met, "met"),
            (ContractResult::Unmet, "unmet"),
            (ContractResult::Waived, "waived"),
        ] {
            assert_eq!(round_trip(&result), json!(text));
        }
    }

    #[test]
    fn coarsening_selects_the_next_rung_written() {
        let ids = SequentialIdGen::new();
        let o = outcome(
            &ids,
            vec![
                projection(&ids, Rung::HEADLINE),
                projection(&ids, Rung::new("custom")),
                projection(&ids, Rung::TRACE),
            ],
        );
        let ladder: Vec<&str> = o.ladder().iter().map(|p| p.rung.as_str()).collect();
        assert_eq!(ladder, ["trace", "headline"]);
        assert_eq!(
            o.coarser_than(&Rung::TRACE).map(|p| p.rung.as_str()),
            Some("headline")
        );
        assert!(o.coarser_than(&Rung::HEADLINE).is_none());
        assert!(o.coarser_than(&Rung::new("custom")).is_none());
        assert!(o.projection(&Rung::new("custom")).is_some());
        assert!(o.projection(&Rung::STUB).is_none());
    }

    #[test]
    fn note_round_trips_with_metadata() {
        let ids = SequentialIdGen::new();
        let mut metadata = serde_json::Map::new();
        metadata.insert("topic".into(), json!("build"));
        let note = Note {
            id: ids.next_id(),
            text_ref: ObjectRef::of(b"the CLI defaults to the public host"),
            source_refs: Vec::new(),
            metadata: Some(metadata),
            defined_by: event_ref(&ids),
        };
        let json = round_trip(&note);
        assert_eq!(json["metadata"]["topic"], json!("build"));
    }
}
