# Review notes: verona-provider-anthropic

Apply the [root checklist](../../REVIEW.md) and the
[shared provider checks](../verona-provider/REVIEW.md) first. These items
cover the Messages lowerer and stream decoder, which Bedrock and Vertex
also use.

- A change that lowers any canonical request to different bytes bumps
  `ADAPTER_VERSION` (`src/lower.rs`). Bedrock and Vertex build their
  versions from it. The insta snapshots in `src/snapshots/` show the
  change. ([spec 13.2](../../docs/spec/data-model.md#132-lowering-contract))
- `lower` records each omission, conversion, truncation and dropped cache
  breakpoint as a `Transformation`, and its tests assert that
  `LoweredRequest::unaccounted_sources` is empty. Signed thinking replays
  unchanged, and only from an original item in its epoch to a model that
  can read it. A server tool call with no result is sent only where the API
  can still run it (`abandoned_server_calls`).
  ([spec 4.5](../../docs/spec/data-model.md#45-provider-bound-content))
- HTTP failures and `StreamDecoder::api_error` use the same
  [`classify` and `error_code`](src/error.rs). Check both paths for a
  prompt-too-long `invalid_request_error` mapping to `ContextTooLong`
  and for preservation of `details.error_code`.
- No `match` on model ids decides a capability here; the catalog's table in
  `crates/verona-catalog/src/anthropic.rs` does. `tests/model_capabilities.rs`
  records what each lookup answers per model, and a PR that changes a row
  says why.
- Media types are compared through `verona_types::MediaType`, without regard
  to case or parameters, and lowering sends the API's lowercase spelling: a
  tool image typed `image/PNG` lowers as `image/png`. A recorded type that
  does not validate matches nothing.
- Unknown events, blocks, deltas and fields pass through as
  `ProviderEvent::Passthrough` ("Nothing is lost" in `src/stream.rs`). The
  goldens in `tests/fixtures/stream/` change only through
  `VERONA_UPDATE_STREAM_GOLDENS=1 cargo test -p verona-provider-anthropic`,
  and the PR explains each changed file.
- Credentials enter a request only in `build_post` (`src/client.rs`), as
  sensitive header values, and it refuses lowered headers that would carry
  them; the count endpoint uses it too. `tests/secrets.rs` checks `Debug`
  and `tracing` output for the key, and a new log line or error path keeps
  it passing. `CacheReport` (`src/cache.rs`) holds positions and counts,
  never prompt text.
- Check the unsanitized JSON in `tests/secrets.rs` against the original
  response. Unknown models stay `unknown`, statuses are numbers and
  only a closed failure kind reaches the log. Check equal and absent
  request IDs. Frame the provider and upstream ID separately even when
  development disclosure is enabled.
- A request cap reaches its 32-bit wire field (`max_tokens`,
  `thinking.budget_tokens`) only through `Lowering::narrow` (`src/lower.rs`),
  which records `Violation::TokensOutOfRange` for a count that does not fit.
  No `as` cast truncates one. (#773, [GLOSSARY.md](../../GLOSSARY.md#tokens))
