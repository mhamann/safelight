-- Bumped whenever a photo's previews are regenerated, so clients can cache preview URLs
-- (`/preview/{id}/{edge}?r={rev}`) forever.
ALTER TABLE photos ADD COLUMN preview_rev INTEGER NOT NULL DEFAULT 0;
