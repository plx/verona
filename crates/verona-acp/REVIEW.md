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
  absolute command, no NUL bytes, and unique names and variables. Its errors
  never quote a declaration, because serde messages can contain the values, and
  its `Debug` prints names only. `EnvVarName` checks a variable's name
  (`each_invalid_variable_gets_one_reply_without_its_name_or_value`).
- A permission request fails closed. The editor gets two options, allow
  once and deny. Any reply but outcome `selected` with option `allow`,
  including an error, a malformed reply or a closed connection, submits a
  denial (`answer`, `src/prompt.rs`).
- The reader loop (`read_frames`, `src/wire.rs`) keeps answering
  `session/cancel` and permission replies while turns run: opening, loading and
  prompt turns run in its `JoinSet`, and `dispatch` does only quick work
  inline. `reserve_prompt` runs inline to claim the prompt slot in receive
  order, so it reads no journal. `finish_prompt` calls `SessionHost::position`
  from the `JoinSet`, and the CLI host replays the journal for it on a blocking
  thread. (`a_prompt_reading_its_start_position_leaves_the_reader_dispatching`)
- Each piece of model text reaches the editor once. `Events`
  (`src/events.rs`) keeps the durable cursor, the text each preview showed
  and the invocations to keep silent: `finish_output` sends only the
  suffix no preview showed, a `PreviewGap` stops previews until committed
  output fills in, and an invocation that `SessionHost::internal_output`
  marks internal shows no text.
- A live notice reaches the editor in the form of a recorded one, also after
  a `PreviewGap`. No replay has it, so `finish_prompt` reads the feed up to the
  last committed event before it answers
  (`a_live_notice_behind_the_end_of_the_turn_still_reaches_the_editor`).
- A wildcard arm over a protocol enum in `src/events.rs` has a comment saying
  what a new variant does there, and a variant that carries text, input or a
  tool result for the editor gets its own arm. Protocol enums keep
  `#[non_exhaustive]`, so the arms stay.
- A permission request and the call that it is about have one `toolCallId`,
  the operation id. `tool_call` (`src/events.rs`) reads it from the approval id
  with `OperationId::of_approval`, which knows each approval id that verona-core
  makes from an operation. A new approval site uses one of those ids or adds
  one there (`a_pending_approval_and_the_call_it_allows_are_one_tool_call`,
  `both_questions_about_one_operation_belong_to_its_tool_call`).
  ([GLOSSARY.md](GLOSSARY.md))
- Each question that a call asks reaches the editor, and a reply settles only
  the question that its request showed. The approvals are a watch, so a
  snapshot can list the second question of a call without an empty one before
  it. `finish_prompt` tells questions apart by the approval id alone, so the
  engine gives each question its own
  (`the_editor_gets_the_second_question_of_a_call_without_a_snapshot_between_the_two`,
  `a_late_reply_to_the_first_question_of_a_call_does_not_answer_the_second`).
- A tool call's ACP `kind` comes from metadata the tool declares. Today
  [`tool_kind`](src/events.rs) still looks up built-in names (#766).
- `just acp-conformance` passes for a change to ACP behavior. It runs in
  CI's test job, not in `just ci`. The pinned SDK client in
  `tests/sdk-client` stays its own Cargo workspace with its own lock file,
  which CI audits separately: the SDK turns on `serde_json/preserve_order`,
  which inside the workspace would change the frozen provider request
  bytes. ([protocol reference](../../docs/protocol.md#agent-client-protocol))
