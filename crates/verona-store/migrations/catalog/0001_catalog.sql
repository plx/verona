-- The project catalog (#355): a derived index of a project's sessions and
-- the links between them (spec 3.7). Every row is rebuilt by scanning the
-- session journals, so nothing here is a second authority.
--
-- `file` is the session's database, relative to the project directory.
-- `head` is the last sequence number of the session that the catalog has
-- indexed, so the catalog can catch up from there. Times are milliseconds
-- since the Unix epoch, taken from the events' `recorded_at`.
CREATE TABLE sessions (
    session_id   TEXT    NOT NULL PRIMARY KEY,
    file         TEXT    NOT NULL,
    head         INTEGER NOT NULL CHECK (head >= 0),
    created_at   INTEGER,
    last_used_at INTEGER,
    status       TEXT,
    title        TEXT,
    working_dir  TEXT
) STRICT;

-- A link recorded by an event in `from_session`'s journal. `to_session` need
-- not have a row in `sessions`: a link can name a session this project does
-- not hold, or one whose file is gone.
CREATE TABLE links (
    from_session TEXT NOT NULL REFERENCES sessions (session_id) ON DELETE CASCADE,
    event_id     TEXT NOT NULL,
    kind         TEXT NOT NULL,
    to_session   TEXT NOT NULL,
    PRIMARY KEY (from_session, event_id, kind, to_session)
) STRICT;

CREATE INDEX links_to_session ON links (to_session);
