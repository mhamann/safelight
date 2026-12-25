-- Paired remote computers running `safelight agent`. Like sessions, only the BLAKE3
-- hash of an agent's token is stored.
CREATE TABLE agents (
    id           INTEGER PRIMARY KEY,
    name         TEXT NOT NULL,
    token_hash   BLOB NOT NULL UNIQUE,
    -- The account that paired it; what the agent does is done as this account.
    user_id      INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    platform     TEXT,
    version      TEXT,
    created_at   INTEGER NOT NULL,   -- unix seconds
    last_seen_at INTEGER
);
