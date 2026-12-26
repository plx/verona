//! Offline token counts for recognized OpenAI model encodings (#167).
//!
//! The model map and vocabulary come from the same pinned tiktoken-rs
//! release. Its six distinct vocabularies have separate count-cache keys.
//! Text is encoded as ordinary user content, including literal special-token
//! spellings. A provider's request framing is outside this text estimate.

use std::sync::Arc;

use tiktoken_rs::tokenizer::{Tokenizer, get_tokenizer};
use verona_types::{AdapterId, OPENAI_ADAPTER};

use crate::estimator::{
    EstimatorRegistry, Precision, TokenEstimate, TokenEstimator, TokenizerFamily,
};

/// A text estimator using an embedded OpenAI vocabulary. The expensive BPE
/// tables are shared across threads and initialized on the first count.
#[derive(Debug, Clone)]
pub struct TiktokenEstimator {
    encoding: Tokenizer,
    family: TokenizerFamily,
}

static ENCODINGS: [TiktokenEstimator; 6] = [
    TiktokenEstimator::new(Tokenizer::O200kBase, "tiktoken-0.12.1-o200k_base"),
    TiktokenEstimator::new(Tokenizer::O200kHarmony, "tiktoken-0.12.1-o200k_harmony"),
    TiktokenEstimator::new(Tokenizer::Cl100kBase, "tiktoken-0.12.1-cl100k_base"),
    TiktokenEstimator::new(Tokenizer::P50kBase, "tiktoken-0.12.1-p50k_base"),
    TiktokenEstimator::new(Tokenizer::P50kEdit, "tiktoken-0.12.1-p50k_edit"),
    TiktokenEstimator::new(Tokenizer::R50kBase, "tiktoken-0.12.1-r50k_base"),
];

impl TiktokenEstimator {
    const fn new(encoding: Tokenizer, family: &'static str) -> Self {
        Self {
            encoding,
            family: TokenizerFamily::from_static(family),
        }
    }

    /// Resolves an OpenAI model, including known dated and fine-tuned names.
    /// Returns `None` for other providers and for models the pin cannot map.
    #[must_use]
    pub fn for_model(adapter: &AdapterId, model: &str) -> Option<&'static Self> {
        if adapter != &*OPENAI_ADAPTER {
            return None;
        }
        let mut encoding = get_tokenizer(model)?;
        if encoding == Tokenizer::Gpt2 {
            encoding = Tokenizer::R50kBase;
        }
        ENCODINGS.iter().find(|est| est.encoding == encoding)
    }

    pub(crate) fn register_all(registry: &mut EstimatorRegistry) {
        for estimator in &ENCODINGS {
            registry.register(Arc::new(estimator.clone()));
        }
    }
}

impl TokenEstimator for TiktokenEstimator {
    fn family(&self) -> &TokenizerFamily {
        &self.family
    }

    #[expect(
        clippy::expect_used,
        reason = "the vocabulary is compiled into the binary, and the tests load every encoding"
    )]
    fn count_text(&self, text: &str) -> TokenEstimate {
        let bpe =
            tiktoken_rs::bpe_for_tokenizer(self.encoding).expect("embedded tiktoken vocabulary");
        TokenEstimate::new(bpe.count_ordinary(text) as u64, Precision::Offline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use verona_types::BaselineTokens;

    #[test]
    fn published_counts_distinguish_the_four_main_encodings() {
        // OpenAI Cookbook, "How to count tokens with tiktoken", examples 5.1–5.3.
        let examples = [
            "antidisestablishmentarianism",
            "2 + 2 = 4",
            "お誕生日おめでとう",
        ];
        for (model, expected) in [
            ("davinci", [5, 5, 14]),
            ("text-davinci-003", [5, 5, 14]),
            ("gpt-4", [6, 7, 9]),
            ("gpt-4o", [6, 7, 8]),
        ] {
            let est = TiktokenEstimator::for_model(&OPENAI_ADAPTER, model).unwrap();
            for (text, count) in examples.iter().zip(expected) {
                assert_eq!(
                    est.count_text(text),
                    TokenEstimate::new(count, Precision::Offline),
                    "{model}: {text}"
                );
            }
            assert_eq!(est.count_text("").tokens, BaselineTokens::ZERO);
            assert!(est.count_text("<|endoftext|>").tokens.get() > 1);
        }
    }

    #[test]
    fn registry_resolves_upstream_names_without_guessing_other_models_or_providers() {
        let registry = EstimatorRegistry::default();
        for (model, family) in [
            ("gpt-4o-2024-05-13", "o200k_base"),
            ("ft:gpt-4o-mini:org:label", "o200k_base"),
            ("gpt-5-mini", "o200k_base"),
            ("gpt-4-0613", "cl100k_base"),
            ("gpt-oss-20b", "o200k_harmony"),
            ("text-davinci-edit-001", "p50k_edit"),
            ("gpt2", "r50k_base"),
        ] {
            let selected = registry.estimator_for(&OPENAI_ADAPTER, model);
            assert!(selected.family().as_str().ends_with(family));
            assert_eq!(
                selected.count_text("hello world"),
                TokenEstimate::new(2, Precision::Offline)
            );
        }
        for (provider, model) in [
            ("anthropic", "gpt-4o"),
            ("openai", "claude-opus-5-5"),
            ("openai", "unmapped-model"),
            ("local", "gpt-4"),
        ] {
            assert!(TiktokenEstimator::for_model(&provider.into(), model).is_none());
            assert_eq!(
                registry.estimator_for(&provider.into(), model).family(),
                &TokenizerFamily::HEURISTIC
            );
        }
        assert_eq!(
            EstimatorRegistry::new(Arc::clone(registry.fallback()))
                .family_for(&OPENAI_ADAPTER, "gpt-4o"),
            None
        );
    }

    proptest! {
        #[test]
        fn unicode_prefixes_fit_the_token_budget(text in ".{0,120}", budget in 0_u64..48) {
            let estimator = TiktokenEstimator::for_model(&OPENAI_ADAPTER,"gpt-4o").unwrap();
            let budget = BaselineTokens::new(budget);
            let prefix = estimator.fit_to_budget(&text,budget);
            prop_assert!(text.starts_with(prefix));
            prop_assert!(estimator.count_text(prefix).tokens <= budget);
        }
    }
}
