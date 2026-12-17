# Review notes: verona-model

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-model`.

- The spec comes first. A change to a type that
  [the data-model spec](../../docs/spec/data-model.md) names cites its
  section, and the spec edit lands first, in the same PR or before it.
  ([AGENTS.md](../../AGENTS.md#working-agreement))
- Recorded events still read. `decode` (`payloads!` in `src/apply.rs`)
  reads every older version of a kind with today's record, so a field
  added to a record is optional on read (`#[serde(default)]`). When older
  readers would misread a new payload, `version_for_kind` raises the
  kind's version, as it does for `ControlCancellationRequested`, so they
  keep the event raw. The fixtures in
  `crates/verona-store/tests/fixtures/journal/` stay frozen, and a new
  event shape adds its own (README there).
  ([spec 3.2](../../docs/spec/data-model.md#32-event-envelope))
- A reader keeps what it does not know and writes it back unchanged: an
  unknown kind (`EventKind::Other`), a newer schema version
  (`JournalEvent::Raw`), an unknown envelope field
  (`SessionEvent::unknown_fields`) and an unknown `ActorRef` or
  `SourceRef` variant (`UnknownVariant`). A new envelope field is
  optional. `apply` advances `applied_through_seq` past a raw event and
  changes nothing else.
  ([spec 19](../../docs/spec/data-model.md#19-rust-realization-notes))
- Nothing here reads the file system, the environment, a process or the
  clock, and a new dependency joins `PURE_ALLOWED` in
  `crates/verona-core/tests/workspace_layout.rs`. That test checks
  dependencies and that no file names `SystemClock`, not uses of
  `std::fs`, `std::env` or `SystemTime`. The one clock read is
  `SystemIdGen`; code that needs new ids takes an `IdGen`, as `fold` does,
  and code that needs the time takes a `Clock`. `apply` reads only the event and the state, and checks
  everything before it changes anything, so a refused event leaves the
  state as it was.
  ([spec 3.5](../../docs/spec/data-model.md#35-reconstruction-is-pure),
  [AGENTS.md](../../AGENTS.md#dependency-direction))
- A value whose constructor proves a check can be built no other way:
  `LegalCut` only through `LegalCut::validate`, and `Scope` has no public
  field. No new `pub` field, constructor or `From` impl skips the check. Today
  `Id` is not sealed, and the `compile_fail` doctests in `scope.rs` and
  `cut.rs` have no compiling twin (#729).
  ([spec 19](../../docs/spec/data-model.md#19-rust-realization-notes))
- A new generated id is named in spec section 2 first, uses `define_id!` with a
  prefix no other id has, and is added to the prefix table in the `id` module
  docs, to `for_each_id!` in its tests and to `VERONA_ID_PREFIXES` in
  `crates/verona-testkit/src/golden.rs`. Today that list holds 15 of the 21
  prefixes (#743).
  ([spec 2](../../docs/spec/data-model.md#2-vocabulary-and-ordering))
- A new event kind is also handled where `verona-store` reads events by
  kind; see [its review notes](../verona-store/REVIEW.md).
- Tests reuse the helpers in `src/fold/harness.rs` instead of copying them;
  this crate cannot use `verona-testkit`, which depends on it. Today nine test
  modules copy `round_trip` (#756).
