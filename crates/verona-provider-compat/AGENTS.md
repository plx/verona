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
- Chat Completions maps an error payload with one function on the HTTP and
  stream paths. Today `Decoder::decode`
  (`crates/verona-provider-compat/src/chat/decode.rs`) makes every error
  frame a retryable `Server` error and drops the cause (#741).
- Status fallbacks come from `verona-provider`. Today `chat::http_error` and
  `gemini::error::response` keep their own tables (#748).
- A change in lowered bytes bumps that adapter's version, including
  `open-responses-v1` when OpenAI's `lower_for` changes.
- The host's provider name is the [adapter id](../../GLOSSARY.md#provider)
  (a `&str` until #785), extras key and quota scope. `with_http` validates
  it, and Open Responses refuses `openai`.
- A `Conversation`'s response id and compacted window never enter the
  journal (`crates/verona-provider-compat/src/responses/chain.rs`).
- Send every request through `verona_provider::http::HttpClient`.
- Local servers are reached only on loopback, with proxies and redirects
  off. Today each client checks its base URL by hand (#768).

## Tests

- `cargo test -p verona-provider-compat`
- `cargo clippy -p verona-provider-compat --all-targets -- -D warnings`
- After an Open Responses change, run the ignored `official_` tests
  ([how](../../docs/testing/open-responses.md#reproduce-the-acceptance-run)).
- `cargo test -p verona-provider-cloud --all-features` for Vertex Gemini,
  which `just ci` skips.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
