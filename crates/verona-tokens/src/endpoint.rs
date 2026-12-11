//! Whole-request reference counts and reconciliation against provider usage (#225).

use serde::{Deserialize, Serialize};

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
    if !fields.get("model").is_some_and(serde_json::Value::is_string)
        || !fields.get("messages").is_some_and(serde_json::Value::is_array)
    {
        return Err(serde_json::Error::custom("expected a model and messages array"));
    }
    fields.retain(|name, _| matches!(name.as_str(),
        "model" | "messages" | "system" | "tools" | "tool_choice" | "thinking"
        | "output_config" | "cache_control" | "speed" | "billing_policy" | "compaction"
        | "context_management" | "mcp_servers"
    ));
    serde_json::to_vec(&fields)
}

/// A per-request estimate compared with observed input usage, in tokens.
///
/// The baseline already covers visible text, tool schemas and estimated framing.
/// The estimate includes the residual overhead learned from an earlier request
/// made with the same provider, model, tokenizer and epoch preamble.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reconciliation {
    /// Provider registration used for the dispatch.
    pub provider: String,
    /// Requested model.
    pub model: String,
    /// Versioned family used to compute the baseline.
    pub family: crate::estimator::TokenizerFamily,
    /// Offline estimate before applying a prior observation.
    pub baseline: u64,
    /// Calibrated estimate available before dispatch.
    pub estimated: u64,
    /// Actual uncached, cache-read and cache-write input tokens together.
    pub reported: u64,
    /// Absolute difference between estimate and reported input.
    pub absolute_error: u64,
    /// Largest absolute error considered within tolerance, inclusive.
    pub margin: u64,
}

impl Reconciliation {
    /// Whether the prediction error exceeds its recorded tolerance.
    #[must_use]
    pub fn outside_margin(&self) -> bool {
        self.absolute_error > self.margin
    }

    /// Accounts for unmodeled overhead using the observed residual, once.
    /// Both overestimates and underestimates are corrected.
    #[must_use]
    pub fn calibrate(&self, baseline: u64) -> u64 {
        if self.reported >= self.baseline {
            baseline.saturating_add(self.reported - self.baseline)
        } else {
            baseline.saturating_sub(self.baseline - self.reported)
        }
    }
}
