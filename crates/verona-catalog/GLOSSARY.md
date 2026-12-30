# Glossary: verona-catalog

Shared terms, including model id, model family and the model catalog, and the
Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Model entry**: `Model` (`crates/verona-catalog/src/model.rs`), one model
  of one provider, looked up by `Catalog::get(provider, model)`.
  `Catalog::get` matches the id or one of the model's `aliases`, and
  prefers an id match over an alias. A provider knows only the id, so role
  resolution replaces an alias with it.
- **Newest Claude model**: the model of a
  [model line](../../GLOSSARY.md#model-id-and-model-family) that has the latest
  release date and is not deprecated, from `Catalog::newest_claude_models`
  (`crates/verona-catalog/src/model.rs`). An agent file for Claude Code names
  it by the line, such as `opus`.
- **Model kind**: `ModelKind` (`crates/verona-catalog/src/model.rs`), `llm` or
  `decision`: what a catalog model is used for, and the kind of model a role
  needs (`RoleDef.kind`, `crates/verona-roles/src/role.rs`).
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
  `SNAPSHOT_JSON` fetched on `SNAPSHOT_DATE`, last changed at
  `SNAPSHOT_CHANGED` and loaded by `bundled`
  (`crates/verona-catalog/src/snapshot.rs`). The loader also reads four Verona
  fields: `aliases`, `kind`, `caching` and `deprecation_date`.
- **Overrides**: `Overrides` (`crates/verona-catalog/src/overrides.rs`), a
  JSON file in the models.dev shape that `Overrides::apply` puts on a loaded
  catalog as a JSON merge patch (RFC 7386). `null` removes a key, so it can
  drop a model. `Overridden` has the result, each `ModelChange` and the entries
  without effect. The CLI reads the user's file,
  `StorageLayout::model_overrides_file` (`models.json`). Not a `-c` override
  or a session override.
- **Catalog cache**: `CatalogCache` (`crates/verona-catalog/src/refresh.rs`),
  the last validated models.dev download under the host's cache root.
  `CatalogCache::load` falls back to the snapshot, also when the download is
  older than it, and reports a `Source` and any `PassedOver` reason. It is not
  the token count cache or the prompt cache.
- **Frozen catalog**: the bytes of `Catalog::freeze`, overrides included. A
  session stores them as an object and reopens them with `Catalog::thaw`
  (`crates/verona-core/src/loop.rs`), so a refresh never changes a running
  session's catalog. `Loaded::version` is their `ObjectRef`.
- **Base model id**: `base_model_id`
  (`crates/verona-catalog/src/anthropic.rs`), the base id that
  [`ModelIdParts`](../../GLOSSARY.md#model-id-and-model-family) reads: the
  model id without its routing prefix, platform prefix, or a Claude id's
  date, `-latest` alias or Bedrock version. The capability tables key on it.
- **Model capabilities**: `ModelCapabilities`
  (`crates/verona-catalog/src/anthropic.rs`), the one table of what the
  Messages API accepts from each Claude model: its reasoning capabilities,
  assistant prefill, forced tool choice, `system` messages, manual
  interleaving, the default effort and the effort cap with thinking off. It
  also holds how long Anthropic keeps data to serve the model. A model can
  leave the table once no route Verona supports can call it.
- **Data retention**: how long a provider keeps prompts and output to serve a
  model, `Catalog::data_retention` (`crates/verona-catalog/src/model.rs`).
  Zero means that an organization with zero data retention can use the model,
  and `None` that there is no record. It comes from the provider's
  documentation, not from models.dev, so a refreshed or frozen catalog does
  not hold it.
- **Reasoning capabilities**: `Reasoning`, with `ThinkingModes` and
  `EffortLevels` (`crates/verona-catalog/src/anthropic.rs`), the Messages
  thinking and effort settings a Claude model accepts, read from its model
  capabilities.
