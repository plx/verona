# Review notes: verona-store

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-store`.

- A schema change is a new SQL file under `migrations/`, appended to
  `MIGRATIONS` in `src/schema.rs` (session journals) or `src/catalog.rs`
  (the catalog). A migration that has shipped is never edited or
  reordered. The `events` table keeps its append-only triggers, and
  `configure` keeps `recursive_triggers` on so that `INSERT OR REPLACE`
  cannot bypass them.
- A change to a projection table, the archive index, or what the reducer
  writes into them raises `PROJECTION_VERSION` (`src/projections.rs`).
  They are rebuilt from the journal, not migrated, and
  `incremental_projections_equal_a_full_rebuild` still passes.
- Durability stays: `configure` sets WAL and `synchronous = FULL`.
  `FsObjectStore` syncs an object's file, publishes it with a hard link
  (never a rename, which could replace another writer's object), and
  syncs its directories before `put` returns. An object is durable before
  an event that references it commits.
  ([spec 3.2](../../docs/spec/data-model.md#32-event-envelope))
- A row's columns are copied from its stored event (`RawEvent::to_stored`,
  `NewEvent::from_stored`), never set from a separate value, and a reader
  treats a mismatch as a corrupt row. Every append names its expected
  head, and every writer, in any process, holds the session's writer
  lease (`ProjectStore::try_session_writer`).
  ([spec 3.2](../../docs/spec/data-model.md#32-event-envelope))
- The first `put` of some bytes fixes their media type, so no reader
  chooses how to decode an object from it (PR #702). Every read hashes
  the bytes again, and a read limit comes from the constant the writer
  checks, as `open_object` caps header lines at `MediaType::MAX_LEN`
  (PR #303). ([GLOSSARY.md](GLOSSARY.md))
- A new event kind is handled wherever the store reads events by kind.
  `Edges::event` (`src/bundle/edges.rs`) names every `Payload` variant, so
  the compiler asks; an `ObjectRef` it does not follow is left out of an
  exported bundle. `ModelIndexer::facts` (`src/catalog.rs`) and
  `index_event` (`src/search/index.rs`) end in `_ =>`, so check them by
  hand. A change to a bundle `Record` raises `VERSION` in `src/bundle.rs`.
- Times and ids come from the caller's clock and id generator, and new APIs
  take `SessionId`, `EventId` and `Timestamp`. The store's own lifecycle
  events (`commit_lifecycle`, `src/sessions.rs`) take the `ProjectStore`'s
  clock and ids, never `SystemClock` or `SystemIdGen` directly. Today the
  `Journal` trait takes `session: &str` (#763).
- Store calls run on a blocking thread, including engine writer turns
  through [`off_workers`](../verona-core/src/api/engine/blocking.rs).
  A call can wait on fsync or up to `DEFAULT_BUSY_TIMEOUT` (5 s) for
  a SQLite lock. Check [the remaining lock scope](../verona-core/REVIEW.md)
  separately (#793).
