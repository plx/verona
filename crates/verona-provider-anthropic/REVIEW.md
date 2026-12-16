# Review notes: verona-provider-anthropic

Apply the [root checklist](../../REVIEW.md) first. These items cover the
Messages lowerer and stream decoder, which Bedrock and Vertex also use.

- A change that lowers any canonical request to different bytes bumps
  `ADAPTER_VERSION` (`src/lower.rs`). Bedrock and Vertex build their
  versions from it. The insta snapshots in `src/snapshots/` show the
  change. ([spec 13.2](../../docs/spec/data-model.md#132-lowering-contract))
- `lower` records each omission, conversion, truncation and dropped cache
  breakpoint as a `Transformation`, and its tests assert that
  `LoweredRequest::unaccounted_sources` is empty. Signed thinking replays
  unchanged, and only from an original item in its epoch to a model that
  can read it.
  ([spec 4.5](../../docs/spec/data-model.md#45-provider-bound-content))
- An Anthropic error maps the same way over HTTP (`classify` in `src/error.rs`)
  and inside a stream (`StreamDecoder::api_error` in `src/stream.rs`). Today
  the stream maps a prompt-too-long `invalid_request_error` to `InvalidRequest`
  and ignores `details.error_code` (#747).
- No `match` on model ids decides a capability here; the catalog's table in
  `crates/verona-catalog/src/anthropic.rs` does. Today `ModelRules::for_model`
  (`src/lower.rs`), the default effort in `src/cache.rs` and the effort cap in
  `src/lower/reasoning.rs` match model ids and cover different models (#778).
- Media types are compared without regard to case or parameters. Today
  `src/lower/media.rs` compares exact strings, so a tool image typed
  `image/PNG` makes every later request fail to lower (#772).
- Unknown events, blocks, deltas and fields pass through as
  `ProviderEvent::Passthrough` ("Nothing is lost" in `src/stream.rs`). The
  goldens in `tests/fixtures/stream/` change only through `UPDATE_GOLDEN=1`,
  and the PR explains each changed file.
- Credentials enter a request only in `build_post` (`src/client.rs`), as
  sensitive header values, and it refuses lowered headers that would carry
  them; the count endpoint uses it too. `tests/secrets.rs` checks `Debug`
  and `tracing` output for the key, and a new log line or error path keeps
  it passing. `CacheReport` (`src/cache.rs`) holds positions and counts,
  never prompt text.
- A request cap reaches its 32-bit wire field (`max_tokens`,
  `thinking.budget_tokens`) only through `Lowering::narrow` (`src/lower.rs`),
  which records `Violation::TokensOutOfRange` for a count that does not fit.
  No `as` cast truncates one. (#773, [GLOSSARY.md](../../GLOSSARY.md#tokens))
