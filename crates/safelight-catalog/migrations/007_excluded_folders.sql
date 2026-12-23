-- Folders left out of the library (and their subfolders): scans skip them.
CREATE TABLE excluded_folders (
    path     TEXT PRIMARY KEY,             -- absolute
    added_at TEXT NOT NULL
);
