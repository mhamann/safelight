//! Per-photo develop settings (edits) with an append-only history.

use rusqlite::{OptionalExtension, params};
use safelight_core::PhotoId;
use safelight_pipeline::{DevelopSettings, ProfileChoice, SettingGroups};

use crate::{Catalog, CatalogError, Result, now};

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HistoryEntry {
    pub id: i64,
    pub label: Option<String>,
    pub created_at: String,
    pub settings: DevelopSettings,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Snapshot {
    pub id: i64,
    pub name: String,
    pub created_at: String,
    pub settings: DevelopSettings,
}

/// What [`Catalog::import_presets`] did.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct PresetImportReport {
    pub imported: Vec<String>,
    pub skipped: Vec<String>,
    /// Lightroom adjustments the presets use that Safelight doesn't have.
    pub unsupported: std::collections::BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Preset {
    pub id: i64,
    pub name: String,
    pub settings: DevelopSettings,
    pub groups: SettingGroups,
}

pub(crate) fn to_json(settings: &DevelopSettings) -> Result<String> {
    serde_json::to_string(settings).map_err(|e| CatalogError::Invalid(e.to_string()))
}

fn parse(json: &str) -> Result<DevelopSettings> {
    let settings: DevelopSettings = serde_json::from_str(json)
        .map_err(|e| CatalogError::Invalid(format!("bad develop settings: {e}")))?;
    // Before process version 3 the default was Safelight's profile: "no edit" as saved
    // then (a reset, in history) is still no edit, not a choice of that profile.
    let neutral = !settings.brighter_base()
        && settings.profile == ProfileChoice::Safelight
        && DevelopSettings {
            profile: ProfileChoice::default(),
            ..settings.clone()
        }
        .is_default();
    Ok(if neutral {
        DevelopSettings::default()
    } else {
        settings
    })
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
    /// edit (the photo goes back to "unedited"). Returns the photos that changed.
    /// Previews are *not* regenerated here; call [`Catalog::rebuild_previews`].
    pub fn set_develop(
        &mut self,
        ids: &[PhotoId],
        settings: &DevelopSettings,
        label: Option<&str>,
    ) -> Result<Vec<PhotoId>> {
        self.update_develop(ids, label, |_| settings.clone())
    }

    /// Apply some groups of `settings` to each photo, keeping the rest of each photo's
    /// own edit (presets, sync). Recorded in history like any edit. Returns the photos
    /// that changed.
    pub fn apply_develop(
        &mut self,
        ids: &[PhotoId],
        settings: &DevelopSettings,
        groups: SettingGroups,
        label: Option<&str>,
    ) -> Result<Vec<PhotoId>> {
        self.update_develop(ids, label, |current| groups.apply(settings, current))
    }

    /// Replace each photo's edit with `edit(current)`, in one transaction.
    fn update_develop(
        &mut self,
        ids: &[PhotoId],
        label: Option<&str>,
        edit: impl Fn(&DevelopSettings) -> DevelopSettings,
    ) -> Result<Vec<PhotoId>> {
        let tx = self.conn.transaction()?;
        let ts = now();
        let mut changed = Vec::new();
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
            let current = current.map(|c| parse(&c)).transpose()?.unwrap_or_default();
            let settings = edit(&current);
            if settings == current {
                continue;
            }
            let json = to_json(&settings)?;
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
            changed.push(*id);
        }
        tx.commit()?;
        Ok(changed)
    }

    /// A photo's snapshots, oldest first.
    pub fn snapshots(&self, id: PhotoId) -> Result<Vec<Snapshot>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, created_at, settings FROM develop_snapshots WHERE photo_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (id, name, created_at, json) = row?;
            Ok(Snapshot {
                id,
                name,
                created_at,
                settings: parse(&json)?,
            })
        })
        .collect()
    }

    /// Save a named state of a photo's edit. Returns the snapshot id.
    pub fn save_snapshot(
        &mut self,
        id: PhotoId,
        name: &str,
        settings: &DevelopSettings,
    ) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() {
            return Err(CatalogError::Invalid("snapshot name is empty".into()));
        }
        if !crate::photo_exists(&self.conn, id)? {
            return Err(CatalogError::NotFound(format!("photo {id}")));
        }
        self.conn.execute(
            "INSERT INTO develop_snapshots (photo_id, name, settings, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![id, name, to_json(settings)?, now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Delete a snapshot; returns the photo it belonged to.
    pub fn delete_snapshot(&mut self, snapshot: i64) -> Result<PhotoId> {
        let photo: Option<PhotoId> = self
            .conn
            .query_row(
                "DELETE FROM develop_snapshots WHERE id = ?1 RETURNING photo_id",
                [snapshot],
                |r| r.get(0),
            )
            .optional()?;
        photo.ok_or_else(|| CatalogError::NotFound(format!("snapshot {snapshot}")))
    }

    /// All presets, by name.
    pub fn presets(&self) -> Result<Vec<Preset>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, settings, groups FROM develop_presets ORDER BY name")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (id, name, settings, groups) = row?;
            Ok(Preset {
                id,
                name,
                settings: parse(&settings)?,
                groups: serde_json::from_str(&groups)
                    .map_err(|e| CatalogError::Invalid(format!("bad preset groups: {e}")))?,
            })
        })
        .collect()
    }

    /// Create a preset, or replace the one with the same name (case-insensitive).
    pub fn save_preset(
        &mut self,
        name: &str,
        settings: &DevelopSettings,
        groups: SettingGroups,
    ) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() {
            return Err(CatalogError::Invalid("preset name is empty".into()));
        }
        if groups.is_empty() {
            return Err(CatalogError::Invalid(
                "a preset needs at least one group".into(),
            ));
        }
        let groups =
            serde_json::to_string(&groups).map_err(|e| CatalogError::Invalid(e.to_string()))?;
        let ts = now();
        Ok(self.conn.query_row(
            "INSERT INTO develop_presets (name, settings, groups, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT (name) DO UPDATE SET name = excluded.name, settings = excluded.settings,
                 groups = excluded.groups, updated_at = excluded.updated_at
             RETURNING id",
            params![name, to_json(settings)?, groups, ts],
            |r| r.get(0),
        )?)
    }

    /// Import Lightroom / Camera Raw presets (`(file name, XMP text)` pairs) as
    /// Safelight presets, named `Group: Name`. Presets with nothing Safelight can apply
    /// (e.g. only a B&W mixer) are skipped.
    pub fn import_presets(&mut self, files: &[(String, String)]) -> Result<PresetImportReport> {
        let mut report = PresetImportReport::default();
        for (file, xml) in files {
            let Some(p) = crate::lightroom_develop::parse_xmp_preset(xml) else {
                report.skipped.push(format!("{file}: not a preset"));
                continue;
            };
            crate::lightroom_develop::tally(&mut report.unsupported, &p.mapped.unsupported);
            if p.groups.is_empty() {
                report
                    .skipped
                    .push(format!("{}: nothing Safelight can apply", p.name));
                continue;
            }
            let name = match &p.group {
                Some(g) if !p.name.starts_with(g.as_str()) => format!("{g}: {}", p.name),
                _ => p.name.clone(),
            };
            self.save_preset(&name, &p.mapped.settings, p.groups)?;
            report.imported.push(name);
        }
        Ok(report)
    }

    pub fn delete_preset(&mut self, id: i64) -> Result<()> {
        match self
            .conn
            .execute("DELETE FROM develop_presets WHERE id = ?1", [id])?
        {
            0 => Err(CatalogError::NotFound(format!("preset {id}"))),
            _ => Ok(()),
        }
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
    fn no_edit_as_saved_before_version_3_is_still_no_edit() {
        // What a reset left in history when Safelight's profile was the default.
        let old = DevelopSettings {
            process: 2,
            profile: ProfileChoice::Safelight,
            ..Default::default()
        };
        assert_eq!(
            parse(&to_json(&old).unwrap()).unwrap(),
            DevelopSettings::default()
        );
        // An edit keeps its profile and version, and so does choosing the profile now.
        for kept in [
            DevelopSettings {
                exposure: 3.0,
                ..old.clone()
            },
            DevelopSettings { process: 3, ..old },
        ] {
            assert_eq!(parse(&to_json(&kept).unwrap()).unwrap(), kept);
        }
    }

    #[test]
    fn previews_noted_as_out_of_date_are_made_once() {
        let dir = tempfile::tempdir().unwrap();
        write_jpeg(&dir.path().join("pics/a.jpg"), 1);
        write_jpeg(&dir.path().join("pics/b.jpg"), 2);
        let mut cat = Catalog::open(dir.path().join("c.sqlite")).unwrap();
        cat.scan(&dir.path().join("pics"), &Default::default(), &mut |_| {})
            .unwrap();
        assert!(cat.stale_previews(0, 10).unwrap().is_empty());
        cat.conn
            .execute("INSERT INTO stale_previews SELECT id FROM photos", [])
            .unwrap();
        let ids = cat.stale_previews(0, 10).unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(cat.stale_previews(ids[0], 10).unwrap(), ids[1..]);
        cat.rebuild_previews(Some(&ids[..1]), &Default::default(), &mut |_, _| {})
            .unwrap();
        assert_eq!(cat.stale_previews(0, 10).unwrap(), ids[1..]);
    }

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
            cat.set_develop(&ids, &brighter, Some("Exposure"))
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            cat.set_develop(&ids, &brighter, None).unwrap().len(),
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

    #[test]
    fn presets_apply_their_groups_and_snapshots_belong_to_a_photo() {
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
        let own = DevelopSettings {
            exposure: 0.8,
            ..Default::default()
        };
        cat.set_develop(&ids[..1], &own, Some("Exposure")).unwrap();

        let look = DevelopSettings {
            exposure: -2.0,
            contrast: 35.0,
            saturation: -20.0,
            ..Default::default()
        };
        let preset = cat
            .save_preset("Punchy", &look, SettingGroups::default())
            .unwrap();
        // Same name (any case) replaces.
        let again = cat
            .save_preset("punchy", &look, SettingGroups::default())
            .unwrap();
        assert_eq!(preset, again);
        assert_eq!(cat.presets().unwrap().len(), 1);
        assert!(
            cat.save_preset("  ", &look, SettingGroups::default())
                .is_err()
        );

        let p = &cat.presets().unwrap()[0];
        assert_eq!(
            cat.apply_develop(&ids, &p.settings, p.groups, Some("Preset: Punchy"))
                .unwrap()
                .len(),
            2
        );
        let first = cat.develop_settings(ids[0]).unwrap();
        assert_eq!(first.exposure, 0.8, "each photo keeps its exposure");
        assert_eq!((first.contrast, first.saturation), (35.0, -20.0));
        assert_eq!(cat.develop_settings(ids[1]).unwrap().exposure, 0.0);
        assert_eq!(
            cat.develop_history(ids[0], 1).unwrap()[0].label.as_deref(),
            Some("Preset: Punchy")
        );
        cat.delete_preset(preset).unwrap();
        assert!(cat.delete_preset(preset).is_err());

        let snap = cat.save_snapshot(ids[0], "Before crop", &first).unwrap();
        cat.save_snapshot(ids[0], "Moody", &look).unwrap();
        let snaps = cat.snapshots(ids[0]).unwrap();
        assert_eq!(
            snaps.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["Before crop", "Moody"]
        );
        assert_eq!(snaps[0].settings, first);
        assert!(cat.snapshots(ids[1]).unwrap().is_empty());
        assert_eq!(cat.delete_snapshot(snap).unwrap(), ids[0]);
        assert_eq!(cat.snapshots(ids[0]).unwrap().len(), 1);
    }
}
