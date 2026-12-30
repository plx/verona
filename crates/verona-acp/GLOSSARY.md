# Glossary: verona-acp

Shared terms, including tool call, operation and command ids, and the Types
table are in the [root glossary](../../GLOSSARY.md); this file adds this
crate's words. The engine side is in the
[protocol glossary](../verona-protocol/GLOSSARY.md).

## Terms

- **ACP session id**: the `sessionId` of ACP v1 is a Verona `SessionId` in
  its text form; `session/load` resumes it (`open_session`,
  `crates/verona-acp/src/lib.rs`). The client's `cwd` must be the served
  project directory, and extra directories or a system prompt are refused.
- **Prompt turn**: one `session/prompt`, from submitting the message to
  `SessionHost::wait_turn` (`crates/verona-acp/src/prompt.rs`). A session
  has at most one. `session/cancel` ends it as `cancelled` before the
  message is accepted, and afterwards submits `Command::Interrupt`.
- **Stop reason**: `StopReason` (`crates/verona-acp/src/lib.rs`), how a
  prompt turn ended: `end_turn`, `cancelled`, `max_turn_requests`,
  `max_tokens` or `refusal`. It is not the provider's or the protocol's
  `StopReason`. The CLI host maps the
  [loop stop](../verona-core/GLOSSARY.md) to it, a stop sequence to
  `end_turn`, and answers an error for a provider stop it does not map, such
  as a pause (`wait_turn`, `crates/verona-cli/src/serve/acp.rs`).
- **ACP tool call id**: the `toolCallId` of a session update or a permission
  request is the Verona operation id's text. The engine makes each approval id
  from an operation id, and `tool_call` (`crates/verona-acp/src/events.rs`)
  reads it back, so the two questions that a scope tool can ask belong to one
  call. It is never the provider's
  [tool call id](../../GLOSSARY.md#tool-call-ids).
- **Tool kind**: ACP's `kind` of a tool call. `tool_kind`
  (`crates/verona-acp/src/events.rs`) maps built-in tool names to `read`,
  `edit`, `search`, `execute`, `fetch` or `other`. It assigns `other` to
  unknown names. This mapping affects only the client display.
- **Permission request**: `session/request_permission`, sent for each
  pending approval with two options, allow once and deny; an error or
  malformed reply denies. Structured questions are not asked; the
  configured fallback answers them.
- **Position**: `Position` (`crates/verona-acp/src/lib.rs`), a session's
  last durable `Seq` and selected context revision, read together. A prompt
  turn reports a changed revision to the client as agent text.
- **Internal invocation**: one whose text the client never sees, decided by
  `SessionHost::internal_output`. The CLI host marks an invocation of the
  compaction role whose input cites the session's hard pressure measurement
  (`crates/verona-cli/src/serve/acp.rs`).
- **Client MCP servers**: `McpServers` (`crates/verona-acp/src/mcp.rs`),
  the stdio servers an editor declares in `session/new` or `session/load`.
  They start only through `SessionHost::open_with_mcp`, which the CLI host
  allows only in a trusted checkout, and cannot change while the session is
  attached.
- **Command and request ids**: every command goes out as a `ClientCommand`
  whose id is `acp/` followed by a fresh `verona_model::id::CommandId`
  (`acp_command_id`, `crates/verona-acp/src/lib.rs`), and each permission request
  has the JSON-RPC id `permission/` followed by another (`Peer::permission`,
  `crates/verona-acp/src/wire.rs`). Neither is the `cmd_` id the engine
  puts on its own events.
- **Resource link**: `input` (`crates/verona-acp/src/prompt.rs`) maps a
  `file:` resource link to `InputPart::AttachmentPath`. The decoded path
  is literal. A URI fragment can select lines, so `file:///w/notes%23L12#L2`
  selects line 2 of `/w/notes#L12`. Other `resource_link` blocks become
  `InputPart::Attachment` with the URI as the reference.
