//! Estimators for tests that need predictable token counts.
//!
//! Owned by #756: shared test helpers. Compiled for this crate's own tests,
//! and for other crates' tests through the `test-support` feature.

use crate::estimator::{Precision, TokenEstimate, TokenEstimator, TokenizerFamily};

/// Counts one token per `char`, like a tokenizer without merges.
///
/// [`PerChar::default`] counts for the `per-char` family; [`PerChar::new`]
/// counts for another.
#[derive(Debug)]
pub struct PerChar(TokenizerFamily);

impl PerChar {
    /// An estimator that counts for `family`.
    #[must_use]
    pub fn new(family: TokenizerFamily) -> Self {
        Self(family)
    }
}

impl Default for PerChar {
    fn default() -> Self {
        Self::new(TokenizerFamily::from_static("per-char"))
    }
}

impl TokenEstimator for PerChar {
    fn family(&self) -> &TokenizerFamily {
        &self.0
    }

    fn count_text(&self, text: &str) -> TokenEstimate {
        TokenEstimate::new(text.chars().count() as u64, Precision::Offline)
    }
}
