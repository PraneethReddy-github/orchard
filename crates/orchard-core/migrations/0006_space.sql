-- The space of devices and of the drives of archives, once for each day.
CREATE TABLE space (
  -- A device or an archive.
  place TEXT NOT NULL,
  -- Days since 1970 in UTC.
  day   INTEGER NOT NULL,
  at    INTEGER NOT NULL,
  total INTEGER NOT NULL,
  free  INTEGER NOT NULL,
  PRIMARY KEY (place, day)
) STRICT, WITHOUT ROWID;
