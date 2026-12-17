# Agent notes: verona-mcp

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns MCP manifest parsing, discovery and the enablement rule
  (`Servers::discover` and `server` in `crates/verona-mcp/src/config.rs`).
  Other crates call it rather than parse `.mcp.json`. Today `verona doctor`
  parses manifests itself and honors only `disabled` (#733).
- Spawning is `verona-exec`'s. Today the stdio transport spawns with
  `kill_on_drop`, which kills the server but not its children (#750).
- HTTP clients come from `verona_provider::http::HttpClient`, with a
  connect timeout and no total timeout, since SSE responses stay open.
  Today `http_client` (`crates/verona-mcp/src/connection.rs`) sets neither
  a connect timeout nor a user agent (#749).

## Rules

- Start a server only from a host-approved declaration: `.mcp.json` only in
  a trusted workspace, and `validate_namespace` before any launch.
- An error names the file and the server, never a value: `env` can hold
  secrets. Today public functions return `anyhow::Result` (#790).
- Apply a declaration's `env` before `SecretEnvironment::scrub`. Today `env`
  keys are unchecked, so `ANTHROPIC_API_KEY=x` passes the scrub (#769).
- Never replay a tool call on a new connection, and resend a request only
  after an HTTP authentication rejection.
- Server text is untrusted: keep the `NOTICE` prefix and
  `MAX_DESCRIPTION_BYTES` cut (`crates/verona-mcp/src/catalog.rs`).
- Changing the input or encoding of `mcp_description_id` (`definition`)
  re-asks every remembered MCP approval, and fails
  `the_description_id_is_the_one_earlier_approvals_remember`. Stored
  `Snapshot` JSON stays readable.
- Check a server value other crates rely on where it enters. Today
  `tool_result` copies an image's `mime_type` unchecked (#772).

## Types

- `mcp_description_id` is a `McpDescriptionId`. Server names are `String`
  until #767, and `env` keys until #769.

## Tests

- `crates/verona-mcp/tests/` runs real servers from
  `crates/verona-mcp/tests/fixtures/`, so it needs `python3` on `PATH`;
  unit tests sit in `src/`.
- `cargo test -p verona-mcp`
- `cargo clippy -p verona-mcp --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
