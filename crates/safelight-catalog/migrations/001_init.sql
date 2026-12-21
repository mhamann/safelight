-- Safelight catalog schema v1.
--
-- Model: a *photo* is one image (ratings, keywords and edits attach here); a *file* is
-- one place that image lives on disk. Two identical files (same BLAKE3 hash) are one
-- photo with two files, so copies across folders or computers never split the metadata.

CREATE TABLE roots (
    id           INTEGER PRIMARY KEY,
    path         TEXT NOT NULL UNIQUE,     -- absolute, canonical
    added_at     TEXT NOT NULL,
    last_scan_at TEXT
);

CREATE TABLE folders (
    id       INTEGER PRIMARY KEY,
    root_id  INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    rel_path TEXT NOT NULL,                -- '' for the root itself, '/'-separated
    UNIQUE (root_id, rel_path)
);

CREATE TABLE photos (
    id             INTEGER PRIMARY KEY,
    kind           TEXT NOT NULL,
    width          INTEGER,
    height         INTEGER,
    orientation    INTEGER,
    capture_time   TEXT,                   -- camera-local clock
    capture_offset TEXT,
    camera_make    TEXT,
    camera_model   TEXT,
    camera_serial  TEXT,
    lens           TEXT,
    focal_length   REAL,
    aperture       REAL,
    exposure_time  REAL,
    iso            INTEGER,
    exposure_bias  REAL,
    gps_lat        REAL,
    gps_lon        REAL,
    artist         TEXT,
    copyright      TEXT,
    rating         INTEGER NOT NULL DEFAULT 0 CHECK (rating BETWEEN 0 AND 5),
    flag           INTEGER NOT NULL DEFAULT 0 CHECK (flag IN (-1, 0, 1)),
    color_label    TEXT,
    title          TEXT,
    caption        TEXT,
    preview_edge   INTEGER,                -- long edge of the largest generated preview
    imported_at    TEXT NOT NULL,
    updated_at     TEXT NOT NULL
);
CREATE INDEX photos_capture_time ON photos (capture_time);
CREATE INDEX photos_rating ON photos (rating);

CREATE TABLE files (
    id        INTEGER PRIMARY KEY,
    photo_id  INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
    folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    name      TEXT NOT NULL,
    size      INTEGER NOT NULL,
    mtime_ns  INTEGER NOT NULL,
    hash      BLOB NOT NULL,               -- BLAKE3 of the whole file
    missing   INTEGER NOT NULL DEFAULT 0,
    UNIQUE (folder_id, name)
);
CREATE INDEX files_hash ON files (hash);
CREATE INDEX files_photo ON files (photo_id);

CREATE TABLE keywords (
    id        INTEGER PRIMARY KEY,
    parent_id INTEGER REFERENCES keywords(id) ON DELETE CASCADE,
    name      TEXT NOT NULL COLLATE NOCASE
);
CREATE UNIQUE INDEX keywords_unique ON keywords (ifnull(parent_id, 0), name);

CREATE TABLE photo_keywords (
    photo_id   INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
    keyword_id INTEGER NOT NULL REFERENCES keywords(id) ON DELETE CASCADE,
    PRIMARY KEY (photo_id, keyword_id)
) WITHOUT ROWID;
CREATE INDEX photo_keywords_keyword ON photo_keywords (keyword_id);

CREATE TABLE collections (
    id         INTEGER PRIMARY KEY,
    parent_id  INTEGER REFERENCES collections(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    kind       TEXT NOT NULL CHECK (kind IN ('manual', 'group', 'smart')),
    query      TEXT,                       -- JSON PhotoFilter for smart collections
    created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX collections_unique ON collections (ifnull(parent_id, 0), name);

CREATE TABLE collection_photos (
    collection_id INTEGER NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    photo_id      INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
    position      INTEGER,
    PRIMARY KEY (collection_id, photo_id)
) WITHOUT ROWID;
CREATE INDEX collection_photos_photo ON collection_photos (photo_id);

-- Full-text search; rowid = photos.id. Maintained by the catalog code (see fts.rs).
CREATE VIRTUAL TABLE photos_fts USING fts5 (body, tokenize = 'unicode61 remove_diacritics 2');
