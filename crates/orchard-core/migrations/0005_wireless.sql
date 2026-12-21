-- Phones that may use the wireless service. Only a hash of each token is kept.
CREATE TABLE phone (
    id TEXT PRIMARY KEY,
    token BLOB NOT NULL UNIQUE,
    record TEXT NOT NULL
) STRICT;

-- Files on their way to or from a phone. Removing a phone removes its row, not the files.
CREATE TABLE exchange (
    id TEXT PRIMARY KEY,
    phone TEXT NOT NULL REFERENCES phone (id) ON DELETE CASCADE,
    added INTEGER NOT NULL,
    record TEXT NOT NULL
) STRICT;
CREATE INDEX exchange_phone ON exchange (phone);
