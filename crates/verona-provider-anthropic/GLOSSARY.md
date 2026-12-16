# Glossary: verona-provider-anthropic

Shared terms, including the four meanings of "provider", and the Types table
are in the [root glossary](../../GLOSSARY.md).

Words common to all adapters, such as lowering and extras key, are in the
[verona-provider glossary](../verona-provider/GLOSSARY.md).

## Terms

- **`PROVIDER`**: `"anthropic"`
  (`crates/verona-provider-anthropic/src/lower.rs`, with a private copy in
  `crates/verona-provider-anthropic/src/stream.rs`). The one string is this
  client's adapter id, its extras key, the binding namespace of its thinking
  blocks, the provider of the native tools it sends, and its credentials key
  (`resolve_credentials` in `crates/verona-provider-anthropic/src/client.rs`).
  Bedrock and Vertex reuse this lowerer and stream decoder, so their thinking
  is bound to `anthropic` too. `AnthropicClient` refuses a lowered request
  whose adapter id is not `anthropic`.
- **Model rules**: `ModelRules`
  (`crates/verona-provider-anthropic/src/lower.rs`), the Messages API rules
  that differ by model: assistant prefill, forced tool choice and system
  messages. `ModelRules::for_model` matches the catalog's `base_model_id`; an
  unknown model gets the most restrictive rules.
  {{KEY:model-capability-tables}} moves the table into the catalog.
- **Violation and rejection**: a `Violation`
  (`crates/verona-provider-anthropic/src/lower.rs`) is one Messages API rule a
  request breaks. A `Rejection` is why `lower` refused a request: protocol
  errors, violations, or an encoding failure.
- **Protocol group and legal cut**: spec 4.4 and 13.2. `MessagesRules`
  (`crates/verona-provider-anthropic/src/cuts.rs`) says when a group is
  complete under the Messages tool-result adjacency rule. `EntryContent` gives
  the item each context entry lowers to.
- **Signed thinking**: a `thinking` block decodes to a `ReasoningBlock` bound
  to `anthropic`, and `redacted_thinking` to an `OpaqueBlock`
  (`crates/verona-provider-anthropic/src/stream.rs`). Both are replayed
  unchanged, and only from an original item to a model that can read them.
  `ReasoningEffect` (`crates/verona-provider-anthropic/src/cuts.rs`) says what
  a cut does to them.
- **Wire types**: the serde types in
  `crates/verona-provider-anthropic/src/wire.rs`. `Role`, `ContentBlock`,
  `TextBlock`, `CacheTtl`, `StopReason`, `Usage` and `Effort` reuse the names
  of types in other crates; write them as `wire::Usage` and so on.
- **Prompt too long**: `PROMPT_TOO_LONG`
  (`crates/verona-provider-anthropic/src/error.rs`). An HTTP 400
  `invalid_request_error` whose message contains it maps to
  `ProviderError::ContextTooLong`. The stream decoder maps the same error to
  `InvalidRequest`; {{KEY:anthropic-error-classes}} classifies both once.
- **Cache report**: `CacheReport`, built by `CacheHistory`
  (`crates/verona-provider-anthropic/src/cache.rs`), compares the cacheable
  prefix of successive lowered bodies with the cache counts the provider
  reported, and classifies the result as a `CacheStatus`.
- **Count endpoint**: `/v1/messages/count_tokens`, reached through
  `AnthropicClient::token_estimator`
  (`crates/verona-provider-anthropic/src/client/count.rs`) under the quota
  scope `anthropic/count_tokens`. Its counts have `Precision::Exact`.
