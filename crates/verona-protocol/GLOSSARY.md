# Glossary: verona-protocol

Shared terms, including the two command ids, and the Types table are in the
[root glossary](../../GLOSSARY.md); this file adds this crate's words.

## Terms

- **Client event**: `ClientEvent`, tagged by `delivery`
  (`crates/verona-protocol/src/event.rs`). A durable event (`DurableEvent`)
  shows one journal event and carries its `Seq`; numbers skip, because not
  every journal event is shown. An ephemeral event (`EphemeralEvent`), such as
  a text delta, has no `Seq` and is never replayed. A `Rejection` answers a
  command the engine did not carry out, and recorded nothing.
  `DurableEvent.recorded_at_ms`, a `Timestamp` sent as a number of
  milliseconds, is for display only.
- **Resume point**: a client asks for durable events strictly after the last
  `Seq` it saw, `Subscribe.after` (`crates/verona-protocol/src/wire.rs`);
  zero replays everything. `Cursor::observe`
  (`crates/verona-protocol/src/event.rs`) drops the overlap between a replay
  and the live stream by `Seq` alone.
- **Client command**: `ClientCommand`, a `Command` with a client-chosen
  [command id](../../GLOSSARY.md#operation-approval-and-command-ids)
  (`crates/verona-protocol/src/command.rs`). The engine carries out an id
  once and names it on the durable events it causes or on the `Rejection`.
  On the wire the method is `session/<type>` and the id is the `command_id`
  parameter; the JSON-RPC `id` matches one reply only
  (`crates/verona-protocol/src/wire/rpc.rs`). A retry reuses `command_id`.
  `kind()` on commands and events returns the serde `type` tag.
- **Session control**: `Control` (`crates/verona-protocol/src/command.rs`):
  `role`, `model_override`, `clear_model_override` or `permission_mode`. Its
  `role`, `provider` and `model`, like those of `Durable::InvocationStarted`,
  are `String`; #759 types them without changing the schema.
- **Output part and index**: `OutputPart` is one block of a finished model
  output. The `index` of `BlockStarted` and the deltas is a `BlockIndex`
  (`crates/verona-types/src/index.rs`), the provider's block index copied
  unchanged, and the part's position in `InvocationFinished.output`. The
  `part` of `ReasoningSummaryDelta` is a `SummaryPartIndex`. Both keep their
  schema formats (`uint32` and `uint`) through `#[schemars(with = ...)]`.
  `OutputPart::Other` holds the place of a block the protocol does not
  describe, such as a server tool call.
- **Wire mirror**: a protocol type that repeats a domain type for clients.
  Of the workspace crates, this one depends only on `verona-model`,
  `verona-content` and `verona-types`. A mirror of a `verona-types` type
  converts with `From` impls here, one each way: `Effort` with
  `ReasoningEffort` and `PermissionMode` with `PermissionMode`
  (`crates/verona-protocol/src/command.rs`). `verona-core` converts each
  other mirror:
  - `ApprovalAnswer` and `RememberScope` to permissions' types
    (`crates/verona-core/src/api/approvals.rs`).
  - `StopReason`, `Usage` and `ErrorKind` from the provider's `StopReason`,
    `Usage` and `ProviderError` (`crates/verona-core/src/stream.rs`),
    dropping a refusal's category and explanation.
  - `ToolContent`, `Rendering` and `Disposition` from the tools and model
    types (`crates/verona-core/src/api/transcript.rs`). `Disposition` goes
    through a serde JSON round trip, so a new variant fails at run time; no
    issue in the epic changes that.
- **Approval shapes**: only `PendingApproval`
  (`crates/verona-protocol/src/wire.rs`) is built in production, from
  permissions' `ApprovalRequest` (`crates/verona-core/src/api/engine/wire.rs`).
  `Durable::ApprovalRequested` and `ApprovalResolved`, and the types they
  carry, are in the schema but built only in this crate's tests. No issue
  in the epic changes this.
- **Capability**: an optional feature named as a string in `initialize`
  (`crates/verona-protocol/src/wire/rpc.rs`): `live_previews` (ephemeral
  events), `pending_approvals` (adds `session/answer_approval`) or
  `structured_questions` (adds `session/answer_question`). The last two need
  host support (`WireEngine`). Unknown names are ignored.
- **Feed**: `Subscription.feed` (`crates/verona-protocol/src/wire.rs`)
  yields `FeedItem`s. `PreviewGap` says live previews were dropped; durable
  events still follow in order. Without an active writer the feed replays
  the journal and ends.
- **Session end**: no wire method sends `Command::Shutdown` (`COMMANDS`,
  `crates/verona-protocol/src/wire.rs`), the engine rejects it as "durable
  shutdown is not supported" (`crates/verona-core/src/api/engine.rs`), and
  nothing emits `Durable::SessionEnded`. #399 tracks shutdown.
- **Bindings**: `bindings/protocol.schema.json` and `bindings/protocol.ts`
  are generated from these types, a test fails when they drift
  (`crates/verona-protocol/src/bindings.rs`), and `just protocol-bindings`
  regenerates them. A `verona-model` type on the wire takes a schema marker
  from `event::model_schema` with `#[schemars(with = "...")]`.
