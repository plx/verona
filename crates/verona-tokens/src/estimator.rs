//! The token estimator interface, the estimator registry, and fitting text
//! to a token budget.
//!
//! Owned by #58: Token estimator trait, heuristic fallback, and count cache.
//!
//! Every token count in Verona goes through [`TokenEstimator`]. An estimator
//! belongs to one [`TokenizerFamily`], counts text synchronously, and may
//! also count a whole request asynchronously (for example through a
//! provider's count endpoint). Each [`TokenEstimate`] carries a
//! [`Precision`] so callers know how far to trust it.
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
use verona_types::BaselineTokens;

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

    /// Whether this count came from the provider itself.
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
/// This text-only shape supports local estimates. Use
/// [`TokenEstimator::count_lowered`] for the full provider input.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountRequest {
    /// The provider's model id.
    pub model: String,
    /// The system prompt, if any.
    pub system: Option<String>,
    /// The conversation, oldest first.
    pub messages: Vec<CountMessage>,
    /// Each tool definition, serialized as the provider receives it.
    pub tools: Vec<String>,
}

/// Why a whole-request count failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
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
    /// which is the default.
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

    /// Counts the provider's lowered input, including native blocks, tool schemas
    /// and version headers. Returns `None` for offline-only estimators.
    ///
    /// # Errors
    ///
    /// When the input is invalid or the provider cannot return a count.
    async fn count_lowered(
        &self,
        _request: crate::endpoint::LoweredCountRequest<'_>,
    ) -> Result<Option<TokenEstimate>, EstimateError> {
        Ok(None)
    }

    /// Returns the longest prefix of `text` that fits in `budget` tokens.
    ///
    /// See [`fit_to_budget`] for the guarantees.
    fn fit_to_budget<'a>(&self, text: &'a str, budget: BaselineTokens) -> &'a str {
        fit_to_budget(self, text, budget)
    }
}

/// Returns a prefix of `text`, cut on a `char` boundary, whose count under
/// `estimator` is at most `budget`.
///
/// The budget is a baseline count, as the estimator's counts are. To fit
/// text into room left under a billed limit, convert that difference with
/// [`BilledTokens::as_marginal_baseline`](verona_types::BilledTokens::as_marginal_baseline).
///
/// Estimators may return counts without token boundaries, so this searches
/// on counts: a binary search over prefix lengths that only ever keeps a
/// prefix it has counted and found within budget. The result therefore never
/// exceeds the budget. When counts grow with prefix length, as they do for
/// the heuristic, the result is also the longest prefix that fits; when they
/// do not, it is still within budget but may be shorter than the best cut.
///
/// The empty prefix is assumed to fit, as every estimator counts the empty
/// string as zero tokens.
pub fn fit_to_budget<'a, E>(estimator: &E, text: &'a str, budget: BaselineTokens) -> &'a str
where
    E: TokenEstimator + ?Sized,
{
    let fits = |end: usize| estimator.count_text(&text[..end]).tokens <= budget;
    if fits(text.len()) {
        return text;
    }
    // Invariant: `text[..lo]` fits (or `lo` is zero), and `text[..hi]` does not.
    let mut lo = 0;
    let mut hi = text.len();
    loop {
        let mut mid = text.floor_char_boundary(lo + (hi - lo) / 2);
        if mid <= lo {
            mid = text.ceil_char_boundary(lo + 1);
        }
        if mid >= hi {
            break;
        }
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    &text[..lo]
}

/// Maps providers and models to tokenizer families, and tokenizer families
/// to estimators.
///
/// Lookup for a provider and model tries, in order: an exact model mapping,
/// the longest matching model prefix, then the provider's default family.
/// The default registry also recognizes versioned Claude models and the
/// names supported by its pinned OpenAI tokenizer. Unmapped models and unregistered families use the fallback.
#[derive(Debug, Clone)]
pub struct EstimatorRegistry {
    fallback: Arc<dyn TokenEstimator>,
    estimators: HashMap<TokenizerFamily, Arc<dyn TokenEstimator>>,
    models: HashMap<(String, String), TokenizerFamily>,
    prefixes: Vec<(String, String, TokenizerFamily)>,
    providers: HashMap<String, TokenizerFamily>,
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
            models: HashMap::new(),
            prefixes: Vec::new(),
            providers: HashMap::new(),
        }
    }

    /// Registers `estimator` under its family, replacing any estimator
    /// already registered for that family.
    pub fn register(&mut self, estimator: Arc<dyn TokenEstimator>) -> &mut Self {
        self.estimators
            .insert(estimator.family().clone(), estimator);
        self
    }

    /// Maps one model of `provider` to `family`.
    pub fn map_model(
        &mut self,
        provider: impl Into<String>,
        model: impl Into<String>,
        family: TokenizerFamily,
    ) -> &mut Self {
        self.models.insert((provider.into(), model.into()), family);
        self
    }

    /// Maps every model of `provider` whose id starts with `prefix` to
    /// `family`. When several prefixes match, the longest wins.
    pub fn map_model_prefix(
        &mut self,
        provider: impl Into<String>,
        prefix: impl Into<String>,
        family: TokenizerFamily,
    ) -> &mut Self {
        let (provider, prefix) = (provider.into(), prefix.into());
        self.prefixes
            .retain(|(p, x, _)| !(p == &provider && x == &prefix));
        self.prefixes.push((provider, prefix, family));
        self
    }

    /// Maps every otherwise unmapped model of `provider` to `family`.
    pub fn map_provider(
        &mut self,
        provider: impl Into<String>,
        family: TokenizerFamily,
    ) -> &mut Self {
        self.providers.insert(provider.into(), family);
        self
    }

    /// The tokenizer family mapped for `provider` and `model`, if any.
    #[must_use]
    pub fn family_for(&self, provider: &str, model: &str) -> Option<&TokenizerFamily> {
        if let Some(family) = self.models.get(&(provider.to_owned(), model.to_owned())) {
            return Some(family);
        }
        let by_prefix = self
            .prefixes
            .iter()
            .filter(|(p, prefix, _)| p == provider && model.starts_with(prefix.as_str()))
            .max_by_key(|(_, prefix, _)| prefix.len())
            .map(|(_, _, family)| family);
        by_prefix
            .or_else(|| self.providers.get(provider))
            .or_else(|| {
                let family = match provider {
                    "anthropic" => {
                        crate::ctok::ClaudeEstimator::for_model(provider, model)?.family()
                    }
                    "openai" => {
                        crate::tiktoken::TiktokenEstimator::for_model(provider, model)?.family()
                    }
                    _ => return None,
                };
                self.estimators
                    .get_key_value(family)
                    .map(|(registered, _)| registered)
            })
    }

    /// The estimator registered for `family`, if any.
    #[must_use]
    pub fn estimator(&self, family: &TokenizerFamily) -> Option<Arc<dyn TokenEstimator>> {
        self.estimators.get(family).cloned()
    }

    /// The estimator to use for `provider` and `model`, falling back when
    /// no family is mapped or no estimator is registered for it.
    #[must_use]
    pub fn estimator_for(&self, provider: &str, model: &str) -> Arc<dyn TokenEstimator> {
        self.family_for(provider, model)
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

    /// Counts one token per `char`, like a tokenizer without merges.
    #[derive(Debug)]
    struct PerChar(TokenizerFamily);

    impl TokenEstimator for PerChar {
        fn family(&self) -> &TokenizerFamily {
            &self.0
        }

        fn count_text(&self, text: &str) -> TokenEstimate {
            TokenEstimate::new(text.chars().count() as u64, Precision::Offline)
        }
    }

    /// Counts that are not monotonic in prefix length, like a BPE tokenizer
    /// whose merges make a longer prefix cheaper.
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

    fn per_char(id: &'static str) -> Arc<dyn TokenEstimator> {
        Arc::new(PerChar(TokenizerFamily::from_static(id)))
    }

    #[test]
    fn fit_returns_whole_text_when_it_fits() {
        let est = PerChar(TokenizerFamily::from_static("c"));
        assert_eq!(est.fit_to_budget("hello", BaselineTokens::new(5)), "hello");
        assert_eq!(est.fit_to_budget("", BaselineTokens::ZERO), "");
    }

    #[test]
    fn fit_finds_longest_prefix_for_monotonic_counts() {
        let est = PerChar(TokenizerFamily::from_static("c"));
        for chars in 0..12 {
            let budget = u64::try_from(chars).expect("small");
            let cut = est.fit_to_budget("héllo wörld", BaselineTokens::new(budget));
            let expected: String = "héllo wörld".chars().take(chars).collect();
            assert_eq!(cut, expected, "budget {budget}");
        }
    }

    #[test]
    fn fit_cuts_on_char_boundaries() {
        let est = HeuristicEstimator::new();
        let text = "日本語のテキスト🙂と絵文字🎉";
        for budget in 0..20 {
            let cut = est.fit_to_budget(text, BaselineTokens::new(budget));
            assert!(text.is_char_boundary(cut.len()));
        }
    }

    #[test]
    fn fit_never_exceeds_budget_for_non_monotonic_counts() {
        let text = "abcdefghijklmnopqrstuvwxyz0123456789";
        for budget in 0..40 {
            let budget = BaselineTokens::new(budget);
            let cut = Bumpy.fit_to_budget(text, budget);
            assert!(Bumpy.count_text(cut).tokens <= budget, "budget {budget}");
        }
    }

    #[test]
    fn registry_falls_back_to_heuristic() {
        let registry = EstimatorRegistry::default();
        let est = registry.estimator_for("anthropic", "claude-unknown");
        assert_eq!(est.family(), &TokenizerFamily::HEURISTIC);
        assert_eq!(registry.family_for("anthropic", "claude-unknown"), None);
    }

    #[test]
    fn registry_prefers_exact_then_longest_prefix_then_provider() {
        let mut registry = EstimatorRegistry::default();
        registry
            .register(per_char("opus-4-8"))
            .register(per_char("claude-3"))
            .register(per_char("exact"))
            .map_provider("anthropic", TokenizerFamily::from_static("claude-3"))
            .map_model_prefix(
                "anthropic",
                "claude-",
                TokenizerFamily::from_static("claude-3"),
            )
            .map_model_prefix(
                "anthropic",
                "claude-opus-4-8",
                TokenizerFamily::from_static("opus-4-8"),
            )
            .map_model(
                "anthropic",
                "claude-opus-4-8-special",
                TokenizerFamily::from_static("exact"),
            );

        let family = |model: &str| registry.estimator_for("anthropic", model).family().clone();
        assert_eq!(family("claude-opus-4-8-special").as_str(), "exact");
        assert_eq!(family("claude-opus-4-8-20260101").as_str(), "opus-4-8");
        assert_eq!(family("claude-haiku-3").as_str(), "claude-3");
        assert_eq!(family("not-claude").as_str(), "claude-3");
        assert_eq!(
            registry.estimator_for("other-provider", "gpt-5").family(),
            &TokenizerFamily::HEURISTIC
        );
    }

    #[test]
    fn registry_falls_back_when_family_has_no_estimator() {
        let mut registry = EstimatorRegistry::default();
        registry.map_provider("openai", TokenizerFamily::from_static("o200k"));
        assert_eq!(
            registry
                .family_for("openai", "gpt-5")
                .map(TokenizerFamily::as_str),
            Some("o200k")
        );
        assert_eq!(
            registry.estimator_for("openai", "gpt-5").family(),
            &TokenizerFamily::HEURISTIC
        );
    }

    #[test]
    fn default_request_count_is_unsupported() {
        let est = PerChar(TokenizerFamily::from_static("c"));
        let request = CountRequest::default();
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
