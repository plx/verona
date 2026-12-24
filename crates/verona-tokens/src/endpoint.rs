//! Input predictions and their reconciliation against provider usage (#225).

use serde::{Deserialize, Serialize};
use verona_types::{BaselineTokens, BilledTokens, Blake3Digest, ModelId, ProviderId};

/// Digest of the serialized system blocks and tool declarations that replace
/// the epoch's preamble for an auxiliary invocation (#1003).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PreambleDigest(#[serde(with = "verona_types::digest::prefixed")] Blake3Digest);

impl PreambleDigest {
    /// The digest of the stored auxiliary preamble.
    #[must_use]
    pub const fn as_digest(&self) -> &Blake3Digest {
        &self.0
    }

    // Only omission identifies an ordinary request. Treating a null field
    // as absent would let a damaged auxiliary sample train the main request.
    fn present<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Self>, D::Error> {
        Self::deserialize(deserializer).map(Some)
    }
}

impl From<Blake3Digest> for PreambleDigest {
    fn from(digest: Blake3Digest) -> Self {
        Self(digest)
    }
}

/// An input prediction that can be made before the request is sent.
///
/// It holds one count of each kind: [`baseline`](Self::baseline), the
/// offline count, and [`estimated`](Self::estimated), the prediction of
/// what the provider will bill. Both serialize as bare numbers, as they did
/// when they were `u64`, so journaled transport attempts still read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputEstimate {
    /// The registration key of the provider the request was dispatched to.
    pub provider: ProviderId,
    /// Requested model.
    pub model: ModelId,
    /// Versioned family used to compute the baseline.
    pub family: crate::estimator::TokenizerFamily,
    /// Digest of an auxiliary invocation's system blocks and tool declarations.
    /// Ordinary invocations use the epoch's preamble and omit this value.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "PreambleDigest::present"
    )]
    pub preamble_override: Option<PreambleDigest>,
    /// Offline estimate including visible tool schemas and default framing.
    pub baseline: BaselineTokens,
    /// Prediction after applying a compatible prior overhead observation,
    /// in billed units. Without one it is the baseline, uncalibrated
    /// ([`BaselineTokens::as_uncalibrated_billed`]).
    pub estimated: BilledTokens,
}

impl InputEstimate {
    /// Predicts an alternative request's input cost with this dispatch's
    /// calibrated overhead. Its provider, model, tokenizer and preamble must
    /// be the same. The baseline is the full replacement request's offline cost.
    /// The replacement holds this request and more, or a part of this request.
    /// If the overhead is negative, a part counts as its own baseline or as
    /// this whole request's estimate, whichever is less (#1394).
    ///
    /// This is the conversion from a whole request's baseline count to a
    /// billed one. For a difference, such as one added item, use
    /// [`BaselineTokens::as_marginal_billed`] instead.
    ///
    /// # Examples
    ///
    /// A baseline count is not compared with a billed budget until it is
    /// converted. With the retained history counted offline and the budget
    /// in billed tokens, this compiles:
    ///
    /// ```
    /// # use verona_tokens::endpoint::InputEstimate;
    /// # use verona_tokens::estimator::TokenizerFamily;
    /// use verona_types::{BaselineTokens, BilledTokens};
    ///
    /// # let estimate = InputEstimate {
    /// #     provider: "anthropic".into(),
    /// #     model: "claude-opus-5-5".into(),
    /// #     family: TokenizerFamily::HEURISTIC,
    /// #     preamble_override: None,
    /// #     baseline: BaselineTokens::new(1_000),
    /// #     estimated: BilledTokens::new(1_200),
    /// # };
    /// // The last request counted 1,000 offline and was billed 1,200.
    /// let retained = BaselineTokens::new(900);
    /// let budget = BilledTokens::new(1_000);
    /// let full = estimate.at_baseline(retained) >= budget;
    /// # assert!(full);
    /// ```
    ///
    /// but comparing the two kinds directly, the mistake behind one of the
    /// bugs that PR #518 fixed, does not:
    ///
    /// ```compile_fail,E0308
    /// # use verona_tokens::endpoint::InputEstimate;
    /// # use verona_tokens::estimator::TokenizerFamily;
    /// use verona_types::{BaselineTokens, BilledTokens};
    ///
    /// # let estimate = InputEstimate {
    /// #     provider: "anthropic".into(),
    /// #     model: "claude-opus-5-5".into(),
    /// #     family: TokenizerFamily::HEURISTIC,
    /// #     preamble_override: None,
    /// #     baseline: BaselineTokens::new(1_000),
    /// #     estimated: BilledTokens::new(1_200),
    /// # };
    /// // The last request counted 1,000 offline and was billed 1,200.
    /// let retained = BaselineTokens::new(900);
    /// let budget = BilledTokens::new(1_000);
    /// let full = retained >= budget;
    /// # assert!(full);
    /// ```
    ///
    /// The second example is the first with only its last visible line
    /// changed, so it fails on that line and nowhere else.
    #[must_use]
    pub fn at_baseline(&self, baseline: BaselineTokens) -> BilledTokens {
        adjusted(baseline, baseline, self.baseline, self.estimated)
    }

    /// Applies the previous request's framing and tool overhead residual exactly
    /// once. Callers supply a sample from the same adapter version and preamble.
    /// `kept` is the part of this baseline that the previous request held too,
    /// with the preamble and framing. If the provider reported less than the
    /// offline count, content that is gone can be the reason, so only what the
    /// kept part can account for applies (#1394).
    /// An incompatible provider, model or tokenizer leaves the baseline intact.
    /// Returns whether this sample was compatible.
    pub fn calibrate(&mut self, previous: &Reconciliation, kept: BaselineTokens) -> bool {
        let past = &previous.prediction;
        if self.preamble_override != past.preamble_override
            || (&self.provider, &self.model, &self.family)
                != (&past.provider, &past.model, &past.family)
        {
            return false;
        }
        self.estimated = adjusted(self.baseline, kept, past.baseline, previous.reported);
        true
    }

    /// Compares the pre-dispatch prediction with total reported input. The
    /// tolerance is inclusive and supplied in tokens.
    #[must_use]
    pub fn reconcile(&self, reported: BilledTokens, margin: BilledTokens) -> Reconciliation {
        let absolute_error = self.estimated.abs_diff(reported);
        Reconciliation {
            prediction: self.clone(),
            reported,
            absolute_error,
            margin,
            outside_margin: absolute_error > margin,
        }
    }
}

/// The billed prediction for a whole request of `baseline` tokens, given an
/// earlier request of `previous_baseline` tokens that was `observed` in
/// billed tokens. `kept` is the part of `baseline` that the earlier request
/// held too, and is cut to `previous_baseline`.
///
/// The overhead is `observed` less `previous_baseline`. An overhead of zero
/// or more is additive. One below zero says that the offline count of some
/// content was too high, but not of which. The kept part cost at most
/// `observed`, so it counts as that if its own offline count is higher. The
/// rest of the request counts in full. If the request only grew, that is
/// additive too. The result saturates at `u64::MAX`.
///
/// This is where calibration converts a baseline count to a billed one;
/// [`InputEstimate::at_baseline`] and [`InputEstimate::calibrate`] call it.
/// Under this model an added item moves both counts by the same number, which
/// the marginal conversions in `verona_types` rely on.
fn adjusted(
    baseline: BaselineTokens,
    kept: BaselineTokens,
    previous_baseline: BaselineTokens,
    observed: BilledTokens,
) -> BilledTokens {
    let (baseline, previous, observed) = (baseline.get(), previous_baseline.get(), observed.get());
    BilledTokens::new(if observed >= previous {
        baseline.saturating_add(observed - previous)
    } else {
        let kept = kept.get().min(previous);
        baseline.saturating_sub(kept.saturating_sub(observed))
    })
}

/// The prediction, actual input usage and measured error for one response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reconciliation {
    /// Estimate available before dispatch.
    #[serde(flatten)]
    pub prediction: InputEstimate,
    /// All input tokens, including cache reads and writes.
    pub reported: BilledTokens,
    /// Absolute difference between estimate and reported input.
    pub absolute_error: BilledTokens,
    /// Largest absolute error considered within tolerance, inclusive.
    pub margin: BilledTokens,
    /// Whether the measured error exceeded the configured tolerance.
    pub outside_margin: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimator::TokenizerFamily;
    use proptest::prelude::*;

    fn prediction(baseline: u64) -> InputEstimate {
        let baseline = BaselineTokens::new(baseline);
        InputEstimate {
            provider: "local".into(),
            model: "model".into(),
            family: TokenizerFamily::HEURISTIC,
            preamble_override: None,
            baseline,
            estimated: baseline.as_uncalibrated_billed(),
        }
    }

    fn billed(count: u64) -> BilledTokens {
        BilledTokens::new(count)
    }

    #[test]
    fn margin_is_inclusive_and_incompatible_models_do_not_train_each_other() {
        let mut estimate = prediction(100);
        assert!(!estimate.reconcile(billed(90), billed(10)).outside_margin);
        assert!(estimate.reconcile(billed(89), billed(10)).outside_margin);
        assert!(estimate.reconcile(billed(111), billed(10)).outside_margin);
        let mut sample = estimate.reconcile(billed(1000), BilledTokens::ZERO);
        sample.prediction.model = "other".into();
        estimate.calibrate(&sample, estimate.baseline);
        assert_eq!(estimate.estimated, billed(100));
    }

    #[test]
    fn a_whole_request_takes_the_observed_overhead_in_either_direction() {
        let mut over = prediction(1_000);
        over.estimated = billed(1_200);
        assert_eq!(over.at_baseline(BaselineTokens::new(900)), billed(1_100));
        assert_eq!(over.at_baseline(BaselineTokens::ZERO), billed(200));
        assert_eq!(
            over.at_baseline(BaselineTokens::new(u64::MAX)),
            billed(u64::MAX)
        );

        let mut under = prediction(1_000);
        under.estimated = billed(700);
        assert_eq!(under.at_baseline(BaselineTokens::new(1_100)), billed(800));
        // The 100 tokens that are gone may have cost nothing.
        assert_eq!(under.at_baseline(BaselineTokens::new(900)), billed(700));
        assert_eq!(under.at_baseline(BaselineTokens::new(100)), billed(100));

        let uncalibrated = prediction(1_000);
        assert_eq!(
            uncalibrated.at_baseline(BaselineTokens::new(900)),
            BaselineTokens::new(900).as_uncalibrated_billed()
        );
    }

    #[test]
    fn content_that_is_gone_takes_its_part_of_an_overcount_along() {
        // The offline count was 40,000 too high, for content that is not named.
        let sample = prediction(50_000).reconcile(billed(10_000), BilledTokens::ZERO);
        for (kept, added, expected) in [
            (50_000, 0, 10_000),
            (50_000, 3_000, 13_000),
            // The 5,000 lost tokens can account for at most 5,000.
            (45_000, 0, 10_000),
            (45_000, 5_000, 15_000),
            (6_000, 0, 6_000),
            (6_000, 60_000, 66_000),
            // The kept part itself grew, for example by a tool.
            (52_000, 0, 12_000),
        ] {
            let mut next = prediction(kept + added);
            assert!(next.calibrate(&sample, BaselineTokens::new(kept)));
            assert_eq!(next.estimated, billed(expected), "{kept} and {added}");
        }
    }

    #[test]
    fn calibration_and_reconciliation_keep_their_json_form() {
        let json = r#"{"provider":"local","model":"model","family":"heuristic","baseline":100,"estimated":130,"reported":125,"absolute_error":5,"margin":16,"outside_margin":false}"#;
        let sample: Reconciliation = serde_json::from_str(json).unwrap();
        assert_eq!(sample.prediction.baseline, BaselineTokens::new(100));
        assert_eq!(sample.prediction.estimated, billed(130));
        assert_eq!(
            (sample.reported, sample.absolute_error, sample.margin),
            (billed(125), billed(5), billed(16))
        );
        assert_eq!(serde_json::to_string(&sample).unwrap(), json);
    }

    #[test]
    fn only_the_same_auxiliary_preamble_reuses_the_observed_overhead() {
        let digest = Blake3Digest::of(b"summary instructions");
        let mut previous = prediction(100);
        previous.preamble_override = Some(digest.into());
        let sample = previous.reconcile(billed(135), BilledTokens::ZERO);
        let mut next = prediction(80);
        next.preamble_override = Some(Blake3Digest::of(b"different instructions").into());
        assert!(!next.calibrate(&sample, next.baseline));
        assert_eq!(next.estimated, billed(80));
        next.preamble_override = Some(digest.into());
        assert!(next.calibrate(&sample, next.baseline));
        assert_eq!(next.estimated, billed(115));
    }

    proptest! {
        #[test]
        fn separate_preambles_do_not_calibrate_each_other(baseline: u64, past: u64, actual: u64) {
            let mut auxiliary = prediction(past);
            auxiliary.preamble_override = Some(Blake3Digest::of(b"summary instructions").into());
            let mut main = prediction(baseline);
            let sample = auxiliary.reconcile(billed(actual), BilledTokens::ZERO);
            prop_assert!(!main.calibrate(&sample, main.baseline));
            let sample = main.reconcile(billed(actual), BilledTokens::ZERO);
            prop_assert!(!auxiliary.calibrate(&sample, auxiliary.baseline));
            prop_assert_eq!(main.estimated, billed(baseline));
            prop_assert_eq!(auxiliary.estimated, billed(past));
        }

        #[test]
        fn past_residual_is_applied_once_and_clamped(baseline: u64, past: u64, actual: u64, observed: u64, margin: u64) {
            let sample = prediction(past).reconcile(billed(actual), BilledTokens::ZERO);
            // The request only grew or only shrank.
            let kept = BaselineTokens::new(baseline.min(past));
            let mut next = prediction(baseline);
            next.calibrate(&sample, kept);
            next.calibrate(&sample, kept);
            let reference = if actual < past && baseline < past {
                i128::from(baseline.min(actual))
            } else {
                (i128::from(baseline) + i128::from(actual) - i128::from(past))
                    .clamp(0, i128::from(u64::MAX))
            };
            prop_assert_eq!(i128::from(next.estimated.get()), reference);
            let check = next.reconcile(billed(observed), billed(margin));
            prop_assert_eq!(check.absolute_error, billed(observed).abs_diff(next.estimated));
            prop_assert_eq!(check.outside_margin, check.absolute_error > billed(margin));
            prop_assert_eq!(serde_json::from_slice::<Reconciliation>(&serde_json::to_vec(&check).unwrap()).unwrap(), check);
        }

        #[test]
        fn a_marginal_difference_matches_the_whole_request_difference(baseline: u64, kept: u64, previous: u64, observed: u64, item in 0..1_000_000u64) {
            // Adding an item to a request moves its calibrated billed count
            // by the item's marginal cost, unless a bound is reached.
            let sample = prediction(previous).reconcile(billed(observed), BilledTokens::ZERO);
            let item = BaselineTokens::new(item);
            let mut before = prediction(baseline);
            let mut after = prediction(before.baseline.saturating_add(item).get());
            let kept = BaselineTokens::new(kept.min(baseline));
            before.calibrate(&sample, kept);
            after.calibrate(&sample, kept);
            if after.estimated < billed(u64::MAX) && after.baseline < BaselineTokens::new(u64::MAX) {
                prop_assert_eq!(
                    after.estimated.saturating_sub(before.estimated),
                    item.as_marginal_billed()
                );
                prop_assert_eq!(before.at_baseline(after.baseline), after.estimated);
            }
        }

        #[test]
        fn an_overcount_never_makes_the_estimate_too_low(
            // Of each item: its offline count, how much of it is billed, and
            // whether it is in the first and in the second request.
            items in prop::collection::vec((0..50_000u64, 0..=100u64, any::<bool>(), any::<bool>()), 0..20),
        ) {
            let sum = |held: &dyn Fn(bool, bool) -> bool, cost: &dyn Fn(u64, u64) -> u64| -> u64 {
                let held = items.iter().filter(|(_, _, first, second)| held(*first, *second));
                held.map(|(count, percent, ..)| cost(*count, *percent)).sum()
            };
            let offline = |count: u64, _| count;
            let real = |count: u64, percent: u64| count * percent / 100;
            let past = prediction(sum(&|first, _| first, &offline));
            let sample = past.reconcile(billed(sum(&|first, _| first, &real)), BilledTokens::ZERO);

            let mut next = prediction(sum(&|_, second| second, &offline));
            let kept = BaselineTokens::new(sum(&|first, second| first && second, &offline));
            prop_assert!(next.calibrate(&sample, kept));
            prop_assert!(next.estimated >= billed(sum(&|_, second| second, &real)));
            prop_assert!(next.estimated <= next.baseline.as_uncalibrated_billed());
        }
    }
}
