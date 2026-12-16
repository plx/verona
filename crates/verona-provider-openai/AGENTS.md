# Agent notes: verona-provider-openai

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns Responses lowering (`lower::lower`, `lower::lower_for`),
  `client::ResponsesTransport`, `stream::StreamDecoder` and
  `error::classify`. Azure and Open Responses go through them.
- Owns `cuts::ResponsesRules`, the cut rules of every Responses adapter.
  Today `verona-core` picks them only for the adapter id `openai` (#731).
- Model facts come from the catalog. Today `lower::lower` reads the bundled
  snapshot, and nothing calls `OpenAiClient::with_catalog` (#799).

## Rules

- Native tool search (`crates/verona-provider-openai/src/lower/search.rs`)
  and the `openai-beta` header go out only under the built-in adapter id.
- A change in lowered bytes bumps the version in `lower::adapter_info` and
  `open-responses-v1` (`crates/verona-provider-compat/src/responses.rs`).
- Send every request through `verona_provider::http::HttpClient`.
- Bodies stay stateless: `store: false`, `stream: true`, whole history.
- `classify` maps HTTP and stream errors alike. Today its status fallbacks
  and `stream::MALFORMED_STREAM` are this crate's own (#748).
- The decoder assigns block indices; never use `output_index` or
  `content_index` as one.
- Compare media types ignoring case. Today
  `crates/verona-provider-openai/src/lower.rs` does not (#772).
- Adapter id and binding namespace are separate values. Today
  `lower::PROVIDER` is both, and `stream` keeps a private copy (#785).

## Types

- `Usage`, `StopReason` and `ReasoningEffort` come from `verona-provider`;
  `wire::sdk` is the `async-openai` wire form.
- `OutputLimits.max_output_tokens` is a `BilledTokens`; `Body` keeps the
  API's `u32`. Fill it only through `max_output_tokens` in
  `crates/verona-provider-openai/src/lower.rs`, which returns
  `Rejection::TokensOutOfRange` for a count that does not fit.

## Tests

- `cargo test -p verona-provider-openai`
- `cargo clippy -p verona-provider-openai --all-targets -- -D warnings`
- `cargo test -p verona-provider-cloud --all-features` for Azure, which
  `just ci` skips.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md),
[README.md](README.md).
