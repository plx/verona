//! Context pressure: measuring the live path against a budget and reporting a
//! tier (spec 10.1, 10.2). Owned by #98.
//!
//! A context revision may be larger than the model's window. Only a prepared
//! request must fit, so an oversized context is another not-ready state, like
//! a context waiting on tool results (spec 10.1, 4.4). This module measures a
//! [`Path`] through a [`TokenCosts`] the caller supplies, compares the
//! estimate with [`PressureThresholds`], and reports a [`PressureTier`].
//!
//! The measurement is a pure function of the path and the costs: the same
//! path and the same costs always give the same [`Measurement`]. The data
//! model does not count tokens itself. A tokenizer, a provider's counting
//! endpoint, or a cached per-entry estimate all fit behind [`TokenCosts`].
//!
//! A [`PressureMeasured`] record carries the measurement into the journal as
//! `context.pressure_measured`, so experiments can read it, and the session
//! state keeps the latest one (spec 12).
//!
//! | Tier | Meaning | Response |
//! | --- | --- | --- |
//! | [`Fits`](PressureTier::Fits) | Below the soft threshold | Nothing |
//! | [`Soft`](PressureTier::Soft) | Approaching the budget | Tell the model, so it can fold at a natural boundary |
//! | [`Hard`](PressureTier::Hard) | The next request cannot be prepared | Relief before the next invocation, or deferral when nothing is waiting |
//!
//! ```
//! use verona_model::entry::{ContextEntry, EntryBase, EntryBody, Retention};
//! use verona_model::id::{IdGen, ObjectRef, SequentialIdGen};
//! use verona_model::pressure::{measure, PressureThresholds, PressureTier};
//! use verona_model::refs::EventRef;
//! use verona_model::tree::EntryTree;
//!
//! let ids = SequentialIdGen::new();
//! let epoch = ids.next_id();
//! let defined_by = EventRef { session_id: ids.next_id(), event_id: ids.next_id() };
//! let mut tree = EntryTree::new(epoch);
//! let entry = ContextEntry {
//!     base: EntryBase {
//!         id: ids.next_id(),
//!         epoch_id: epoch,
//!         parent: None,
//!         retention: Retention::Region,
//!         derived_from: vec![],
//!         defined_by,
//!     },
//!     body: EntryBody::Content {
//!         content_ref: ObjectRef::of(b"hello"),
//!         source_refs: vec![],
//!         origin_attempt_id: None,
//!         protocol_group_id: None,
//!     },
//! };
//! let root = tree.root();
//! let path = tree.extend(&root, vec![entry]).unwrap();
//!
//! // Every entry costs 900 tokens in this example.
//! let costs = |_: &ContextEntry| 900_u64;
//! let thresholds = PressureThresholds::new(800, 1_000).unwrap();
//! let measured = measure(&path, &costs, thresholds);
//! assert_eq!(measured.estimated_tokens, 900);
//! assert_eq!(measured.tier, PressureTier::Soft);
//! ```

use serde::{Deserialize, Serialize};

use crate::entry::ContextEntry;
use crate::id::{ObjectRef, RevisionId};
use crate::tree::Path;

/// What each entry of a path costs, in tokens, for one model configuration.
///
/// The caller supplies this. The estimate should be what the entry adds to a
/// prepared request for the model being measured against, so entries with no
/// model-visible tokens, such as scope markers by default (spec 4.1), cost
/// zero.
///
/// Any `Fn(&ContextEntry) -> u64` is a `TokenCosts` with no fixed overhead.
pub trait TokenCosts {
    /// The tokens one entry adds to a prepared request.
    fn entry_tokens(&self, entry: &ContextEntry) -> u64;

    /// Tokens every request carries whatever the path holds, such as the
    /// epoch's preamble and the lowering's fixed framing (spec 4.3, 13.2).
    /// Defaults to zero.
    fn fixed_tokens(&self) -> u64 {
        0
    }
}

impl<F> TokenCosts for F
where
    F: Fn(&ContextEntry) -> u64,
{
    fn entry_tokens(&self, entry: &ContextEntry) -> u64 {
        self(entry)
    }
}

/// The estimated size of a prepared request for this path: the fixed tokens
/// plus every entry's cost. Saturates at `u64::MAX` instead of overflowing.
#[must_use]
pub fn estimate<C: TokenCosts + ?Sized>(path: &Path, costs: &C) -> u64 {
    path.iter_rev().fold(costs.fixed_tokens(), |total, entry| {
        total.saturating_add(costs.entry_tokens(entry))
    })
}

/// Measure a path against thresholds (spec 10.1).
///
/// A pure function of the path, the costs, and the thresholds.
#[must_use]
pub fn measure<C: TokenCosts + ?Sized>(
    path: &Path,
    costs: &C,
    thresholds: PressureThresholds,
) -> Measurement {
    let estimated_tokens = estimate(path, costs);
    Measurement {
        estimated_tokens,
        budget_tokens: thresholds.budget_tokens(),
        tier: thresholds.tier(estimated_tokens),
    }
}

/// The pressure tier of a measurement (spec 10.1).
///
/// Deferral is not a tier: it is a decision recorded against a hard
/// measurement (see [`PressureResponse::Defer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureTier {
    /// The request fits with room to spare.
    Fits,
    /// Approaching the budget. The next request can still be prepared.
    Soft,
    /// Over the budget: the next request cannot be prepared.
    Hard,
}

impl PressureTier {
    /// The tier as written in the journal.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fits => "fits",
            Self::Soft => "soft",
            Self::Hard => "hard",
        }
    }

    /// Whether a request can be prepared at this tier. Only a hard
    /// measurement blocks preparing an invocation.
    #[must_use]
    pub const fn can_prepare(self) -> bool {
        !matches!(self, Self::Hard)
    }

    /// The typical response to this tier (spec 10.1).
    ///
    /// `input_waiting` says whether anything is waiting to be sent to the
    /// model. A hard measurement with nothing waiting is deferred: the next
    /// input says what the relief should serve.
    #[must_use]
    pub const fn response(self, input_waiting: bool) -> PressureResponse {
        match self {
            Self::Fits => PressureResponse::None,
            Self::Soft => PressureResponse::Notify,
            Self::Hard if input_waiting => PressureResponse::ReliefNow,
            Self::Hard => PressureResponse::Defer,
        }
    }

    /// The relief options this tier allows (spec 10.2).
    ///
    /// A measurement that fits calls for no pressure relief. A soft or a
    /// hard measurement makes every option available. The data model does
    /// not restrict them further: which option to take, and in what order
    /// to try them, is policy (spec 10.2, 17).
    #[must_use]
    pub const fn relief_options(self) -> &'static [ReliefOption] {
        match self {
            Self::Fits => &[],
            Self::Soft | Self::Hard => ReliefOption::ALL,
        }
    }

    /// Whether this tier allows a relief option.
    #[must_use]
    pub fn allows(self, option: ReliefOption) -> bool {
        self.relief_options().contains(&option)
    }
}

/// What the harness does in response to a tier (spec 10.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PressureResponse {
    /// Nothing: the context fits.
    None,
    /// Tell the model in the open attempt, so it can fold at a natural
    /// boundary.
    Notify,
    /// Relief now, before the next invocation.
    ReliefNow,
    /// Over budget, but nothing is waiting to be sent. Wait, and relieve
    /// once the next input says what the relief should serve.
    Defer,
}

/// A way to relieve context pressure (spec 10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReliefOption {
    /// Fold or rewind at the tail (spec 8.6). Removes recent work in the
    /// innermost attempt and re-bills from the cut.
    FoldTail,
    /// Continue the attempt fresh (spec 8.4). Replaces the innermost
    /// attempt's body with a handoff and re-bills from its resume point.
    ContinueFresh,
    /// A selective new epoch (spec 10.3). Shows coarser rungs for settled
    /// results anywhere, at the cost of one full re-bill.
    SelectiveEpoch,
    /// A handoff epoch (spec 10.3). Keeps only an authored handoff and what
    /// retention requires, at the cost of one full re-bill and the working
    /// detail of every open attempt.
    HandoffEpoch,
}

impl ReliefOption {
    /// Every option, cheapest to reach first.
    pub const ALL: &'static [Self] = &[
        Self::FoldTail,
        Self::ContinueFresh,
        Self::SelectiveEpoch,
        Self::HandoffEpoch,
    ];

    /// The class of transition the option commits (spec 5.2).
    #[must_use]
    pub const fn class(self) -> ReliefClass {
        match self {
            Self::FoldTail | Self::ContinueFresh => ReliefClass::CutAndExtend,
            Self::SelectiveEpoch | Self::HandoffEpoch => ReliefClass::Rebuild,
        }
    }
}

/// The transition class a relief option belongs to (spec 5.2, 10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReliefClass {
    /// Keep an ancestor of the head and add entries after it, within the
    /// epoch. Re-bills from the cut.
    CutAndExtend,
    /// Start a new epoch. One full re-bill, and no bound reasoning carries
    /// over.
    Rebuild,
}

/// Where the tiers begin, in tokens.
///
/// A measurement below `soft_tokens` fits. From `soft_tokens` up to and
/// including `budget_tokens` it is soft: the request can still be prepared.
/// Above `budget_tokens` it is hard. The budget is what a prepared request
/// may hold, after whatever the caller reserves for output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PressureThresholds {
    soft_tokens: u64,
    budget_tokens: u64,
}

impl PressureThresholds {
    /// Thresholds with a soft tier from `soft_tokens` and a hard tier above
    /// `budget_tokens`.
    ///
    /// # Errors
    ///
    /// [`ThresholdError::SoftAboveBudget`] when `soft_tokens` is greater
    /// than `budget_tokens`. Equal values give no soft tier.
    pub const fn new(soft_tokens: u64, budget_tokens: u64) -> Result<Self, ThresholdError> {
        if soft_tokens > budget_tokens {
            return Err(ThresholdError::SoftAboveBudget {
                soft_tokens,
                budget_tokens,
            });
        }
        Ok(Self {
            soft_tokens,
            budget_tokens,
        })
    }

    /// The token count at which the soft tier begins.
    #[must_use]
    pub const fn soft_tokens(self) -> u64 {
        self.soft_tokens
    }

    /// The most a prepared request may hold.
    #[must_use]
    pub const fn budget_tokens(self) -> u64 {
        self.budget_tokens
    }

    /// The tier for an estimate.
    #[must_use]
    pub const fn tier(self, estimated_tokens: u64) -> PressureTier {
        if estimated_tokens > self.budget_tokens {
            PressureTier::Hard
        } else if estimated_tokens >= self.soft_tokens {
            PressureTier::Soft
        } else {
            PressureTier::Fits
        }
    }
}

/// Why thresholds were refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ThresholdError {
    /// The soft tier would begin above the budget.
    #[error("soft threshold {soft_tokens} is above the budget {budget_tokens}")]
    SoftAboveBudget {
        /// The soft threshold given.
        soft_tokens: u64,
        /// The budget given.
        budget_tokens: u64,
    },
}

/// The result of measuring a path, before it is tied to a revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Measurement {
    /// The estimated size of a prepared request.
    pub estimated_tokens: u64,
    /// The most a prepared request may hold.
    pub budget_tokens: u64,
    /// The tier the estimate falls in.
    pub tier: PressureTier,
}

/// The payload of `context.pressure_measured` (spec 10.1).
///
/// Records one measurement of a context revision against one model
/// configuration, so that relief decisions and experiments can read what was
/// measured. A deferral or a relief transition refers to this event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PressureMeasured {
    /// The revision measured.
    pub revision_id: RevisionId,
    /// The model configuration measured against.
    pub model_config_ref: ObjectRef,
    /// The estimated size of a prepared request.
    pub estimated_tokens: u64,
    /// The most a prepared request may hold.
    pub budget_tokens: u64,
    /// The tier the estimate falls in.
    pub tier: PressureTier,
}

impl PressureMeasured {
    /// The record of `measurement`, taken of `revision_id` against
    /// `model_config_ref`.
    #[must_use]
    pub const fn new(
        revision_id: RevisionId,
        model_config_ref: ObjectRef,
        measurement: Measurement,
    ) -> Self {
        Self {
            revision_id,
            model_config_ref,
            estimated_tokens: measurement.estimated_tokens,
            budget_tokens: measurement.budget_tokens,
            tier: measurement.tier,
        }
    }

    /// The measurement this record holds.
    #[must_use]
    pub const fn measurement(&self) -> Measurement {
        Measurement {
            estimated_tokens: self.estimated_tokens,
            budget_tokens: self.budget_tokens,
            tier: self.tier,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::{EntryBase, EntryBody, Retention};
    use crate::id::{AttemptId, EpochId, IdGen, SequentialIdGen};
    use crate::refs::EventRef;
    use crate::tree::EntryTree;

    fn content(ids: &SequentialIdGen, epoch: EpochId, bytes: &[u8]) -> ContextEntry {
        ContextEntry {
            base: EntryBase {
                id: ids.next_id(),
                epoch_id: epoch,
                parent: None,
                retention: Retention::Region,
                derived_from: vec![],
                defined_by: EventRef {
                    session_id: ids.next_id(),
                    event_id: ids.next_id(),
                },
            },
            body: EntryBody::Content {
                content_ref: ObjectRef::of(bytes),
                source_refs: vec![],
                origin_attempt_id: None,
                protocol_group_id: None,
            },
        }
    }

    fn open(ids: &SequentialIdGen, epoch: EpochId) -> ContextEntry {
        let mut entry = content(ids, epoch, b"");
        let attempt_id: AttemptId = ids.next_id();
        entry.body = EntryBody::ScopeOpen { attempt_id };
        entry
    }

    /// Every content entry costs the same; scope markers cost nothing.
    struct Costs {
        per_content: u64,
        fixed: u64,
    }

    impl TokenCosts for Costs {
        fn entry_tokens(&self, entry: &ContextEntry) -> u64 {
            match entry.body {
                EntryBody::Content { .. } => self.per_content,
                _ => 0,
            }
        }

        fn fixed_tokens(&self) -> u64 {
            self.fixed
        }
    }

    fn path_of(n: usize) -> (EntryTree, Path) {
        let ids = SequentialIdGen::new();
        let epoch = ids.next_id();
        let mut tree = EntryTree::new(epoch);
        let mut entries = vec![open(&ids, epoch)];
        for i in 0..n {
            let mut entry = content(&ids, epoch, &[u8::try_from(i % 256).unwrap()]);
            entry.base.parent = entries.last().map(ContextEntry::id);
            entries.push(entry);
        }
        let root = tree.root();
        let path = tree.extend(&root, entries).unwrap();
        (tree, path)
    }

    #[test]
    fn tier_boundaries() {
        let t = PressureThresholds::new(80, 100).unwrap();
        assert_eq!(t.tier(0), PressureTier::Fits);
        assert_eq!(t.tier(79), PressureTier::Fits);
        assert_eq!(t.tier(80), PressureTier::Soft);
        assert_eq!(t.tier(100), PressureTier::Soft);
        assert_eq!(t.tier(101), PressureTier::Hard);
        assert_eq!(t.tier(u64::MAX), PressureTier::Hard);
    }

    #[test]
    fn equal_thresholds_have_no_soft_tier_below_the_budget() {
        let t = PressureThresholds::new(100, 100).unwrap();
        assert_eq!(t.tier(99), PressureTier::Fits);
        assert_eq!(t.tier(100), PressureTier::Soft);
        assert_eq!(t.tier(101), PressureTier::Hard);
    }

    #[test]
    fn zero_soft_threshold_is_never_fits() {
        let t = PressureThresholds::new(0, 10).unwrap();
        assert_eq!(t.tier(0), PressureTier::Soft);
        assert_eq!(t.tier(11), PressureTier::Hard);
    }

    #[test]
    fn soft_above_budget_is_refused() {
        assert_eq!(
            PressureThresholds::new(101, 100),
            Err(ThresholdError::SoftAboveBudget {
                soft_tokens: 101,
                budget_tokens: 100
            })
        );
    }

    #[test]
    fn measurement_sums_entries_and_fixed_tokens() {
        let (_tree, path) = path_of(3);
        let costs = Costs {
            per_content: 10,
            fixed: 5,
        };
        let t = PressureThresholds::new(30, 40).unwrap();
        let m = measure(&path, &costs, t);
        assert_eq!(m.estimated_tokens, 35);
        assert_eq!(m.budget_tokens, 40);
        assert_eq!(m.tier, PressureTier::Soft);
    }

    #[test]
    fn measurement_is_pure() {
        let (_tree, path) = path_of(5);
        let costs = Costs {
            per_content: 7,
            fixed: 1,
        };
        let t = PressureThresholds::new(10, 30).unwrap();
        let first = measure(&path, &costs, t);
        let second = measure(&path, &costs, t);
        assert_eq!(first, second);
        assert_eq!(first.tier, PressureTier::Hard);
        let parent = path.parent();
        assert_eq!(measure(&parent, &costs, t).estimated_tokens, 29);
        assert_eq!(measure(&parent, &costs, t).tier, PressureTier::Soft);
    }

    #[test]
    fn empty_path_costs_only_fixed_tokens() {
        let ids = SequentialIdGen::new();
        let tree = EntryTree::new(ids.next_id());
        let costs = Costs {
            per_content: 10,
            fixed: 3,
        };
        assert_eq!(estimate(&tree.root(), &costs), 3);
        assert_eq!(estimate(&tree.root(), &|_: &ContextEntry| 9_u64), 0);
    }

    #[test]
    fn estimate_saturates() {
        let (_tree, path) = path_of(2);
        assert_eq!(estimate(&path, &|_: &ContextEntry| u64::MAX), u64::MAX);
    }

    #[test]
    fn responses_follow_the_tier() {
        assert_eq!(PressureTier::Fits.response(true), PressureResponse::None);
        assert_eq!(PressureTier::Soft.response(false), PressureResponse::Notify);
        assert_eq!(
            PressureTier::Hard.response(true),
            PressureResponse::ReliefNow
        );
        assert_eq!(PressureTier::Hard.response(false), PressureResponse::Defer);
        assert!(PressureTier::Soft.can_prepare());
        assert!(!PressureTier::Hard.can_prepare());
    }

    #[test]
    fn relief_options_by_tier() {
        assert_eq!(
            PressureTier::Fits.relief_options(),
            Vec::<ReliefOption>::new()
        );
        for option in ReliefOption::ALL {
            assert!(!PressureTier::Fits.allows(*option));
            assert!(PressureTier::Soft.allows(*option));
            assert!(PressureTier::Hard.allows(*option));
        }
        assert_eq!(ReliefOption::FoldTail.class(), ReliefClass::CutAndExtend);
        assert_eq!(
            ReliefOption::ContinueFresh.class(),
            ReliefClass::CutAndExtend
        );
        assert_eq!(ReliefOption::SelectiveEpoch.class(), ReliefClass::Rebuild);
        assert_eq!(ReliefOption::HandoffEpoch.class(), ReliefClass::Rebuild);
    }

    #[test]
    fn record_round_trips_as_the_spec_shape() {
        let ids = SequentialIdGen::new();
        let record = PressureMeasured::new(
            ids.next_id(),
            ObjectRef::of(b"model config"),
            Measurement {
                estimated_tokens: 1_200,
                budget_tokens: 1_000,
                tier: PressureTier::Hard,
            },
        );
        let value = serde_json::to_value(record).unwrap();
        let keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys.len(),
            5,
            "revision_id, model_config_ref, estimated_tokens, budget_tokens, tier"
        );
        assert_eq!(value["tier"], "hard");
        assert_eq!(value["estimated_tokens"], 1_200);
        let back: PressureMeasured = serde_json::from_value(value).unwrap();
        assert_eq!(back, record);
        assert_eq!(back.measurement().tier, PressureTier::Hard);
        for tier in [PressureTier::Fits, PressureTier::Soft, PressureTier::Hard] {
            assert_eq!(serde_json::to_value(tier).unwrap(), tier.as_str());
        }
    }
}
