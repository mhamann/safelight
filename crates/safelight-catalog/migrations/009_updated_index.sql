-- Finding what changed since a moment (another process's edits, pushed live).
CREATE INDEX photos_updated ON photos (updated_at);
