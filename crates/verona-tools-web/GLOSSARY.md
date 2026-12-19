# Glossary: verona-tools-web

Shared terms, including the meanings of [provider](../../GLOSSARY.md#provider),
and the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Hosted and harness web search**: both are the tool `web_search`
  (`WEB_SEARCH`, `crates/verona-tools-web/src/search.rs`). Hosted search is
  a [server tool](../../GLOSSARY.md#tool-names) the provider runs, declared
  as a `ToolSpec::Native`. Harness search is `WebSearch`, which queries the
  host's SearXNG endpoint. A request offers at most one of them.
- **Registration**: `Registration`, the search choices frozen in the epoch:
  whether hosted search is on, and an optional `SearchEndpointDigest`.
  This BLAKE3 digest covers the parsed SearXNG URL bytes. Only its 32
  integers enter the epoch. `Registration::select` swaps in the hosted tool. Its
  `provider: &str` parameter receives the adapter id, and only `anthropic` and
  `openai`, for some models, get hosted search, so a `bedrock` or `vertex`
  request uses SearXNG or drops the tool. #785 types adapter ids.
- **Search settings**: `Settings` in `search.rs`, the `[web_search]` section
  (`hosted`, `searxng_url`). The URL must use HTTPS or a loopback IP literal,
  with no credentials, query or fragment. #768 replaces this check with a
  shared endpoint policy.
- **Prompted fetch**: a `web_fetch` call with a `prompt`
  (`crates/verona-tools-web/src/fetch.rs`). The page goes into the call's
  `SummaryInput`, never into the tool result; the host asks the summarizer
  role and returns only its answer.
- **Untrusted Markdown**: what `web_fetch` returns: the page converted to
  Markdown, without scripts, navigation and the other tags in `CHROME`. It
  makes one request and follows no redirect, so approving one URL never
  approves a second.
- **Tool name constants**: `WEB_SEARCH` is defined here, but `WEB_FETCH` is in
  `crates/verona-permissions/src/domain.rs`, with the domain rules that match
  fetch calls. #765 adds `BuiltinTool`.
