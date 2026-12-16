# Review notes: verona-acp

Apply the [root checklist](../../REVIEW.md) first. These items cover the
Agent Client Protocol adapter between an editor and a served project.

- The editor cannot widen what a session reaches. `open_session`
  (`src/lib.rs`) refuses a `cwd` other than the served project, extra
  directories and a system prompt. Editor-declared MCP servers start only
  through `SessionHost::open_with_mcp`, whose default refuses; the CLI host
  requires `verona trust`, refuses a name a configured server uses, and
  takes credentials from host settings (`client_mcp_environment`,
  `crates/verona-cli/src/serve/acp.rs`). An attached session's servers
  cannot change.
- `McpServers::parse` (`src/mcp.rs`) accepts only stdio servers with an
  absolute command, no NUL bytes, and unique names and variables. Its
  errors never quote a declaration, because serde messages can contain the
  values, and its `Debug` prints names only. Today variable names are
  checked by hand ({{KEY:env-var-names}}).
- A permission request fails closed. The editor gets two options, allow
  once and deny. Any reply but outcome `selected` with option `allow`,
  including an error, a malformed reply or a closed connection, submits a
  denial (`answer`, `src/prompt.rs`).
- The reader loop (`read_frames`, `src/wire.rs`) keeps answering
  `session/cancel` and permission replies while turns run: opening,
  loading and prompt turns run in its `JoinSet`, and `dispatch` does only
  quick work inline. Today `reserve_prompt` runs inline and calls
  `SessionHost::position`, which the CLI host answers by replaying the
  whole journal ({{KEY:async-store}}).
- Each piece of model text reaches the editor once. `Events`
  (`src/events.rs`) keeps the durable cursor, the text each preview showed
  and the invocations to keep silent: `finish_output` sends only the
  suffix no preview showed, a `PreviewGap` stops previews until committed
  output fills in, and an invocation that `SessionHost::internal_output`
  marks internal shows no text.
- A wildcard arm over a protocol enum in `src/events.rs` has a comment
  saying what a new variant does there, and a variant that carries text,
  input or a tool result for the editor gets its own arm. Protocol enums
  keep `#[non_exhaustive]`, so the arms stay. Today they have no comment
  ({{KEY:non-exhaustive}}), and a `file:` resource link becomes an
  attachment that verona-core reads as mention syntax, so a `#L<digit>` in
  its path changes its meaning ({{KEY:attachment-ref}}).
- A permission request's `toolCallId` is the approval id, and a started
  call's is the operation id. They name one call only because verona-core
  builds every approval id from the operation id's text, so a new approval
  site does the same. Today each site writes that by hand, and ACP keys
  `Events.tools` by `String`
  ({{KEY:approval-and-client-command-ids}}). ACP's `kind` comes from
  `tool_kind`, a table of tool names ({{KEY:tool-capabilities}}).
  ([GLOSSARY.md](GLOSSARY.md))
- `just acp-conformance` passes for a change to ACP behavior. It runs in
  CI's test job, not in `just ci`. The pinned SDK client in
  `tests/sdk-client` stays its own Cargo workspace with its own lock file,
  which CI audits separately: the SDK turns on `serde_json/preserve_order`,
  which inside the workspace would change the frozen provider request
  bytes. ([protocol reference](../../docs/protocol.md#agent-client-protocol))
