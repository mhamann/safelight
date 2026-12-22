-- Named states of one photo's edit (Develop → Snapshots).
CREATE TABLE develop_snapshots (
    id         INTEGER PRIMARY KEY,
    photo_id   INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    settings   TEXT NOT NULL,              -- DevelopSettings as JSON
    created_at TEXT NOT NULL
);
CREATE INDEX develop_snapshots_photo ON develop_snapshots (photo_id);

-- Reusable looks: settings plus which groups of them to apply.
CREATE TABLE develop_presets (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE COLLATE NOCASE,
    settings   TEXT NOT NULL,              -- DevelopSettings as JSON
    groups     TEXT NOT NULL,              -- SettingGroups as JSON
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
