# Agent notes: verona-catalog

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns model facts (`Catalog`, `Model`, `Features`, `Pricing` in
  `crates/verona-catalog/src/model.rs`), the bundled snapshot, overrides,
  the refresh cache (`CatalogCache`), usage costs and `ModelFamily`.
- Owns the per-model capability table, `ModelCapabilities` in
  `crates/verona-catalog/src/anthropic.rs`; adapters read it. Add a model
  there, in one arm with every value, never as a `match` in an adapter.

## Rules

- Model ids are parsed by one grammar, `verona_types::ModelIdParts`. Read
  a prefix, base id, line, version or date through it, never by slicing
  the id.
- `bedrock::claude` never infers or replaces a Bedrock inference profile.
- `Catalog::thaw` reads every catalog a session has frozen. A PR that
  changes the serde form of `Model` says whether `Catalog::freeze` output
  changes, since its digest is the session's catalog version.
- A change to `crates/verona-catalog/data/models-dev.json` updates
  `SNAPSHOT_DATE`.
- `CatalogCache::refresh` publishes only a validated document, atomically
  under `refresh.lock`, and measures the cache's age by its `Clock`
  (`CatalogCache::with_clock`). Today it does the file work inline in its
  `async fn` (#793) and caps the body with its own loop (#749).
- A cost is `None` when a count or price is missing, never zero.

## Types

- `Pricing` holds `UsdPerMTok` rates, and costs are `Usd`
  (`verona-types`). Price tokens with `UsdPerMTok::cost`.
- Use `verona_types::{ProviderId, ModelId}`, not the deprecated aliases in
  `model` (#759). Pass `Catalog::get` the typed ids where you hold them.
  Today `InvocationUsage` holds them as `String` (#759).
- `ModelKind` is also the kind of model a role needs; `verona-roles`'
  `RoleKind` is a deprecated alias of it. `ModelFamily` is not the
  tokenizer's `TokenizerFamily`.
- `Model`'s `context_window`, `input_limit` and `output_limit` are
  `BilledTokens`. The models.dev mirror `RawLimit` stays `u64` and converts
  once.

## Tests

- Unit tests sit in `crates/verona-catalog/src/`; refresh runs on wiremock.
- `cargo test -p verona-catalog`
- `cargo clippy -p verona-catalog --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
