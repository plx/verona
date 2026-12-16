//! Whole-request reference counts and reconciliation against provider usage (#225).

use serde::{Deserialize, Serialize};
use verona_types::{ModelId, ProviderId};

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preamble_override: Option<String>,
    /// Offline estimate including visible tool schemas and default framing.
    pub baseline: u64,
    /// Prediction after applying a compatible prior overhead observation.
    pub estimated: u64,
}

impl InputEstimate {
    /// Predicts an alternative request's input cost with this dispatch's
    /// calibrated overhead. Its provider, model, tokenizer and preamble must
    /// be the same. The baseline is the full replacement request's offline cost.
    #[must_use]
    pub fn at_baseline(&self, baseline: u64) -> u64 {
        adjusted(baseline, self.baseline, self.estimated)
    }

    /// Applies the previous request's framing and tool overhead residual exactly
    /// once. Callers supply a sample from the same adapter version and preamble.
    /// An incompatible provider, model or tokenizer leaves the baseline intact.
    /// Returns whether this sample was compatible.
    pub fn calibrate(&mut self, previous: &Reconciliation) -> bool {
        let past = &previous.prediction;
        if self.preamble_override != past.preamble_override
            || (&self.provider, &self.model, &self.family)
                != (&past.provider, &past.model, &past.family)
        {
            return false;
        }
        self.estimated = adjusted(self.baseline, past.baseline, previous.reported);
        true
    }

    /// Compares the pre-dispatch prediction with total reported input. The
    /// tolerance is inclusive and supplied in tokens.
    #[must_use]
    pub fn reconcile(&self, reported: u64, margin: u64) -> Reconciliation {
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

fn adjusted(baseline: u64, previous_baseline: u64, observed: u64) -> u64 {
    if observed >= previous_baseline {
        baseline.saturating_add(observed - previous_baseline)
    } else {
        baseline.saturating_sub(previous_baseline - observed)
    }
}

/// The prediction, actual input usage and measured error for one response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reconciliation {
    /// Estimate available before dispatch.
    #[serde(flatten)]
    pub prediction: InputEstimate,
    /// All input tokens, including cache reads and writes.
    pub reported: u64,
    /// Absolute difference between estimate and reported input.
    pub absolute_error: u64,
    /// Largest absolute error considered within tolerance, inclusive.
    pub margin: u64,
    /// Whether the measured error exceeded the configured tolerance.
    pub outside_margin: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimator::TokenizerFamily;
    use proptest::prelude::*;

    fn prediction(baseline: u64) -> InputEstimate {
        InputEstimate {
            provider: "local".into(),
            model: "model".into(),
            family: TokenizerFamily::HEURISTIC,
            preamble_override: None,
            baseline,
            estimated: baseline,
        }
    }

    #[test]
    fn margin_is_inclusive_and_incompatible_models_do_not_train_each_other() {
        let mut estimate = prediction(100);
        assert!(!estimate.reconcile(90, 10).outside_margin);
        assert!(estimate.reconcile(89, 10).outside_margin);
        assert!(estimate.reconcile(111, 10).outside_margin);
        let mut sample = estimate.reconcile(1000, 0);
        sample.prediction.model = "other".into();
        estimate.calibrate(&sample);
        assert_eq!(estimate.estimated, 100);
    }

    proptest! {
        #[test]
        fn separate_preambles_do_not_calibrate_each_other(baseline: u64, past: u64, actual: u64) {
            let mut auxiliary = prediction(past);
            auxiliary.preamble_override = Some("alternate-system-and-tools".to_owned());
            let mut main = prediction(baseline);
            prop_assert!(!main.calibrate(&auxiliary.reconcile(actual, 0)));
            prop_assert!(!auxiliary.calibrate(&main.reconcile(actual, 0)));
            prop_assert_eq!(main.estimated, baseline);
            prop_assert_eq!(auxiliary.estimated, past);
        }

        #[test]
        fn past_residual_is_applied_once_and_clamped(baseline: u64, past: u64, actual: u64, observed: u64, margin: u64) {
            let sample = prediction(past).reconcile(actual, 0);
            let mut next = prediction(baseline);
            next.calibrate(&sample);
            next.calibrate(&sample);
            let reference = (i128::from(baseline) + i128::from(actual) - i128::from(past))
                .clamp(0, i128::from(u64::MAX));
            prop_assert_eq!(i128::from(next.estimated), reference);
            let check = next.reconcile(observed, margin);
            prop_assert_eq!(check.absolute_error, observed.abs_diff(next.estimated));
            prop_assert_eq!(check.outside_margin, check.absolute_error > margin);
            prop_assert_eq!(serde_json::from_slice::<Reconciliation>(&serde_json::to_vec(&check).unwrap()).unwrap(), check);
        }
    }
}
