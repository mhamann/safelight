//! Paired remote computers (`safelight agent`). Token generation and the connection
//! itself live in the server crate; this module only persists them.

use rusqlite::{OptionalExtension, params};

use crate::{Catalog, Result};

/// A paired agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRecord {
    pub id: i64,
    pub name: String,
    /// The account that paired it (the agent acts as this account).
    pub user_id: i64,
    pub platform: Option<String>,
    pub version: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

const COLUMNS: &str = "id, name, user_id, platform, version, created_at, last_seen_at";

fn record(r: &rusqlite::Row) -> rusqlite::Result<AgentRecord> {
    Ok(AgentRecord {
        id: r.get(0)?,
        name: r.get(1)?,
        user_id: r.get(2)?,
        platform: r.get(3)?,
        version: r.get(4)?,
        created_at: r.get(5)?,
        last_seen_at: r.get(6)?,
    })
}

impl Catalog {
    pub fn create_agent(
        &mut self,
        name: &str,
        token_hash: &[u8; 32],
        user_id: i64,
        platform: Option<&str>,
        version: Option<&str>,
    ) -> Result<i64> {
        let name: String = name.trim().chars().take(64).collect();
        self.conn.execute(
            "INSERT INTO agents (name, token_hash, user_id, platform, version, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                name,
                &token_hash[..],
                user_id,
                platform,
                version,
                now_secs()
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// The agent a token belongs to (if its account still exists).
    pub fn agent_by_token(&self, token_hash: &[u8; 32]) -> Result<Option<AgentRecord>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM agents WHERE token_hash = ?1"),
                [&token_hash[..]],
                record,
            )
            .optional()?)
    }

    pub fn agents(&self) -> Result<Vec<AgentRecord>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM agents ORDER BY name COLLATE NOCASE, id"
        ))?;
        let rows = stmt
            .query_map([], record)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Note that an agent connected (with what it runs now).
    pub fn agent_seen(&mut self, id: i64, platform: &str, version: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE agents SET platform = ?2, version = ?3, last_seen_at = ?4 WHERE id = ?1",
            params![id, platform, version, now_secs()],
        )?;
        Ok(())
    }

    pub fn rename_agent(&mut self, id: i64, name: &str) -> Result<bool> {
        let name: String = name.trim().chars().take(64).collect();
        Ok(self.conn.execute(
            "UPDATE agents SET name = ?2 WHERE id = ?1",
            params![id, name],
        )? > 0)
    }

    /// Unpair: its token stops working.
    pub fn delete_agent(&mut self, id: i64) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM agents WHERE id = ?1", [id])?
            > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_find_touch_and_forget() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        let user = cat.create_user("ana", "x").unwrap();
        let hash = [7u8; 32];
        let id = cat
            .create_agent("  Studio PC ", &hash, user, Some("windows"), Some("0.1.0"))
            .unwrap();
        let found = cat.agent_by_token(&hash).unwrap().unwrap();
        assert_eq!((found.id, found.name.as_str()), (id, "Studio PC"));
        assert_eq!(found.last_seen_at, None);
        assert!(cat.agent_by_token(&[8u8; 32]).unwrap().is_none());

        cat.agent_seen(id, "macos", "0.2.0").unwrap();
        let seen = &cat.agents().unwrap()[0];
        assert_eq!(seen.platform.as_deref(), Some("macos"));
        assert!(seen.last_seen_at.is_some());

        assert!(cat.rename_agent(id, "Laptop").unwrap());
        assert_eq!(cat.agents().unwrap()[0].name, "Laptop");
        assert!(cat.delete_agent(id).unwrap());
        assert!(cat.agent_by_token(&hash).unwrap().is_none());

        // Deleting the account that paired it unpairs it too.
        let id2 = cat.create_agent("B", &[9u8; 32], user, None, None).unwrap();
        assert!(id2 > 0);
        cat.delete_user("ana").unwrap();
        assert!(cat.agents().unwrap().is_empty());
    }
}
