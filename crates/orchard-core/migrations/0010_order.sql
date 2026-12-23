-- Imports that somebody put first have a higher number.
ALTER TABLE job ADD COLUMN priority INTEGER NOT NULL DEFAULT 0;

-- To find what is known about a place in an archive.
CREATE INDEX archived_file_path ON archived_file (archive, path);
