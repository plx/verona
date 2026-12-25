# Glossary: verona-provider-anthropic

Shared terms, including the four meanings of "provider", and the Types table
are in the [root glossary](../../GLOSSARY.md).

Words common to all adapters, such as lowering and extras key, are in the
[verona-provider glossary](../verona-provider/GLOSSARY.md).

## Terms

- **Request ID view** is `RequestId` in
  `crates/verona-provider-anthropic/src/client.rs`. For the
  `verona/provider-request/v1` correlation domain, it frames the provider
  name `anthropic` and the exact upstream request ID separately.
  The decoder and ordinary errors keep the original ID.

- **Anthropic namespace** is `ANTHROPIC_NAMESPACE` in
  `crates/verona-types/src/provider.rs`. The Messages lowerer and decoder
  use it for extras, native tools and thinking blocks, including on Bedrock
  and Vertex. `AnthropicClient` sends only requests lowered by
  `ANTHROPIC_ADAPTER`. It looks up credentials under `ProviderId::ANTHROPIC`.
- **Model rules**: `ModelRules`
  (`crates/verona-provider-anthropic/src/lower.rs`), the Messages API rules
  that differ by model: assistant prefill, forced tool choice and system
  messages. `ModelRules::for_model` reads them from the catalog's
  `ModelCapabilities`; a model the catalog does not name gets the most
  restrictive rules.
- **Route**: `Route` (`crates/verona-provider-anthropic/src/lower.rs`), what
  the platform that serves a request does differently: its tool delivery, and
  whether documents count toward the 20 blocks above which images have a
  smaller limit on their dimensions. The caller of `lower_for` passes it.
- **Tool delivery**: `ToolDelivery`
  (`crates/verona-provider-anthropic/src/lower.rs`), how a route gives the
  model a tool that a search loaded. `Inline` sends the definition in a
  `system` message under the `inline-tools` beta, where the model rules allow
  one. `Manual` always sends the tool load's manual. The Claude API uses the
  first, Bedrock and Vertex the second.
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
  (`crates/verona-provider-anthropic/src/error.rs`). Both HTTP errors and
  stream `error` events use `classify`. An `invalid_request_error` whose
  message contains this phrase in any case maps to
  `ProviderError::ContextTooLong`.
- **Refusal for data retention**: `NEEDS_DATA_RETENTION`
  (`crates/verona-provider-anthropic/src/error.rs`), the phrase in the
  `invalid_request_error` for a model that the organization's data retention
  does not allow. `error_code` gives the error the shared code
  `DATA_RETENTION_REQUIRED` (`crates/verona-provider/src/error.rs`), and
  `verona-core` adds the setting that avoids it.
- **Cache report**: `CacheReport`, built by `CacheHistory`
  (`crates/verona-provider-anthropic/src/cache.rs`), compares the cacheable
  prefix of successive lowered bodies with the cache counts the provider
  reported, and classifies the result as a `CacheStatus`.
- **Count endpoint**: `/v1/messages/count_tokens`, reached through
  `AnthropicClient::token_estimator`
  (`crates/verona-provider-anthropic/src/client/count.rs`) under the quota
  scope `anthropic/count_tokens`. Its counts have `Precision::Exact`.
