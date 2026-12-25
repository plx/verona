# Review notes: verona-catalog

Apply the [root checklist](../../REVIEW.md) first. These items cover the
model catalog, its bundled snapshot and its cache.

- `Catalog::thaw` (`src/refresh.rs`) reads every catalog a session has
  frozen. A change to the serde form of `Model` or a type it holds says in
  the PR whether `Catalog::freeze` output changes, since its digest is a
  session's catalog version (`Loaded::version`).
- `data/models-dev.json` is a trimmed models.dev fetch, and a change to it
  updates `SNAPSHOT_CHANGED` (`src/snapshot.rs`), or users with an older
  saved catalog do not get it. A new fetch also updates `SNAPSHOT_DATE`.
- Each Claude model in `data/models-dev.json` has an entry in
  `ModelCapabilities::for_model` (`src/anthropic.rs`), as a test there
  checks. Per-model capabilities live in that one table, so a `match` on
  model ids in an adapter is a review flag. A change to a table value cites
  Anthropic's current documentation and updates the rows in
  `crates/verona-provider-anthropic/tests/model_capabilities.rs`. For
  `data_retention`, which no adapter reads, it updates the lists in the tests
  of `src/model.rs`.
- Model ids are parsed by one grammar, `verona_types::ModelIdParts`.
  `base_model_id`, `bedrock::claude` and `ModelFamily` read ids through it,
  so code that slices an id (`find("claude-")`, `rsplit('/')`, a date
  check) is a review flag.
- `bedrock::claude` never infers an inference profile or replaces one with
  another, because a profile changes routing (`src/bedrock.rs`).
- `CatalogCache::refresh` publishes only a validated document, atomically,
  under the `refresh.lock` lease, and a failure leaves the old cache. Only the
  download runs on the calling task. `CatalogCache::begin` and
  `Download::publish` do the lock and file work on the blocking pool, and the
  lock is held from the first to the end of the second (`src/refresh.rs`).
- A cost is `None` when a count or price it needs is missing, never zero
  (`Pricing::token_cost_usd`). Every rate is a `UsdPerMTok`, so a catalog
  with a negative or non-finite price fails to load, and money stays typed
  as `Usd`, in a report's total too, until a wire field needs the `f64`.
- `Overrides::apply` (`src/overrides.rs`) keeps every value that the file does
  not name, so `RawModel` (`src/snapshot.rs`) holds each field of `Model`, and
  an empty file leaves `Catalog::freeze` output as it was. An entry never
  changes an id or `Catalog::data_retention`. One that does nothing is in
  `Overridden::unused`, not an error, because a refresh or an upgrade can take
  its model away. (#1391)
- An error that repeats text from a feed, a saved catalog or an override file
  shows it through `Escaped::line`. That includes serde's own error, which can
  quote a value, so `CatalogError` (`src/model.rs`) holds it escaped (#1354).
