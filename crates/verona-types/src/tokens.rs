//! The two kinds of token count: [`BaselineTokens`], counted offline by
//! Verona, and [`BilledTokens`], in the provider's own units.
//!
//! Owned by #773: Separate baseline and billed token counts.
//!
//! - A [`BaselineTokens`] is what a `verona-tokens` estimator gives for
//!   Verona's view of a request, offline and before calibration.
//! - A [`BilledTokens`] is in the provider's own units: what it reports in
//!   usage, what it bills, and what its limits are stated in.
//!
//! Both wrap a `u64` and serialize as a bare number. Neither implements
//! `Add` or `Sub`, so each sum and difference names its overflow rule:
//! `saturating_add`, `saturating_sub` and `abs_diff`, and a `Sum` that
//! saturates. No operation takes one kind and returns the other except the
//! conversions below. The Tokens section of the root `GLOSSARY.md` names
//! the counts of each kind.
//!
//! # Calibration
//!
//! `verona_tokens::endpoint::InputEstimate` holds one count of each kind for
//! a request: `baseline`, the offline count, and `estimated`, the
//! prediction after calibration, in billed units. Calibration is an additive
//! residual. The private `adjusted` in `verona_tokens::endpoint` adds the
//! last observed overhead (the reported input less that request's baseline)
//! to a new baseline, and `InputEstimate::at_baseline` applies the same
//! overhead to another whole request. A negative overhead applies only as far
//! as the content that both requests hold can account for it (#1394).
//!
//! # Conversions
//!
//! - A whole request: `InputEstimate::at_baseline`, which applies the
//!   calibrated overhead.
//! - A whole request with no prior observation:
//!   [`BaselineTokens::as_uncalibrated_billed`].
//! - A difference, such as the room left under a budget or the cost of one
//!   added item: [`BaselineTokens::as_marginal_billed`] and
//!   [`BilledTokens::as_marginal_baseline`]. Under the additive model a
//!   token added to a request moves both of its counts by the same amount, so
//!   a difference is the same number in either kind. A whole request is not a
//!   difference: it also carries the overhead. Removed content can take a part
//!   of a negative overhead with it, so estimate what is left as a whole
//!   request.
//!
//! # Rules
//!
//! - Keep the two kinds apart: give them no `Add`, `Sub` or `From` between
//!   them, and no operation that takes one kind and returns the other
//!   beyond the conversions above.
//! - Name the overflow rule of each sum and difference, as
//!   `saturating_add`, `saturating_sub`, `abs_diff` and `Sum` do.

use std::fmt;
use std::iter::Sum;

use serde::{Deserialize, Serialize};

/// Defines the shared shape of one kind of token count. The kind-specific
/// documentation and conversions are written at the call.
macro_rules! token_count {
    (
        $(#[$meta:meta])*
        pub struct $name:ident(u64);
    ) => {
        $(#[$meta])*
        #[derive(
            Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(u64);

        impl $name {
            /// No tokens.
            pub const ZERO: Self = Self(0);

            /// A count of `count` tokens of this kind.
            #[must_use]
            pub const fn new(count: u64) -> Self {
                Self(count)
            }

            /// The count as a plain number, for a boundary that has no
            /// typed form, such as a wire field or a model-crate type.
            #[must_use]
            pub const fn get(self) -> u64 {
                self.0
            }

            /// The sum of both counts, or `u64::MAX` tokens if it overflows.
            #[must_use]
            pub const fn saturating_add(self, other: Self) -> Self {
                Self(self.0.saturating_add(other.0))
            }

            /// `self` less `other`, or zero if `other` is larger.
            #[must_use]
            pub const fn saturating_sub(self, other: Self) -> Self {
                Self(self.0.saturating_sub(other.0))
            }

            /// The distance between both counts, which never overflows.
            #[must_use]
            pub const fn abs_diff(self, other: Self) -> Self {
                Self(self.0.abs_diff(other.0))
            }
        }

        impl fmt::Display for $name {
            /// Writes the number alone, without a unit.
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        /// Adds with [`saturating_add`](Self::saturating_add).
        impl Sum for $name {
            fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
                iter.fold(Self::ZERO, Self::saturating_add)
            }
        }

        /// Adds with [`saturating_add`](Self::saturating_add).
        impl<'a> Sum<&'a $name> for $name {
            fn sum<I: Iterator<Item = &'a Self>>(iter: I) -> Self {
                iter.copied().sum()
            }
        }
    };
}

token_count! {
    /// A baseline token count: what a `verona-tokens` estimator gives for
    /// Verona's view of a request, offline and before calibration.
    ///
    /// `TokenEstimate.tokens`, `InputEstimate.baseline`, the counts of
    /// `RequestCosts` and the budget of `fit_to_budget` are baseline
    /// counts. A provider neither reports nor bills them, so a baseline
    /// count meets a [`BilledTokens`] only through one of these conversions:
    /// `InputEstimate::at_baseline` for a whole request,
    /// [`as_uncalibrated_billed`](Self::as_uncalibrated_billed) for a whole
    /// request with no prior observation, and
    /// [`as_marginal_billed`](Self::as_marginal_billed) for a difference.
    ///
    /// Neither kind has `+` or `-`, so each operation names its overflow
    /// rule:
    ///
    /// ```
    /// use verona_types::BaselineTokens;
    ///
    /// let (system, history) = (BaselineTokens::new(120), BaselineTokens::new(880));
    /// let total = system.saturating_add(history);
    /// assert_eq!(total.get(), 1_000);
    /// ```
    ///
    /// ```compile_fail,E0369
    /// use verona_types::BaselineTokens;
    ///
    /// let (system, history) = (BaselineTokens::new(120), BaselineTokens::new(880));
    /// let total = system + history;
    /// # assert_eq!(total.get(), 1_000);
    /// ```
    ///
    /// The second example is the first with only its last visible line
    /// changed, so it fails on that line and nowhere else.
    pub struct BaselineTokens(u64);
}

token_count! {
    /// A billed token count, in the provider's own units: what it reports in
    /// usage, what it bills, and what its limits are stated in, such as the
    /// catalog's context window and output limit, the pressure thresholds
    /// built from them, and a request's output and reasoning caps.
    ///
    /// `InputEstimate.estimated`, the prediction after calibration, is a
    /// billed count, as are the reported input, absolute error and margin
    /// of `Reconciliation`. A billed count meets a [`BaselineTokens`] only
    /// through one of these conversions: the baseline side's
    /// `InputEstimate::at_baseline` or
    /// [`BaselineTokens::as_uncalibrated_billed`] for a whole request, and
    /// [`as_marginal_baseline`](Self::as_marginal_baseline) for a
    /// difference.
    pub struct BilledTokens(u64);
}

impl BaselineTokens {
    /// The billed prediction for a whole request when no compatible request
    /// has been observed: the baseline count itself, uncalibrated.
    ///
    /// Use it only where no observation is available, or where the
    /// documentation says the measurement is not calibrated. With an
    /// `InputEstimate` for the request at hand, use
    /// `InputEstimate::at_baseline`, which adds the observed overhead.
    #[must_use]
    pub const fn as_uncalibrated_billed(self) -> BilledTokens {
        BilledTokens(self.0)
    }

    /// The same number of billed tokens, for a difference of baseline
    /// counts, such as the cost of one item added to a request. Never use
    /// it for a whole request.
    ///
    /// Calibration is additive: the private `adjusted` in
    /// `verona_tokens::endpoint` adds one observed overhead to a whole
    /// baseline. A token added to a request moves its baseline and its
    /// billed count by the same amount, so a difference converts one to
    /// one. A whole request also carries the overhead, which this leaves
    /// out.
    #[must_use]
    pub const fn as_marginal_billed(self) -> BilledTokens {
        BilledTokens(self.0)
    }
}

impl BilledTokens {
    /// The same number of baseline tokens, for a difference of billed
    /// counts, such as the room left under a budget. Never use it for a
    /// whole request.
    ///
    /// Calibration is additive: the private `adjusted` in
    /// `verona_tokens::endpoint` adds one observed overhead to a whole
    /// baseline. Room for one more token in the billed count is room for
    /// one more token in the baseline count, so a difference converts one
    /// to one. A whole request also carries the overhead, which this leaves
    /// out.
    #[must_use]
    pub const fn as_marginal_baseline(self) -> BaselineTokens {
        BaselineTokens(self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: u64 = u64::MAX;

    #[test]
    fn baseline_operations_saturate_at_the_bounds() {
        let max = BaselineTokens::new(MAX);
        let one = BaselineTokens::new(1);
        assert_eq!(max.saturating_add(one), max);
        assert_eq!(max.saturating_add(max), max);
        assert_eq!(
            BaselineTokens::ZERO.saturating_sub(one),
            BaselineTokens::ZERO
        );
        assert_eq!(max.saturating_sub(one).get(), MAX - 1);
        assert_eq!(BaselineTokens::ZERO.abs_diff(max), max);
        assert_eq!(max.abs_diff(BaselineTokens::ZERO), max);
        assert_eq!(one.abs_diff(BaselineTokens::new(4)).get(), 3);
        assert_eq!([max, one, one].into_iter().sum::<BaselineTokens>(), max);
        assert_eq!([one, one].iter().sum::<BaselineTokens>().get(), 2);
        assert_eq!(
            std::iter::empty::<BaselineTokens>().sum::<BaselineTokens>(),
            BaselineTokens::ZERO
        );
    }

    #[test]
    fn billed_operations_saturate_at_the_bounds() {
        let max = BilledTokens::new(MAX);
        let one = BilledTokens::new(1);
        assert_eq!(max.saturating_add(one), max);
        assert_eq!(max.saturating_add(max), max);
        assert_eq!(BilledTokens::ZERO.saturating_sub(one), BilledTokens::ZERO);
        assert_eq!(max.saturating_sub(one).get(), MAX - 1);
        assert_eq!(BilledTokens::ZERO.abs_diff(max), max);
        assert_eq!(max.abs_diff(BilledTokens::ZERO), max);
        assert_eq!(BilledTokens::new(4).abs_diff(one).get(), 3);
        assert_eq!([one, max, one].into_iter().sum::<BilledTokens>(), max);
        assert_eq!([one, one].iter().sum::<BilledTokens>().get(), 2);
        assert_eq!(BilledTokens::default(), BilledTokens::ZERO);
    }

    #[test]
    fn each_conversion_keeps_the_number() {
        for count in [0, 1, 4_096, MAX] {
            let baseline = BaselineTokens::new(count);
            let billed = BilledTokens::new(count);
            assert_eq!(baseline.as_uncalibrated_billed(), billed);
            assert_eq!(baseline.as_marginal_billed(), billed);
            assert_eq!(billed.as_marginal_baseline(), baseline);
        }
    }

    #[test]
    fn a_marginal_conversion_preserves_a_difference_under_an_additive_overhead() {
        // A request whose provider count is its baseline plus a fixed
        // overhead: the room left in either kind is the same number.
        let overhead = 37;
        let budget = BilledTokens::new(1_000);
        let request = BaselineTokens::new(600);
        let billed = BilledTokens::new(request.get() + overhead);
        let room = budget.saturating_sub(billed);
        let item = room.as_marginal_baseline();
        let grown = BilledTokens::new(request.saturating_add(item).get() + overhead);
        assert_eq!(grown, budget);
        assert_eq!(item.as_marginal_billed(), room);
    }

    #[test]
    fn both_kinds_serialize_as_a_bare_number_and_display_it() {
        for count in [0, 12_345, MAX] {
            let bare = serde_json::to_string(&count).unwrap();
            let baseline = BaselineTokens::new(count);
            let billed = BilledTokens::new(count);
            assert_eq!(serde_json::to_string(&baseline).unwrap(), bare);
            assert_eq!(serde_json::to_string(&billed).unwrap(), bare);
            assert_eq!(
                serde_json::from_str::<BaselineTokens>(&bare).unwrap(),
                baseline
            );
            assert_eq!(serde_json::from_str::<BilledTokens>(&bare).unwrap(), billed);
            assert_eq!(baseline.to_string(), count.to_string());
            assert_eq!(billed.to_string(), count.to_string());
        }
        assert!(serde_json::from_str::<BilledTokens>("-1").is_err());
    }

    #[test]
    fn counts_order_by_their_number() {
        assert!(BaselineTokens::new(1) < BaselineTokens::new(2));
        assert!(BilledTokens::new(MAX) > BilledTokens::ZERO);
        assert_eq!(
            [3, 1, 2].map(BilledTokens::new).into_iter().max(),
            Some(BilledTokens::new(3))
        );
    }
}
