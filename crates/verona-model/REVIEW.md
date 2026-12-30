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
- A recorded working directory that is not an absolute path still reads, and
  keeps its text (`RecordedWorkingDirectory`, `src/session.rs`). Code that uses
  the directory takes it from `SessionInfo::working_directory`, which has none
  then. Only code that shows or indexes the text reads it. `Session::open` in
  `verona-core` logs one warning.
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
  field. No new `pub` field, constructor or `From` impl skips the check, and
  `Id` stays sealed.
  ([spec 19](../../docs/spec/data-model.md#19-rust-realization-notes))
- A new generated id is named in spec section 2 first, joins the one
  `define_id!` call with a prefix no other id has, which also puts it in the
  `id` tests and in `GENERATED_ID_PREFIXES`, and is added to the prefix
  table in the `id` module docs.
  ([spec 2](../../docs/spec/data-model.md#2-vocabulary-and-ordering))
- A new event kind is also handled where `verona-store` reads events by
  kind; see [its review notes](../verona-store/REVIEW.md).
- Tests reuse `src/fold/harness.rs` for session fixtures and
  `testing::round_trip` (`src/testing.rs`) for JSON round trips.
  This crate cannot use `verona-testkit`, which depends on it.
