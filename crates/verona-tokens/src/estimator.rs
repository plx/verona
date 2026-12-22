//! The token estimator interface, the estimator registry, and fitting text
//! to a token budget.
//!
//! Owned by #58: Token estimator trait, heuristic fallback, and count cache.
//!
//! Every token count in Verona goes through [`TokenEstimator`]. An estimator
//! belongs to one [`TokenizerFamily`] and counts text synchronously. Each
//! [`TokenEstimate`] carries a [`Precision`] so callers know how far to
//! trust it. An estimator may also count a whole [`CountRequest`]
//! asynchronously. The engine never does. Only the scheduled token drift
//! check (`crates/verona-tokens/tests/token_drift.rs`) asks a provider's
//! count endpoint for a reference count this way.
//!
//! [`EstimatorRegistry`] maps a provider and model to a tokenizer family, and
//! a tokenizer family to an estimator, falling back to the conservative
//! [`HeuristicEstimator`] when nothing
//! more specific is registered.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use verona_types::{AdapterId, BaselineTokens, ModelId};

use crate::heuristic::HeuristicEstimator;

/// Identifies a tokenizer: two estimators with the same family must produce
/// the same count for the same text.
///
/// Families are compared by their string id, such as `"heuristic"` or
/// `"claude-opus-4-8"`. The id is also part of the
/// [`CountCache`](crate::cache::CountCache) key, so an estimator whose counts
/// change must use a new family id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TokenizerFamily(Cow<'static, str>);

impl TokenizerFamily {
    /// The family of [`HeuristicEstimator`].
    pub const HEURISTIC: Self = Self::from_static("heuristic");

    /// Creates a family from a static string, usable in `const` items.
    #[must_use]
    pub const fn from_static(id: &'static str) -> Self {
        Self(Cow::Borrowed(id))
    }

    /// Creates a family from any string.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(Cow::Owned(id.into()))
    }

    /// The family's string id.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TokenizerFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How a token count was obtained, and so how far to trust it.
///
/// The variants are ordered from least to most trustworthy, so
/// `a.precision < b.precision` means `b` is the better estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Precision {
    /// A rule of thumb with no tokenizer behind it. Meant to over-count.
    Heuristic,
    /// A local tokenizer that matches, or closely reconstructs, the
    /// provider's tokenizer, computed without a network call.
    Offline,
    /// The provider's own count, such as a count endpoint's answer.
    Exact,
}

/// A token count together with how it was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TokenEstimate {
    /// The number of tokens: a baseline count, even when the provider's
    /// count endpoint gave it ([`Precision::Exact`]).
    pub tokens: BaselineTokens,
    /// How the count was obtained.
    pub precision: Precision,
}

impl TokenEstimate {
    /// Creates an estimate of `tokens` baseline tokens.
    #[must_use]
    pub const fn new(tokens: u64, precision: Precision) -> Self {
        Self {
            tokens: BaselineTokens::new(tokens),
            precision,
        }
    }

    /// Whether this count came from the provider itself. The token drift
    /// check uses it to accept only a provider's reference count.
    #[must_use]
    pub const fn is_exact(&self) -> bool {
        matches!(self.precision, Precision::Exact)
    }
}

/// One message of a [`CountRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountMessage {
    /// The message's role as the provider names it, such as `"user"`.
    pub role: String,
    /// The message's text, with non-text content rendered as text.
    pub text: String,
}

/// The parts of a model request that a whole-request count needs.
///
/// This shape is text only. The engine estimates its own requests from
/// their fragments and never builds one. It exists for the scheduled token
/// drift check (`crates/verona-tokens/tests/token_drift.rs`), which sends
/// fixed messages to a provider's count endpoint through
/// [`TokenEstimator::count_request`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountRequest {
    /// The provider's model id.
    pub model: ModelId,
    /// The system prompt, if any.
    pub system: Option<String>,
    /// The conversation, oldest first.
    pub messages: Vec<CountMessage>,
    /// Each tool definition, serialized as the provider receives it.
    pub tools: Vec<String>,
}

/// Why a whole-request count failed.
#[derive(Debug, thiserror::Error)]
pub enum EstimateError {
    /// The estimator's backend, such as a count endpoint, failed.
    #[error("token count failed: {message}")]
    Backend {
        /// What went wrong.
        message: String,
        /// The underlying error, if any.
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },
}

/// Counts tokens for one tokenizer family.
///
/// Implementations must be deterministic: the same text always yields the
/// same count. [`count_text`](Self::count_text) must return zero for the
/// empty string.
#[async_trait]
pub trait TokenEstimator: fmt::Debug + Send + Sync {
    /// The tokenizer family this estimator counts for.
    fn family(&self) -> &TokenizerFamily;

    /// Counts the tokens in `text`.
    fn count_text(&self, text: &str) -> TokenEstimate;

    /// Counts a whole request, including any per-message and tool overhead.
    ///
    /// Returns `Ok(None)` when the estimator cannot count whole requests,
    /// which is the default. The engine does not call this. The scheduled
    /// token drift check (`crates/verona-tokens/tests/token_drift.rs`) uses
    /// it to get a provider's reference count.
    ///
    /// # Errors
    ///
    /// Returns [`EstimateError`] when the estimator supports whole-request
    /// counts but its backend fails.
    async fn count_request(
        &self,
        request: &CountRequest,
    ) -> Result<Option<TokenEstimate>, EstimateError> {
        let _ = request;
        Ok(None)
    }

    /// Returns a prefix of `text` within `budget`. See [`fit_to_budget`]
    /// for when the prefix is guaranteed to be the longest that fits.
    fn fit_to_budget<'a>(&self, text: &'a str, budget: BaselineTokens) -> &'a str {
        fit_to_budget(self, text, budget)
    }
}

/// Returns a prefix of `text` ending on a `char` boundary within the
/// baseline token budget.
///
/// The prefix is the longest that fits if appending characters never
/// reduces the count. Otherwise it still fits but may be shorter. See
/// [`fit_suffix`] for the corresponding cut from the other end.
///
/// To fit text into room left under a billed limit, convert that difference
/// with [`BilledTokens::as_marginal_baseline`](verona_types::BilledTokens::as_marginal_baseline).
pub fn fit_to_budget<'a, E>(estimator: &E, text: &'a str, budget: BaselineTokens) -> &'a str
where
    E: TokenEstimator + ?Sized,
{
    Side::Prefix.fit(estimator, text, budget)
}

/// Returns a suffix of `text` starting on a `char` boundary within the
/// baseline token budget.
///
/// The suffix is the longest that fits if prepending characters never
/// reduces the count. Otherwise it still fits but may be shorter. See
/// [`fit_to_budget`] for the corresponding prefix.
pub fn fit_suffix<'a, E>(estimator: &E, text: &'a str, budget: BaselineTokens) -> &'a str
where
    E: TokenEstimator + ?Sized,
{
    Side::Suffix.fit(estimator, text, budget)
}

#[derive(Clone, Copy)]
enum Side {
    Prefix,
    Suffix,
}

impl Side {
    fn fit<'a>(
        self,
        estimator: &(impl TokenEstimator + ?Sized),
        text: &'a str,
        budget: BaselineTokens,
    ) -> &'a str {
        if estimator.count_text(text).tokens <= budget {
            return text;
        }
        // The empty slice fits by contract. Keep one fitting boundary and
        // one over budget, even when counts fall as the slice grows.
        let (mut fits, mut over) = match self {
            Self::Prefix => (0, text.len()),
            Self::Suffix => (text.len(), 0),
        };
        loop {
            let mid = self.probe(text, fits, over);
            if mid == over {
                return self.slice(text, fits);
            }
            if estimator.count_text(self.slice(text, mid)).tokens <= budget {
                fits = mid;
            } else {
                over = mid;
            }
        }
    }

    fn slice(self, text: &str, boundary: usize) -> &str {
        match self {
            Self::Prefix => &text[..boundary],
            Self::Suffix => &text[boundary..],
        }
    }

    // Round the byte midpoint down in both directions, then snap toward
    // the fitting boundary. The order matters for nonmonotone counts.
    fn probe(self, text: &str, fits: usize, over: usize) -> usize {
        let mid = fits.midpoint(over);
        let boundary = match self {
            Self::Prefix => text.floor_char_boundary(mid),
            Self::Suffix => text.ceil_char_boundary(mid),
        };
        if boundary != fits {
            return boundary;
        }
        // Advance one character or reach the other boundary and stop.
        match self {
            Self::Prefix => text.ceil_char_boundary(fits + 1),
            Self::Suffix => text.floor_char_boundary(fits - 1),
        }
    }
}

/// Maps providers and models to tokenizer families, and tokenizer families
/// to estimators.
///
/// Lookup recognizes versioned Claude models and the names supported by the
/// pinned OpenAI tokenizer, when their families are registered, as they are
/// in the default registry. Other models use the fallback.
#[derive(Debug, Clone)]
pub struct EstimatorRegistry {
    fallback: Arc<dyn TokenEstimator>,
    estimators: HashMap<TokenizerFamily, Arc<dyn TokenEstimator>>,
}

impl Default for EstimatorRegistry {
    fn default() -> Self {
        let mut registry = Self::new(Arc::new(HeuristicEstimator::new()));
        crate::ctok::ClaudeEstimator::register_all(&mut registry);
        crate::tiktoken::TiktokenEstimator::register_all(&mut registry);
        registry
    }
}

impl EstimatorRegistry {
    /// Creates an empty registry that falls back to `fallback`.
    ///
    /// The fallback is also registered under its own family.
    #[must_use]
    pub fn new(fallback: Arc<dyn TokenEstimator>) -> Self {
        let mut estimators = HashMap::new();
        estimators.insert(fallback.family().clone(), Arc::clone(&fallback));
        Self {
            fallback,
            estimators,
        }
    }

    /// Registers `estimator` under its family, replacing any estimator
    /// already registered for that family.
    pub fn register(&mut self, estimator: Arc<dyn TokenEstimator>) -> &mut Self {
        self.estimators
            .insert(estimator.family().clone(), estimator);
        self
    }

    /// The registered tokenizer family for `adapter` and `model`, if any.
    #[must_use]
    pub fn family_for(&self, adapter: &AdapterId, model: &str) -> Option<&TokenizerFamily> {
        let family = crate::ctok::ClaudeEstimator::for_model(adapter, model)
            .map(TokenEstimator::family)
            .or_else(|| {
                crate::tiktoken::TiktokenEstimator::for_model(adapter, model)
                    .map(TokenEstimator::family)
            })?;
        self.estimators
            .get_key_value(family)
            .map(|(registered, _)| registered)
    }

    /// The estimator registered for `family`, if any.
    #[must_use]
    pub fn estimator(&self, family: &TokenizerFamily) -> Option<Arc<dyn TokenEstimator>> {
        self.estimators.get(family).cloned()
    }

    /// The estimator to use for `adapter` and `model`, falling back when
    /// no registered family matches.
    #[must_use]
    pub fn estimator_for(&self, adapter: &AdapterId, model: &str) -> Arc<dyn TokenEstimator> {
        self.family_for(adapter, model)
            .and_then(|family| self.estimator(family))
            .unwrap_or_else(|| Arc::clone(&self.fallback))
    }

    /// The fallback estimator.
    #[must_use]
    pub fn fallback(&self) -> &Arc<dyn TokenEstimator> {
        &self.fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::PerChar;

    /// A BPE merge can make a longer prefix or suffix cheaper.
    #[derive(Debug)]
    struct Bumpy;

    impl TokenEstimator for Bumpy {
        fn family(&self) -> &TokenizerFamily {
            static FAMILY: TokenizerFamily = TokenizerFamily::from_static("bumpy");
            &FAMILY
        }

        fn count_text(&self, text: &str) -> TokenEstimate {
            let n = text.len() as u64;
            let tokens = if n.is_multiple_of(3) { n / 2 } else { n };
            TokenEstimate::new(tokens, Precision::Offline)
        }
    }

    #[test]
    fn fit_returns_whole_text_when_it_fits() {
        let est = PerChar::new(TokenizerFamily::from_static("c"));
        assert_eq!(est.fit_to_budget("hello", BaselineTokens::new(5)), "hello");
        assert_eq!(est.fit_to_budget("", BaselineTokens::ZERO), "");
    }

    const TEXTS: &[&str] = &[
        "",
        "a",
        "é",
        "日",
        "🙂",
        "héllo wörld",
        "e\u{301}x生日🙂",
        "🙂aé日b🙂é",
        "日本語のテキスト🙂と絵文字🎉",
        "abcdefghijklmnopqrstuvwxyz0123456789",
    ];

    #[test]
    fn monotone_fits_match_an_exhaustive_search_of_character_boundaries() {
        let counters: [&dyn TokenEstimator; 2] = [&PerChar::default(), &HeuristicEstimator::new()];
        for est in counters {
            for &text in TEXTS {
                for n in 0..=text.len() as u64 + 1 {
                    let budget = BaselineTokens::new(n);
                    let mut boundaries = text.char_indices().map(|(i, _)| i).chain([text.len()]);
                    let end = boundaries
                        .clone()
                        .rfind(|&i| est.count_text(&text[..i]).tokens <= budget)
                        .expect("the empty prefix fits");
                    let start = boundaries
                        .find(|&i| est.count_text(&text[i..]).tokens <= budget)
                        .expect("the empty suffix fits");
                    assert_eq!(
                        (
                            est.fit_to_budget(text, budget),
                            fit_suffix(est, text, budget)
                        ),
                        (&text[..end], &text[start..]),
                        "{est:?}, {text:?}, budget {budget}"
                    );
                }
            }
        }
    }

    #[test]
    fn fit_never_exceeds_budget_for_non_monotonic_counts() {
        for &text in TEXTS {
            for n in 0..=text.len() as u64 + 1 {
                let budget = BaselineTokens::new(n);
                let head = Bumpy.fit_to_budget(text, budget);
                let tail = fit_suffix(&Bumpy, text, budget);
                assert!(text.starts_with(head) && text.ends_with(tail));
                for cut in [head, tail] {
                    assert!(
                        Bumpy.count_text(cut).tokens <= budget,
                        "{text:?}, budget {budget}"
                    );
                }
            }
        }
    }

    #[test]
    fn bumpy_keeps_the_original_midpoint_rounding_and_whole_text_check() {
        // Captured from the separate searches before #1045. With five
        // bytes the same midpoint probes two prefix bytes and three suffix
        // bytes. Bumpy counts those slices as two tokens and one token.
        for (text, n, head, tail) in [
            ("aaaaa", 1, "a", "aaa"),
            ("aaaa日", 4, "aaaa", "aaa日"),
            ("aaaé日", 3, "aaa", "aé日"),
            ("éééé", 3, "é", "é"),
            ("aaéé", 3, "aaéé", "aaéé"),
        ] {
            let budget = BaselineTokens::new(n);
            assert_eq!(Bumpy.fit_to_budget(text, budget), head);
            assert_eq!(fit_suffix(&Bumpy, text, budget), tail);
        }
    }

    #[test]
    fn registry_falls_back_to_heuristic() {
        let registry = EstimatorRegistry::default();
        for (adapter, model) in [
            ("anthropic", "claude-unknown"),
            ("bedrock", "claude-opus-4-7"),
            ("vertex", "claude-opus-4-7"),
            ("azure.r.d", "gpt-4o"),
        ] {
            let adapter = AdapterId::new(adapter);
            assert_eq!(registry.family_for(&adapter, model), None);
            let est = registry.estimator_for(&adapter, model);
            assert_eq!(est.family(), &TokenizerFamily::HEURISTIC);
        }
    }

    #[test]
    fn default_request_count_is_unsupported() {
        let est = PerChar::new(TokenizerFamily::from_static("c"));
        let request = CountRequest {
            model: "claude-opus-4-7".into(),
            system: None,
            messages: vec![],
            tools: vec![],
        };
        let result = futures::executor::block_on(est.count_request(&request));
        assert!(matches!(result, Ok(None)));
    }

    #[test]
    fn precision_orders_by_trust() {
        assert!(Precision::Heuristic < Precision::Offline);
        assert!(Precision::Offline < Precision::Exact);
        assert!(TokenEstimate::new(1, Precision::Exact).is_exact());
    }
}
