-- Issue #251. The archive is a rebuildable session-local projection.
CREATE TABLE IF NOT EXISTS archive_frontiers (
    session TEXT PRIMARY KEY,
    seq INTEGER NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS archive_records (
    rowid INTEGER PRIMARY KEY,
    session TEXT NOT NULL,
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    event TEXT NOT NULL,
    seq INTEGER NOT NULL,
    recorded_at INTEGER NOT NULL,
    UNIQUE (session, kind, id)
) STRICT;
CREATE VIRTUAL TABLE IF NOT EXISTS archive_text USING fts5(body);
CREATE TABLE IF NOT EXISTS archive_owners (
    session TEXT NOT NULL,
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    attempt TEXT NOT NULL,
    PRIMARY KEY (session, kind, id, attempt)
) STRICT;
CREATE TABLE IF NOT EXISTS archive_pending (
    session TEXT NOT NULL,
    seq INTEGER NOT NULL,
    PRIMARY KEY (session, seq)
) STRICT;

-- Context lineage remains available across cuts and epoch changes.
CREATE TABLE IF NOT EXISTS archive_entries (
    session TEXT NOT NULL,
    entry TEXT NOT NULL,
    parent TEXT,
    represented_attempt TEXT,
    PRIMARY KEY (session, entry)
) STRICT;
CREATE TABLE IF NOT EXISTS archive_entry_records (
    session TEXT NOT NULL,
    entry TEXT NOT NULL,
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    PRIMARY KEY (session, entry, kind, id)
) STRICT;
