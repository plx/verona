//! Catalog-priced token usage for one invocation or a group of invocations (#160).
//!
//! Costs use USD base token prices from the caller's catalog. Adapters already
//! separate uncached input, cache reads and cache writes. Reasoning is part
//! of output, and cache-lifetime counters are parts of cache writes. Neither
//! is an additional charge. Provider-run tools, tier adjustments and taxes
//! are outside the catalog's token rates.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use verona_model::id::InvocationId;
use verona_provider::event::Usage;
use verona_types::{BilledTokens, ModelId, ProviderId, RoleId, Usd};

use crate::model::{Catalog, Pricing};

impl Pricing {
    /// Prices the reported tokens at this model's USD rates per million.
    /// A missing input or output count leaves the total unknown. Optional
    /// cache counts are unused unless reported. Each used category needs a
    /// price, and a cost too large for `f64` is unknown too. An explicitly
    /// free model can cost zero. When only the two cache-write lifetimes are
    /// reported and their sum passes `u64::MAX` tokens, that many are priced
    /// and the cost is a lower bound.
    #[must_use]
    pub fn token_cost_usd(self, usage: &Usage) -> Option<Usd> {
        let input = usage.input_tokens?;
        let output = usage.output_tokens?;
        let writes = write_tokens(usage)?;
        let prices = [
            (input, Some(self.input)),
            (output, Some(self.output)),
            (usage.cache_read_tokens.unwrap_or_default(), self.cache_read),
            (writes, self.cache_write),
        ];
        let mut usd = Usd::ZERO;
        for (tokens, rate) in prices {
            if tokens > BilledTokens::ZERO {
                usd = usd.checked_add(rate?.cost(tokens)?)?;
            }
        }
        Some(usd)
    }
}

// A provider can send the aggregate and its lifetime breakdown together.
// When only part of that breakdown is known, its complete price is unknown.
// The sum of both lifetimes saturates at `u64::MAX` tokens.
fn write_tokens(usage: &Usage) -> Option<BilledTokens> {
    if let Some(total) = usage.cache_write_tokens {
        return Some(total);
    }
    match (
        usage.cache_write_default_ttl_tokens,
        usage.cache_write_extended_ttl_tokens,
    ) {
        (Some(short), Some(long)) => Some(short.saturating_add(long)),
        (None, None) => Some(BilledTokens::ZERO),
        _ => None,
    }
}

/// The identity and cumulative normalized counters of one invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvocationUsage {
    /// The role this invocation was requested for.
    pub role: RoleId,
    /// The registration key of the selected provider.
    pub provider: ProviderId,
    /// The responding model, or the frozen request model when none was reported.
    pub model: ModelId,
    /// The provider's cumulative counters, including any partial response.
    /// Use [`Usage::merge`] to incorporate subsequent cumulative reports.
    pub usage: Usage,
}

impl InvocationUsage {
    /// USD token estimate using the supplied catalog, including its aliases
    /// and overrides. An unknown model or price returns `None`.
    #[must_use]
    pub fn cost_usd(&self, catalog: &Catalog) -> Option<Usd> {
        catalog
            .get(&self.provider, &self.model)?
            .pricing?
            .token_cost_usd(&self.usage)
    }
}

/// Reported token counts and their combined estimated USD value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageTotals {
    /// Number of distinct invocations included.
    pub invocations: usize,
    /// Reported input tokens that were neither read from nor written to cache.
    pub input_tokens: u128,
    /// Reported generated tokens, including reasoning.
    pub output_tokens: u128,
    /// Reported cached input reads.
    pub cache_read_tokens: u128,
    /// Reported cached input writes, including known lifetime-specific writes.
    pub cache_write_tokens: u128,
    /// The reported reasoning subset of output.
    pub reasoning_tokens: u128,
    /// Sum of token costs in USD. Unknown when any included invocation
    /// lacks the information required to price it, or when the sum is too
    /// large for `f64`. An empty sum is zero.
    pub cost_usd: Option<Usd>,
}

impl Default for UsageTotals {
    fn default() -> Self {
        Self {
            invocations: 0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cost_usd: Some(Usd::ZERO),
        }
    }
}

impl UsageTotals {
    /// Includes one invocation's reported counters and catalog-priced cost.
    /// Call once per distinct invocation in the group.
    pub fn add(&mut self, invocation: &InvocationUsage, catalog: &Catalog) {
        let u = &invocation.usage;
        self.invocations += 1;
        self.input_tokens += u128::from(u.input_tokens.unwrap_or_default().get());
        self.output_tokens += u128::from(u.output_tokens.unwrap_or_default().get());
        self.cache_read_tokens += u128::from(u.cache_read_tokens.unwrap_or_default().get());
        // `write_tokens` saturates at `u64::MAX`, so this sums the lifetimes itself.
        self.cache_write_tokens += u.cache_write_tokens.map_or_else(
            || {
                u128::from(u.cache_write_default_ttl_tokens.unwrap_or_default().get())
                    + u128::from(u.cache_write_extended_ttl_tokens.unwrap_or_default().get())
            },
            |total| u128::from(total.get()),
        );
        self.reasoning_tokens += u128::from(u.reasoning_tokens.unwrap_or_default().get());
        self.cost_usd = self
            .cost_usd
            .zip(invocation.cost_usd(catalog))
            .and_then(|(total, cost)| total.checked_add(cost));
    }
}

/// A session's reported usage, keyed by invocation so replay or repeated
/// reads of the same cumulative counters cannot multiply its charge.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUsage {
    /// Each invocation's frozen role, provider and actual reported counters.
    pub invocations: BTreeMap<InvocationId, InvocationUsage>,
}

impl SessionUsage {
    /// Totals for every invocation in this session.
    #[must_use]
    pub fn total(&self, catalog: &Catalog) -> UsageTotals {
        let mut totals = UsageTotals::default();
        for invocation in self.invocations.values() {
            totals.add(invocation, catalog);
        }
        totals
    }

    /// Totals for each role that has made an invocation in this session.
    #[must_use]
    pub fn by_role(&self, catalog: &Catalog) -> BTreeMap<RoleId, UsageTotals> {
        let mut roles = BTreeMap::<RoleId, UsageTotals>::new();
        for invocation in self.invocations.values() {
            roles
                .entry(invocation.role.clone())
                .or_default()
                .add(invocation, catalog);
        }
        roles
    }

    /// Totals for a run's invocation IDs present in this session. An ID
    /// appearing more than once still contributes once.
    #[must_use]
    pub fn for_invocations(&self, catalog: &Catalog, ids: &[InvocationId]) -> UsageTotals {
        let mut totals = UsageTotals::default();
        for id in ids.iter().collect::<BTreeSet<_>>() {
            if let Some(invocation) = self.invocations.get(id) {
                totals.add(invocation, catalog);
            }
        }
        totals
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;
    use verona_model::id::{IdGen, SequentialIdGen};

    use super::*;
    use crate::model::rate;
    use crate::snapshot::from_models_dev_value;

    const PRICES: Pricing = Pricing {
        input: rate(4.0),
        output: rate(16.0),
        cache_read: Some(rate(1.0)),
        cache_write: Some(rate(6.0)),
    };

    fn cost(rates: Pricing, usage: &Usage) -> Option<f64> {
        rates.token_cost_usd(usage).map(Usd::get)
    }

    fn usage() -> Usage {
        Usage {
            input_tokens: Some(BilledTokens::new(250_000)),
            output_tokens: Some(BilledTokens::new(125_000)),
            cache_read_tokens: Some(BilledTokens::new(500_000)),
            cache_write_tokens: Some(BilledTokens::new(250_000)),
            reasoning_tokens: Some(BilledTokens::new(100_000)),
            cache_write_default_ttl_tokens: Some(BilledTokens::new(200_000)),
            cache_write_extended_ttl_tokens: Some(BilledTokens::new(50_000)),
            ..Usage::default()
        }
    }

    #[test]
    fn prices_disjoint_categories_at_per_million_rates() {
        // $1 of uncached input, $2 of output, $0.50 of cache reads and
        // $1.50 of cache writes. Reasoning and TTL detail add no tokens.
        assert_eq!(cost(PRICES, &usage()), Some(5.0));
        let mut counts = usage();
        counts.cache_write_tokens = None;
        assert_eq!(cost(PRICES, &counts), Some(5.0));
        counts.cache_write_extended_ttl_tokens = None;
        assert_eq!(cost(PRICES, &counts), None);
        counts.cache_write_default_ttl_tokens = Some(BilledTokens::ZERO);
        assert_eq!(cost(PRICES, &counts), None);
    }

    #[test]
    fn distinguishes_unreported_and_unpriced_from_free() {
        let mut rates = PRICES;
        rates.cache_read = None;
        assert_eq!(cost(rates, &usage()), None);
        let mut counts = usage();
        counts.cache_read_tokens = None;
        assert_eq!(cost(rates, &counts), Some(4.5));
        rates.cache_write = None;
        assert_eq!(cost(rates, &counts), None);
        assert_eq!(cost(rates, &Usage::default()), None);
        let empty = Usage {
            input_tokens: Some(BilledTokens::ZERO),
            output_tokens: Some(BilledTokens::ZERO),
            ..Usage::default()
        };
        assert_eq!(cost(rates, &empty), Some(0.0));
        rates = Pricing {
            input: rate(0.0),
            output: rate(0.0),
            cache_read: Some(rate(0.0)),
            cache_write: Some(rate(0.0)),
        };
        assert_eq!(cost(rates, &usage()), Some(0.0));
    }

    #[test]
    fn a_cost_too_large_for_f64_is_unknown() {
        let mut rates = PRICES;
        rates.output = rate(f64::MAX);
        assert_eq!(cost(rates, &usage()), None);
        let mut counts = usage();
        counts.output_tokens = Some(BilledTokens::ZERO);
        assert_eq!(cost(rates, &counts), Some(3.0));
    }

    #[test]
    fn a_cache_write_sum_beyond_u64_is_priced_as_u64_max() {
        let maximum = BilledTokens::new(u64::MAX);
        let mut counts = Usage {
            input_tokens: Some(BilledTokens::ZERO),
            output_tokens: Some(BilledTokens::ZERO),
            cache_write_default_ttl_tokens: Some(maximum),
            cache_write_extended_ttl_tokens: Some(maximum),
            ..Usage::default()
        };
        let lower_bound = rate(6.0).cost(maximum);
        assert_eq!(PRICES.token_cost_usd(&counts), lower_bound);
        counts.cache_write_tokens = Some(maximum);
        assert_eq!(PRICES.token_cost_usd(&counts), lower_bound);
    }

    #[test]
    fn cumulative_usage_adds_lifetime_counts_beyond_u64() {
        let maximum = Some(BilledTokens::new(u64::MAX));
        let invocation = InvocationUsage {
            role: "main".into(),
            provider: "demo".into(),
            model: "unpriced".into(),
            usage: Usage {
                input_tokens: maximum,
                cache_write_default_ttl_tokens: maximum,
                cache_write_extended_ttl_tokens: maximum,
                ..Usage::default()
            },
        };
        let mut totals = UsageTotals::default();
        let catalog = Catalog::default();
        totals.add(&invocation, &catalog);
        totals.add(&invocation, &catalog);
        assert_eq!(totals.input_tokens, 2 * u128::from(u64::MAX));
        assert_eq!(totals.cache_write_tokens, 4 * u128::from(u64::MAX));
    }

    #[test]
    fn unknown_invocations_propagate_only_to_groups_containing_them() {
        let catalog = from_models_dev_value(
            json!({"demo":{"models":{
                "priced": {"limit":{"context":200,"output":20},"cost":PRICES,"aliases":["fast"]},
                "unpriced": {"limit":{"context":200,"output":20}}
            }}}),
            None,
        )
        .unwrap();
        let inv = |role: &str, model: &str| InvocationUsage {
            role: role.into(),
            provider: "demo".into(),
            model: model.into(),
            usage: usage(),
        };
        let ids = SequentialIdGen::new();
        let [a, b, c] = std::array::from_fn(|_| ids.next_id());
        let session = SessionUsage {
            invocations: [
                (a, inv("main", "fast")),
                (b, inv("main", "priced")),
                (c, inv("summary", "unpriced")),
            ]
            .into(),
        };
        assert_eq!(
            session.invocations[&a].cost_usd(&catalog).map(Usd::get),
            Some(5.0)
        );
        assert_eq!(inv("main", "missing").cost_usd(&catalog), None);
        let totals = session.total(&catalog);
        assert_eq!(totals.cost_usd, None);
        assert_eq!(totals.invocations, 3);
        assert_eq!(totals.input_tokens, 750_000);
        assert_eq!(totals.output_tokens, 375_000);
        assert_eq!(totals.cache_read_tokens, 1_500_000);
        assert_eq!(totals.cache_write_tokens, 750_000);
        assert_eq!(totals.reasoning_tokens, 300_000);
        let roles = session.by_role(&catalog);
        assert_eq!(roles["main"].cost_usd.map(Usd::get), Some(10.0));
        assert_eq!(roles["summary"].cost_usd, None);
        assert_eq!(session.for_invocations(&catalog, &[b, a, a]), roles["main"]);
        assert_eq!(
            session.for_invocations(&catalog, &[]),
            UsageTotals::default()
        );
    }

    proptest! {
        #[test]
        fn splitting_counts_between_two_reports_preserves_cost(
            counts in prop::array::uniform4(0_u32..10_000_000),
            splits in prop::array::uniform4(any::<u32>()),
        ) {
            let price = |[i, o, r, w]: [u32; 4]| cost(PRICES, &Usage {
                input_tokens: Some(BilledTokens::new(i.into())),
                output_tokens: Some(BilledTokens::new(o.into())),
                cache_read_tokens: Some(BilledTokens::new(r.into())),
                cache_write_tokens: Some(BilledTokens::new(w.into())),
                ..Usage::default()
            }).unwrap();
            let left = std::array::from_fn(|i| splits[i] % (counts[i] + 1));
            let right = std::array::from_fn(|i| counts[i] - left[i]);
            prop_assert!((price(counts) - price(left) - price(right)).abs() < 1e-9);
        }
    }
}
