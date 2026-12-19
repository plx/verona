# Agent notes: verona-tools-web

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns `web_fetch` (`crates/verona-tools-web/src/fetch.rs`), the harness
  `web_search` over SearXNG and the hosted-search choice
  (`Registration::select`, `crates/verona-tools-web/src/search.rs`).
- Calls, never copies: `verona_permissions::domain::destination` parses
  every URL, and `verona_provider::http::HttpClient::single_request` sends
  it. Both tools pass `MAX_BODY` to `HttpResponse::bytes_limited`
  (`crates/verona-provider/src/http.rs`).

## Rules

- One request per call, to the URL `destination` returns: no redirect, no
  retry, so approving one URL never approves a second.
- Only the host's `[web_search]` settings choose the SearXNG endpoint; tool
  arguments carry only the query. Today `WebSearch::build` checks the URL
  by hand (#768).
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
- `hosted_tool` matches the adapter ids `anthropic` and `openai` on
  purpose: hosted search is per provider, not per dialect, and #731 leaves
  this match alone. A model added to `claude_search` or `responses_search`
  gets a case in
  `only_supported_adapters_with_a_surviving_approved_tool_offer_native_search`.

## Types

- Adapter ids are `&str` until #785. `WebFetch` reads `Content-Type` as a
  `verona_types::MediaType`. `WEB_SEARCH` is here but `WEB_FETCH` is in
  `crates/verona-permissions/src/domain.rs` until #765.

## Tests

- Unit tests sit in `crates/verona-tools-web/src/fetch/tests.rs` and
  `crates/verona-tools-web/src/search/tests.rs`, against `wiremock`.
- `cargo test -p verona-tools-web`
- `cargo clippy -p verona-tools-web --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
