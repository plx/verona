# Agent notes: verona-provider-anthropic

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the Messages lowerer (`lower::lower`), stream decoder
  (`stream::StreamDecoder`) and Anthropic error mapping (`error::classify`).
  Bedrock and Vertex reuse the lowerer and decoder.
- Per-model capabilities come from `verona_catalog::anthropic`'s
  `ModelCapabilities`; do not match model ids here to decide one.
- Status fallbacks and `MALFORMED_STREAM` belong in `verona-provider`. Today
  `error::classify` has its own fallbacks and `stream` its own code (#748).

## Rules

- Use `classify` and `error_code` in
  `crates/verona-provider-anthropic/src/error.rs` for both HTTP errors
  and stream `error` events.
- Any change in lowered bytes bumps `lower::ADAPTER_VERSION`, which Bedrock
  and Vertex embed; review the insta snapshots it changes.
- Send every request through `verona_provider::http::HttpClient`.
- Credentials enter a request only in `AnthropicClient::build_post`, as
  sensitive headers; `crates/verona-provider-anthropic/tests/secrets.rs`
  checks that logs never show them.
- In `crates/verona-provider-anthropic/src/client.rs`, use `ModelLabels`
  and `ProviderError::kind`. Keep URLs and response text out of diagnostics.
  Log a present request ID only through the sensitive `RequestId` view.
- Compare media types with `verona_types::MediaType::is`, which ignores
  case and parameters, and send the lowercase type the Messages API lists
  (`IMAGE_TYPES` in `crates/verona-provider-anthropic/src/lower/media.rs`).
- Match the built-in adapter against `ANTHROPIC_ADAPTER` and its native
  content against `ANTHROPIC_NAMESPACE` from `verona-types`.

## Types

- `Usage` and `StopReason` come from `verona-provider`, and
  `ReasoningEffort` from `verona-types`. The same names in `wire`, and
  `wire::Effort`, are the API's mirrors: write `wire::Usage`.
- The request caps are `BilledTokens`; `max_tokens` and
  `thinking.budget_tokens` in `wire` stay `u32`. Fill them only through
  `Lowering::narrow`, which records `Violation::TokensOutOfRange` for a count
  that does not fit.

## Tests

- `cargo test -p verona-provider-anthropic`; stream goldens in
  `crates/verona-provider-anthropic/tests/fixtures/stream/` change only
  with `VERONA_UPDATE_STREAM_GOLDENS=1`.
- `cargo clippy -p verona-provider-anthropic --all-targets -- -D warnings`
- `cargo test -p verona-provider-cloud --all-features` for Bedrock and
  Vertex, which `just ci` skips.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
