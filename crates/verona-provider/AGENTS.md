# Agent notes: verona-provider

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the adapter contract (`ProviderAdapter`), `ProviderError`, SSE and
  WebSocket decoding, retry and admission. `verona-catalog` depends on this
  crate, so no per-model table goes here.
- Owns the status and transport mapping (`ProviderError::from_status`,
  `from_http`, `malformed_stream`); adapters add only what they recognize.
- Owns `HttpClient` and `BlockingHttpClient`
  (`crates/verona-provider/src/http.rs`), which build every `reqwest` client
  but the sandbox proxy's. `HttpClient::new` follows no redirect. Read
  a whole body with `bytes_limited` or `text_limited`.

## Rules

- Every decoder is an `SseDecoder` run by the reader in
  `crates/verona-provider/src/sse.rs`, which enforces the contract on
  `ProviderAdapter::stream`. Nothing retries inside a stream.
- Log typed retry decisions. Use `ProviderError::kind` for failure labels.
- Build sensitive headers with `CredentialHeader::build`. Keep credentials
  out of `LoweredRequest.headers`, URLs and `ErrorDetail`.
- Keep the serde form of what `verona-core` stores: `AdapterInfo`,
  `SourceMap`, `Transformation`, `DecodedResponse`.
- Lowering records each omitted block and maps each sent one by position.
- Override `ProviderAdapter::uses_inline_media_types` when inline
  image files need image capability.
- Read the wall clock from the `HttpClient`'s `Clock` (`with_clock`), not
  `SystemTime`: `retry-after` dates and resets count from it.
- Put a WebSocket error's causes in its message with `failed`
  (`crates/verona-provider/src/ws.rs`), without the URL.

## Types

- Use `Usage` and `verona_types::{ModelId, ReasoningEffort, secret::Secret}`.
- Use `AdapterId` for the adapter instance and `BindingNamespace` for
  request extras, native tools and raw events. Share a `QuotaScope`
  across HTTP and WebSocket calls charged to one allowance.
- Number stream blocks with `BlockIndex` and summary parts with
  `SummaryPartIndex` (`verona-types`). A provider's own index is a wire
  index: an integer named `wire_index`, never a `BlockIndex`.
- Build and read a `preamble:` source only with `RequestSourceRef::preamble`
  and `as_preamble` (`crates/verona-provider/src/request.rs`). An adapter
  reads no source but `ToolLoad::SEARCH_SOURCE`.
- The request caps (`OutputLimits.max_output_tokens`,
  `ReasoningControls.budget_tokens`) are `BilledTokens`. An adapter whose
  API field is narrower narrows a cap once and refuses a count that does not
  fit, never truncating it.
- Convert provider token counts to `BilledTokens` when building `Usage`
  (`crates/verona-provider/src/event.rs`). Keep `server_tool_requests` as
  request counts.

## Tests

- `cargo test -p verona-provider`
- `cargo clippy -p verona-provider --all-targets -- -D warnings`
- A contract change reaches every adapter: test the `verona-provider-*`
  crates too, and cloud with `--all-features`, which `just ci` skips.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
