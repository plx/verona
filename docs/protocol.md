# Protocol reference

A client sends a command envelope with a client-chosen string ID and a tagged command. The ID correlates a command with its durable effects or rejection. For example, this envelope changes the permission mode on an existing session.

```json
{
  "id": "plan-mode",
  "command": {
    "type": "set_control",
    "session": "ses_00000000000000000000000000000001",
    "control": {"kind": "permission_mode", "mode": "plan"}
  }
}
```

## Events and reconnects

Send `invoke_command` to run a local Markdown definition registered by the engine host. Supply the target `session`, command `name` and its positional `arguments`. An optional `input` preserves original spelling and spacing for templates that use the whole input. The optional `grants` array explicitly approves a subset of the definition's requested tools for one contracted attempt.

A command with a result contract enters the scope at an idle boundary. The entry records the template's exact source, rendered goal and contract. `scope_finish` validates the structured value and the durable outcome records its contract check. An explicit `scope_finish` grant for this attempt also satisfies its manual lifecycle approval. A definition without a contract follows the ordinary message path. Reusing a committed command ID returns the existing receipt after reconnection.

| Delivery | What the client receives | Replay |
| --- | --- | --- |
| Durable | A committed journal fact, such as a message receipt or a finished invocation | Carries a session sequence number. Subscribe after the last number processed. |
| Ephemeral | Live output deltas and running usage updates | Delivered live. The finished invocation contains its coalesced output. |
| Rejected | A command rejection | Returned to the client that submitted the command. |

Durable sequence numbers can skip because the client sees a projection of the journal. Store the last processed sequence number per session. The session reader can catch up after a disconnect and then follow new events. A message receipt establishes that the engine recorded the message. A prepared invocation's input lists the messages presented to the model. An explicit disposition records handling.

The `scope_entered.goal` field contains the display text of the scope’s brief, or the full goal when no brief exists. The reader decodes goals stored as JSON strings, including quotation marks and newlines in the text. Older goals stored as plain UTF-8 text are returned verbatim. Live delivery and replay use the same representation, including for existing sessions.

The Rust protocol types and their JSON Schema exports define the fields and variants. The session reader exposes committed state, immutable objects and the event subscription. [Commands](../crates/verona-protocol/src/command.rs) · [Events](../crates/verona-protocol/src/event.rs) · [Session reader](../crates/verona-core/src/api.rs)

A `peer_message_received` event reports a message from another session. Its `sender` and `origin` identify the sending session and its journal event. Its stable `message` and optional `in_reply_to` link the two sides of a task or reply. The event records receipt. The receiving session's frozen invocation records show when it presented that input to the model.
