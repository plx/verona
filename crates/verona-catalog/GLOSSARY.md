# Glossary: verona-catalog

Shared terms, including model id, model family and the model catalog, and the
Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Model entry**: `Model` (`crates/verona-catalog/src/model.rs`), one model
  of one provider, looked up by `Catalog::get(provider, model)`.
  `Catalog::get` matches the id or one of the model's `aliases`, and
  prefers an id match over an alias.
- **Model kind**: `ModelKind` (`crates/verona-catalog/src/model.rs`), `llm` or
  `decision`. `RoleKind` (`crates/verona-roles/src/role.rs`) has the same two
  values, and `verona-core` converts one to the other by hand
  (`crates/verona-core/src/roles.rs`). #777 defines the kind once.
- **Context window, input limit and output limit**: billed token counts
  (`BilledTokens`) on `Model`. `context_window` holds input and output
  together; `input_limit` is set only when the provider caps input below the
  window; `output_limit` caps one response. The models.dev `limit` object
  stays a `u64` mirror (`RawLimit`, `crates/verona-catalog/src/snapshot.rs`)
  and converts once.
- **Features**: `Features` (`crates/verona-catalog/src/model.rs`), what
  models.dev and overrides say a model supports: tools, reasoning, caching and
  structured output. What an adapter can send is its `Capabilities`
  (`crates/verona-provider/src/adapter.rs`).
- **Pricing and cost**: `Pricing` holds US dollars per million tokens as
  `UsdPerMTok` rates. `Pricing::token_cost_usd` and `UsageTotals.cost_usd`
  (`crates/verona-catalog/src/usage.rs`) give a `Usd`, or `None` when a
  count or price is missing. See Money in the
  [root glossary](../../GLOSSARY.md#money).
- **Snapshot**: the trimmed models.dev copy compiled into the crate,
  `SNAPSHOT_JSON` dated `SNAPSHOT_DATE` and loaded by `bundled`
  (`crates/verona-catalog/src/snapshot.rs`). The loader also reads four Verona
  fields: `aliases`, `kind`, `caching` and `deprecation_date`.
- **Overrides**: `Overrides` (`crates/verona-catalog/src/overrides.rs`), a
  JSON file in the models.dev shape applied as a JSON merge patch (RFC 7386)
  before loading. `null` removes a key, so it can drop a model.
- **Catalog cache**: `CatalogCache` (`crates/verona-catalog/src/refresh.rs`),
  the last validated models.dev download under the host's cache root.
  `CatalogCache::load` falls back to the snapshot and reports a `Source`. It
  is not the token count cache or the prompt cache.
- **Frozen catalog**: the bytes of `Catalog::freeze`, overrides included. A
  session stores them as an object and reopens them with `Catalog::thaw`
  (`crates/verona-core/src/loop.rs`), so a refresh never changes a running
  session's catalog. `Loaded::version` is their `ObjectRef`.
- **Base model id**: `base_model_id`
  (`crates/verona-catalog/src/anthropic.rs`), a Claude model id without its
  platform prefix, `@` or `:` version, `-v<n>` suffix and date suffix. Other
  code parses the same names its own way: `ModelFamily::for_model_id`,
  `ClaudeEstimator::for_model` (`crates/verona-tokens/src/ctok.rs`) and
  Vertex's `Publisher::for_model`
  (`crates/verona-provider-cloud/src/vertex/endpoint.rs`). A Bedrock profile
  such as `us.anthropic.claude-sonnet-4-6` gets no family at all. #786 plans
  one grammar.
- **Reasoning capabilities**: `Reasoning`, with `ThinkingModes` and
  `EffortLevels` (`crates/verona-catalog/src/anthropic.rs`), the Messages
  thinking and effort settings each Claude generation accepts. #778 merges
  them with the per-model tables in `verona-provider-anthropic` into one
  catalog table.
