-- Second copies of archives.
CREATE TABLE replica (
  id      TEXT PRIMARY KEY,
  archive TEXT NOT NULL REFERENCES archive (id),
  path    TEXT NOT NULL,
  added   INTEGER NOT NULL
) STRICT;

-- The last results for an archive or a replica, as JSON.
CREATE TABLE upkeep (
  folder  TEXT PRIMARY KEY,
  checked TEXT,
  synced  TEXT
) STRICT;
