-- Finds copies of a file in any archive.
CREATE INDEX archived_file_source ON archived_file (device, source_path, size, modified_ns);
