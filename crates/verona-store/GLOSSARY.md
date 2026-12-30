# Glossary: verona-store

Shared terms and the Types table are in the
[root glossary](../../GLOSSARY.md); this file adds this crate's words.

## Terms

- **Journal**: one session's append-only event log, behind the `Journal`
  trait; `SqliteJournal` implements it (`crates/verona-store/src/journal.rs`).
  It treats payloads as opaque bytes and takes the session as `&SessionId`.
- **Head and expected head**: a session's head is the `Seq` of its last
  event, or `Seq::ZERO` when it has none. Every append names the head it
  expects and fails with `JournalError::HeadMismatch` if the head moved
  (`crates/verona-store/src/journal.rs`). This is not the context's head
  revision; see
  [Head](../../GLOSSARY.md#other-words-with-more-than-one-meaning).
- **New event and stored event**: `NewEvent.id` is an `EventId`. The
  journal assigns the `Seq` on append. `StoredEvent` holds `session` as a
  `SessionId`, `id` and `kind` as `String`, and the whole event as `payload`
  bytes (`crates/verona-store/src/journal.rs`). `StoredEvent::columns`
  parses the row's id and kind. `NewEvent::from_stored` takes a
  `verona_model::event::StoredEvent`.
- **Object**: immutable bytes stored once under the
  [store digest](../../GLOSSARY.md#digests) of the bytes alone
  (`ObjectStore`, `FsObjectStore`, `crates/verona-store/src/objects.rs`).
  Every read checks the digest again. The first `put` of some bytes decides
  their `MediaType`; a later `put` under another media type keeps it.
  `put` refuses an unrecognized `MediaType`, so every object it stores
  reads back.
- **Project store**: `ProjectStore` (`crates/verona-store/src/layout.rs`)
  keeps one project data directory: `sessions/<session_id>.db` per session,
  `objects/` and `catalog.db`. It implements `Journal` by routing each session
  to its own file. `verona-config` names only the directory
  (`ProjectDataPaths`), and `layout.rs` names everything in it.
- **Writer lease**: `ProjectStore::try_session_writer` locks
  `sessions/<session_id>.writer-lock` and returns a `SessionLease`
  (`crates/verona-store/src/sessions.rs`). Dropping it unlocks the file,
  even while a child process holds an inherited descriptor.
  `SessionReservation` holds a `SessionLease`. A second writer gets
  `SessionError::ActiveWriter`.
- **Catalog facts and catalog head**: a `CatalogIndexer`, such as
  `ModelIndexer`, reads `CatalogFact`s out of events, including `LinkKind`
  links such as `continued_from` and `cites`
  (`crates/verona-store/src/catalog.rs`). Each `SessionRecord` keeps the last
  `Seq` indexed, so the catalog can lag the journals and catch up.
  `SessionRecord.status` is `verona-model`'s `SessionStatus`.
- **Projection tables**: the per-session `projection_*` tables that
  `Projector` updates inside each append's transaction by running the
  model's reducer (`crates/verona-store/src/projections.rs`). If the reducer
  refuses an event, the append rolls back. Tables at a version other than
  `PROJECTION_VERSION` are dropped and rebuilt, not migrated. `Projections`
  reads them without running the reducer.
- **Archive**: archiving a session seals its journal with
  `SealReason::Archived` (`ProjectStore::archive_session`,
  `crates/verona-store/src/sessions.rs`). Archive search is a separate
  full-text index of messages, content, notes, outcomes and exports
  (`ArchiveQuery`, `ArchiveHit`, `crates/verona-store/src/search.rs`).
  `ArchiveHit.kind` is an `ArchiveRecordKind`.
- **Bundle**: a portable export of one session, one JSON record per line: a
  header, the journal events, one record per reachable object, then a
  trailer (`ProjectStore::export_session`,
  `crates/verona-store/src/bundle.rs`).
