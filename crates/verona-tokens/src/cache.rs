//! A bounded cache of token counts, keyed by content digest and tokenizer
//! family.
//!
//! Owned by #58: Token estimator trait, heuristic fallback, and count cache.
//!
//! Content objects are immutable, so a count for a given digest and
//! tokenizer family never goes stale. [`CountCache`] keeps the most recently
//! used counts up to a fixed capacity and evicts the least recently used
//! entry when full. It is safe to share between threads.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::estimator::{TokenEstimate, TokenEstimator, TokenizerFamily};

/// A BLAKE3 digest of some content, used as part of a cache key.
///
/// Callers that already hold a 32-byte content hash, such as an object
/// store key, can wrap it with [`ContentDigest::from_bytes`] instead of
/// hashing the text again.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ContentDigest([u8; 32]);

impl ContentDigest {
    /// Hashes `bytes` with BLAKE3.
    #[must_use]
    pub fn of_bytes(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }

    /// Hashes the UTF-8 bytes of `text` with BLAKE3.
    #[must_use]
    pub fn of_text(text: &str) -> Self {
        Self::of_bytes(text.as_bytes())
    }

    /// Wraps an existing 32-byte digest.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The digest's bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for ContentDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for ContentDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContentDigest({self})")
    }
}

/// Counters describing how a [`CountCache`] has been used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Lookups that found a count.
    pub hits: u64,
    /// Lookups that found nothing.
    pub misses: u64,
    /// Entries evicted to stay within capacity.
    pub evictions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    digest: ContentDigest,
    family: TokenizerFamily,
}

#[derive(Debug)]
struct Slot {
    estimate: TokenEstimate,
    last_used: u64,
}

#[derive(Debug, Default)]
struct Inner {
    entries: HashMap<Key, Slot>,
    /// Entries by last use, oldest first.
    recency: BTreeMap<u64, Key>,
    clock: u64,
    stats: CacheStats,
}

impl Inner {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
}

/// A bounded, least-recently-used cache of token counts.
///
/// Entries are keyed by [`ContentDigest`] and [`TokenizerFamily`], so the
/// same text counted by two tokenizers occupies two entries.
#[derive(Debug)]
pub struct CountCache {
    capacity: NonZeroUsize,
    inner: Mutex<Inner>,
}

impl CountCache {
    /// Creates an empty cache that holds at most `capacity` counts.
    #[must_use]
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// The most counts the cache holds.
    #[must_use]
    pub const fn capacity(&self) -> NonZeroUsize {
        self.capacity
    }

    /// The number of counts held now.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Whether the cache holds no counts.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().entries.is_empty()
    }

    /// Hit, miss and eviction counters since the cache was created.
    #[must_use]
    pub fn stats(&self) -> CacheStats {
        self.lock().stats
    }

    /// Removes every count. The statistics are kept.
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.entries.clear();
        inner.recency.clear();
    }

    /// Looks up the count for `digest` under `family`, marking it as
    /// recently used.
    #[must_use]
    pub fn get(&self, digest: ContentDigest, family: &TokenizerFamily) -> Option<TokenEstimate> {
        let key = Key {
            digest,
            family: family.clone(),
        };
        let mut inner = self.lock();
        let now = inner.tick();
        let Some(slot) = inner.entries.get_mut(&key) else {
            inner.stats.misses += 1;
            return None;
        };
        let previous = std::mem::replace(&mut slot.last_used, now);
        let estimate = slot.estimate;
        inner.recency.remove(&previous);
        inner.recency.insert(now, key);
        inner.stats.hits += 1;
        Some(estimate)
    }

    /// Stores the count for `digest` under `family`, evicting the least
    /// recently used count if the cache is full.
    pub fn insert(&self, digest: ContentDigest, family: &TokenizerFamily, estimate: TokenEstimate) {
        let key = Key {
            digest,
            family: family.clone(),
        };
        let mut inner = self.lock();
        let now = inner.tick();
        let slot = Slot {
            estimate,
            last_used: now,
        };
        if let Some(old) = inner.entries.insert(key.clone(), slot) {
            inner.recency.remove(&old.last_used);
        }
        inner.recency.insert(now, key);
        while inner.entries.len() > self.capacity.get() {
            let Some((_, oldest)) = inner.recency.pop_first() else {
                break;
            };
            inner.entries.remove(&oldest);
            inner.stats.evictions += 1;
        }
    }

    /// Counts `text` with `estimator`, using a cached count when there is
    /// one and caching the result when there is not.
    pub fn count_text<E>(&self, estimator: &E, text: &str) -> TokenEstimate
    where
        E: TokenEstimator + ?Sized,
    {
        self.count_with_digest(estimator, ContentDigest::of_text(text), text)
    }

    /// Like [`count_text`](Self::count_text), for a caller that already
    /// knows the text's digest.
    ///
    /// `digest` must identify `text`; a digest of other content returns
    /// that content's cached count.
    pub fn count_with_digest<E>(
        &self,
        estimator: &E,
        digest: ContentDigest,
        text: &str,
    ) -> TokenEstimate
    where
        E: TokenEstimator + ?Sized,
    {
        let family = estimator.family();
        if let Some(estimate) = self.get(digest, family) {
            return estimate;
        }
        // Count without holding the lock. Two threads missing at once may
        // both count; they store the same result.
        let estimate = estimator.count_text(text);
        self.insert(digest, family, estimate);
        estimate
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // The cache holds no invariant a panic could break halfway that
        // lookups rely on for safety, so a poisoned lock is still usable.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::estimator::Precision;
    use crate::heuristic::HeuristicEstimator;

    /// Wraps the heuristic and records how many times it counted.
    #[derive(Debug)]
    struct Counting {
        family: TokenizerFamily,
        calls: AtomicUsize,
    }

    impl Counting {
        fn new(id: &'static str) -> Self {
            Self {
                family: TokenizerFamily::from_static(id),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl TokenEstimator for Counting {
        fn family(&self) -> &TokenizerFamily {
            &self.family
        }

        fn count_text(&self, text: &str) -> TokenEstimate {
            self.calls.fetch_add(1, Ordering::SeqCst);
            HeuristicEstimator::new().count_text(text)
        }
    }

    fn cache(capacity: usize) -> CountCache {
        CountCache::new(NonZeroUsize::new(capacity).expect("non-zero capacity"))
    }

    #[test]
    fn hit_does_not_recount() {
        let cache = cache(8);
        let est = Counting::new("a");
        let first = cache.count_text(&est, "some text to count");
        let second = cache.count_text(&est, "some text to count");
        assert_eq!(first, second);
        assert_eq!(est.calls(), 1);
        assert_eq!(
            cache.stats(),
            CacheStats {
                hits: 1,
                misses: 1,
                evictions: 0
            }
        );
    }

    #[test]
    fn hit_through_dyn_estimator_does_not_recount() {
        let cache = cache(8);
        let est = Counting::new("a");
        let dyn_est: &dyn TokenEstimator = &est;
        cache.count_text(dyn_est, "text");
        cache.count_text(dyn_est, "text");
        assert_eq!(est.calls(), 1);
    }

    #[test]
    fn families_are_cached_separately() {
        let cache = cache(8);
        let a = Counting::new("a");
        let b = Counting::new("b");
        cache.count_text(&a, "text");
        cache.count_text(&b, "text");
        assert_eq!((a.calls(), b.calls()), (1, 1));
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn known_digest_skips_hashing_and_recounting() {
        let cache = cache(8);
        let est = Counting::new("a");
        let digest = ContentDigest::from_bytes([7; 32]);
        cache.count_with_digest(&est, digest, "text");
        cache.count_with_digest(&est, digest, "text");
        assert_eq!(est.calls(), 1);
        assert_eq!(
            cache.get(digest, est.family()).map(|e| e.tokens.get()),
            Some(2)
        );
    }

    #[test]
    fn evicts_least_recently_used() {
        let cache = cache(2);
        let family = TokenizerFamily::from_static("f");
        let estimate = TokenEstimate::new(1, Precision::Offline);
        let (a, b, c) = (
            ContentDigest::of_text("a"),
            ContentDigest::of_text("b"),
            ContentDigest::of_text("c"),
        );
        cache.insert(a, &family, estimate);
        cache.insert(b, &family, estimate);
        // Touch `a`, so `b` is now the least recently used.
        assert!(cache.get(a, &family).is_some());
        cache.insert(c, &family, estimate);
        assert_eq!(cache.len(), 2);
        assert!(cache.get(a, &family).is_some());
        assert!(cache.get(b, &family).is_none());
        assert!(cache.get(c, &family).is_some());
        assert_eq!(cache.stats().evictions, 1);
    }

    #[test]
    fn reinserting_does_not_grow_or_evict() {
        let cache = cache(2);
        let family = TokenizerFamily::from_static("f");
        let digest = ContentDigest::of_text("a");
        cache.insert(digest, &family, TokenEstimate::new(1, Precision::Offline));
        cache.insert(digest, &family, TokenEstimate::new(2, Precision::Exact));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.stats().evictions, 0);
        assert_eq!(
            cache.get(digest, &family),
            Some(TokenEstimate::new(2, Precision::Exact))
        );
    }

    #[test]
    fn stays_bounded() {
        let cache = cache(16);
        let est = HeuristicEstimator::new();
        for i in 0..1000 {
            cache.count_text(&est, &i.to_string());
        }
        assert_eq!(cache.len(), 16);
        assert_eq!(cache.stats().evictions, 1000 - 16);
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn digest_displays_as_hex() {
        let digest = ContentDigest::from_bytes([0xab; 32]);
        assert_eq!(digest.to_string(), "ab".repeat(32));
        assert_eq!(digest.as_bytes(), &[0xab; 32]);
        assert_ne!(ContentDigest::of_text("a"), ContentDigest::of_text("b"));
    }
}
