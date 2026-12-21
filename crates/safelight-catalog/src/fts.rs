//! Full-text index. Each photo gets one document combining everything a person might type
//! into a search box: file and folder names, camera, lens, keywords, caption, and the
//! capture date spelled several ways ("2025-12-25", "december 2025", "christmas" via
//! keywords).

use chrono::{Datelike, NaiveDateTime};
use rusqlite::{Connection, OptionalExtension};

use crate::Result;

pub(crate) fn refresh(conn: &Connection, photo_id: i64) -> Result<()> {
    conn.execute("DELETE FROM photos_fts WHERE rowid = ?1", [photo_id])?;
    let Some(body) = document(conn, photo_id)? else {
        return Ok(());
    };
    conn.execute(
        "INSERT INTO photos_fts (rowid, body) VALUES (?1, ?2)",
        rusqlite::params![photo_id, body],
    )?;
    Ok(())
}

pub(crate) fn rebuild_all(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM photos_fts", [])?;
    let ids: Vec<i64> = tx
        .prepare("SELECT id FROM photos")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in ids {
        refresh(&tx, id)?;
    }
    tx.commit()?;
    Ok(())
}

fn document(conn: &Connection, photo_id: i64) -> Result<Option<String>> {
    let row = conn
        .query_row(
            "SELECT capture_time, camera_make, camera_model, lens, title, caption, kind FROM photos WHERE id = ?1",
            [photo_id],
            |r| {
                Ok((
                    r.get::<_, Option<NaiveDateTime>>(0)?,
                    [
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                    ],
                ))
            },
        )
        .optional()?;
    let Some((capture, texts)) = row else {
        return Ok(None);
    };

    let mut parts: Vec<String> = texts.into_iter().flatten().collect();
    if let Some(t) = capture {
        parts.push(t.format("%Y-%m-%d %B %A").to_string());
        parts.push(season(t.month()).to_string());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT d.rel_path, f.name FROM files f JOIN folders d ON d.id = f.folder_id WHERE f.photo_id = ?1",
    )?;
    for row in stmt.query_map([photo_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (dir, name) = row?;
        parts.push(dir);
        parts.push(name);
    }
    // Keywords plus their ancestors, so "family" finds photos tagged "family/charlotte".
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE k(id, name, parent_id) AS (
             SELECT kw.id, kw.name, kw.parent_id FROM photo_keywords pk JOIN keywords kw ON kw.id = pk.keyword_id
             WHERE pk.photo_id = ?1
             UNION SELECT p.id, p.name, p.parent_id FROM keywords p JOIN k ON k.parent_id = p.id)
         SELECT DISTINCT name FROM k",
    )?;
    for name in stmt.query_map([photo_id], |r| r.get::<_, String>(0))? {
        parts.push(name?);
    }
    let mut stmt = conn.prepare_cached(
        "SELECT c.name FROM collection_photos cp JOIN collections c ON c.id = cp.collection_id WHERE cp.photo_id = ?1",
    )?;
    for name in stmt.query_map([photo_id], |r| r.get::<_, String>(0))? {
        parts.push(name?);
    }
    Ok(Some(parts.join(" ")))
}

fn season(month: u32) -> &'static str {
    match month {
        12 | 1 | 2 => "winter",
        3..=5 => "spring",
        6..=8 => "summer",
        _ => "fall autumn",
    }
}

/// Turn free text into a safe FTS5 query: every word must match, as a prefix.
/// `IMG_61` → `"IMG_61"*`, so punctuation can't be interpreted as FTS syntax.
pub(crate) fn match_expression(input: &str) -> Option<String> {
    let terms: Vec<String> = input
        .split_whitespace()
        .map(|t| t.replace('"', ""))
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .map(|t| format!("\"{t}\"*"))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_expression_quotes_terms() {
        assert_eq!(
            match_expression("IMG_6121").as_deref(),
            Some("\"IMG_6121\"*")
        );
        assert_eq!(
            match_expression("december  2025").as_deref(),
            Some("\"december\"* \"2025\"*")
        );
        assert_eq!(
            match_expression("a\"b OR").as_deref(),
            Some("\"ab\"* \"OR\"*")
        );
        assert_eq!(match_expression("  -- ").as_deref(), None);
    }
}
