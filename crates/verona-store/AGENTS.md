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
- A new event kind needs a hand check of the `_ =>` arms in
  `ModelIndexer::facts` and `index_event`.
- Take times and ids from a `Clock` and `IdGen` the caller chose. The
  store's own lifecycle events use the `ProjectStore`'s
  (`ProjectStore::with_clock`, `ProjectStore::with_ids`).
- Every call can block, on fsync or up to `DEFAULT_BUSY_TIMEOUT` on a
  lock, so async code calls it on a blocking thread. Today the session
  writer does not (#793).

## Types

- `SessionId`, `EventId` and `Timestamp` from `verona-model`, `Clock`
  from `verona-types`. Today `Journal` takes `session: &str` (#763).
- Objects are addressed by `verona_types::Blake3Digest`. Read an
  `ObjectRef` with `as_digest`, and name a stored object with
  `ObjectMeta::object_ref`. A bundle follows a `SpillHandle` only in its
  `spill:` form. Use `verona_types::MediaType`; `objects::MediaType` is a
  deprecated alias that #772 deletes. `SessionRecord.status` and
  `ArchiveHit.kind` are `String` until #782.

## Tests

- `crates/verona-store/tests/schema_evolution.rs` replays the frozen
  fixtures; unit tests sit in `crates/verona-store/src/`.
- `cargo test -p verona-store`
- `cargo clippy -p verona-store --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
