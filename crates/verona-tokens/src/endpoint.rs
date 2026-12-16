//! Whole-request reference counts and reconciliation against provider usage (#225).

use serde::{Deserialize, Serialize};
use verona_types::{BaselineTokens, BilledTokens};

/// The frozen input an endpoint counts. Credentials are supplied separately by the adapter.
#[derive(Clone, Copy)]
pub struct LoweredCountRequest<'a> {
    /// Adapter that produced the body.
    pub adapter: &'a str,
    /// Version and beta headers that determine how the API interprets the body.
    pub headers: &'a [(String, String)],
    /// Complete serialized request, including native content and tool schemas.
    pub body: &'a [u8],
}

impl std::fmt::Debug for LoweredCountRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoweredCountRequest")
            .field("adapter", &self.adapter)
            .field("header_count", &self.headers.len())
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// The request fields supported by the Anthropic Messages count endpoint, including
/// beta fields. Generation-only parameters such as `max_tokens` are excluded.
/// Native blocks, tools, cache controls and output schemas are retained verbatim
/// as JSON values. The lowered body is never changed.
///
/// # Errors
///
/// If the body is not a JSON object with a model and an array of messages.
pub fn anthropic_count_body(body: &[u8]) -> Result<Vec<u8>, serde_json::Error> {
    use serde::de::Error;
    let mut fields: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(body)?;
    if !fields
        .get("model")
        .is_some_and(serde_json::Value::is_string)
        || !fields
            .get("messages")
            .is_some_and(serde_json::Value::is_array)
    {
        return Err(serde_json::Error::custom(
            "expected a model and messages array",
        ));
    }
    fields.retain(|name, _| {
        matches!(
            name.as_str(),
            "model"
                | "messages"
                | "system"
                | "tools"
                | "tool_choice"
                | "thinking"
                | "output_config"
                | "cache_control"
                | "speed"
                | "billing_policy"
                | "compaction"
                | "context_management"
                | "mcp_servers"
        )
    });
    serde_json::to_vec(&fields)
}

/// An input prediction that can be made before the request is sent.
///
/// It holds one count of each kind: [`baseline`](Self::baseline), the
/// offline count, and [`estimated`](Self::estimated), the prediction of
/// what the provider will bill. Both serialize as bare numbers, as they did
/// when they were `u64`, so journaled transport attempts still read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputEstimate {
    /// Provider registration used for the dispatch.
    pub provider: String,
    /// Requested model.
    pub model: String,
    /// Versioned family used to compute the baseline.
    pub family: crate::estimator::TokenizerFamily,
    /// Digest of an auxiliary invocation's system blocks and tool declarations.
    /// Ordinary invocations use the epoch's preamble and omit this value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preamble_override: Option<String>,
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
        adjusted(baseline, self.baseline, self.estimated)
    }

    /// Applies the previous request's framing and tool overhead residual exactly
    /// once. Callers supply a sample from the same adapter version and preamble.
    /// An incompatible provider, model or tokenizer leaves the baseline intact.
    /// Returns whether this sample was compatible.
    pub fn calibrate(&mut self, previous: &Reconciliation) -> bool {
        let past = &previous.prediction;
        if self.preamble_override != past.preamble_override
            || (self.provider.as_str(), self.model.as_str(), &self.family)
                != (past.provider.as_str(), past.model.as_str(), &past.family)
        {
            return false;
        }
        self.estimated = adjusted(self.baseline, past.baseline, previous.reported);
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
/// billed tokens. The overhead, `observed` less `previous_baseline`, is
/// additive and may be negative. The result saturates at zero and at
/// `u64::MAX`.
///
/// This is where calibration converts a baseline count to a billed one;
/// [`InputEstimate::at_baseline`] and [`InputEstimate::calibrate`] call it.
/// Under this model a difference of counts is the same in either kind,
/// which the marginal conversions in `verona_types` rely on.
fn adjusted(
    baseline: BaselineTokens,
    previous_baseline: BaselineTokens,
    observed: BilledTokens,
) -> BilledTokens {
    let (baseline, previous, observed) = (baseline.get(), previous_baseline.get(), observed.get());
    BilledTokens::new(if observed >= previous {
        baseline.saturating_add(observed - previous)
    } else {
        baseline.saturating_sub(previous - observed)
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
        estimate.calibrate(&sample);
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
        assert_eq!(under.at_baseline(BaselineTokens::new(900)), billed(600));
        assert_eq!(
            under.at_baseline(BaselineTokens::new(100)),
            BilledTokens::ZERO
        );

        let uncalibrated = prediction(1_000);
        assert_eq!(
            uncalibrated.at_baseline(BaselineTokens::new(900)),
            BaselineTokens::new(900).as_uncalibrated_billed()
        );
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

    proptest! {
        #[test]
        fn separate_preambles_do_not_calibrate_each_other(baseline: u64, past: u64, actual: u64) {
            let mut auxiliary = prediction(past);
            auxiliary.preamble_override = Some("alternate-system-and-tools".to_owned());
            let mut main = prediction(baseline);
            prop_assert!(!main.calibrate(&auxiliary.reconcile(billed(actual), BilledTokens::ZERO)));
            prop_assert!(!auxiliary.calibrate(&main.reconcile(billed(actual), BilledTokens::ZERO)));
            prop_assert_eq!(main.estimated, billed(baseline));
            prop_assert_eq!(auxiliary.estimated, billed(past));
        }

        #[test]
        fn past_residual_is_applied_once_and_clamped(baseline: u64, past: u64, actual: u64, observed: u64, margin: u64) {
            let sample = prediction(past).reconcile(billed(actual), BilledTokens::ZERO);
            let mut next = prediction(baseline);
            next.calibrate(&sample);
            next.calibrate(&sample);
            let reference = (i128::from(baseline) + i128::from(actual) - i128::from(past))
                .clamp(0, i128::from(u64::MAX));
            prop_assert_eq!(i128::from(next.estimated.get()), reference);
            let check = next.reconcile(billed(observed), billed(margin));
            prop_assert_eq!(check.absolute_error, billed(observed).abs_diff(next.estimated));
            prop_assert_eq!(check.outside_margin, check.absolute_error > billed(margin));
            prop_assert_eq!(serde_json::from_slice::<Reconciliation>(&serde_json::to_vec(&check).unwrap()).unwrap(), check);
        }

        #[test]
        fn a_marginal_difference_matches_the_whole_request_difference(baseline: u64, previous: u64, observed: u64, item in 0..1_000_000u64) {
            // Adding an item to a request moves its calibrated billed count
            // by the item's marginal cost, unless a bound is reached.
            let mut estimate = prediction(previous);
            estimate.estimated = billed(observed);
            let base = BaselineTokens::new(baseline);
            let grown = base.saturating_add(BaselineTokens::new(item));
            let (before, after) = (estimate.at_baseline(base), estimate.at_baseline(grown));
            if before > BilledTokens::ZERO && after < billed(u64::MAX) && grown.get() == baseline + item {
                prop_assert_eq!(
                    after.saturating_sub(before),
                    grown.saturating_sub(base).as_marginal_billed()
                );
            }
        }
    }
}
