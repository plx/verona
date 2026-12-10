-- The session journal (#70): an append-only, ordered event log per session.
--
-- `seq` counts from 1 within each session with no gaps. The journal assigns
-- it at commit, so a session's head is its largest `seq`, or 0 when it has no
-- events. `recorded_at` is milliseconds since the Unix epoch. `payload` is
-- opaque here: `verona-model` owns the event types and their encoding.
CREATE TABLE events (
    session_id     TEXT    NOT NULL,
    seq            INTEGER NOT NULL CHECK (seq > 0),
    event_id       TEXT    NOT NULL,
    kind           TEXT    NOT NULL,
    schema_version INTEGER NOT NULL CHECK (schema_version >= 0),
    recorded_at    INTEGER NOT NULL,
    payload        BLOB    NOT NULL,
    PRIMARY KEY (session_id, seq),
    UNIQUE (session_id, event_id)
) STRICT;

-- Recorded events never change. Statements run inside an append (for
-- example projection updates) cannot rewrite or remove them either.
CREATE TRIGGER events_no_update BEFORE UPDATE ON events
BEGIN
    SELECT RAISE(ABORT, 'journal events are append-only');
END;

CREATE TRIGGER events_no_delete BEFORE DELETE ON events
BEGIN
    SELECT RAISE(ABORT, 'journal events are append-only');
END;
