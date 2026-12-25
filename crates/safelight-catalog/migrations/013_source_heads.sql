-- An imported file's size and the BLAKE3 of its first 256 KB: enough to recognize it on
-- the card or phone again without reading it all.
ALTER TABLE import_sources ADD COLUMN size INTEGER;
ALTER TABLE import_sources ADD COLUMN head BLOB;
CREATE INDEX import_sources_size ON import_sources (size);
CREATE INDEX files_size ON files (size);
