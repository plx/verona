# Review notes: verona-catalog

Apply the [root checklist](../../REVIEW.md) first. These items cover the
model catalog, its bundled snapshot and its cache.

- `Catalog::thaw` (`src/refresh.rs`) reads every catalog a session has
  frozen. A change to the serde form of `Model` or a type it holds says in
  the PR whether `Catalog::freeze` output changes, since its digest is a
  session's catalog version (`Loaded::version`).
- `data/models-dev.json` is a trimmed models.dev fetch, and a change to it
  updates `SNAPSHOT_DATE` (`src/snapshot.rs`). Each Claude model in it has
  an entry in the capability tables. Per-model capabilities live here, so
  a `match` on model ids in an adapter is a review flag. Today there are
  five tables, in `src/anthropic.rs` and verona-provider-anthropic, and
  they cover different models ({{KEY:model-capability-tables}}).
- Model ids are parsed by one grammar. Today `base_model_id`,
  `bedrock::claude`, `ModelFamily::for_model_id` and
  `ClaudeEstimator::for_model` (verona-tokens) each parse their own way, so
  `us.anthropic.claude-sonnet-4-6` gets no family
  ({{KEY:model-id-grammar}}).
- `bedrock::claude` never infers an inference profile or replaces one with
  another, because a profile changes routing (`src/bedrock.rs`).
- `CatalogCache::refresh` publishes only a validated document, atomically,
  under the `refresh.lock` lease, and a failure leaves the old cache. Today
  it does that file work inline in an `async fn`, because the crate has no
  runtime to hand it to ({{KEY:async-store}}).
- A cost is `None` when a count or price it needs is missing, never zero,
  and every rate is finite and non-negative (`Pricing::token_cost_usd`,
  `validate` in `src/refresh.rs`). Today money is a bare `f64`
  ({{KEY:money-types}}).
