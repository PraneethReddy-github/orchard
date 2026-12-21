ALTER TABLE device ADD COLUMN import_on_connect INTEGER NOT NULL DEFAULT 0;

-- What a device held when it was last examined.
CREATE TABLE source_file (
  id          INTEGER PRIMARY KEY,
  device      TEXT NOT NULL,
  path        TEXT NOT NULL,
  size        INTEGER NOT NULL,
  modified_ns INTEGER NOT NULL,
  asset       TEXT NOT NULL,
  part        TEXT NOT NULL,
  -- The scan that last saw this file. Older than the device's scan means it is gone.
  scan        INTEGER NOT NULL,
  UNIQUE (device, path)
) STRICT;
CREATE INDEX source_file_asset ON source_file (device, asset);

CREATE TABLE scan (
  id       INTEGER PRIMARY KEY,
  device   TEXT NOT NULL,
  finished INTEGER NOT NULL,
  files    INTEGER NOT NULL,
  -- JSON list of entries that could not be read. Empty only for a complete scan.
  unread   TEXT NOT NULL,
  -- JSON counts from the device's Photos library. NULL until it was read.
  hints    TEXT
) STRICT;

CREATE TABLE archive (
  id    TEXT PRIMARY KEY,
  path  TEXT NOT NULL,
  added INTEGER NOT NULL
) STRICT;

-- Evidence that exact contents reached an archive.
CREATE TABLE archived_file (
  id          INTEGER PRIMARY KEY,
  archive     TEXT NOT NULL REFERENCES archive (id),
  device      TEXT NOT NULL,
  source_path TEXT NOT NULL,
  size        INTEGER NOT NULL,
  modified_ns INTEGER NOT NULL,
  path        TEXT NOT NULL,
  sha256      TEXT NOT NULL,
  verified    INTEGER NOT NULL,
  UNIQUE (archive, device, source_path, size, modified_ns)
) STRICT;

CREATE TABLE job (
  id          INTEGER PRIMARY KEY,
  device      TEXT NOT NULL,
  archive     TEXT NOT NULL REFERENCES archive (id),
  on_conflict TEXT NOT NULL,
  state       TEXT NOT NULL,
  waiting_for TEXT,
  created     INTEGER NOT NULL,
  finished    INTEGER,
  -- Kept up to date by the triggers below, because counting is slow for large imports.
  files           INTEGER NOT NULL DEFAULT 0,
  bytes           INTEGER NOT NULL DEFAULT 0,
  settled_files   INTEGER NOT NULL DEFAULT 0,
  settled_bytes   INTEGER NOT NULL DEFAULT 0,
  imported        INTEGER NOT NULL DEFAULT 0,
  already_present INTEGER NOT NULL DEFAULT 0,
  skipped         INTEGER NOT NULL DEFAULT 0,
  failed          INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE TABLE job_item (
  id          INTEGER PRIMARY KEY,
  job         INTEGER NOT NULL REFERENCES job (id) ON DELETE CASCADE,
  source_path TEXT NOT NULL,
  size        INTEGER NOT NULL,
  modified_ns INTEGER NOT NULL,
  target      TEXT NOT NULL,
  state       TEXT NOT NULL,
  attempts    INTEGER NOT NULL DEFAULT 0,
  note        TEXT,
  UNIQUE (job, source_path)
) STRICT;
-- Finds the next item without sorting.
CREATE INDEX job_item_next ON job_item (job, state, attempts, id);

-- Finds other unfinished imports of the same file.
CREATE INDEX job_item_source ON job_item (source_path, state);

CREATE TRIGGER job_item_added AFTER INSERT ON job_item BEGIN
  UPDATE job SET files = files + 1, bytes = bytes + NEW.size WHERE id = NEW.job;
END;

CREATE TRIGGER job_item_moved AFTER UPDATE OF state ON job_item WHEN OLD.state != NEW.state BEGIN
  UPDATE job SET
    settled_files = settled_files + (NEW.state != 'waiting') - (OLD.state != 'waiting'),
    settled_bytes = settled_bytes
      + NEW.size * ((NEW.state != 'waiting') - (OLD.state != 'waiting')),
    imported = imported + (NEW.state = 'imported') - (OLD.state = 'imported'),
    already_present = already_present
      + (NEW.state = 'already_present') - (OLD.state = 'already_present'),
    skipped = skipped + (NEW.state = 'skipped') - (OLD.state = 'skipped'),
    failed = failed + (NEW.state = 'failed') - (OLD.state = 'failed')
  WHERE id = NEW.job;
END;
