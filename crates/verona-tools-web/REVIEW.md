# Review notes: verona-tools-web

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-tools-web`.

- `web_fetch` sends one request, to the URL that
  `verona_permissions::domain::destination` parses, the parser the domain rules
  match. `HttpClient::single_request` follows no redirect and does not retry,
  so approving one URL never approves a second.
- `web_fetch` and `web_search` send data to an outside service, so their
  `ToolMeta` keeps `conservative()` and is never `read_only`: each call needs
  an approval or a rule. Only `destructive`, `idempotent` and `concurrency` are
  relaxed.
- Web content reaches the model only as untrusted data. Text results say so,
  and `structured` carries `"trusted": false`. A prompted fetch hands the page
  to the summarizer through `SummaryInput` and clears the result's content, so
  the page never enters the tool result. Errors do not quote the response body
  or the query (`max_error_body_bytes = 0`), as a test in `src/search/tests.rs`
  checks.
- Every size is bounded. Downloads stop at 1 MiB, checked against
  `Content-Length` and while streaming. Markdown is cut at 64 KiB on a
  character boundary. `select` (`src/fetch.rs`) checks HTML depth and node
  count without recursion before the recursive conversion, which runs in
  `spawn_blocking` under a two-permit semaphore. `prompt` and `query` are
  checked in characters, as their schemas' `maxLength` counts. Today the
  messages restate limits as literals ({{KEY:sizes-durations}}).
  ([GLOSSARY.md](../../GLOSSARY.md#bytes-characters-and-lines))
- Only the host's `[web_search]` settings choose the SearXNG endpoint: HTTPS or
  a loopback IP, with no credentials, query or fragment. Tool arguments carry
  only the query, and `Settings`' `Debug` hides the URL. Today
  `WebSearch::build` checks the URL by hand ({{KEY:http-endpoint}}).
- `Registration` is frozen in each epoch (`RequestPreamble.web_search`,
  `crates/verona-core/src/prepare.rs`), with the endpoint as the BLAKE3 hash of
  its URL text, serialized as 32 integers, for resume checks. Its fields, their
  serde form and the hashed text stay as they are; {{KEY:fingerprints}} types
  the hash and keeps that form.
- `hosted_tool` offers provider search by adapter id (`anthropic`, `openai`)
  and by model tables (`claude_search`, `responses_search`). Hosted search is a
  per-provider feature, so {{KEY:wire-dialect}} keeps this id match, and
  {{KEY:provider-adapter-ids}} types the id. A model added to a table gets a
  case in
  `only_supported_adapters_with_a_surviving_approved_tool_offer_native_search`.
  ([GLOSSARY.md](GLOSSARY.md))
