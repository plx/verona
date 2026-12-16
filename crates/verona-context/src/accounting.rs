//! Token accounting per entry and per scope. Owned by #104.
//!
//! Knows what every entry and every scope costs, and how much room is left
//! (spec 10.1).
//!
//! - [`Accountant`] computes the token cost of one entry and caches it in a
//!   [`CountCache`], keyed by content digest and tokenizer family. Content
//!   objects are immutable, so a cached cost never goes stale, and a repeated
//!   measurement of the same content does not count it again.
//! - [`Accountant::account`] walks a [`Path`] and aggregates those costs per
//!   attempt, per scope, and for the whole path into a [`PathAccount`]. Every
//!   aggregate is a sum of entry costs.
//! - [`ModelLimits`] reads the resolved model's limits from the catalog and
//!   turns them into a budget, [`Headroom`], and the
//!   [`PressureThresholds`] that the model crate's pressure measurement uses.
//! - [`PathAccount`] implements [`TokenCosts`], so it can be handed straight
//!   to [`verona_model::pressure::measure`].
//!
//! Every cost here is a [`BaselineTokens`] count, and the limits are
//! [`BilledTokens`]. Nothing here calibrates: [`PathAccount::headroom`],
//! [`PathAccount::measure`] and the [`TokenCosts`] impl take the baseline
//! counts as billed with [`BaselineTokens::as_uncalibrated_billed`]. A
//! caller with an `InputEstimate` for the same request converts with its
//! `at_baseline` instead.
//!
//! The accountant does no I/O itself. An [`EntrySource`] says which content
//! an entry shows the model and loads its text when the cache misses.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;

use verona_catalog::model::Model;
use verona_model::entry::{ContextEntry, EntryBody};
use verona_model::id::{AttemptId, EntryId, ScopeId};
use verona_model::pressure::{
    Measurement, PressureThresholds, PressureTier, ThresholdError, TokenCosts,
};
use verona_model::tree::{AttemptStack, Path, StackError};
use verona_tokens::cache::{ContentDigest, CountCache};
use verona_tokens::estimator::{Precision, TokenEstimate, TokenEstimator, TokenizerFamily};
use verona_types::{BaselineTokens, BilledTokens};

/// Says what an entry shows the model, and loads it on a cache miss.
///
/// [`digest`](Self::digest) is called for every entry measured. It should be
/// cheap: a content entry already names its object by digest (see
/// [`content_digest`]). [`text`](Self::text) is called only when the count
/// for that digest and tokenizer family is not cached.
pub trait EntrySource {
    /// The digest of the content this entry adds to a prepared request, or
    /// `None` when the entry has no model-visible tokens, such as a scope
    /// marker by default (spec 4.1).
    fn digest(&self, entry: &ContextEntry) -> Option<ContentDigest>;

    /// The text whose tokens the entry adds, as the model will see it.
    ///
    /// # Errors
    ///
    /// [`AccountingError`] when the content cannot be loaded.
    fn text(&self, entry: &ContextEntry, digest: ContentDigest) -> Result<String, AccountingError>;
}

/// The digest of a content entry's content object, or `None` for every other
/// entry kind.
///
/// The object store names objects by BLAKE3 digest, so this is the same key
/// a [`CountCache`] uses, and no content is read to compute it.
#[must_use]
pub fn content_digest(entry: &ContextEntry) -> Option<ContentDigest> {
    match &entry.body {
        EntryBody::Content { content_ref, .. } => {
            Some(ContentDigest::from_bytes(*content_ref.digest()))
        }
        _ => None,
    }
}

/// Why an entry or a path could not be accounted.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AccountingError {
    /// The entry's content could not be loaded.
    #[error("content {digest} of entry {entry_id} could not be loaded: {message}")]
    Content {
        /// The entry being measured.
        entry_id: EntryId,
        /// The content's digest.
        digest: ContentDigest,
        /// What went wrong.
        message: String,
    },
    /// The path's scope markers do not form a valid attempt stack.
    #[error("the path's attempt stack is invalid: {0}")]
    Stack(#[from] StackError),
}

/// The cost of one entry, for one tokenizer family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EntryCost {
    /// The entry measured.
    pub entry_id: EntryId,
    /// The tokens the entry adds to a prepared request.
    pub tokens: BaselineTokens,
    /// How the count was obtained, or `None` when the entry has no
    /// model-visible tokens.
    pub precision: Option<Precision>,
}

/// Computes and caches entry costs for one tokenizer family.
///
/// Clone the [`CountCache`] `Arc` into every accountant that should share
/// counts. Counts for different tokenizer families never collide, because
/// the family is part of the key.
pub struct Accountant<S> {
    estimator: Arc<dyn TokenEstimator>,
    cache: Arc<CountCache>,
    source: S,
    fixed_tokens: BaselineTokens,
}

impl<S: fmt::Debug> fmt::Debug for Accountant<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Accountant")
            .field("family", self.estimator.family())
            .field("source", &self.source)
            .field("fixed_tokens", &self.fixed_tokens)
            .finish_non_exhaustive()
    }
}

impl<S: EntrySource> Accountant<S> {
    /// An accountant that counts with `estimator`, caches in `cache`, and
    /// reads content through `source`. It has no fixed tokens until
    /// [`with_fixed_tokens`](Self::with_fixed_tokens) sets them.
    #[must_use]
    pub fn new(estimator: Arc<dyn TokenEstimator>, cache: Arc<CountCache>, source: S) -> Self {
        Self {
            estimator,
            cache,
            source,
            fixed_tokens: BaselineTokens::ZERO,
        }
    }

    /// Sets the tokens every request carries whatever the path holds, such
    /// as the epoch's preamble and the lowering's fixed framing (spec 4.3,
    /// 13.2).
    #[must_use]
    pub const fn with_fixed_tokens(mut self, fixed_tokens: BaselineTokens) -> Self {
        self.fixed_tokens = fixed_tokens;
        self
    }

    /// The tokenizer family costs are counted in.
    #[must_use]
    pub fn family(&self) -> &TokenizerFamily {
        self.estimator.family()
    }

    /// The fixed tokens every request carries.
    #[must_use]
    pub const fn fixed_tokens(&self) -> BaselineTokens {
        self.fixed_tokens
    }

    /// The cache counts are kept in.
    #[must_use]
    pub fn cache(&self) -> &Arc<CountCache> {
        &self.cache
    }

    /// The cost of one entry. A cached count is used when there is one;
    /// otherwise the entry's text is loaded, counted, and cached.
    ///
    /// # Errors
    ///
    /// [`AccountingError::Content`] when the source cannot load the text.
    pub fn entry_cost(&self, entry: &ContextEntry) -> Result<EntryCost, AccountingError> {
        let entry_id = entry.id();
        let Some(digest) = self.source.digest(entry) else {
            return Ok(EntryCost {
                entry_id,
                tokens: BaselineTokens::ZERO,
                precision: None,
            });
        };
        let estimate = self.count(entry, digest)?;
        Ok(EntryCost {
            entry_id,
            tokens: estimate.tokens,
            precision: Some(estimate.precision),
        })
    }

    fn count(
        &self,
        entry: &ContextEntry,
        digest: ContentDigest,
    ) -> Result<TokenEstimate, AccountingError> {
        let family = self.estimator.family();
        if let Some(estimate) = self.cache.get(digest, family) {
            return Ok(estimate);
        }
        let text = self.source.text(entry, digest)?;
        let estimate = self.estimator.count_text(&text);
        self.cache.insert(digest, family, estimate);
        Ok(estimate)
    }

    /// Accounts every entry of `path` and aggregates the costs.
    ///
    /// `scope_of` names the scope an attempt belongs to. The session state
    /// knows this, not the path, so the caller supplies it. An attempt it
    /// returns `None` for contributes to no scope total.
    ///
    /// Each entry is attributed to every attempt open on the derived stack
    /// once the entry is applied (spec 4.7). A scope-opening marker belongs
    /// to the attempt it opens, and a succession marker to the successor.
    ///
    /// # Errors
    ///
    /// [`AccountingError::Content`] when an entry's text cannot be loaded,
    /// and [`AccountingError::Stack`] when the path's markers do not form a
    /// valid attempt stack.
    pub fn account<F>(&self, path: &Path, scope_of: F) -> Result<PathAccount, AccountingError>
    where
        F: Fn(AttemptId) -> Option<ScopeId>,
    {
        let mut stack = AttemptStack::default();
        let mut account = PathAccount {
            family: self.family().clone(),
            fixed_tokens: self.fixed_tokens,
            entries: Vec::with_capacity(path.len()),
            index: HashMap::with_capacity(path.len()),
            attempts: BTreeMap::new(),
            scopes: BTreeMap::new(),
            unscoped_tokens: BaselineTokens::ZERO,
            entry_tokens: BaselineTokens::ZERO,
        };
        for entry in path.entries() {
            stack.apply(entry)?;
            let cost = self.entry_cost(entry)?;
            account.add(cost, &stack, &scope_of);
        }
        Ok(account)
    }
}

/// Totals for one attempt on an accounted path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct AttemptTotals {
    /// Tokens of the entries whose innermost open attempt is this one.
    pub own_tokens: BaselineTokens,
    /// Tokens of every entry inside the attempt's region, nested attempts
    /// included.
    pub inclusive_tokens: BaselineTokens,
    /// How many entries the inclusive total covers.
    pub entries: usize,
}

/// What a path costs, entry by entry, per attempt, per scope, and in total,
/// for one tokenizer family, in baseline tokens.
///
/// Every aggregate is a sum of entry costs:
///
/// - [`total_tokens`](Self::total_tokens) is the fixed tokens plus every
///   entry.
/// - [`entry_tokens`](Self::entry_tokens) is the sum of
///   [`entries`](Self::entries), and equals the unscoped tokens plus the own
///   tokens of every attempt.
/// - An attempt's inclusive total is the sum of the entries inside its
///   region, and a scope's total is the sum of the entries inside any of its
///   attempts, each counted once.
///
/// Sums saturate at `u64::MAX` instead of overflowing.
///
/// Its measurements are not calibrated: [`headroom`](Self::headroom),
/// [`measure`](Self::measure) and its [`TokenCosts`] take the baseline
/// counts as billed ([`BaselineTokens::as_uncalibrated_billed`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathAccount {
    family: TokenizerFamily,
    fixed_tokens: BaselineTokens,
    entries: Vec<EntryCost>,
    index: HashMap<EntryId, usize>,
    attempts: BTreeMap<AttemptId, AttemptTotals>,
    scopes: BTreeMap<ScopeId, BaselineTokens>,
    unscoped_tokens: BaselineTokens,
    entry_tokens: BaselineTokens,
}

impl PathAccount {
    fn add<F>(&mut self, cost: EntryCost, stack: &AttemptStack, scope_of: &F)
    where
        F: Fn(AttemptId) -> Option<ScopeId>,
    {
        let tokens = cost.tokens;
        self.index.insert(cost.entry_id, self.entries.len());
        self.entries.push(cost);
        self.entry_tokens = self.entry_tokens.saturating_add(tokens);

        let frames = stack.frames();
        match frames.last() {
            None => self.unscoped_tokens = self.unscoped_tokens.saturating_add(tokens),
            Some(top) => {
                let totals = self.attempts.entry(top.attempt_id).or_default();
                totals.own_tokens = totals.own_tokens.saturating_add(tokens);
            }
        }
        let mut scopes = BTreeSet::new();
        for frame in frames {
            let totals = self.attempts.entry(frame.attempt_id).or_default();
            totals.inclusive_tokens = totals.inclusive_tokens.saturating_add(tokens);
            totals.entries += 1;
            if let Some(scope) = scope_of(frame.attempt_id) {
                scopes.insert(scope);
            }
        }
        for scope in scopes {
            let total = self.scopes.entry(scope).or_default();
            *total = total.saturating_add(tokens);
        }
    }

    /// The tokenizer family the costs are counted in.
    #[must_use]
    pub const fn family(&self) -> &TokenizerFamily {
        &self.family
    }

    /// Each entry's cost, in context order.
    #[must_use]
    pub fn entries(&self) -> &[EntryCost] {
        &self.entries
    }

    /// The cost of one entry, if it is on the accounted path.
    #[must_use]
    pub fn entry(&self, entry_id: EntryId) -> Option<&EntryCost> {
        self.index.get(&entry_id).map(|&i| &self.entries[i])
    }

    /// Totals for one attempt, if any entry on the path falls inside it.
    #[must_use]
    pub fn attempt(&self, attempt_id: AttemptId) -> Option<AttemptTotals> {
        self.attempts.get(&attempt_id).copied()
    }

    /// Totals for every attempt with an entry on the path.
    pub fn attempts(&self) -> impl Iterator<Item = (AttemptId, AttemptTotals)> + '_ {
        self.attempts.iter().map(|(id, totals)| (*id, *totals))
    }

    /// The tokens inside any attempt of `scope`, or zero when none are on
    /// the path.
    #[must_use]
    pub fn scope_tokens(&self, scope_id: ScopeId) -> BaselineTokens {
        self.scopes
            .get(&scope_id)
            .copied()
            .unwrap_or(BaselineTokens::ZERO)
    }

    /// The total of every scope with an entry on the path.
    pub fn scopes(&self) -> impl Iterator<Item = (ScopeId, BaselineTokens)> + '_ {
        self.scopes.iter().map(|(id, tokens)| (*id, *tokens))
    }

    /// Tokens of the entries outside every attempt.
    #[must_use]
    pub const fn unscoped_tokens(&self) -> BaselineTokens {
        self.unscoped_tokens
    }

    /// The sum of every entry's cost.
    #[must_use]
    pub const fn entry_tokens(&self) -> BaselineTokens {
        self.entry_tokens
    }

    /// The fixed tokens every request carries.
    #[must_use]
    pub const fn fixed_tokens(&self) -> BaselineTokens {
        self.fixed_tokens
    }

    /// The baseline size of a prepared request for the whole path: the
    /// fixed tokens plus every entry.
    #[must_use]
    pub const fn total_tokens(&self) -> BaselineTokens {
        self.fixed_tokens.saturating_add(self.entry_tokens)
    }

    /// The least trustworthy precision among the entries with model-visible
    /// tokens, or `None` when there are none.
    #[must_use]
    pub fn precision(&self) -> Option<Precision> {
        self.entries.iter().filter_map(|cost| cost.precision).min()
    }

    /// The room left under `budget_tokens`.
    ///
    /// Not calibrated: the request's size is the baseline total taken as
    /// billed ([`BaselineTokens::as_uncalibrated_billed`]).
    #[must_use]
    pub const fn headroom(&self, budget_tokens: BilledTokens) -> Headroom {
        Headroom::new(self.total_tokens().as_uncalibrated_billed(), budget_tokens)
    }

    /// Measure the account against thresholds (spec 10.1).
    ///
    /// Equal to [`verona_model::pressure::measure`] over the accounted path
    /// with this account as its [`TokenCosts`]. Not calibrated: the
    /// estimate is the baseline total taken as billed
    /// ([`BaselineTokens::as_uncalibrated_billed`]).
    #[must_use]
    pub const fn measure(&self, thresholds: PressureThresholds) -> Measurement {
        let estimated_tokens = self.total_tokens().as_uncalibrated_billed().get();
        Measurement {
            estimated_tokens,
            budget_tokens: thresholds.budget_tokens(),
            tier: thresholds.tier(estimated_tokens),
        }
    }
}

/// Supplies accounted costs to the model crate's pressure measurement.
///
/// An entry that is not on the accounted path costs zero, so measure only
/// the path that was accounted, or a prefix of it. The thresholds are in
/// billed tokens, so each baseline count is taken as billed, uncalibrated
/// ([`BaselineTokens::as_uncalibrated_billed`]).
impl TokenCosts for PathAccount {
    fn entry_tokens(&self, entry: &ContextEntry) -> u64 {
        self.entry(entry.id())
            .map_or(BaselineTokens::ZERO, |cost| cost.tokens)
            .as_uncalibrated_billed()
            .get()
    }

    fn fixed_tokens(&self) -> u64 {
        self.fixed_tokens.as_uncalibrated_billed().get()
    }
}

/// The limits of a resolved model that bound a prepared request, in the
/// provider's billed tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModelLimits {
    /// The context window: input and output together.
    pub context_window: BilledTokens,
    /// The most input tokens, when the provider caps input below the
    /// context window.
    pub input_limit: Option<BilledTokens>,
    /// The most output tokens in one response.
    pub output_limit: BilledTokens,
}

impl ModelLimits {
    /// The limits the catalog lists for `model`.
    #[must_use]
    pub const fn of(model: &Model) -> Self {
        Self {
            context_window: BilledTokens::new(model.context_window),
            input_limit: match model.input_limit {
                Some(limit) => Some(BilledTokens::new(limit)),
                None => None,
            },
            output_limit: BilledTokens::new(model.output_limit),
        }
    }

    /// The most a prepared request may hold when `reserved_output` tokens
    /// are kept for the response.
    ///
    /// The window less the reservation, capped by the input limit when
    /// there is one. A reservation above the output limit is reduced to it,
    /// since the response can never use more.
    #[must_use]
    pub const fn input_budget(&self, reserved_output: BilledTokens) -> BilledTokens {
        let reserved = if reserved_output.get() < self.output_limit.get() {
            reserved_output
        } else {
            self.output_limit
        };
        let window = self.context_window.saturating_sub(reserved);
        match self.input_limit {
            Some(limit) if limit.get() < window.get() => limit,
            _ => window,
        }
    }

    /// Pressure thresholds for this model: the budget is
    /// [`input_budget`](Self::input_budget), and the soft tier begins at
    /// `soft_percent` of it. A percentage above 100 is treated as 100.
    ///
    /// # Errors
    ///
    /// None in practice, since the soft threshold never exceeds the budget;
    /// the [`ThresholdError`] is passed through from
    /// [`PressureThresholds::new`].
    pub fn thresholds(
        &self,
        reserved_output: BilledTokens,
        soft_percent: u8,
    ) -> Result<PressureThresholds, ThresholdError> {
        let budget = self.input_budget(reserved_output).get();
        let percent = u128::from(soft_percent.min(100));
        let soft = u64::try_from(u128::from(budget) * percent / 100).unwrap_or(budget);
        PressureThresholds::new(soft, budget)
    }
}

impl From<&Model> for ModelLimits {
    fn from(model: &Model) -> Self {
        Self::of(model)
    }
}

/// How much room is left under a budget, in billed tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Headroom {
    /// The estimated size of a prepared request.
    pub estimated_tokens: BilledTokens,
    /// The most a prepared request may hold.
    pub budget_tokens: BilledTokens,
}

impl Headroom {
    /// The headroom of `estimated_tokens` under `budget_tokens`.
    #[must_use]
    pub const fn new(estimated_tokens: BilledTokens, budget_tokens: BilledTokens) -> Self {
        Self {
            estimated_tokens,
            budget_tokens,
        }
    }

    /// Tokens that can still be added before the budget is exceeded. This
    /// is a difference, so [`BilledTokens::as_marginal_baseline`] gives the
    /// baseline tokens of text that still fits.
    #[must_use]
    pub const fn remaining(&self) -> BilledTokens {
        self.budget_tokens.saturating_sub(self.estimated_tokens)
    }

    /// Tokens over the budget, or zero when the request fits.
    #[must_use]
    pub const fn overflow(&self) -> BilledTokens {
        self.estimated_tokens.saturating_sub(self.budget_tokens)
    }

    /// Whether a request of this size can be prepared.
    #[must_use]
    pub const fn fits(&self) -> bool {
        self.estimated_tokens.get() <= self.budget_tokens.get()
    }

    /// The tier under `thresholds`, which should share this budget.
    #[must_use]
    pub const fn tier(&self, thresholds: PressureThresholds) -> PressureTier {
        thresholds.tier(self.estimated_tokens.get())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::num::NonZeroUsize;

    use verona_catalog::model::{
        Features, Modalities, ModelId, ModelKind, ModelStatus, ProviderId,
    };
    use verona_model::entry::{EntryBase, Retention};
    use verona_model::id::{EpochId, IdGen, ObjectRef, SequentialIdGen};
    use verona_model::pressure::measure;
    use verona_model::refs::EventRef;
    use verona_model::tree::EntryTree;
    use verona_tokens::heuristic::HeuristicEstimator;

    use super::*;

    fn baseline(count: u64) -> BaselineTokens {
        BaselineTokens::new(count)
    }

    fn billed(count: u64) -> BilledTokens {
        BilledTokens::new(count)
    }

    /// Content texts by digest; counts how often text was loaded.
    #[derive(Debug, Default)]
    struct Texts {
        by_digest: HashMap<ContentDigest, String>,
        loads: Cell<usize>,
    }

    impl Texts {
        fn add(&mut self, text: &str) -> ObjectRef {
            let object = ObjectRef::of(text.as_bytes());
            self.by_digest
                .insert(ContentDigest::from_bytes(*object.digest()), text.to_owned());
            object
        }
    }

    impl EntrySource for &Texts {
        fn digest(&self, entry: &ContextEntry) -> Option<ContentDigest> {
            content_digest(entry)
        }

        fn text(
            &self,
            entry: &ContextEntry,
            digest: ContentDigest,
        ) -> Result<String, AccountingError> {
            self.loads.set(self.loads.get() + 1);
            self.by_digest
                .get(&digest)
                .cloned()
                .ok_or_else(|| AccountingError::Content {
                    entry_id: entry.id(),
                    digest,
                    message: "missing".into(),
                })
        }
    }

    /// Counts one token per byte, so costs are easy to check.
    #[derive(Debug)]
    struct PerByte(TokenizerFamily);

    impl TokenEstimator for PerByte {
        fn family(&self) -> &TokenizerFamily {
            &self.0
        }

        fn count_text(&self, text: &str) -> TokenEstimate {
            TokenEstimate::new(text.len() as u64, Precision::Offline)
        }
    }

    struct Fixture {
        ids: SequentialIdGen,
        epoch: EpochId,
        entries: Vec<ContextEntry>,
    }

    impl Fixture {
        fn new() -> Self {
            let ids = SequentialIdGen::new();
            let epoch = ids.next_id();
            Self {
                ids,
                epoch,
                entries: vec![],
            }
        }

        fn push(&mut self, body: EntryBody) -> EntryId {
            let entry = ContextEntry {
                base: EntryBase {
                    id: self.ids.next_id(),
                    epoch_id: self.epoch,
                    parent: self.entries.last().map(ContextEntry::id),
                    retention: Retention::Region,
                    derived_from: vec![],
                    defined_by: EventRef {
                        session_id: self.ids.next_id(),
                        event_id: self.ids.next_id(),
                    },
                },
                body,
            };
            let id = entry.id();
            self.entries.push(entry);
            id
        }

        fn content(&mut self, object: ObjectRef) -> EntryId {
            self.push(EntryBody::Content {
                content_ref: object,
                source_refs: vec![],
                origin_attempt_id: None,
                protocol_group_id: None,
            })
        }

        fn open(&mut self) -> AttemptId {
            let attempt_id = self.ids.next_id();
            self.push(EntryBody::ScopeOpen { attempt_id });
            attempt_id
        }

        fn path(self) -> (EntryTree, Path) {
            let mut tree = EntryTree::new(self.epoch);
            let root = tree.root();
            let path = tree.extend(&root, self.entries).unwrap();
            (tree, path)
        }
    }

    fn accountant(texts: &Texts) -> Accountant<&Texts> {
        Accountant::new(
            Arc::new(PerByte(TokenizerFamily::from_static("per-byte"))),
            Arc::new(CountCache::new(NonZeroUsize::new(64).unwrap())),
            texts,
        )
    }

    #[test]
    fn aggregates_equal_the_sum_of_their_entries() {
        let mut texts = Texts::default();
        let top_text = texts.add("aaaa"); // 4
        let outer_text = texts.add("bbbbbbbbbb"); // 10
        let inner_text = texts.add("cc"); // 2
        let inner_text2 = texts.add("ddddddd"); // 7

        let mut fx = Fixture::new();
        let scope_outer: ScopeId = fx.ids.next_id();
        let scope_inner: ScopeId = fx.ids.next_id();
        let e_top = fx.content(top_text);
        let outer = fx.open();
        let e_outer = fx.content(outer_text);
        let inner = fx.open();
        let e_inner = fx.content(inner_text);
        let e_inner2 = fx.content(inner_text2);
        let (_tree, path) = fx.path();

        let scope_of = |attempt| {
            if attempt == outer {
                Some(scope_outer)
            } else if attempt == inner {
                Some(scope_inner)
            } else {
                None
            }
        };
        let account = accountant(&texts)
            .with_fixed_tokens(baseline(100))
            .account(&path, scope_of)
            .unwrap();

        assert_eq!(account.entries().len(), path.len());
        assert_eq!(account.entry(e_top).unwrap().tokens, baseline(4));
        assert_eq!(account.entry(e_outer).unwrap().tokens, baseline(10));
        assert_eq!(account.entry(e_inner).unwrap().tokens, baseline(2));
        assert_eq!(account.entry(e_inner2).unwrap().tokens, baseline(7));

        let sum: BaselineTokens = account.entries().iter().map(|c| c.tokens).sum();
        assert_eq!(account.entry_tokens(), sum);
        assert_eq!(sum, baseline(23));
        assert_eq!(account.total_tokens(), baseline(123));

        assert_eq!(account.unscoped_tokens(), baseline(4));
        let outer_totals = account.attempt(outer).unwrap();
        let inner_totals = account.attempt(inner).unwrap();
        assert_eq!(outer_totals.own_tokens, baseline(10));
        assert_eq!(outer_totals.inclusive_tokens, baseline(19));
        assert_eq!(inner_totals.own_tokens, baseline(9));
        assert_eq!(inner_totals.inclusive_tokens, baseline(9));
        let own_sum: BaselineTokens = account.attempts().map(|(_, t)| t.own_tokens).sum();
        assert_eq!(
            account.unscoped_tokens().saturating_add(own_sum),
            account.entry_tokens()
        );

        assert_eq!(account.scope_tokens(scope_outer), baseline(19));
        assert_eq!(account.scope_tokens(scope_inner), baseline(9));
        assert_eq!(account.scopes().count(), 2);

        // Markers have no model-visible tokens.
        assert_eq!(account.precision(), Some(Precision::Offline));
        assert_eq!(
            account
                .entries()
                .iter()
                .filter(|c| c.precision.is_none())
                .count(),
            2
        );
    }

    #[test]
    fn a_repeated_measurement_hits_the_cache() {
        let mut texts = Texts::default();
        let a = texts.add("hello world");
        let b = texts.add("again");
        let mut f = Fixture::new();
        f.content(a);
        f.content(b);
        f.content(a); // same content, second entry
        let (_tree, path) = f.path();

        let acct = accountant(&texts);
        let first = acct.account(&path, |_| None).unwrap();
        assert_eq!(texts.loads.get(), 2, "the shared content is loaded once");
        let stats = acct.cache().stats();
        assert_eq!(stats.misses, 2);
        assert_eq!(stats.hits, 1);

        let second = acct.account(&path, |_| None).unwrap();
        assert_eq!(first, second);
        assert_eq!(texts.loads.get(), 2, "no text loaded on a repeat");
        let stats = acct.cache().stats();
        assert_eq!(stats.misses, 2);
        assert_eq!(stats.hits, 4);
    }

    #[test]
    fn families_do_not_share_counts() {
        let mut texts = Texts::default();
        let a = texts.add("some text here");
        let mut f = Fixture::new();
        f.content(a);
        let (_tree, path) = f.path();

        let cache = Arc::new(CountCache::new(NonZeroUsize::new(8).unwrap()));
        let per_byte = Accountant::new(
            Arc::new(PerByte(TokenizerFamily::from_static("per-byte"))),
            Arc::clone(&cache),
            &texts,
        );
        let heuristic = Accountant::new(Arc::new(HeuristicEstimator::new()), cache, &texts);
        let x = per_byte.account(&path, |_| None).unwrap();
        let y = heuristic.account(&path, |_| None).unwrap();
        assert_eq!(texts.loads.get(), 2);
        assert_eq!(x.entry_tokens(), baseline(14));
        assert_eq!(y.family(), &TokenizerFamily::HEURISTIC);
        assert_eq!(y.precision(), Some(Precision::Heuristic));
    }

    #[test]
    fn missing_content_is_an_error() {
        let texts = Texts::default();
        let mut f = Fixture::new();
        f.content(ObjectRef::of(b"not stored"));
        let (_tree, path) = f.path();
        let err = accountant(&texts).account(&path, |_| None).unwrap_err();
        assert!(matches!(err, AccountingError::Content { .. }));
    }

    #[test]
    fn supplies_costs_to_pressure_measurement() {
        let mut texts = Texts::default();
        let a = texts.add("0123456789");
        let mut f = Fixture::new();
        f.open();
        f.content(a);
        f.content(a);
        let (_tree, path) = f.path();
        let account = accountant(&texts)
            .with_fixed_tokens(baseline(5))
            .account(&path, |_| None)
            .unwrap();

        let thresholds = PressureThresholds::new(20, 30).unwrap();
        let via_model = measure(&path, &account, thresholds);
        assert_eq!(via_model, account.measure(thresholds));
        assert_eq!(via_model.estimated_tokens, 25);
        assert_eq!(via_model.tier, PressureTier::Soft);
        // A prefix of the accounted path measures with the same costs.
        assert_eq!(
            measure(&path.parent(), &account, thresholds).estimated_tokens,
            15
        );
        // Uncalibrated: the baseline total is the estimate.
        let headroom = account.headroom(billed(30));
        assert_eq!(
            headroom.estimated_tokens,
            account.total_tokens().as_uncalibrated_billed()
        );
        assert_eq!(headroom.remaining(), billed(5));
        assert_eq!(headroom.tier(thresholds), via_model.tier);
    }

    #[test]
    fn headroom_against_model_limits() {
        let limits = ModelLimits {
            context_window: billed(200_000),
            input_limit: None,
            output_limit: billed(32_000),
        };
        assert_eq!(limits.input_budget(billed(8_000)), billed(192_000));
        assert_eq!(
            limits.input_budget(billed(1_000_000)),
            billed(168_000),
            "capped at output"
        );
        let capped = ModelLimits {
            input_limit: Some(billed(150_000)),
            ..limits
        };
        assert_eq!(capped.input_budget(billed(8_000)), billed(150_000));

        let t = limits.thresholds(billed(8_000), 80).unwrap();
        assert_eq!(t.budget_tokens(), 192_000);
        assert_eq!(t.soft_tokens(), 153_600);
        assert_eq!(
            limits.thresholds(billed(8_000), 250).unwrap().soft_tokens(),
            192_000
        );

        let h = Headroom::new(billed(190_000), billed(192_000));
        assert_eq!(h.remaining(), billed(2_000));
        assert_eq!(h.overflow(), BilledTokens::ZERO);
        assert!(h.fits());
        assert_eq!(h.tier(t), PressureTier::Soft);
        let over = Headroom::new(billed(200_000), billed(192_000));
        assert_eq!(over.remaining(), BilledTokens::ZERO);
        assert_eq!(over.overflow(), billed(8_000));
        assert!(!over.fits());
        assert_eq!(over.tier(t), PressureTier::Hard);
    }

    #[test]
    fn limits_come_from_the_catalog() {
        let model = Model {
            provider: ProviderId::new("anthropic"),
            id: ModelId::new("test-model"),
            aliases: vec![],
            name: "Test".into(),
            kind: ModelKind::Llm,
            context_window: 100_000,
            input_limit: Some(90_000),
            output_limit: 8_000,
            pricing: None,
            modalities: Modalities::text(),
            features: Features::default(),
            knowledge_cutoff: None,
            release_date: None,
            deprecation_date: None,
            status: ModelStatus::Stable,
        };
        let limits = ModelLimits::from(&model);
        assert_eq!(limits.context_window, billed(100_000));
        assert_eq!(limits.input_limit, Some(billed(90_000)));
        assert_eq!(limits.input_budget(billed(8_000)), billed(90_000));
    }
}
