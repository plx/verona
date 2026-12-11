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

| Delivery | What the client receives | Replay |
| --- | --- | --- |
| Durable | A committed journal fact, such as a message receipt or a finished invocation | Carries a session sequence number. Subscribe after the last number processed. |
| Ephemeral | Live output deltas and running usage updates | Delivered live. The finished invocation contains its coalesced output. |
| Rejected | A command rejection | Returned to the client that submitted the command. |

Durable sequence numbers can skip because the client sees a projection of the journal. Store the last processed sequence number per session. The session reader can catch up after a disconnect and then follow new events. A message receipt establishes that the engine recorded the message. A prepared invocation's input lists the messages presented to the model. An explicit disposition records handling.

The Rust protocol types and their JSON Schema exports define the fields and variants. The session reader exposes committed state, immutable objects and the event subscription. [Commands](../crates/verona-protocol/src/command.rs) · [Events](../crates/verona-protocol/src/event.rs) · [Session reader](../crates/verona-core/src/api.rs)
