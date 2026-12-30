# Agent notes: verona-acp

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the Agent Client Protocol adapter: the reader loop, sessions and
  the `SessionHost` trait (`crates/verona-acp/src/lib.rs`), prompt turns,
  permission requests, event mapping and editor-declared MCP servers
  (`McpServers`).
- The NUL check on an editor-declared command line is
  `verona_mcp::config::validate_command_line`, shared with configuration.
- The CLI implements `SessionHost` (`crates/verona-cli/src/serve/acp.rs`).
  A change to the trait changes that host in the same PR.

## Rules

- The editor never widens what a session reaches. `open_session` refuses
  another `cwd`, extra directories and a system prompt, and editor MCP
  servers start only through `SessionHost::open_with_mcp`, whose default
  refuses.
- Fail closed. Any permission reply but outcome `selected` with option
  `allow`, including an error or a closed connection, submits a denial
  (`answer`, `crates/verona-acp/src/prompt.rs`).
- Keep `read_frames` answering `session/cancel` and permission replies
  while turns run: slow work goes into its `JoinSet`. `reserve_prompt`
  runs inline to claim the prompt slot in receive order, so it reads no
  journal. `finish_prompt` reads the start position in the `JoinSet`.
- `McpServers::parse` errors and `Debug` never show a declared value.
  `EnvVarName` checks a variable's name. Check its value for NUL here.
- Comment each wildcard arm over a protocol enum in
  `crates/verona-acp/src/events.rs` with what a new variant does there.
- Send a resource link's path as a literal path
  (`InputPart::AttachmentPath`), never as mention syntax.
- Map every `BuiltinTool` to its ACP `kind` in `tool_kind`
  (`crates/verona-acp/src/events.rs`). Use `other` for unknown names.

## Types

- `StopReason` (`crates/verona-acp/src/lib.rs`) is how an ACP prompt turn
  ended, not the provider's or the protocol's `StopReason`.
- A `toolCallId` is the text of the operation id, for a started call and
  for each permission request about it. `Events` keys calls by `ApprovalId`.
  Convert with `ApprovalId::from(operation)`, and take the call that a
  question is about from `events::tool_call`. Answer a question by its own
  `approval` id: one call can ask two.

## Tests

- Unit tests sit in `crates/verona-acp/src/`. End-to-end tests drive the
  binary: `bazel test //crates/verona-cli:run_test --test_arg=acp`.
- `bazel test //crates/verona-acp/...`
- `bazel build --config=lint //crates/verona-acp/...`
- `bazel test //crates/verona-cli:acp_conformance_test` after a change to
  ACP behavior. `crates/verona-acp/tests/sdk-client` stays its own Cargo
  workspace: its SDK enables `serde_json/preserve_order`, which would
  change Verona's frozen provider request bytes.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
