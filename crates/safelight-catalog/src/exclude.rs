//! Folders left out of the library (app caches, exports...): scans skip them and
//! their subfolders, and excluding one forgets the photos that only live there. Files
//! on disk are never touched; including the folder again and rescanning brings them
//! back (without their edits).

use std::path::{Path, PathBuf};

use rusqlite::params;

use crate::{Catalog, Result, now, remove_previews};

/// `path` canonical (like roots) when it exists, without a trailing slash: as stored.
fn normalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(key(path)))
}

fn key(path: &Path) -> String {
    let s = path.to_string_lossy();
    let t = s.trim_end_matches(['/', '\\']);
    if t.is_empty() {
        s.into_owned()
    } else {
        t.to_owned()
    }
}

/// Whether `path` is `excluded` or inside it.
pub(crate) fn is_under(path: &Path, excluded: &[PathBuf]) -> bool {
    excluded.iter().any(|e| path.starts_with(e))
}

/// What excluding a folder would remove.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExclusionImpact {
    pub photos: u64,
    /// Of those, how many have edits (which would be lost).
    pub edited: u64,
}

impl Catalog {
    /// The excluded folders (absolute paths).
    pub fn excluded_folders(&self) -> Result<Vec<PathBuf>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM excluded_folders ORDER BY path")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok()).map(PathBuf::from).collect())
    }

    /// The excluded folders at or under `root` (as recorded), relative to it and
    /// `/`-separated; `""` when `root` itself is excluded. For roots on other
    /// computers, whose paths mean nothing here.
    pub fn exclusions_in(&self, root: &Path) -> Result<Vec<String>> {
        let root = key(root);
        Ok(self
            .excluded_folders()?
            .iter()
            .filter_map(|e| {
                let rest = e.to_str()?.strip_prefix(root.as_str())?;
                if rest.is_empty() {
                    Some(String::new())
                } else {
                    Some(rest.strip_prefix(['/', '\\'])?.replace('\\', "/"))
                }
            })
            .collect())
    }

    /// Catalog folders at or under `path`.
    fn folders_under(&self, path: &Path) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT d.id, r.path, d.rel_path FROM folders d JOIN roots r ON r.id = d.root_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        Ok(rows
            .filter_map(|r| r.ok())
            .filter(|(_, root, rel)| {
                let abs = if rel.is_empty() {
                    PathBuf::from(root)
                } else {
                    Path::new(root).join(rel)
                };
                abs.starts_with(path)
            })
            .map(|(id, _, _)| id)
            .collect())
    }

    /// Photos only in `folders` (they'd be forgotten without them).
    fn photos_only_in(&self, folders: &[i64]) -> Result<Vec<(i64, bool)>> {
        if folders.is_empty() {
            return Ok(Vec::new());
        }
        let list = folders
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT p.id, EXISTS (SELECT 1 FROM develop v WHERE v.photo_id = p.id)
             FROM photos p
             WHERE EXISTS (SELECT 1 FROM files f WHERE f.photo_id = p.id AND f.folder_id IN ({list}))
               AND NOT EXISTS (SELECT 1 FROM files f WHERE f.photo_id = p.id AND f.folder_id NOT IN ({list}))"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// What [`Self::exclude_folder`] would remove.
    pub fn exclusion_impact(&self, path: &Path) -> Result<ExclusionImpact> {
        let path = &normalize(path);
        let photos = self.photos_only_in(&self.folders_under(path)?)?;
        Ok(ExclusionImpact {
            photos: photos.len() as u64,
            edited: photos.iter().filter(|(_, e)| *e).count() as u64,
        })
    }

    /// Leave `path` (and everything under it) out of the library from now on, and
    /// forget the photos that only live there. Returns how many were forgotten.
    pub fn exclude_folder(&mut self, path: &Path) -> Result<u64> {
        let path = &normalize(path);
        let folders = self.folders_under(path)?;
        let photos: Vec<i64> = self
            .photos_only_in(&folders)?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO excluded_folders (path, added_at) VALUES (?1, ?2)",
            params![key(path), now()],
        )?;
        for id in &folders {
            // (Their files go with them; photos with copies elsewhere keep those.)
            tx.execute("DELETE FROM folders WHERE id = ?1", [id])?;
        }
        for id in &photos {
            tx.execute("DELETE FROM photos WHERE id = ?1", [id])?;
            tx.execute("DELETE FROM photos_fts WHERE rowid = ?1", [id])?;
        }
        tx.commit()?;
        for id in &photos {
            remove_previews(&self.previews_dir, *id);
        }
        Ok(photos.len() as u64)
    }

    /// Stop excluding `path` (a rescan brings its photos in). Whether it was excluded.
    pub fn include_folder(&mut self, path: &Path) -> Result<bool> {
        let (canonical, given) = (key(&normalize(path)), key(path));
        Ok(self.conn.execute(
            "DELETE FROM excluded_folders WHERE path = ?1 OR path = ?2",
            [canonical, given],
        )? > 0)
    }
}

#[cfg(test)]
mod tests {
    use crate::test_util::write_jpeg;
    use crate::{Catalog, ScanOptions};

    #[test]
    fn excluded_folders_are_left_out_and_forgotten() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("Pictures");
        write_jpeg(&lib.join("keep.jpg"), 1);
        write_jpeg(&lib.join("cache/thumbs/a.jpg"), 2);
        write_jpeg(&lib.join("cache/b.jpg"), 3);
        // A copy of keep.jpg inside the cache: the photo stays (its other copy).
        write_jpeg(&lib.join("cache/keep-copy.jpg"), 1);
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&lib, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        assert_eq!(cat.stats().unwrap().photos, 3);
        let b = cat
            .photo_id_for_path(&lib.join("cache/b.jpg"))
            .unwrap()
            .unwrap();
        cat.set_develop(
            &[b],
            &safelight_pipeline::DevelopSettings {
                exposure: 1.0,
                ..Default::default()
            },
            None,
        )
        .unwrap();

        let cache = lib.join("cache");
        let impact = cat.exclusion_impact(&cache).unwrap();
        assert_eq!((impact.photos, impact.edited), (2, 1));
        assert_eq!(cat.exclude_folder(&cache).unwrap(), 2);
        assert_eq!(cat.stats().unwrap().photos, 1);
        assert_eq!(
            cat.excluded_folders().unwrap(),
            vec![cache.canonicalize().unwrap()]
        );
        // Rescans skip it; new photos there stay out.
        write_jpeg(&lib.join("cache/new.jpg"), 4);
        cat.scan(&lib, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        assert_eq!(cat.stats().unwrap().photos, 1);
        assert!(
            cat.photo_id_for_path(&lib.join("cache/new.jpg"))
                .unwrap()
                .is_none()
        );
        // Included again, a rescan brings them back.
        assert!(cat.include_folder(&lib.join("cache/")).unwrap());
        cat.scan(&lib, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        assert_eq!(cat.stats().unwrap().photos, 4);
    }

    #[test]
    fn exclusions_on_another_computer_are_relative_to_its_root() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        let root = cat
            .add_agent_root(7, r"C:\Users\ana\Pictures")
            .unwrap()
            .path;
        for p in [
            r"agent:7:C:\Users\ana\Pictures/2026/cache",
            r"agent:7:C:\Users\ana\Pictures2/other",
            r"agent:8:C:\Users\ana\Pictures/2025",
        ] {
            cat.exclude_folder(std::path::Path::new(p)).unwrap();
        }
        assert_eq!(cat.exclusions_in(&root).unwrap(), ["2026/cache"]);
        cat.exclude_folder(&root).unwrap();
        assert_eq!(cat.exclusions_in(&root).unwrap(), ["", "2026/cache"]);
        assert!(cat.include_folder(&root).unwrap());
    }
}
