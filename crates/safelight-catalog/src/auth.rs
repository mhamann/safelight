//! Account and session storage. Password hashing and token generation live in the
//! server crate; this module only persists their outputs.

use rusqlite::{OptionalExtension, params};

use crate::{Catalog, CatalogError, Result};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UserInfo {
    pub id: i64,
    pub username: String,
    /// Unix seconds.
    pub created_at: i64,
    pub active_sessions: u64,
    /// View-only.
    pub viewer: bool,
}

/// A valid (unexpired) session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub user_id: i64,
    pub username: String,
    /// Unix seconds.
    pub expires_at: i64,
    /// The account can look but not change anything.
    pub viewer: bool,
}

/// One signed-in device of an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub token_hash: [u8; 32],
    pub user_agent: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
    pub last_seen_at: i64,
}

/// What login needs to check a password.
#[derive(Debug, Clone)]
pub struct Credentials {
    pub user_id: i64,
    /// Canonical spelling (usernames are case-insensitive).
    pub username: String,
    pub password_hash: String,
}

/// 1–64 characters: letters, digits, `.`, `_`, `-`, `@`.
pub fn validate_username(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'));
    if ok {
        Ok(())
    } else {
        Err(CatalogError::Invalid(
            "usernames are 1-64 characters: letters, digits, '.', '_', '-', '@'".into(),
        ))
    }
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Catalog {
    pub fn user_count(&self) -> Result<u64> {
        Ok(self
            .conn
            .query_row("SELECT count(*) FROM users", [], |r| r.get(0))?)
    }

    pub fn create_user(&mut self, username: &str, password_hash: &str) -> Result<i64> {
        validate_username(username)?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO users (username, password_hash, created_at) VALUES (?1, ?2, ?3)",
            params![username, password_hash, now_secs()],
        )?;
        if inserted == 0 {
            return Err(CatalogError::Invalid(format!(
                "user {username:?} already exists"
            )));
        }
        Ok(self.conn.last_insert_rowid())
    }

    pub fn credentials(&self, username: &str) -> Result<Option<Credentials>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, username, password_hash FROM users WHERE username = ?1",
                [username],
                |r| {
                    Ok(Credentials {
                        user_id: r.get(0)?,
                        username: r.get(1)?,
                        password_hash: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn users(&self) -> Result<Vec<UserInfo>> {
        let now = now_secs();
        let mut stmt = self.conn.prepare(
            "SELECT u.id, u.username, u.created_at,
                    (SELECT count(*) FROM sessions s WHERE s.user_id = u.id AND s.expires_at > ?1),
                    u.role = 'viewer'
             FROM users u ORDER BY u.username",
        )?;
        let rows = stmt.query_map([now], |r| {
            Ok(UserInfo {
                id: r.get(0)?,
                username: r.get(1)?,
                created_at: r.get(2)?,
                active_sessions: r.get(3)?,
                viewer: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Remove a user and all their sessions. Returns false if no such user.
    pub fn delete_user(&mut self, username: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM users WHERE username = ?1", [username])?
            > 0)
    }

    /// Change a password and sign the user out everywhere.
    pub fn set_password(&mut self, username: &str, password_hash: &str) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE users SET password_hash = ?2 WHERE username = ?1",
            params![username, password_hash],
        )?;
        tx.execute(
            "DELETE FROM sessions WHERE user_id = (SELECT id FROM users WHERE username = ?1)",
            [username],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn create_session(
        &mut self,
        token_hash: &[u8; 32],
        user_id: i64,
        expires_at: i64,
        user_agent: Option<&str>,
    ) -> Result<()> {
        let now = now_secs();
        self.conn.execute(
            "INSERT INTO sessions (token_hash, user_id, created_at, expires_at, last_seen_at, user_agent)
             VALUES (?1, ?2, ?3, ?4, ?3, ?5)",
            params![&token_hash[..], user_id, now, expires_at, user_agent.map(|u| &u[..u.len().min(256)])],
        )?;
        Ok(())
    }

    /// The session for a token hash, if it exists and hasn't expired.
    pub fn session(&self, token_hash: &[u8; 32]) -> Result<Option<SessionInfo>> {
        Ok(self
            .conn
            .query_row(
                "SELECT s.user_id, u.username, s.expires_at, u.role = 'viewer' FROM sessions s JOIN users u ON u.id = s.user_id
                 WHERE s.token_hash = ?1 AND s.expires_at > ?2",
                params![&token_hash[..], now_secs()],
                |r| Ok(SessionInfo { user_id: r.get(0)?, username: r.get(1)?, expires_at: r.get(2)?, viewer: r.get(3)? }),
            )
            .optional()?)
    }

    /// Slide a session's expiry forward.
    pub fn extend_session(&mut self, token_hash: &[u8; 32], expires_at: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET expires_at = ?2, last_seen_at = ?3 WHERE token_hash = ?1",
            params![&token_hash[..], expires_at, now_secs()],
        )?;
        Ok(())
    }

    pub fn delete_session(&mut self, token_hash: &[u8; 32]) -> Result<()> {
        self.conn.execute(
            "DELETE FROM sessions WHERE token_hash = ?1",
            [&token_hash[..]],
        )?;
        Ok(())
    }

    /// Make an account view-only, or able to edit again. False if no such user.
    pub fn set_viewer(&mut self, username: &str, viewer: bool) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE users SET role = ?2 WHERE username = ?1",
            params![username, if viewer { "viewer" } else { "editor" }],
        )? > 0)
    }

    /// An account's signed-in devices (unexpired), most recently seen first.
    pub fn sessions_of(&self, user_id: i64) -> Result<Vec<SessionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT token_hash, user_agent, created_at, last_seen_at FROM sessions
             WHERE user_id = ?1 AND expires_at > ?2 ORDER BY last_seen_at DESC",
        )?;
        let rows = stmt.query_map(params![user_id, now_secs()], |r| {
            let hash: Vec<u8> = r.get(0)?;
            Ok(SessionRecord {
                token_hash: hash.try_into().unwrap_or([0; 32]),
                user_agent: r.get(1)?,
                created_at: r.get(2)?,
                last_seen_at: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Sign an account out everywhere except `keep`. Returns how many went.
    pub fn delete_other_sessions(&mut self, user_id: i64, keep: &[u8; 32]) -> Result<u64> {
        Ok(self.conn.execute(
            "DELETE FROM sessions WHERE user_id = ?1 AND token_hash != ?2",
            params![user_id, &keep[..]],
        )? as u64)
    }

    pub fn purge_expired_sessions(&mut self) -> Result<u64> {
        Ok(self
            .conn
            .execute("DELETE FROM sessions WHERE expires_at <= ?1", [now_secs()])?
            as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn users_and_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        assert_eq!(cat.user_count().unwrap(), 0);
        let id = cat.create_user("Matt", "hash1").unwrap();
        assert!(
            cat.create_user("matt", "x").is_err(),
            "usernames are case-insensitive"
        );
        assert!(cat.create_user("has space", "x").is_err());
        assert_eq!(cat.credentials("MATT").unwrap().unwrap().username, "Matt");

        let token = [7u8; 32];
        let future = now_secs() + 3600;
        cat.create_session(&token, id, future, Some("test"))
            .unwrap();
        assert_eq!(cat.session(&token).unwrap().unwrap().username, "Matt");
        assert_eq!(cat.users().unwrap()[0].active_sessions, 1);

        // Expired sessions don't validate and get purged.
        let old = [8u8; 32];
        cat.create_session(&old, id, now_secs() - 1, None).unwrap();
        assert!(cat.session(&old).unwrap().is_none());
        assert_eq!(cat.purge_expired_sessions().unwrap(), 1);

        // Password change signs out everywhere.
        assert!(cat.set_password("matt", "hash2").unwrap());
        assert!(cat.session(&token).unwrap().is_none());
        assert_eq!(
            cat.credentials("matt").unwrap().unwrap().password_hash,
            "hash2"
        );

        cat.create_session(&token, id, future, None).unwrap();
        assert!(cat.delete_user("MATT").unwrap());
        assert!(
            cat.session(&token).unwrap().is_none(),
            "sessions cascade with the user"
        );
        assert!(!cat.delete_user("matt").unwrap());
    }
}
