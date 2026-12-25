-- XMP sidecars to write beside photos kept on paired computers, once those are
-- connected. `generation` goes up when a photo changes again meanwhile, so a write
-- of the older state doesn't take the newer one off the list.
CREATE TABLE pending_sidecars (
    photo_id   INTEGER PRIMARY KEY REFERENCES photos(id) ON DELETE CASCADE,
    generation INTEGER NOT NULL DEFAULT 1
);
