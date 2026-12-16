# Review notes: verona-provider

Apply the [root checklist](../../REVIEW.md) first. These items cover the
provider interface, the shared HTTP client and the stream machinery that
every adapter builds on.

- The stream contract in `ProviderAdapter::stream` (`src/adapter.rs`) and
  `src/event.rs` holds: events in order, nothing after the first error,
  `StreamInterrupted` with the decoded prefix once events were yielded,
  `Cancelled` on cancellation, and no retry inside a stream. Every decoder
  runs through the reader in `src/sse.rs` (`decoded_stream`), which checks
  the order with `ResponseAccumulator`; a new decoder does too.
- Retry follows one rule: a status with no error code the adapter
  recognizes maps to the same `ProviderError`, with the same retry class,
  in every adapter. The PR lists each error whose retry class changes.
  Today each adapter maps statuses with its own table and the tables
  disagree. Only Anthropic's and the WebSocket mapping use
  `is_retryable_status` (`src/http.rs`), and no adapter's mapping reads
  `HttpStatusError::should_retry` ({{KEY:status-mapping}}).
- What verona-core stores for each invocation still reads: the serde form
  of `AdapterInfo`, `SourceMap`, `Transformation`, and `DecodedResponse`
  with `Usage`, `StopReason` and `RawEvent`
  (`crates/verona-core/src/prepare.rs`, `crates/verona-core/src/retry.rs`),
  and the input layout of `registration_fingerprint`, which matches
  journaled provider health after a restart.
- A credential goes only into a header value marked sensitive, never into
  `LoweredRequest.headers`, which verona-core stores with the model config,
  or into a URL. `HttpStatusError`'s `Display` includes the response body,
  which can echo a credential or private input, so an adapter copies into
  `ErrorDetail` only what its error mapping documents. Today `Secret`
  (`src/adapter.rs`) wraps a plain `String` ({{KEY:secrets}}).
  ([GLOSSARY.md](../../GLOSSARY.md#secrets))
- `HttpClient` builds every `reqwest` client except the sandbox proxy's, with
  rustls, a connect timeout, `USER_AGENT` and the proxy setting, and no
  constructor skips them. A whole-body read has a byte limit. Today MCP,
  URL attachments and OAuth build `reqwest` clients by hand,
  `HttpResponse::bytes` and `text` read without a limit, and each
  whole-body reader writes its own capped loop over `into_byte_stream`
  ({{KEY:http-clients}}).
- `TokenBudget::charges` and the per-dimension arrays in
  `src/ratelimit.rs` follow `Dimension::ALL` (`src/ratelimit/headers.rs`).
  Today they match it by position ({{KEY:block-index-and-ratelimit}}).
- A WebSocket failure keeps its cause, as `HttpError` does. Today `network`
  in `src/ws.rs` takes a `&'static str`, so connect, upgrade and write
  failures lose it ({{KEY:error-collapse}}).
