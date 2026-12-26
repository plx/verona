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
- An error whose message shows a response's body or header shows it through
  `Escaped::line`, as `HttpStatusError` does (`src/http.rs`), and its fields
  keep the original text. Code classifies by the fields, never by the message.
  The message of an `ErrorDetail` stays as the provider wrote it, because JSON
  output returns it. A command escapes it when it prints it (#1404).
- HTTP and stream paths classify the same provider error alike. Keep the
  recognized code and safe parse diagnostics. Check that a malformed
  response cannot expose credentials or private input through its error.
- Compare retry events with what `RetrySchedule::after_failure` returns.
  A caller that stops on the provider's failure without asking it calls
  `RetrySchedule::give_up`, so that the log has the decision (#1438).
  Check numeric attempts and nanosecond delays, the selected source and the
  reason for stopping.
  Keep errors and partial SSE data out of diagnostics.
- Retry follows one rule: a status with no error code the adapter recognizes
  maps to the same `ProviderError`, with the same retry class, in every
  adapter, through `ProviderError::from_status` (`src/error.rs`), which also
  applies `x-should-retry`. An adapter lists its refinements in its module
  docs and tests every other status against the default. One that builds
  `RateLimited`, `Overloaded`, `Network` or `Server` from a rejected
  response passes the header on, unless its provider documents none, as for
  Bedrock. The PR lists each error whose retry class changes.
- Lowering records each block that it leaves out whole as `OmittedBound` or
  `Omitted` with the block's position, and maps each block that it sends with
  its position. `LoweredRequest::omitted_blocks` (`src/adapter.rs`) reads
  both, and verona-core's estimate leaves those blocks out. A sent block with
  no mapping and a recorded omission, such as of its citations, would count
  as zero.
- What verona-core stores for each invocation still reads: the serde form
  of `AdapterInfo`, `SourceMap`, `Transformation`, and `DecodedResponse`
  with `Usage`, `StopReason` and `RawEvent`
  (`crates/verona-core/src/prepare.rs`, `crates/verona-core/src/retry.rs`),
  and the input layout of `registration_fingerprint`, which matches
  journaled provider health after a restart.
- A credential goes only into a header value marked sensitive, never into
  `LoweredRequest.headers`, which verona-core stores with the model config, or
  into a URL. `HttpStatusError`'s `Display` includes the response body, which
  can echo a credential or private input, so an adapter copies into
  `ErrorDetail` only what its error mapping documents. Use
  `CredentialHeader::build` (`src/http.rs`) for raw and bearer credentials.
  ([GLOSSARY.md](../../GLOSSARY.md#secrets))
- `HttpClient` and `BlockingHttpClient` build every `reqwest` client except
  the sandbox proxy's, with rustls, a connect timeout, `USER_AGENT` and the
  proxy setting, and no constructor skips them. A client that uses the proxy
  variables of the environment refuses every connection while it cannot read
  one (`src/http/proxy.rs`). Its error, a log and `Debug` name the variable and
  never show the value, which can hold a password. An address in
  `ProxyConfig::Url` is a `Secret`, and one that cannot be read gives
  `HttpError::ProxyAddress`, without a source. An adapter or a tool that
  replaces the text of an `HttpError` keeps the one of `HttpError::Proxy`.
  `HttpClient::new` follows no
  redirect, and a redirect's error hides the target, whose query can hold a
  secret. A caller that needs redirects uses `with_redirect_policy` and says
  why, and its request carries no secret or its policy checks each target.
  Each adapter that uses `HttpClient::new` has a test with
  `refused_by_adapter` (`crates/verona-testkit/src/redirect.rs`). A whole-body read has a byte
  limit. `HttpResponse::bytes_limited` and `text_limited` (`src/http.rs`)
  check the declared length and count incoming bytes before decoding.
  Check both paths, including a response with no declared length.
- Adapter HTTP requests use [`HttpClient`](src/http.rs), including Vertex
  and Azure. Bedrock uses the AWS SDK client with retries disabled.
- A [cassette refresh](../../docs/testing/provider-smoke.md)
  is intentional. The PR explains each change and the reviewer checks the
  diff for secrets and private content against the
  [testkit rules](../verona-testkit/REVIEW.md).
- The per-dimension values in `src/ratelimit.rs`, such as
  `TokenBudget::charges` and the buckets, are a `PerDimension`, read and
  written by `Dimension` (`src/ratelimit/headers.rs`), never by position. A
  new dimension is a new `Dimension` variant, and `Dimension::ALL` lists the
  variants in declaration order, as a compile-time check in
  `src/ratelimit.rs` requires.
- `RateLimitKey` in `src/ratelimit.rs` groups requests by `QuotaScope`,
  URL origin and credential digest. The same allowance spans HTTP and
  WebSocket requests even when their paths differ. Keep the credential
  and its digest out of debug output.
- A WebSocket failure keeps the text of its causes in its `ErrorDetail`, as
  the adapters keep an `HttpError`'s. `failed` in `src/ws.rs` writes it. The
  text has no URL and nothing from a message, a close frame or a header that
  the peer sent. It can name the hosts in a certificate that was refused.
