# Review notes: verona-protocol

Apply the [root checklist](../../REVIEW.md) first. These items cover the
client protocol: its Rust types, the JSON-RPC wire and the generated
bindings that clients outside the workspace build against.

- Version-1 clients keep working. No method, notification, field, serde tag
  or variant is renamed or removed, and a field added to anything a client
  sends is optional (`#[serde(default)]`, as on `Initialize.capabilities`).
  `initialize` (`src/wire/rpc.rs`) refuses every version but `VERSION`
  (`src/wire.rs`), so raising it cuts off every existing client.
  ([protocol reference](../../docs/protocol.md#out-of-process-clients))
- The generated artifacts change with the types. `schema()` in
  `src/bindings.rs` lists the notifications and non-command methods by hand
  and reaches types only from `Roots`, so a new notification, method or
  top-level params type is added there, or the schema omits it while the
  drift test still passes. The PR regenerates `bindings/`
  (`just protocol-bindings`) and the snapshots in `src/snapshots/`, and
  updates `tests/typescript/client.ts`, which only CI's docs job
  type-checks with `tsc --strict`; `just ci` does not.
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
  A new mirror is built on a production path. Today
  `Durable::ApprovalRequested` and `ApprovalResolved` are in the schema but
  nothing builds them, and no issue changes that.
  ([GLOSSARY.md](GLOSSARY.md))
- `serve` (`src/wire/connection.rs`) calls `Connection::frame`,
  `WireEngine::open` and `WireEngine::subscribe` inside its `select!` loop,
  so work that waits goes into the returned future, never into those calls.
  Answers and interrupts take `steering` permits, apart from
  `submissions`, so queued commands cannot block them
  (`a_batch_of_pending_requests_leaves_capacity_for_an_interrupt`). Today
  `WireEngine::open` is synchronous, and the CLI host builds an engine,
  takes a file lock and replays a journal in it ({{KEY:async-cli}},
  {{KEY:async-store}}).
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
