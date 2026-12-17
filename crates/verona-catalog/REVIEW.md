# Review notes: verona-catalog

Apply the [root checklist](../../REVIEW.md) first. These items cover the
model catalog, its bundled snapshot and its cache.

- `Catalog::thaw` (`src/refresh.rs`) reads every catalog a session has
  frozen. A change to the serde form of `Model` or a type it holds says in
  the PR whether `Catalog::freeze` output changes, since its digest is a
  session's catalog version (`Loaded::version`).
- `data/models-dev.json` is a trimmed models.dev fetch, and a change to it
  updates `SNAPSHOT_DATE` (`src/snapshot.rs`). Each Claude model in it has an
  entry in `ModelCapabilities::for_model` (`src/anthropic.rs`), as a test
  there checks. Per-model capabilities live in that one table, so a `match`
  on model ids in an adapter is a review flag. A change to a table value
  cites Anthropic's current documentation and updates the rows in
  `crates/verona-provider-anthropic/tests/model_capabilities.rs`.
- Model ids are parsed by one grammar. Today `base_model_id`,
  `bedrock::claude`, `ModelFamily::for_model_id` and
  `ClaudeEstimator::for_model` (verona-tokens) each parse their own way, so
  `us.anthropic.claude-sonnet-4-6` gets no family (#786).
- `bedrock::claude` never infers an inference profile or replaces one with
  another, because a profile changes routing (`src/bedrock.rs`).
- `CatalogCache::refresh` publishes only a validated document, atomically,
  under the `refresh.lock` lease, and a failure leaves the old cache. Today it
  does that file work inline in an `async fn`, because the crate has no runtime
  to hand it to (#793).
- A cost is `None` when a count or price it needs is missing, never zero
  (`Pricing::token_cost_usd`). Every rate is a `UsdPerMTok`, so a catalog
  with a negative or non-finite price fails to load, and money stays typed
  as `Usd` until a report or wire field needs the `f64`.
