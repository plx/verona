# Agent notes: verona-protocol

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the client protocol: commands, events, the JSON-RPC wire and
  `serve` (`crates/verona-protocol/src/wire.rs`), and the generated
  `crates/verona-protocol/bindings/`.
- Depends only on `verona-model`, `verona-content` and `verona-types`. A
  type from another crate gets a wire mirror here, and `verona-core`
  converts it. Add a mirror only with the production code that builds it.

## Rules

- Change the protocol only by adding. The one exception, approved by the
  owner, is #827's removal of `Durable::ApprovalRequested` and
  `ApprovalResolved`, which nothing had ever built or sent. Never rename or
  remove a method, notification, field, serde tag, variant or error code,
  and give a new field in anything a client sends `#[serde(default)]`.
  Raising `VERSION` cuts off every client.
- Keep `#[non_exhaustive]` on wire types: Rust code outside the workspace
  matches them.
- Add a new notification, method or top-level params type to `schema()`
  (`crates/verona-protocol/src/bindings.rs`) by hand, or the schema omits
  it and the drift test still passes.
- After a wire type changes, run `just protocol-bindings`, update the
  insta snapshots in `crates/verona-protocol/src/snapshots/` and
  `crates/verona-protocol/tests/typescript/client.ts`, and read the diffs.
  Only CI's Docs job type-checks `client.ts`; `just ci` does not.
- Give a `verona-model` type on the wire a schema marker from
  `event::model_schema`, and a new id type an `id_schema!` marker.
- Never wait inside `Connection::frame`, `WireEngine::open` or
  `WireEngine::subscribe`: `serve` calls them inside its `select!` loop.
  Today `WireEngine::open` is synchronous, and the CLI host replays a
  journal in it (#792, #793).

## Types

- `event::ToolCallId` re-exports `verona_types::ToolCallId`. A field of
  that type names `ToolCallIdSchema` in `#[schemars(with)]` and, in tests,
  `#[ts(as)]`, so the bindings keep their `ToolCallId`.
- `CommandId` (`crates/verona-protocol/src/command.rs`) is the client's id,
  not `verona_model::id::CommandId`. #780 renames it `ClientCommandId` and
  merges this crate's `ApprovalId` with `verona-permissions`'.
- Expose `DurableEvent.recorded_at_ms` (`Timestamp`) as `i64` and `Usage`
  counts (`BilledTokens`) as `u64` in both bindings.
- Role, provider and model fields use `verona_types::{RoleId, ProviderId,
  ModelId}`, and block and summary-part indices `BlockIndex` and
  `SummaryPartIndex`. Each keeps `#[schemars(with = ...)]` and
  `#[cfg_attr(test, ts(as = ...))]`, so the schema and bindings keep a
  plain string, `uint32` or `uint`.

## Tests

- Unit and snapshot tests sit in `crates/verona-protocol/src/`; wire tests
  in `crates/verona-protocol/tests/wire.rs`.
- `cargo test -p verona-protocol`
- `cargo clippy -p verona-protocol --all-targets -- -D warnings`
- `just protocol-bindings` after any change to a type on the wire.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
