# Review notes: verona-protocol

Apply the [root checklist](../../REVIEW.md) first. These items cover the
client protocol: its Rust types, the JSON-RPC wire and the generated
bindings that clients outside the workspace build against.

- Version-1 clients keep working. No method, notification, field, serde tag
  or variant is renamed or removed (the owner approved one exception: #827
  removed the two approval events that nothing sent), and a field added to
  anything a client sends is optional (`#[serde(default)]`, as on
  `Initialize.capabilities`).
  `initialize` (`src/wire/rpc.rs`) refuses every version but `VERSION`
  (`src/wire.rs`), so raising it cuts off every existing client.
  ([protocol reference](../../docs/protocol.md#out-of-process-clients))
- Classify every command in `command_methods!` (`src/command.rs`) as base,
  gated by approvals or questions, or local-only. Keep `Shutdown` local.
  Check the negotiated order and both peers' capabilities in `tests/wire.rs`.
  `methods_by_tag` in `src/bindings.rs` checks the descriptors against the
  derived command tags after removing only explicit local cases.
- Use the same control and notification names from `src/wire.rs` in dispatch,
  emission and `schema()`. Register new payloads in `Roots` and validate
  emitted frames against the exported schema. The PR regenerates `bindings/`
  (`just protocol-bindings`) and the snapshots in `src/snapshots/`, and
  updates `tests/typescript/client.ts`, which
  `//crates/verona-protocol:typescript_test` type-checks with `tsc --strict`.
  ([client bindings](../../docs/protocol.md#client-bindings))
- A `verona-model` type on the wire takes a schema marker from
  `event::model_schema` through `#[schemars(with = "...")]`, and an id also
  takes `#[cfg_attr(test, ts(as = "String"))]`, so its `$defs` name stays
  stable. A marker's pattern and description match the text form that
  `verona-model` writes; a new id type gets an `id_schema!` marker with its
  prefix.
- This crate depends only on `verona-model`, `verona-content` and
  `verona-types`, so a tools, permissions or provider type is mirrored here
  and `verona-core` converts it ([its review notes](../verona-core/REVIEW.md)).
  A new mirror is built on a production path ([GLOSSARY.md](GLOSSARY.md)).
- `serve` (`src/wire/connection.rs`) calls `Connection::frame`,
  `WireEngine::open` and `WireEngine::subscribe` inside its `select!` loop, so
  work that waits goes into the returned future, never into those calls, and
  work that blocks goes to a blocking thread. A later frame waits for a
  subscribe, so a command sent after one finds its session attached
  (`a_subscribe_holds_back_later_requests_and_not_other_feeds`).
  `dispatch` polls each `WireSession::submit` once before the next request, so
  commands reach the session in the order sent, also when the rest of their
  batch waits
  (`a_command_is_submitted_in_order_even_if_its_batch_waits_for_an_open`).
  Answers and interrupts take `steering` permits, apart from `submissions`, so
  queued commands cannot block them
  (`a_batch_of_pending_requests_leaves_capacity_for_an_interrupt`).
- `LocalListener::accept` (`src/wire/local.rs`) drops a peer whose
  effective user id differs before reading a byte. Only Linux also binds
  the socket with mode `0o600`, so elsewhere that check is the only guard.
  `MAX_FRAME_LEN` (16 MiB) is documented and also bounds ACP frames.
- An error code keeps its number and meaning. Standard codes come from
  `jsonrpsee`'s `ErrorCode`; the application codes are literals:
  `-32001` initialization order, `-32002` unsupported version, `-32003` a
  rejected command with the `Rejection` in `data`, and `-32004` a failed
  subscribe (`src/wire/rpc.rs`, `src/wire/connection.rs`). A new code takes
  an unused number.
