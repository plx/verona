//! Offline estimates for versioned Claude model IDs (#166).
//!
//! ctok-rs reconstructs a provider's *single user message* count. Verona
//! counts fragments independently of framing, so it removes the family's
//! fixed message overhead. The remaining estimate includes the tokenizer's
//! normalization and boundary behavior. Empty fragments always cost zero.

use std::sync::Arc;

use ctok_rs::Family;
use verona_types::{ANTHROPIC_ADAPTER, AdapterId, ModelIdParts};

use crate::estimator::{
    EstimatorRegistry, Precision, TokenEstimate, TokenEstimator, TokenizerFamily,
};

/// Claude text estimator with a cache key for the pinned vocabulary and frame.
#[derive(Clone, Debug)]
pub struct ClaudeEstimator {
    version: Family,
    family: TokenizerFamily,
}

static FAMILIES: [ClaudeEstimator; 3] = [
    ClaudeEstimator::new(Family::V3, "ctok-0.1.3-v3"),
    ClaudeEstimator::new(Family::V4_7, "ctok-0.1.3-v4.7"),
    ClaudeEstimator::new(Family::V4_8, "ctok-0.1.3-v4.8"),
];

impl ClaudeEstimator {
    const fn new(version: Family, family: &'static str) -> Self {
        Self {
            version,
            family: TokenizerFamily::from_static(family),
        }
    }

    /// Resolves an Anthropic model ID in either name order, including its
    /// dated or `latest` alias and its platform forms, by the model line and
    /// version that [`ModelIdParts`] reads. A version number and one of the
    /// lines `opus`, `sonnet`, `haiku` or `fable` are required. Versions from
    /// 4.8 onward use ctok's reconstructed 4.8 family.
    #[must_use]
    pub fn for_model(adapter: &AdapterId, model: &str) -> Option<&'static Self> {
        if adapter != &*ANTHROPIC_ADAPTER {
            return None;
        }
        let claude = ModelIdParts::parse(model).claude()?;
        if !matches!(claude.line()?, "opus" | "sonnet" | "haiku" | "fable") {
            return None;
        }
        let parsed = Family::from_version(&claude.version()?.replace('-', ".")).ok()?;
        FAMILIES
            .iter()
            .find(|candidate| candidate.version == parsed)
    }

    /// Estimate a single user message including this tokenizer family's fixed
    /// frame. Compare like-for-like with the count endpoint for plain text
    /// without tools or a system prompt (#245). For fragments, use
    /// [`TokenEstimator::count_text`] to avoid paying that frame repeatedly.
    ///
    /// # Panics
    ///
    /// Panics if the pinned ctok vocabulary embedded in this build cannot load.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "the vocabulary is compiled into the binary, and the tests load every family"
    )]
    pub fn count_user_message(&self, text: &str) -> TokenEstimate {
        let counter = ctok_rs::counter(self.version).expect("pinned embedded ctok vocabulary");
        TokenEstimate::new(counter.count(text) as u64, Precision::Offline)
    }

    pub(crate) fn register_all(registry: &mut EstimatorRegistry) {
        for estimator in &FAMILIES {
            registry.register(Arc::new(estimator.clone()));
        }
    }
}

impl TokenEstimator for ClaudeEstimator {
    fn family(&self) -> &TokenizerFamily {
        &self.family
    }

    #[expect(
        clippy::expect_used,
        reason = "the vocabulary is compiled into the binary, and the tests load every family"
    )]
    fn count_text(&self, text: &str) -> TokenEstimate {
        let tokens = if text.is_empty() {
            // Older generations' full empty message includes a boundary
            // token in addition to the fixed frame. A fragment has neither.
            0
        } else {
            let counter = ctok_rs::counter(self.version).expect("pinned embedded ctok vocabulary");
            counter.count(text) - counter.message_overhead()
        };
        TokenEstimate::new(tokens as u64, Precision::Offline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use verona_types::BaselineTokens;

    #[test]
    fn published_single_message_counts_become_unframed_fragment_estimates() {
        // Reference counts and family frame sizes from ctok-rs 0.1.3 tests/api.rs.
        for (model, family, full_message, frame, empty_message) in [
            ("claude-3-5-sonnet-20241022", "v3", 10, 7, 8),
            ("claude-opus-4-7", "v4.7", 15, 11, 12),
            ("claude-fable-5", "v4.8", 10, 6, 6),
        ] {
            let estimator = ClaudeEstimator::for_model(&ANTHROPIC_ADAPTER, model).unwrap();
            assert!(estimator.family().as_str().ends_with(family));
            let counter = ctok_rs::counter(estimator.version).unwrap();
            assert_eq!(counter.message_overhead(), frame);
            assert_eq!(counter.count(""), empty_message);
            assert_eq!(
                estimator.count_user_message("").tokens.get(),
                empty_message as u64
            );
            assert_eq!(
                estimator.count_user_message("hello, world"),
                TokenEstimate::new(full_message as u64, Precision::Offline)
            );
            assert_eq!(
                estimator.count_text(""),
                TokenEstimate::new(0, Precision::Offline)
            );
            assert_eq!(
                estimator.count_text("hello, world"),
                TokenEstimate::new((full_message - frame) as u64, Precision::Offline)
            );
        }
    }

    #[test]
    fn versioned_names_and_aliases_route_without_guessing_other_models() {
        let registry = EstimatorRegistry::default();
        for (model, family) in [
            ("claude-3-haiku-20240307", "v3"),
            ("claude-opus-4-20250514", "v3"),
            ("claude-3.7-sonnet-latest", "v3"),
            ("claude-3-5-haiku-latest", "v3"),
            ("claude-sonnet-4-6", "v3"),
            ("claude-opus-4.7", "v4.7"),
            ("claude-opus-4-8", "v4.8"),
            ("claude-opus-4-10", "v4.8"),
            ("claude-sonnet-5", "v4.8"),
            ("claude-opus-5-5", "v4.8"),
            ("claude-opus-5-6", "v4.8"),
            ("claude-sonnet-5-6", "v4.8"),
            // Platform forms of the same models read with the same grammar.
            ("anthropic.claude-opus-4-7", "v4.7"),
            ("us.anthropic.claude-sonnet-4-6", "v3"),
            ("anthropic.claude-haiku-4-5-20251001-v1:0", "v3"),
            ("claude-opus-4-5@20251101", "v3"),
            ("anthropic/claude-opus-4.8", "v4.8"),
        ] {
            assert!(
                registry
                    .estimator_for(&ANTHROPIC_ADAPTER, model)
                    .family()
                    .as_str()
                    .ends_with(family),
                "{model}"
            );
        }
        for (provider, model) in [
            ("openai", "claude-opus-4-7"),
            ("anthropic", "gpt-4o"),
            ("anthropic", "claude-opus-latest"),
            ("anthropic", "claude-2-sonnet"),
            ("anthropic", "claude-haiku-4-x"),
            ("anthropic", "claude-example-5"),
            ("anthropic", "claude-mythos-preview"),
            ("anthropic", "claude-opus-4-2025"),
        ] {
            assert!(ClaudeEstimator::for_model(&provider.into(), model).is_none());
        }
    }

    proptest! {
        #[test]
        fn unicode_and_whitespace_fragments_fit_the_budget(text in "(?s).{0,70}", budget in 0_u64..32, family in 0_usize..3) {
            let estimator = &FAMILIES[family];
            let budget = BaselineTokens::new(budget);
            let prefix = estimator.fit_to_budget(&text,budget);
            prop_assert!(text.starts_with(prefix));
            prop_assert!(estimator.count_text(prefix).tokens <= budget);
            if !text.is_empty() {
                let counter = ctok_rs::counter(estimator.version).unwrap();
                prop_assert_eq!(estimator.count_text(&text).tokens.get() + counter.message_overhead() as u64, counter.count(&text) as u64);
            }
        }
    }
}
