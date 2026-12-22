# Review notes: verona-provider-compat

Apply the [root checklist](../../REVIEW.md) and the
[shared provider checks](../verona-provider/REVIEW.md) first. These items
cover Chat Completions, local servers, Open Responses and native Gemini.

- An error keeps only the status, request id, retry hint and recognized
  codes, never the provider's message, the endpoint or a header value,
  because a compatible service can echo private input (`http_error` in
  `src/chat.rs`, `response` in `src/gemini/error.rs`). A new error path has
  a test like
  `aborted_or_contradictory_streams_never_yield_a_completed_tool_call`
  (`src/chat/tests.rs`) that sends a private string and checks the error
  does not contain it.
- Chat Completions uses [`chat::classify`](src/chat.rs) for both HTTP and
  stream errors, as Gemini uses `gemini::error::response`. Check that
  [`Decoder::decode`](src/chat/decode.rs) recognizes an error before it
  tries to parse a chunk. For a malformed chunk, `unparsed` keeps serde's
  category, line and column and omits its text, which can quote the input.
- A change that lowers any request to different bytes bumps that adapter's
  version: `chat-completions-v1`, `LocalServer::version`,
  `gemini::ADAPTER_VERSION` for native Google, `gemini::LOWER_REQUEST_VERSION`
  for the profile Vertex embeds, or `open-responses-v2`,
  which does not follow the OpenAI `lower_for` it lowers through.
- Native Google image and PDF support agrees with the session catalog in
  both capabilities and lowering. Check ordinary parts, function responses
  and unknown models in `tests/gemini.rs`. Vertex keeps its own profile.
- A Gemini request cap reaches its signed 32-bit wire field
  (`maxOutputTokens`, `thinkingBudget`) only through `narrow`
  (`src/gemini/lower.rs`), which returns `LowerError::Unsupported` for a
  count that does not fit. No `as` cast truncates one.
  (#969, [GLOSSARY.md](../../GLOSSARY.md#tokens))
- The host's provider name is the adapter id, the extras key, the quota
  scope and, for Open Responses, the binding namespace.
  `ChatClient::with_http` and `OpenResponsesClient::with_http` validate it,
  and Open Responses refuses `openai` in any case, so its bound content
  never shares OpenAI's namespace.
- A `Conversation`'s previous response id and compacted window stay in
  memory, private to one session and epoch, and never enter the journal
  (`src/responses/chain.rs`, `src/responses/prepare.rs`).
- Local discovery and `LocalServer::client` (`src/chat/local.rs`) reach only
  loopback addresses, with proxies and redirects off, and discovery sends no
  key or custom header. Both use `LocalApiRoot` and pin `localhost` to
  `127.0.0.1` before connecting. Gemini restricts HTTP to loopback.
- A change to Open Responses lowering or transport runs the ignored
  `official_` acceptance tests, which CI does not run
  ([how](../../docs/testing/open-responses.md#reproduce-the-acceptance-run)).
