-- Files imported from cards/folders, keyed by the *source* file's hash. Needed because
-- converting to DNG on import gives the library file a different hash than the card
-- file, and re-importing the same card must still recognize everything.
CREATE TABLE import_sources (
    source_hash BLOB PRIMARY KEY,
    source_name TEXT NOT NULL,
    file_id     INTEGER REFERENCES files(id) ON DELETE SET NULL,
    imported_at TEXT NOT NULL
) WITHOUT ROWID;
