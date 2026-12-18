# Agent notes: verona-provider-anthropic

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the Messages lowerer (`lower::lower`), stream decoder
  (`stream::StreamDecoder`) and Anthropic error mapping (`error::classify`).
  Bedrock and Vertex reuse the lowerer and decoder.
- Per-model capabilities belong to `verona_catalog::anthropic`. Today
  `ModelRules::for_model`, the default effort in
  `crates/verona-provider-anthropic/src/cache.rs` and `supported` in
  `crates/verona-provider-anthropic/src/lower/reasoning.rs` match model ids
  (#778).
- Status fallbacks and `MALFORMED_STREAM` belong in `verona-provider`. Today
  `error::classify` has its own fallbacks and `stream` its own code (#748).

## Rules

- An HTTP error and a stream `error` event share one classifier. Today
  `StreamDecoder::api_error` maps prompt-too-long to `InvalidRequest` (#747).
- Any change in lowered bytes bumps `lower::ADAPTER_VERSION`, which Bedrock
  and Vertex embed; review the insta snapshots it changes.
- Send every request through `verona_provider::http::HttpClient`.
- Credentials enter a request only in `AnthropicClient::build_post`, as
  sensitive headers; `crates/verona-provider-anthropic/tests/secrets.rs`
  checks that logs never show them.
- Compare media types with `verona_types::MediaType::is`, which ignores
  case and parameters, and send the lowercase type the Messages API lists
  (`IMAGE_TYPES` in `crates/verona-provider-anthropic/src/lower/media.rs`).
- Adapter id and binding namespace are separate values. Today
  `lower::PROVIDER` is both, and `stream` keeps a private copy (#785).

## Types

- `Usage` and `StopReason` come from `verona-provider`, and
  `ReasoningEffort` from `verona-types`. The same names in `wire`, and
  `wire::Effort`, are the API's mirrors: write `wire::Usage`.

## Tests

- `cargo test -p verona-provider-anthropic`; stream goldens in
  `crates/verona-provider-anthropic/tests/fixtures/stream/` change only
  with `UPDATE_GOLDEN=1`.
- `cargo clippy -p verona-provider-anthropic --all-targets -- -D warnings`
- `cargo test -p verona-provider-cloud --all-features` for Bedrock and
  Vertex, which `just ci` skips.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
