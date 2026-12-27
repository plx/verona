//! Complete native JSON evidence and independent display budgets (#1590).

use serde_json::Value;
use verona_store::objects::ObjectError;
use verona_tokens::estimator::fit_to_budget;
use verona_tools::result::{CheckedEvidence, ExecutionStatus, NativeResult};
use verona_tools::validate::{
    NativeJsonError, NativeSchema, NativeSchemaError, SchemaBoundary, decode_native_json,
};
use verona_types::{ByteSize, MediaType};

use super::Spiller;

/// Host retention limits for the complete encoded JSON value. These limits
/// never describe how much the original operation examined or displayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvidenceLimits {
    /// Keep at most this much JSON in the operation receipt.
    pub inline: ByteSize,
    /// Above this ceiling retain no value, even if the inline limit is larger.
    pub retained: ByteSize,
}

impl Default for EvidenceLimits {
    fn default() -> Self {
        Self {
            inline: ByteSize::from_kib(32),
            retained: ByteSize::from_mib(1),
        }
    }
}

/// The evidence could not be stored or verified.
#[derive(Debug, thiserror::Error)]
pub enum EvidenceError {
    /// Failed to access an immutable object.
    #[error(transparent)]
    Store(#[from] ObjectError),
    /// Unable to encode the complete checked value.
    #[error("cannot encode the checked result")]
    Encode(#[from] serde_json::Error),
    /// The stored object was not a valid native document.
    #[error(transparent)]
    Decode(#[from] NativeJsonError),
    /// The value failed its bound contract.
    #[error(transparent)]
    Contract(#[from] NativeSchemaError),
    /// The selected contract, operation or object is incompatible.
    #[error("the result does not match the recorded contract or size")]
    Mismatch,
    /// No complete checked value is available.
    #[error("no complete checked result is available")]
    Unavailable,
}

impl Spiller {
    /// Retain the complete value after the host's secret check. A partial
    /// capture has no handle and cannot pass for a checked object. The
    /// ordinary text spill reader grants no access to this reference.
    ///
    /// # Errors
    ///
    /// Refuses invalid successes and returns the original storage error.
    pub fn retain_evidence(
        &self,
        schema: &NativeSchema,
        value: &Value,
        limits: EvidenceLimits,
    ) -> Result<CheckedEvidence, EvidenceError> {
        if schema.boundary() != SchemaBoundary::Success {
            return Err(EvidenceError::Mismatch);
        }
        schema.validate(value)?;
        let encoded = serde_json::to_vec(value)?;
        let bytes = ByteSize::from_len(encoded.len());
        if bytes > limits.retained {
            return Ok(CheckedEvidence::OverLimit {
                bytes,
                limit: limits.retained,
            });
        }
        if bytes <= limits.inline {
            return Ok(CheckedEvidence::Inline {
                value: value.clone(),
            });
        }
        let stored = self.store.put(&MediaType::JSON, &encoded)?;
        // A deduplicating put can reuse an existing entry by its metadata.
        // Check the stored bytes before marking that entry complete.
        if !stored.created {
            self.store.get(&stored.meta.digest)?;
        }
        Ok(CheckedEvidence::Object {
            object_ref: stored.meta.object_ref(),
            bytes,
        })
    }

    /// Resolve a previously authorized operation receipt. The object store
    /// verifies the digest. Recheck the complete size, schema identity and
    /// contents before returning any value to a renderer.
    ///
    /// # Errors
    ///
    /// Rejects absent, incomplete, corrupt and incompatible evidence.
    pub fn read_evidence(
        &self,
        result: &NativeResult,
        schema: &NativeSchema,
    ) -> Result<Value, EvidenceError> {
        if result.status != ExecutionStatus::Success || !result.contract.matches(schema) {
            return Err(EvidenceError::Mismatch);
        }
        let value = match &result.evidence {
            CheckedEvidence::Inline { value } => value.clone(),
            CheckedEvidence::Object { object_ref, bytes } => {
                let stored = self.store.get(object_ref.as_digest())?;
                if ByteSize::from_len(stored.bytes.len()) != *bytes {
                    return Err(EvidenceError::Mismatch);
                }
                decode_native_json(&stored.bytes, *bytes)?
            }
            CheckedEvidence::OverLimit { .. }
            | CheckedEvidence::Redacted
            | CheckedEvidence::Unavailable
            | CheckedEvidence::None => return Err(EvidenceError::Unavailable),
        };
        schema.validate(&value)?;
        Ok(value)
    }

    /// Fit a host diagnostic or measure a candidate presentation without
    /// persisting another copy of the evidence.
    #[must_use]
    pub fn fit_preview<'a>(&self, tool: &str, text: &'a str) -> &'a str {
        let limits = self.policy.limits_for(tool);
        let max = limits.max_bytes.to_usize().unwrap_or(usize::MAX);
        let end = text.floor_char_boundary(max.min(text.len()));
        fit_to_budget(&*self.estimator, &text[..end], limits.max_tokens)
    }
}
