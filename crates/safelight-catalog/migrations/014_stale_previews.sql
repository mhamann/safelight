-- Photos whose previews are to be made again, because their default look changed. Here:
-- unedited raws, which now get their camera's profile and exposure (they were too dark).
-- The server works through them in the background.
CREATE TABLE stale_previews (
    photo_id INTEGER PRIMARY KEY REFERENCES photos(id) ON DELETE CASCADE
);
INSERT INTO stale_previews (photo_id)
SELECT id FROM photos
WHERE kind IN ('raw', 'dng') AND id NOT IN (SELECT photo_id FROM develop);
