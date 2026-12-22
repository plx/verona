# Agent notes: verona-tools-web

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns `web_fetch` (`crates/verona-tools-web/src/fetch.rs`), the harness
  `web_search` over SearXNG and the hosted-search choice
  (`Registration::select`, `crates/verona-tools-web/src/search.rs`).
- Calls, never copies: `verona_permissions::domain::destination` parses
  fetch targets. Send both tools' requests with
  `verona_provider::http::HttpClient::single_request` and pass
  `MAX_BODY_BYTES` to `HttpResponse::bytes_limited`
  (`crates/verona-provider/src/http.rs`).

## Rules

- Send one request per call with no redirect or retry. Fetch only the URL
  `destination` returns so approving one URL never approves a second.
- Only the host's `[web_search]` settings choose the SearXNG endpoint.
  Use `HttpEndpoint<SearchEndpoint>` in `crates/verona-tools-web/src/search.rs`
  to check it on input. Tool arguments carry only the query.
- Both tools send data out, so their `ToolMeta` starts from
  `conservative()` and is never `read_only`.
- Web content reaches the model only as untrusted data (`"trusted": false`).
  A prompted fetch hands the page to the summarizer through `SummaryInput`
  and never puts it in the result; errors never quote the body or query.
- Bound every size: the 1 MiB body, the 64 KiB Markdown cut and the HTML
  depth and node checks in `select`. `prompt` and `query` limits count
  characters. Messages format each limit from its constant, a byte limit
  through `ByteSize`.
- Keep `Registration` frozen across epochs. `SearchEndpointDigest` in
  `crates/verona-tools-web/src/search.rs` hashes the parsed URL text.
  Preserve its 32-integer array and `null` for no fallback.
- Do not change a definition in `hosted_tool` for running sessions.
  `crates/verona-core/src/scheduler/web_search.rs` tells hosted, local and
  absent search apart, but not two hosted definitions, so it would replay
  reasoning ahead of the new one.
- `hosted_tool` matches the adapter ids `anthropic` and `openai` on
  purpose: hosted search is per provider, not per dialect, and #731 leaves
  this match alone. A model added to `claude_search` or `responses_search`
  gets a case in
  `only_supported_adapters_with_a_surviving_approved_tool_offer_native_search`.

## Types

- Use `AdapterId` in `hosted_tool`. `WebFetch` reads `Content-Type` as a
  `verona_types::MediaType`. `WEB_SEARCH` is here but `WEB_FETCH` is in
  `crates/verona-permissions/src/domain.rs` until #765.

## Tests

- Unit tests sit in `crates/verona-tools-web/src/fetch/tests.rs` and
  `crates/verona-tools-web/src/search/tests.rs`, against `wiremock`.
- `cargo test -p verona-tools-web`
- `cargo clippy -p verona-tools-web --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
