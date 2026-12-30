# Agent notes: verona-store

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the journal, the object store, projections, the catalog, archive
  search, bundles, and the names inside a project directory
  (`ProjectStore`, `crates/verona-store/src/layout.rs`). Create owner-only
  directories with `verona_config::paths::create_private_dir`; never copy
  it.

## Rules

- Never edit or reorder a shipped migration; append a new SQL file to
  `MIGRATIONS` in `crates/verona-store/src/schema.rs` or
  `crates/verona-store/src/catalog.rs`.
- Keep the durability settings in `configure` (WAL, `synchronous = FULL`,
  recursive triggers) and the fsync and hard-link publish in
  `FsObjectStore`.
- Data written before your change still opens, and
  `crates/verona-store/tests/fixtures/journal/` stays frozen. A
  projection change raises `PROJECTION_VERSION`.
- Open a session database that a scan found (`ProjectStore::session_ids`)
  with `open_if_created`, and pass over it on `None`. Decide nowhere else
  whether a file holds a session. Never migrate or delete the file: another
  process may be creating the session. A read-only command opens the catalog
  in the same way.
- Open a session's file or the catalog through `schema::connect`. Its error
  leaves out the path, which a client must not see. So does the message of
  `LayoutError`.
- Migrate a database with `schema::migrate`, never with
  `Migrations::to_latest` alone. Two processes can open one database at once,
  and only `migrate` reads the version under the write lock.
- Keep the `Payload` matches in `ModelIndexer::facts` and `index_event`
  exhaustive. Explain why an event adds no catalog fact or search record.
- Bundle only host-issued evidence links.
- Hold a `rusqlite` or `rusqlite_migration` error in a `ForeignError`
  (`crates/verona-types/src/error.rs`). Their messages can repeat a cause.
- Take times and ids from a `Clock` and `IdGen` the caller chose. The
  store's own lifecycle events use the `ProjectStore`'s
  (`ProjectStore::with_clock`, `ProjectStore::with_ids`).
- Run store calls on a blocking thread. A call can wait on fsync or up to
  `DEFAULT_BUSY_TIMEOUT` for a lock. Engine writer turns use `off_workers`
  in `crates/verona-core/src/api/engine/blocking.rs`.

## Types

- `SessionId`, `EventId` and `Timestamp` from `verona-model`, `Clock`
  from `verona-types`.
- Objects are addressed by `verona_types::Blake3Digest`. Read an
  `ObjectRef` with `as_digest`, and name a stored object with
  `ObjectMeta::object_ref`. Bundle only the `spill:` form of a
  `SpillHandle`. `MediaType` from `verona-types`. `SessionRecord.status` is
  `verona-model`'s `SessionStatus`, and `ArchiveHit.kind` an
  `ArchiveRecordKind`.

## Tests

- `crates/verona-store/tests/schema_evolution.rs` replays the frozen
  fixtures; unit tests sit in `crates/verona-store/src/`.
- `bazel test //crates/verona-store/...`
- `bazel build --config=lint //crates/verona-store/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
