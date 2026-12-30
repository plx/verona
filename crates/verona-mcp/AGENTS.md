# Agent notes: verona-mcp

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns MCP manifest parsing, discovery, overrides and enablement.
  Keep `Servers::inspect` and `Servers::discover` on the same merge and
  validation path in `crates/verona-mcp/src/config.rs`. Inspection starts
  nothing and reports checkout-only candidates separately from approvals.
- Spawning is `verona-exec`'s. The stdio transport builds its command
  with `verona_exec::process::long_lived_command` (`Kind::new`,
  `crates/verona-mcp/src/connection.rs`), so dropping the transport kills
  the server's process group.
- HTTP clients come from `verona_provider::http::HttpClient`, with a
  connect timeout and no total timeout, since SSE responses stay open.
- Use `HttpEndpoint<McpServerUrl>` for `Endpoint::Http` in
  `crates/verona-mcp/src/lib.rs`. Check active URLs after enablement and
  preserve queries and fragments.

## Rules

- Start a server only from a host-approved declaration: `.mcp.json` only in
  a trusted workspace, and `ToolNamespace::new` before any launch.
- An error names the file and the server, never a value: `env` can hold
  secrets. A transport error may add a URL's scheme, host and port. Send
  every HTTP request through `Client`
  (`crates/verona-mcp/src/connection/client.rs`), which hides the rest
  before `rmcp` logs it. Call the OAuth client of `rmcp` under
  `verona_log::Span::silent` (`crates/verona-mcp/src/authorization.rs`).
- Apply a declaration's `env` before `SecretEnvironment::scrub`. Keep its keys
  `EnvVarName`s: a key such as `ANTHROPIC_API_KEY=x` would pass the scrub.
- Check a declared `command` and `args` with `validate_command_line`
  (`crates/verona-mcp/src/config.rs`) before building `Endpoint::Stdio`.
- Never replay a tool call on a new connection, and resend a request only
  after an HTTP authentication rejection.
- Server text is untrusted: keep the `NOTICE` prefix and
  `MAX_DESCRIPTION_BYTES` cut (`crates/verona-mcp/src/catalog.rs`).
- Changing the input or encoding of `mcp_description_id` (`definition`)
  re-asks every remembered MCP approval, and fails
  `the_description_id_is_the_one_earlier_approvals_remember`. Stored
  `Snapshot` JSON stays readable.
- Check a server value other crates rely on where it enters, as
  `tool_result` does an image's `mime_type`.

## Types

- Convert each page's lifetime to `Millis` on receipt. Keep its expiry
  as a monotonic `Instant` and the snapshot's `ttlMs` as a JSON integer.
- Keep enabled server names as `ToolNamespace`, `mcp_description_id` as
  `McpDescriptionId` and `env` keys as `EnvVarName`.

## Tests

- `crates/verona-mcp/tests/` runs real servers from
  `crates/verona-mcp/tests/fixtures/`, started with
  `verona_testkit::checkout::python`; unit tests sit in `src/`.
- `bazel test //crates/verona-mcp/...`
- `bazel build --config=lint //crates/verona-mcp/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
