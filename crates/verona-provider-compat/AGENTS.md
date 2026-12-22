# Agent notes: verona-provider-compat

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns Chat Completions (`chat::ChatClient`), local servers
  (`chat::local::LocalServer`), Open Responses
  (`responses::OpenResponsesClient`) and native Gemini (`gemini`), whose
  lowerer and decoder Vertex reuses.
- Open Responses calls `verona-provider-openai`'s `lower_for` and
  `ResponsesTransport`; never copy them here.

## Rules

- An error keeps only the status, request id, retry hint and recognized
  codes, never the provider's message, the endpoint or a header value. Each
  new error path gets a test that a private string does not leak.
- Chat Completions maps an error payload with one function
  (`chat::classify`) on the HTTP and stream paths.
- Keep `ChatClient::uses_inline_media_types` enabled in
  `crates/verona-provider-compat/src/chat.rs` so named tool images get the
  same text notice as image blocks.
- Use `GeminiClient::media_inputs` in
  `crates/verona-provider-compat/src/gemini.rs` for native Google
  capabilities and lowering, including function responses. Keep the
  original inline media profile for unknown models and for Vertex.
- Status fallbacks come from `verona-provider`. Today `chat::http_error` and
  `gemini::error::response` keep their own tables (#748).
- A change in lowered bytes bumps that adapter's version, including
  `open-responses-v1` when OpenAI's `lower_for` changes. Bump
  `gemini::ADAPTER_VERSION` for native Google and
  `gemini::LOWER_REQUEST_VERSION` for `gemini::lower_request`.
- The request caps are `BilledTokens`. Fill Gemini's `maxOutputTokens` and
  `thinkingBudget` only through `narrow` in
  `crates/verona-provider-compat/src/gemini/lower.rs`, which refuses a count
  above `i32::MAX`.
- The host's provider name is the [adapter id](../../GLOSSARY.md#provider)
  (`AdapterId`), extras key and quota scope. `with_http` validates it, and
  Open Responses refuses `openai`.
- A `Conversation`'s response id and compacted window never enter the
  journal (`crates/verona-provider-compat/src/responses/chain.rs`).
- Send every request through `verona_provider::http::HttpClient`.
- Check roots through `HttpEndpoint` in `crates/verona-types/src/endpoint.rs`.
  Use `ApiRoot` for Chat and Open Responses, `TlsOrLoopback` for Gemini and
  `LocalApiRoot` for local servers. Keep local proxies and redirects off.

## Tests

- `cargo test -p verona-provider-compat`
- `cargo clippy -p verona-provider-compat --all-targets -- -D warnings`
- After an Open Responses change, run the ignored `official_` tests
  ([how](../../docs/testing/open-responses.md#reproduce-the-acceptance-run)).
- `cargo test -p verona-provider-cloud --all-features` for Vertex Gemini,
  which `just ci` skips.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
