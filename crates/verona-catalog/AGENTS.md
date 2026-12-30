# Agent notes: verona-catalog

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns model facts (`Catalog`, `Model`, `Features`, `Pricing` in
  `crates/verona-catalog/src/model.rs`), the bundled snapshot, overrides,
  the refresh cache (`CatalogCache`), usage costs and `ModelFamily`.
- Read declared image and PDF inputs through `Model::media_inputs` in
  `crates/verona-catalog/src/model.rs`. Leave unknown-model policy to the
  adapter.
- Owns the per-model capability table, `ModelCapabilities` in
  `crates/verona-catalog/src/anthropic.rs`; adapters read it. Add a model
  there, in one arm with every value, never as a `match` in an adapter.
- Read a model's data retention through `Catalog::data_retention`. Take the
  value from the provider's documentation and leave it out where that says
  nothing about the model. It is never part of a frozen catalog, and an
  override cannot set it.

## Rules

- Model ids are parsed by one grammar, `verona_types::ModelIdParts`. Read
  a prefix, base id, line, version or date through it, never by slicing
  the id.
- `bedrock::claude` never infers or replaces a Bedrock inference profile.
- `Catalog::thaw` reads every catalog a session has frozen. A PR that
  changes the serde form of `Model` says whether `Catalog::freeze` output
  changes, since its digest is the session's catalog version.
- A change to `crates/verona-catalog/data/models-dev.json` updates
  `SNAPSHOT_CHANGED`, and `SNAPSHOT_DATE` if it comes from a new fetch.
  `CatalogCache::load` passes over a catalog that was saved before
  `SNAPSHOT_CHANGED`.
- Read or write a models.dev entry only through `RawModel`
  (`crates/verona-catalog/src/snapshot.rs`). `Overrides::apply` turns each
  model into one and back, so a new field of `Model` needs both directions.
- `CatalogCache::refresh` publishes only a validated document, atomically
  under `refresh.lock`, and measures the cache's age by its `Clock`
  (`CatalogCache::with_clock`). Pass `MAX_BYTES` to
  `HttpResponse::bytes_limited` (`crates/verona-catalog/src/refresh.rs`).
  Keep its lock and file work in the two steps that run on the blocking pool.
- A cost is `None` when a count or price is missing, never zero.

## Types

- `Pricing` holds `UsdPerMTok` rates, and costs are `Usd`
  (`verona-types`). Price tokens with `UsdPerMTok::cost`.
- Providers and models are `verona_types::{ProviderId, ModelId}`, and
  roles `RoleId`. Pass `Catalog::get` the typed ids where you hold them.
- `ModelKind` is also the kind of model a role needs (`verona-roles`'
  `RoleDef.kind`). `ModelFamily` is not the tokenizer's `TokenizerFamily`.
- `Model`'s `context_window`, `input_limit` and `output_limit` are
  `BilledTokens`. The models.dev mirror `RawLimit` stays `u64` and converts
  once.

## Tests

- Unit tests sit in `crates/verona-catalog/src/`; refresh runs on wiremock.
- `bazel test //crates/verona-catalog/...`
- `bazel build --config=lint //crates/verona-catalog/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
