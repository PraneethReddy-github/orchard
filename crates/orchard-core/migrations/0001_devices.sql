CREATE TABLE device (
  udid       TEXT PRIMARY KEY,
  name       TEXT NOT NULL,
  model      TEXT NOT NULL,
  os_version TEXT NOT NULL,
  first_seen INTEGER NOT NULL,
  last_seen  INTEGER NOT NULL
) STRICT;

CREATE TABLE setting (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
) STRICT;
