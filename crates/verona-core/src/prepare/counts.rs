//! Runtime-only counts for repeated request measurements (#639).

use super::{CanonicalRequest, OmittedBlocks, RequestCosts, TokenEstimator};
use std::num::NonZeroUsize;
use verona_tokens::{
    cache::CountCache,
    estimator::{TokenEstimate, TokenizerFamily},
};

/// One bounded cache per live agent. Never save this in a session snapshot.
/// Only the family and actual bytes of each text fragment determine its
/// tokenization, even if a projection keeps the same entry id.
#[derive(Debug)]
pub(crate) struct RequestCounter(CountCache);

impl Default for RequestCounter {
    fn default() -> Self {
        Self(CountCache::new(
            const { NonZeroUsize::new(4096).expect("nonzero capacity") },
        ))
    }
}

impl RequestCounter {
    pub(crate) fn measure(
        &self,
        request: &CanonicalRequest,
        omitted: &OmittedBlocks,
        estimator: &dyn TokenEstimator,
    ) -> RequestCosts {
        // The fallback uses just the byte length. Hashing that text would
        // replace constant-time arithmetic with a scan of every byte.
        if estimator.family() == &TokenizerFamily::HEURISTIC {
            return RequestCosts::count(request, omitted, estimator);
        }
        // Always account for the current framing, projections and sources.
        // Limits and calibration are applied by the caller on every pass.
        RequestCosts::count(
            request,
            omitted,
            &CachedText {
                cache: &self.0,
                estimator,
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> verona_tokens::cache::CacheStats {
        self.0.stats()
    }
}

/// Private to synchronous text accounting. Whole-request and provider
/// counts must still go through the selected estimator directly.
#[derive(Debug)]
struct CachedText<'a> {
    cache: &'a CountCache,
    estimator: &'a dyn TokenEstimator,
}

impl TokenEstimator for CachedText<'_> {
    fn family(&self) -> &TokenizerFamily {
        self.estimator.family()
    }

    fn count_text(&self, text: &str) -> TokenEstimate {
        self.cache.count_text(self.estimator, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepare::entry_source;
    use proptest::prelude::*;
    use verona_content::item::{Item, Role};
    use verona_model::id::{IdGen, SequentialIdGen};
    use verona_provider::request::{RequestItem, SystemBlock};
    use verona_tokens::{
        estimator::EstimatorRegistry, heuristic::HeuristicEstimator, testing::PerChar,
    };

    /// A miss is a text that the estimator had to count.
    #[test]
    fn repeated_measurements_of_an_unchanged_request_reuse_the_entry_count() {
        let estimator = PerChar::default();
        let omitted = OmittedBlocks::default();
        let counter = RequestCounter::default();
        let mut request = CanonicalRequest::new("fixture-model");
        request.items.push(RequestItem::new(
            entry_source(SequentialIdGen::new().next_id()),
            Item::text(Role::User, "synthetic fixture text"),
        ));

        let first = counter.measure(&request, &omitted, &estimator);
        assert_eq!(counter.stats().misses, 1);
        assert_eq!(counter.measure(&request, &omitted, &estimator), first);
        assert_eq!(counter.stats().misses, 1, "the entry was counted again");

        request.items.push(request.items[0].clone());
        let copied = counter.measure(&request, &omitted, &estimator);
        assert!(copied.total_tokens() > first.total_tokens());
        assert_eq!(counter.stats().misses, 1, "the copy was counted again");

        // A projection can change while its entry identity stays the same.
        request.items[1].item = Item::text(Role::User, "a different rendering");
        let changed = counter.measure(&request, &omitted, &estimator);
        assert_eq!(counter.stats().misses, 2, "the change was not counted");

        let fresh = RequestCounter::default();
        assert_eq!(fresh.measure(&request, &omitted, &estimator), changed);
        assert_eq!(fresh.stats().misses, 2, "a fresh counter counts everything");
    }

    #[test]
    fn heuristic_is_direct_and_the_least_recent_tokenization_is_evicted() {
        let counter = RequestCounter(CountCache::new(NonZeroUsize::MIN));
        let estimator =
            EstimatorRegistry::default().estimator_for(&verona_types::OPENAI_ADAPTER, "gpt-4o");
        let mut request = CanonicalRequest::new("gpt-4o");
        request
            .preamble
            .system
            .push(SystemBlock::new("instructions", "one"));
        let omitted = OmittedBlocks::default();
        counter.measure(&request, &omitted, &HeuristicEstimator::default());
        assert_eq!(counter.stats(), verona_tokens::cache::CacheStats::default());
        for text in ["one", "one", "two", "one"] {
            text.clone_into(&mut request.preamble.system[0].text);
            let cold = RequestCosts::count(&request, &omitted, estimator.as_ref());
            let warm = counter.measure(&request, &omitted, estimator.as_ref());
            assert_eq!(warm, cold);
        }
        let stats = counter.stats();
        assert_eq!((stats.hits, stats.misses, stats.evictions), (1, 3, 2));
    }

    proptest! {
        #[test]
        fn cached_costs_follow_the_current_sources_framing_and_tokenizer(
            edits in prop::collection::vec((".{0,12}", any::<bool>(), 0..3usize), 1..10),
        ) {
            let ids = SequentialIdGen::new();
            let entries = [entry_source(ids.next_id()), entry_source(ids.next_id())];
            let registry = EstimatorRegistry::default();
            let counter = RequestCounter(CountCache::new(NonZeroUsize::new(4).unwrap()));
            let omitted = OmittedBlocks::default();
            let mut request = CanonicalRequest::new("gpt-4");
            request.preamble.system.push(SystemBlock::new("system", "お誕生日おめでとう"));
            for (text, modern, source) in edits {
                request.model = if modern { "gpt-4o" } else { "gpt-4" }.into();
                let estimator = registry.estimator_for(&verona_types::OPENAI_ADAPTER, request.model.as_str());
                if let Some(entry) = entries.get(source) {
                    request.items.push(RequestItem::new(entry.clone(), Item::text(Role::User, text)));
                } else {
                    request.items.pop();
                    request.preamble.system[0].text = text;
                }
                prop_assert_eq!(
                    counter.measure(&request, &omitted, estimator.as_ref()),
                    RequestCosts::count(&request, &omitted, estimator.as_ref())
                );
            }
        }
    }
}
