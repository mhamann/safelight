//! Per-photo develop settings (edits) with an append-only history.

use rusqlite::{OptionalExtension, params};
use safelight_core::PhotoId;
use safelight_pipeline::DevelopSettings;

use crate::{Catalog, CatalogError, Result, now};

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HistoryEntry {
    pub id: i64,
    pub label: Option<String>,
    pub created_at: String,
    pub settings: DevelopSettings,
}

fn parse(json: &str) -> Result<DevelopSettings> {
    serde_json::from_str(json)
        .map_err(|e| CatalogError::Invalid(format!("bad develop settings: {e}")))
}

impl Catalog {
    /// What a photo's pixels are derived from: the BLAKE3 content hash (hex) of its
    /// files and its EXIF orientation. Caches of decoded pixels (editing proxies) key on
    /// this, so they stay valid across moves and renames and die with content changes.
    pub fn pixel_source(&self, id: PhotoId) -> Result<(String, u16)> {
        self.conn
            .query_row(
                "SELECT f.hash, p.orientation FROM photos p JOIN files f ON f.photo_id = p.id
                 WHERE p.id = ?1 ORDER BY f.missing, f.id LIMIT 1",
                [id],
                |r| {
                    let hash: Vec<u8> = r.get(0)?;
                    let orientation: Option<u16> = r.get(1)?;
                    Ok((hash, orientation))
                },
            )
            .optional()?
            .map(|(hash, orientation)| {
                let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
                (hex, orientation.unwrap_or(1))
            })
            .ok_or_else(|| CatalogError::NotFound(format!("photo {id}")))
    }

    /// A photo's current edit (the default look if it has none).
    pub fn develop_settings(&self, id: PhotoId) -> Result<DevelopSettings> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT settings FROM develop WHERE photo_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        json.map(|j| parse(&j))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    /// Set the edit for each photo and record it in history. Default settings remove the
    /// edit (the photo goes back to "unedited"). Returns how many photos changed.
    /// Previews are *not* regenerated here; call [`Catalog::rebuild_previews`].
    pub fn set_develop(
        &mut self,
        ids: &[PhotoId],
        settings: &DevelopSettings,
        label: Option<&str>,
    ) -> Result<u64> {
        let json =
            serde_json::to_string(settings).map_err(|e| CatalogError::Invalid(e.to_string()))?;
        let tx = self.conn.transaction()?;
        let ts = now();
        let mut changed = 0;
        for id in ids {
            if !crate::photo_exists(&tx, *id)? {
                return Err(CatalogError::NotFound(format!("photo {id}")));
            }
            let current: Option<String> = tx
                .query_row(
                    "SELECT settings FROM develop WHERE photo_id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            let same = match &current {
                Some(c) => parse(c)? == *settings,
                None => settings.is_default(),
            };
            if same {
                continue;
            }
            if settings.is_default() {
                tx.execute("DELETE FROM develop WHERE photo_id = ?1", [id])?;
            } else {
                tx.execute(
                    "INSERT INTO develop (photo_id, settings, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT (photo_id) DO UPDATE SET settings = excluded.settings, updated_at = excluded.updated_at",
                    params![id, json, ts],
                )?;
            }
            tx.execute(
                "INSERT INTO develop_history (photo_id, settings, label, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![id, json, label, ts],
            )?;
            tx.execute(
                "UPDATE photos SET updated_at = ?2 WHERE id = ?1",
                params![id, ts],
            )?;
            changed += 1;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Newest first.
    pub fn develop_history(&self, id: PhotoId, limit: u32) -> Result<Vec<HistoryEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, label, created_at, settings FROM develop_history WHERE photo_id = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![id, limit], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (id, label, created_at, json) = row?;
            Ok(HistoryEntry {
                id,
                label,
                created_at,
                settings: parse(&json)?,
            })
        })
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::write_jpeg;

    #[test]
    fn edits_are_stored_with_history_and_reset_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        write_jpeg(&tmp.path().join("lib/a.jpg"), 1);
        write_jpeg(&tmp.path().join("lib/b.jpg"), 2);
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&tmp.path().join("lib"), &Default::default(), &mut |_| {})
            .unwrap();
        let ids: Vec<i64> = cat
            .query(&Default::default())
            .unwrap()
            .iter()
            .map(|p| p.id)
            .collect();

        assert!(cat.develop_settings(ids[0]).unwrap().is_default());
        let brighter = DevelopSettings {
            exposure: 0.7,
            shadows: 30.0,
            ..Default::default()
        };
        assert_eq!(
            cat.set_develop(&ids, &brighter, Some("Exposure")).unwrap(),
            2
        );
        assert_eq!(
            cat.set_develop(&ids, &brighter, None).unwrap(),
            0,
            "no-op edits aren't recorded"
        );
        assert_eq!(cat.develop_settings(ids[1]).unwrap(), brighter);
        assert!(
            cat.grid(&Default::default())
                .unwrap()
                .iter()
                .all(|g| g.edited)
        );

        cat.set_develop(&ids[..1], &DevelopSettings::default(), Some("Reset"))
            .unwrap();
        let grid = cat.grid(&Default::default()).unwrap();
        assert_eq!(grid.iter().filter(|g| g.edited).count(), 1);
        let history = cat.develop_history(ids[0], 10).unwrap();
        assert_eq!(
            history
                .iter()
                .map(|h| h.label.as_deref())
                .collect::<Vec<_>>(),
            [Some("Reset"), Some("Exposure")]
        );
        assert_eq!(history[1].settings, brighter);
        assert!(cat.set_develop(&[999_999], &brighter, None).is_err());
    }
}
