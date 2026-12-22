-- Edits. `develop` holds each edited photo's current settings (JSON DevelopSettings);
-- photos without a row use the default look. `develop_history` is append-only, so any
-- earlier state can be restored.
CREATE TABLE develop (
    photo_id   INTEGER PRIMARY KEY REFERENCES photos(id) ON DELETE CASCADE,
    settings   TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE develop_history (
    id         INTEGER PRIMARY KEY,
    photo_id   INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
    settings   TEXT NOT NULL,
    label      TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX develop_history_photo ON develop_history (photo_id, id);
