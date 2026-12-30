# Glossary: verona-provider

Shared terms, including the four meanings of "provider", and the Types table
are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Lowering**: turning a `CanonicalRequest`
  (`crates/verona-provider/src/request.rs`) into a `LoweredRequest`
  (`crates/verona-provider/src/adapter.rs`), the exact body and headers an
  adapter would send (spec 13.2). It does no I/O. A lowered request is only
  prepared; the first `ProviderEvent::ResponseStart` shows a provider accepted
  it (spec 13.1).
- **Preparation failure**: lowering failed and nothing was sent, a
  `LowerError` (`crates/verona-provider/src/error.rs`). The Anthropic and
  OpenAI `Rejection` types convert into it. A `ProviderError` means sending or
  streaming failed.
- **Request source reference**: `RequestSourceRef`
  (`crates/verona-provider/src/request.rs`), the request meaning of
  [source reference](../../GLOSSARY.md#other-words-with-more-than-one-meaning):
  the string the caller gives each system block, tool definition and item.
  `SourceMap` maps JSON Pointers in the lowered body back to them. A
  preamble element's source is `preamble:` and a `PreambleSource`, such as
  `preamble:tool:read`: `RequestSourceRef::preamble` writes it and
  `as_preamble` reads it. The engine gives an item its context entry's id
  (`entry_source` and `entry_of`, `crates/verona-core/src/prepare.rs`). The
  OpenAI lowerer reads one source, `ToolLoad::SEARCH_SOURCE`.
- **Transformation**: a `Transformation` holding a `Change`
  (`crates/verona-provider/src/adapter.rs`). Lowering records one for every
  truncation, omission, dropped cache breakpoint or conversion.
  `Change::other_provider` words the omission of content that only another
  provider can read.
- **Omitted blocks**: `OmittedBlocks`
  (`crates/verona-provider/src/adapter.rs`), the item blocks that a lowered
  body leaves out whole. It is read from the transformations and the source
  map, never decided again. `verona-core` counts these blocks as zero
  (`RequestCosts`, `crates/verona-core/src/prepare.rs`).
- **Provenance**: `Provenance::Original` or `Provenance::Copy` on a
  `RequestItem` (`crates/verona-provider/src/request.rs`). Only an original
  item replays its provider-bound blocks (spec 4.5).
- **Adapter version**: `AdapterInfo.version`
  (`crates/verona-provider/src/adapter.rs`). It changes whenever the same
  canonical request would lower to a different body (`ADAPTER_VERSION`,
  `crates/verona-provider-anthropic/src/lower.rs`).
- **Extras key** is the `BindingNamespace` a lowerer reads from
  `CanonicalRequest.extras`. Messages uses `"anthropic"`, including on
  Bedrock and Vertex. Other dialects use the adapter's own name. The Messages
  and Responses lowerers send a `ToolSpec::Native` only when its `provider` is
  that key. `WireDialect::extras_key` names it.
- **Wire dialect**: the format an adapter speaks for a model: Messages,
  Responses, Chat Completions or Gemini (`WireDialect`,
  `crates/verona-provider/src/adapter.rs`), as `ProviderAdapter::dialect`
  reports it. `Dialect` (`crates/verona-provider/src/output_schema.rs`)
  covers only the structured-output grammar.
- **Block index**: `BlockIndex` (`crates/verona-types/src/index.rs`), the
  `index` of `ProviderEvent::BlockStart`, `BlockDelta`, `BlockStop`,
  `ReasoningMetadata` and `TextMetadata` and of `DecodedResponse.incomplete`
  (`crates/verona-provider/src/event.rs`), counted from zero in the order
  blocks start. The client protocol carries the same value. A decoder mints
  it with `BlockIndex::checked_next` and fails the stream when none is left.
  It is not a wire index: a provider's own index, such as the Messages
  `index` or the Responses `output_index`, stays an integer named
  `wire_index` (`WireIndex` in the Responses decoder). A summary part's
  index is a `SummaryPartIndex`.
- **Response id and request id**: the response id is the provider's id for one
  response, `ProviderEvent::ResponseStart.response_id`. The request id comes
  from a header in `DEFAULT_REQUEST_ID_HEADERS`
  (`crates/verona-provider/src/http.rs`) and travels in
  `ErrorDetail.request_id`. It is a `ProviderRequestId`
  (`crates/verona-types/src/provider.rs`), also in the journal and in the
  client's `ErrorInfo`. The response id is a `String`. For diagnostics
  the [Anthropic adapter](../verona-provider-anthropic/src/client.rs)
  uses a separate `RequestId` view. It tags the issuer and ID together
  for [correlation](../verona-log/GLOSSARY.md#terms) or masks the value.
- **Retry attempt**: one send of a request under a `RetrySchedule`
  (`crates/verona-provider/src/retry.rs`), which the caller drives; see
  [attempt](../../GLOSSARY.md#other-words-with-more-than-one-meaning). Once
  output has reached the caller, `RetrySchedule::after_failure` allows no
  retry unless `RetryPolicy.retry_after_output` is set.
- **Admission**: `RateLimits::acquire`
  (`crates/verona-provider/src/ratelimit.rs`) queues a request under its
  `RateLimitKey` and grants a `Reservation`. `TokenBudget::for_body`
  divides the frozen byte length by `DEFAULT_BYTES_PER_TOKEN`, rounding up.
  It reserves the specified output count, including zero, or 1,024 when
  absent. `TokenBudget::for_request` reads the first cap present in the
  order `max_output_tokens`, `max_completion_tokens`, `max_tokens`.
- **Capabilities**: `Capabilities` (`crates/verona-provider/src/adapter.rs`),
  what a model supports through one adapter. The catalog's `Features`
  (`crates/verona-catalog/src/model.rs`) is what the model supports at all.
