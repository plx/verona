//! Policy identities, transition costs, and experiment measurements. Owned
//! by #88.
//!
//! Spec 17: the purpose of this layer, for now, is to make it cheap to try
//! different ways of using scopes and to tell which of them work. A policy
//! is code or prompt text outside the data model, named by a
//! [`PolicyId`] that includes its version. A session records its
//! [`PolicySet`] by event, and every verdict, resolution, and relief
//! transition records the policy that produced it.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::id::{PolicyId, Seq};
use crate::refs::{EntryRef, SourceRef};

/// The policies a session runs under. Spec 17.
///
/// This is also the payload of the event that selects them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PolicySet {
    /// How scopes are used: boundary, obligation, contract, and acceptance
    /// (6.4).
    pub scope_regime: PolicyId,
    /// Approval modes and reviewers, per kind of decision (section 7).
    pub approval: PolicyId,
    /// Which attempt receives a raised signal (8.3).
    pub signal_resolution: PolicyId,
    /// Which rung to show at closure, and the trace rules (section 9).
    pub projection: PolicyId,
    /// Which relief to apply under context pressure (10.2).
    pub relief: PolicyId,
    /// How capabilities are indexed, loaded, and hoisted (section 11).
    pub capability: PolicyId,
}

/// What a cut-and-extend or a rebuild cost. Spec 17, "Costs on
/// transitions".
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TransitionCost {
    /// The estimated tokens the next request bills again because the
    /// cached prefix changed.
    pub tokens_billed_again: u64,
    /// Provider-bound content that is no longer replayed (4.5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bound_content_dropped: Vec<EntryRef>,
}

/// A measure derivable from the journal. Spec 17.
///
/// The spec names six. This is an open set: a measure this version does not
/// know is kept by name rather than rejected.
///
/// ```
/// use verona_model::policy::Measure;
///
/// assert_eq!(serde_json::to_string(&Measure::FoldMiss).unwrap(), r#""fold_miss""#);
/// let custom: Measure = serde_json::from_str(r#""cache_hit_rate""#).unwrap();
/// assert_eq!(custom, Measure::Other("cache_hit_rate".into()));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Measure {
    /// After a fold, the model reads that attempt's archive or repeats an
    /// operation equivalent to one inside it. The rung shown was too
    /// coarse.
    FoldMiss,
    /// An operation repeats a dead end that a stated fact described, or
    /// that a rewind removed.
    ReExploration,
    /// Rejected proposals per accepted proposal, by kind.
    PushBackRate,
    /// Attempts closed per signal, and the share of signals resolved as
    /// resume.
    UnwindDepth,
    /// Tokens billed again and reasoning dropped, per relief.
    ReliefCost,
    /// Attempts whose body was a handful of entries.
    TrivialScopes,
    /// A measure this version does not name.
    Other(String),
}

impl Measure {
    /// The measure's name, as serialized.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::FoldMiss => "fold_miss",
            Self::ReExploration => "re_exploration",
            Self::PushBackRate => "push_back_rate",
            Self::UnwindDepth => "unwind_depth",
            Self::ReliefCost => "relief_cost",
            Self::TrivialScopes => "trivial_scopes",
            Self::Other(name) => name,
        }
    }

    /// The measure with this name. A name the spec does not define becomes
    /// [`Measure::Other`].
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        match name {
            "fold_miss" => Self::FoldMiss,
            "re_exploration" => Self::ReExploration,
            "push_back_rate" => Self::PushBackRate,
            "unwind_depth" => Self::UnwindDepth,
            "relief_cost" => Self::ReliefCost,
            "trivial_scopes" => Self::TrivialScopes,
            other => Self::Other(other.to_owned()),
        }
    }
}

impl fmt::Display for Measure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Measure {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Measure {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Ok(Self::from_name(&name))
    }
}

/// One value of a measure, derived from a journal. Spec 17.
///
/// Measurements are derived, never authoritative: the journal can always
/// produce them again. A record says how far into the journal it looked and
/// which events or entries it counted, so a reader can check it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Measurement {
    /// What was measured.
    pub measure: Measure,
    /// The value. Its unit depends on the measure: a count, a ratio, or a
    /// number of tokens.
    pub value: f64,
    /// The policies the session ran under, so runs can be compared.
    pub policies: PolicySet,
    /// The last event the derivation read.
    pub through_seq: Seq,
    /// The events, entries, or other sources the value was derived from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<SourceRef>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::{EntryId, EventId, IdGen, SequentialIdGen, SessionId};
    use crate::refs::EventRef;

    fn round_trip<T>(value: &T) -> serde_json::Value
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_value(value).unwrap();
        let back: T = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(&back, value);
        json
    }

    fn policies() -> PolicySet {
        let p = |name: &str| PolicyId::new(name, 1).unwrap();
        PolicySet {
            scope_regime: p("hierarchical-goals"),
            approval: p("approval.manual"),
            signal_resolution: p("signal.parent"),
            projection: p("projection.default"),
            relief: p("relief.fold-first"),
            capability: p("capability.index"),
        }
    }

    #[test]
    fn policy_set_round_trips_with_the_six_names() {
        let json = round_trip(&policies());
        let object = json.as_object().unwrap();
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "approval",
                "capability",
                "projection",
                "relief",
                "scope_regime",
                "signal_resolution",
            ]
        );
        assert_eq!(json["relief"], "pol_relief.fold-first@1");
    }

    #[test]
    fn transition_cost_round_trips() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        let json = round_trip(&TransitionCost::default());
        assert_eq!(json, serde_json::json!({ "tokens_billed_again": 0 }));
        round_trip(&TransitionCost {
            tokens_billed_again: 12_000,
            bound_content_dropped: vec![EntryRef {
                session_id,
                entry_id: ids.next_id::<EntryId>(),
            }],
        });
    }

    #[test]
    fn every_named_measure_round_trips_and_unknown_ones_are_kept() {
        for (measure, name) in [
            (Measure::FoldMiss, "fold_miss"),
            (Measure::ReExploration, "re_exploration"),
            (Measure::PushBackRate, "push_back_rate"),
            (Measure::UnwindDepth, "unwind_depth"),
            (Measure::ReliefCost, "relief_cost"),
            (Measure::TrivialScopes, "trivial_scopes"),
            (Measure::Other("cache_hit_rate".into()), "cache_hit_rate"),
        ] {
            assert_eq!(round_trip(&measure), name);
            assert_eq!(measure.to_string(), name);
            assert_eq!(Measure::from_name(name), measure);
        }
    }

    #[test]
    fn measurement_round_trips() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        let measurement = Measurement {
            measure: Measure::PushBackRate,
            value: 0.25,
            policies: policies(),
            through_seq: Seq::new(4_096),
            evidence: vec![SourceRef::Event {
                event: EventRef {
                    session_id,
                    event_id: ids.next_id::<EventId>(),
                },
            }],
        };
        let json = round_trip(&measurement);
        assert_eq!(json["measure"], "push_back_rate");
        assert_eq!(json["through_seq"], 4_096);

        let json = round_trip(&Measurement {
            evidence: vec![],
            ..measurement
        });
        assert!(json.get("evidence").is_none());
    }
}
