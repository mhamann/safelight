//! The Safelight catalog: a SQLite database describing photos that live in one or more
//! *root* folders (local disks or network shares), plus a cache of generated previews.
//!
//! Invariants:
//! - Originals are never written to. Everything Safelight produces lives next to the
//!   catalog database (`<catalog>.previews/`), never beside the photos.
//! - The database must live on a local disk. SQLite over SMB/NFS corrupts under load,
//!   which is also why Lightroom refuses network catalogs. Roots can be anywhere.
//! - A root that isn't reachable (unmounted share) is never treated as "all files deleted".

use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};

pub mod agents;
pub mod auth;
pub mod browse;
pub mod detect;
mod develop;
mod edit;
pub mod enhance;
mod exclude;
mod export;
mod fts;
pub mod hdr;
mod import;
mod lightroom;
pub mod lightroom_develop;
pub mod looks;
pub mod originals;
pub mod pano;
mod query;
mod scan;
pub mod xmp;

pub use develop::{HistoryEntry, Preset, PresetImportReport, Snapshot};
pub use exclude::ExclusionImpact;
pub use export::{ExportFormat, ExportOptions, Exported};
pub use import::{
    Head, ImportOptions, ImportReport, ImportStep, Survey, head_of, small_picture, survey,
};
pub use lightroom::{LightroomImportOptions, LightroomImportReport};
pub use safelight_core as core;
pub use scan::{
    FileSource, LocalFiles, RawPreviews, Reading, RebuildReport, ScanEvent, ScanOptions,
    ScanReport, below, list_files, listed_path, read_file, skips_folder,
};

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("folder is not reachable (unmounted or offline?): {0}")]
    RootUnavailable(PathBuf),
    #[error("{0}")]
    Invalid(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, CatalogError>;

const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/001_init.sql"),
    include_str!("../migrations/002_preview_rev.sql"),
    include_str!("../migrations/003_auth.sql"),
    include_str!("../migrations/004_import_sources.sql"),
    include_str!("../migrations/005_develop.sql"),
    include_str!("../migrations/006_snapshots_presets.sql"),
    include_str!("../migrations/007_excluded_folders.sql"),
    include_str!("../migrations/008_video_duration.sql"),
    include_str!("../migrations/009_updated_index.sql"),
    include_str!("../migrations/010_roles.sql"),
    include_str!("../migrations/011_agents.sql"),
    include_str!("../migrations/012_pending_sidecars.sql"),
    include_str!("../migrations/013_source_heads.sql"),
    include_str!("../migrations/014_stale_previews.sql"),
];

/// A top-level folder Safelight watches.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RootInfo {
    pub id: i64,
    /// On this computer; for a paired computer's folder, `agent:<id>:<path there>`
    /// (see [`agent_root`]).
    pub path: PathBuf,
    /// The paired computer the folder is on (`None`: this one).
    pub agent: Option<i64>,
    pub photo_count: u64,
    pub file_count: u64,
    pub missing_count: u64,
    pub last_scan_at: Option<String>,
    pub available: bool,
}

pub struct Catalog {
    conn: Connection,
    db_path: PathBuf,
    previews_dir: PathBuf,
}

impl Catalog {
    /// Open (creating if needed) the catalog at `db_path`.
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;",
        )?;
        migrate(&conn)?;
        let previews_dir = db_path.with_extension("previews");
        Ok(Self {
            conn,
            db_path,
            previews_dir,
        })
    }

    pub fn path(&self) -> &Path {
        &self.db_path
    }

    pub fn previews_dir(&self) -> &Path {
        &self.previews_dir
    }

    /// Where the preview for `photo_id` at size bucket `edge` lives (whether or not it exists).
    pub fn preview_path(&self, photo_id: i64, edge: u32) -> PathBuf {
        preview_path(&self.previews_dir, photo_id, edge)
    }

    /// The smallest generated preview at least `min_edge` wide, else the largest one.
    pub fn best_preview(&self, photo_id: i64, min_edge: u32) -> Option<PathBuf> {
        let dir = self.preview_path(photo_id, 0).parent()?.to_path_buf();
        let prefix = format!("{photo_id}-");
        let mut sizes: Vec<u32> = fs::read_dir(dir)
            .ok()?
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                name.strip_prefix(&prefix)?
                    .strip_suffix(".jpg")?
                    .parse()
                    .ok()
            })
            .collect();
        sizes.sort_unstable();
        let pick = sizes
            .iter()
            .copied()
            .find(|&s| s >= min_edge)
            .or(sizes.last().copied())?;
        Some(self.preview_path(photo_id, pick))
    }

    /// Register a folder as a root. Nested roots are refused so no file is cataloged twice.
    pub fn add_root(&mut self, path: impl AsRef<Path>) -> Result<RootInfo> {
        let path = path.as_ref();
        if !path.is_dir() {
            return Err(CatalogError::RootUnavailable(path.to_path_buf()));
        }
        let path = path.canonicalize()?;
        let path_str = path_to_str(&path)?;
        for root in self.roots()? {
            if root.path == path {
                return Ok(root);
            }
            if path.starts_with(&root.path) {
                return Err(CatalogError::Invalid(format!(
                    "{} is inside existing root {}; scan that root instead",
                    path.display(),
                    root.path.display()
                )));
            }
            if root.path.starts_with(&path) {
                return Err(CatalogError::Invalid(format!(
                    "{} contains existing root {}; remove that root first",
                    path.display(),
                    root.path.display()
                )));
            }
        }
        self.conn.execute(
            "INSERT INTO roots (path, added_at) VALUES (?1, ?2)",
            params![path_str, Utc::now().to_rfc3339()],
        )?;
        let id = self.conn.last_insert_rowid();
        self.root(id)?
            .ok_or_else(|| CatalogError::NotFound(format!("root {id}")))
    }

    /// Register a folder on paired computer `agent` (`path` as that computer spells
    /// it). Its photos are read there and cataloged here; nested roots are refused.
    pub fn add_agent_root(&mut self, agent: i64, path: &str) -> Result<RootInfo> {
        let path = path.trim_end_matches(['/', '\\']);
        if path.is_empty() {
            return Err(CatalogError::Invalid("no folder".into()));
        }
        let within = |inner: &str, outer: &str| {
            inner == outer
                || inner
                    .strip_prefix(outer)
                    .is_some_and(|rest| rest.starts_with(['/', '\\']))
        };
        for root in self.roots()? {
            let Some((_, there)) = root
                .path
                .to_str()
                .and_then(parse_agent_root)
                .filter(|(id, _)| *id == agent)
            else {
                continue;
            };
            if there == path {
                return Ok(root);
            }
            if within(path, &there) {
                return Err(CatalogError::Invalid(format!(
                    "{path} is inside {there}, already in the library"
                )));
            }
            if within(&there, path) {
                return Err(CatalogError::Invalid(format!(
                    "{path} contains {there}, already in the library; remove that first"
                )));
            }
        }
        self.conn.execute(
            "INSERT INTO roots (path, added_at) VALUES (?1, ?2)",
            params![agent_root(agent, path), Utc::now().to_rfc3339()],
        )?;
        let id = self.conn.last_insert_rowid();
        self.root(id)?
            .ok_or_else(|| CatalogError::NotFound(format!("root {id}")))
    }

    pub fn roots(&self) -> Result<Vec<RootInfo>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.id, r.path, r.last_scan_at,
                    (SELECT count(DISTINCT f.photo_id) FROM files f JOIN folders d ON d.id = f.folder_id WHERE d.root_id = r.id),
                    (SELECT count(*) FROM files f JOIN folders d ON d.id = f.folder_id WHERE d.root_id = r.id),
                    (SELECT count(*) FROM files f JOIN folders d ON d.id = f.folder_id WHERE d.root_id = r.id AND f.missing)
             FROM roots r ORDER BY r.path",
        )?;
        let rows = stmt.query_map([], |row| {
            let raw: String = row.get(1)?;
            let agent = parse_agent_root(&raw).map(|(id, _)| id);
            let path = PathBuf::from(raw);
            Ok(RootInfo {
                id: row.get(0)?,
                // (A paired computer's folders are reachable when it's connected,
                // which the server knows.)
                available: agent.is_none() && path.is_dir(),
                agent,
                path,
                last_scan_at: row.get(2)?,
                photo_count: row.get(3)?,
                file_count: row.get(4)?,
                missing_count: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn root(&self, id: i64) -> Result<Option<RootInfo>> {
        Ok(self.roots()?.into_iter().find(|r| r.id == id))
    }

    /// The root containing `path`, if any.
    pub fn root_for_path(&self, path: &Path) -> Result<Option<RootInfo>> {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        Ok(self
            .roots()?
            .into_iter()
            .find(|r| path.starts_with(&r.path)))
    }

    /// Forget a root and every photo that only lives there. Files on disk are untouched.
    pub fn remove_root(&mut self, id: i64) -> Result<u64> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM roots WHERE id = ?1", [id])?;
        let orphans: Vec<i64> = tx
            .prepare("SELECT id FROM photos WHERE NOT EXISTS (SELECT 1 FROM files WHERE files.photo_id = photos.id)")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in &orphans {
            tx.execute("DELETE FROM photos WHERE id = ?1", [id])?;
            tx.execute("DELETE FROM photos_fts WHERE rowid = ?1", [id])?;
        }
        tx.commit()?;
        for id in &orphans {
            remove_previews(&self.previews_dir, *id);
        }
        Ok(orphans.len() as u64)
    }

    /// Catalog-wide counts.
    pub fn stats(&self) -> Result<CatalogStats> {
        Ok(self.conn.query_row(
            "SELECT (SELECT count(*) FROM photos),
                    (SELECT count(*) FROM files),
                    (SELECT count(*) FROM files WHERE missing),
                    (SELECT ifnull(sum(size), 0) FROM files),
                    (SELECT count(*) FROM (SELECT photo_id FROM files GROUP BY photo_id HAVING count(*) > 1)),
                    (SELECT count(*) FROM photos WHERE flag = 1),
                    (SELECT count(*) FROM photos WHERE rating > 0),
                    (SELECT count(*) FROM keywords),
                    (SELECT count(*) FROM collections WHERE kind != 'group'),
                    (SELECT min(capture_time) FROM photos),
                    (SELECT max(capture_time) FROM photos)",
            [],
            |r| {
                Ok(CatalogStats {
                    photos: r.get(0)?,
                    files: r.get(1)?,
                    missing_files: r.get(2)?,
                    total_bytes: r.get(3)?,
                    photos_with_copies: r.get(4)?,
                    picks: r.get(5)?,
                    rated: r.get(6)?,
                    keywords: r.get(7)?,
                    collections: r.get(8)?,
                    earliest_capture: r.get(9)?,
                    latest_capture: r.get(10)?,
                })
            },
        )?)
    }

    /// Run SQLite's integrity check and rebuild the full-text index.
    pub fn maintain(&mut self) -> Result<String> {
        let check: String = self
            .conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        fts::rebuild_all(&self.conn)?;
        self.conn
            .execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(check)
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CatalogStats {
    pub photos: u64,
    pub files: u64,
    pub missing_files: u64,
    pub total_bytes: u64,
    pub photos_with_copies: u64,
    pub picks: u64,
    pub rated: u64,
    pub keywords: u64,
    pub collections: u64,
    pub earliest_capture: Option<String>,
    pub latest_capture: Option<String>,
}

fn migrate(conn: &Connection) -> Result<()> {
    let version: usize = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > MIGRATIONS.len() {
        return Err(CatalogError::Invalid(format!(
            "catalog schema v{version} is newer than this Safelight (v{}); upgrade Safelight",
            MIGRATIONS.len()
        )));
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(version) {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", i + 1)?;
        tx.commit()?;
    }
    Ok(())
}

/// Where the preview for `photo_id` at size bucket `edge` lives under `dir`.
pub fn preview_path(dir: &Path, photo_id: i64, edge: u32) -> PathBuf {
    dir.join(format!("{:04}", photo_id / 1000))
        .join(format!("{photo_id}-{edge}.jpg"))
}

pub(crate) fn remove_previews(dir: &Path, photo_id: i64) {
    let Some(bucket) = preview_path(dir, photo_id, 0)
        .parent()
        .map(Path::to_path_buf)
    else {
        return;
    };
    let prefix = format!("{photo_id}-");
    if let Ok(entries) = fs::read_dir(bucket) {
        for e in entries.flatten() {
            if e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(&prefix))
            {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

/// How a folder on paired computer `agent` is recorded as a root.
pub fn agent_root(agent: i64, path: &str) -> String {
    format!("agent:{agent}:{path}")
}

/// `(agent, path there)` for a root recorded by [`agent_root`].
pub fn parse_agent_root(root: &str) -> Option<(i64, String)> {
    let rest = root.strip_prefix("agent:")?;
    let (id, path) = rest.split_once(':')?;
    Some((id.parse().ok()?, path.to_owned()))
}

pub(crate) fn path_to_str(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| {
        CatalogError::Invalid(format!("path is not valid UTF-8: {}", path.display()))
    })
}

/// Absolute path of a file row, from its parts.
pub(crate) fn join_file_path(root: &str, rel_dir: &str, name: &str) -> PathBuf {
    let mut p = PathBuf::from(root);
    if !rel_dir.is_empty() {
        p.push(rel_dir);
    }
    p.push(name);
    p
}

impl Catalog {
    /// SQLite's `data_version`: changes whenever another connection (another
    /// process, or another connection of this one) commits.
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    /// Photos changed after `since` (a timestamp this returned before; `None`: just
    /// the newest timestamp), and the newest change.
    pub fn changed_since(
        &self,
        since: Option<&str>,
    ) -> Result<(Vec<safelight_core::PhotoId>, Option<String>)> {
        let newest: Option<String> =
            self.conn
                .query_row("SELECT max(updated_at) FROM photos", [], |r| r.get(0))?;
        let Some(since) = since else {
            return Ok((Vec::new(), newest));
        };
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM photos WHERE updated_at > ?1 LIMIT 5000")?;
        let ids = stmt
            .query_map([since], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok((ids, newest))
    }

    /// Changes whenever the library's structure does (photos added or removed,
    /// keywords, collections, folders, exclusions): a cheap fingerprint.
    pub fn structure_signature(&self) -> Result<String> {
        Ok(self.conn.query_row(
            "SELECT (SELECT count(*) FROM photos) || '/' || (SELECT ifnull(max(id), 0) FROM photos)
                 || '/' || (SELECT count(*) FROM photo_keywords) || '/' || (SELECT count(*) FROM keywords)
                 || '/' || (SELECT count(*) FROM collections) || '/' || (SELECT count(*) FROM collection_photos)
                 || '/' || (SELECT ifnull(max(id), 0) FROM collections) || '/' || (SELECT count(*) FROM folders)
                 || '/' || (SELECT count(*) FROM excluded_folders) || '/' || (SELECT count(*) FROM files WHERE missing)",
            [],
            |r| r.get(0),
        )?)
    }
}

pub(crate) fn now() -> String {
    Utc::now().to_rfc3339()
}

pub(crate) fn photo_exists(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn
        .query_row("SELECT 1 FROM photos WHERE id = ?1", [id], |_| Ok(()))
        .optional()?
        .is_some())
}

#[cfg(test)]
pub(crate) mod test_util {
    use std::io::Cursor;
    use std::path::Path;

    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};

    /// Write a small JPEG whose pixels (and therefore hash) depend on `seed`.
    pub fn write_jpeg(path: &Path, seed: u8) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let img = RgbImage::from_fn(96, 64, |x, y| {
            Rgb([seed, (x as u8).wrapping_mul(seed), y as u8])
        });
        let mut buf = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut buf), ImageFormat::Jpeg)
            .unwrap();
        std::fs::write(path, buf).unwrap();
    }
}
