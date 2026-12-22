-- What the person wants to happen by itself, and what happened.
CREATE TABLE rule (
    id     TEXT PRIMARY KEY,
    -- Unix milliseconds of the last change.
    saved  INTEGER NOT NULL,
    record TEXT NOT NULL
) STRICT;

CREATE TABLE rule_run (
    id     INTEGER PRIMARY KEY,
    rule   TEXT NOT NULL REFERENCES rule (id) ON DELETE CASCADE,
    -- Why it began. The same reason counts once.
    cause  TEXT NOT NULL,
    began  INTEGER NOT NULL,
    record TEXT NOT NULL,
    UNIQUE (rule, cause)
) STRICT;
