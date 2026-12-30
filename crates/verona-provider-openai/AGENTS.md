# Agent notes: verona-provider-openai

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns Responses lowering (`lower::lower`, `lower::lower_for`),
  `client::ResponsesTransport`, `stream::StreamDecoder` and
  `error::classify`. Azure and Open Responses go through them.
- Owns `cuts::ResponsesRules`, the cut rules of every Responses adapter.
- Read reasoning, image and PDF support through `model_capabilities` in
  `crates/verona-provider-openai/src/lower.rs`. The CLI installs the session
  catalog with `OpenAiClient::with_catalog`. Azure and Open Responses pass
  their own deployment settings to `lower_for`.

## Rules

- Native tool search (`crates/verona-provider-openai/src/lower/search.rs`)
  and the `openai-beta` header go out only under the built-in adapter id.
- A change in lowered bytes bumps the version in `lower::adapter_info` and
  `open-responses-v3` (`crates/verona-provider-compat/src/responses.rs`).
- Send every request through `verona_provider::http::HttpClient`.
- Bodies stay stateless: `store: false`, `stream: true`, whole history.
- Keep a message's `phase` on its text blocks through `wire::phase_payload`.
  Send it only to the namespace it came from, and start a new message where
  it changes.
- `classify` maps HTTP and stream errors alike. Status fallbacks and
  `MALFORMED_STREAM` come from `verona-provider`.
- The decoder assigns block indices; never use `output_index` or
  `content_index` as one.
- Compare media types through `verona_types::MediaType`, ignoring case and
  parameters, and send the recorded text. Keep
  `OpenAiClient::uses_inline_media_types` enabled so preparation checks
  a named tool image against the same image policy as lowering.
- Match the built-in adapter against `OPENAI_ADAPTER` and its native
  content against `OPENAI_NAMESPACE` from `verona-types`.

## Types

- `Usage` and `StopReason` come from `verona-provider`, and
  `ReasoningEffort` from `verona-types`; `wire::sdk` is the `async-openai`
  wire form.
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
