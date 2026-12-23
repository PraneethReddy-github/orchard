-- Short texts, tasks and links on their way to or from a phone, until somebody is done with them.
CREATE TABLE note (
    id      TEXT PRIMARY KEY,
    phone   TEXT NOT NULL REFERENCES phone (id) ON DELETE CASCADE,
    added   INTEGER NOT NULL,
    record  TEXT NOT NULL
) STRICT;
CREATE INDEX note_phone ON note (phone);
