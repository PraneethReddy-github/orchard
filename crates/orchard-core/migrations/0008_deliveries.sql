-- What other programs are told about, once for each event and receiver.
CREATE TABLE delivery (
    id      INTEGER PRIMARY KEY,
    -- `hook:` or `addon:` and its id.
    target  TEXT NOT NULL,
    event   TEXT NOT NULL,
    record  TEXT NOT NULL,
    tries   INTEGER NOT NULL DEFAULT 0,
    -- Unix milliseconds of the next try. Absent once it is over.
    due     INTEGER,
    -- `waiting`, `started`, `done` or `failed`.
    state   TEXT NOT NULL DEFAULT 'waiting',
    answer  TEXT,
    UNIQUE (target, event)
) STRICT;
