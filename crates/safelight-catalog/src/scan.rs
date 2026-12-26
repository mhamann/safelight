//! Scanning a root: discover files, read each new/changed one exactly once (hash +
//! metadata + preview from the same buffer), and reconcile with the catalog.
//!
//! Reconciliation rules for a file at a path the catalog hasn't seen:
//! - same hash as a cataloged file whose old path is gone → it **moved**; update the path,
//!   keep everything attached to the photo.
//! - same hash as a cataloged file that still exists → a **duplicate**; add the path as a
//!   second file of the same photo.
//! - otherwise → a **new** photo.
//!
//! Files that vanished are flagged `missing`, never deleted, because a network share
//! that's half-mounted looks exactly like a lot of deleted files.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension, params};
use safelight_core::{FileReading, ListedFile, MediaKind, PhotoMetadata};
use walkdir::{DirEntry, WalkDir};

use crate::{Catalog, CatalogError, Result, fts, join_file_path, now, path_to_str, preview_path};

#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Long-edge sizes of the JPEG previews to generate (grid thumbnail, loupe).
    pub preview_edges: Vec<u32>,
    pub jpeg_quality: u8,
    /// Re-read every file even if size and mtime are unchanged.
    pub force: bool,
    /// Where raw files' previews come from.
    pub raw_previews: RawPreviews,
}

/// Source of previews for raw files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum RawPreviews {
    /// The JPEG the camera or converter embedded. Fastest, and reflects edits made in
    /// other software when they updated it (e.g. Lightroom's DNG previews), but often
    /// small (Lightroom-converted DNGs embed only 1024 px).
    Embedded,
    /// Develop with Safelight when the embedded preview is smaller than the largest
    /// preview size; otherwise use the embedded one.
    #[default]
    WhenSmall,
    /// Always develop with Safelight (consistent look across cameras).
    Always,
}

impl std::str::FromStr for RawPreviews {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "embedded" => Ok(Self::Embedded),
            "when-small" | "auto" => Ok(Self::WhenSmall),
            "always" | "develop" => Ok(Self::Always),
            _ => Err(format!(
                "unknown preview source {s:?} (embedded, when-small, always)"
            )),
        }
    }
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            preview_edges: vec![512, 2048],
            jpeg_quality: 82,
            force: false,
            raw_previews: RawPreviews::default(),
        }
    }
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct ScanReport {
    pub root: PathBuf,
    pub files_seen: u64,
    pub unchanged: u64,
    pub added: u64,
    pub updated: u64,
    pub moved: u64,
    pub duplicates: u64,
    /// Previously missing files that are back at their old path.
    pub recovered: u64,
    /// Files newly flagged missing by this scan.
    pub missing: u64,
    pub bytes_read: u64,
    pub warnings: Vec<(PathBuf, String)>,
    pub failed: Vec<(PathBuf, String)>,
    pub elapsed_ms: u64,
}

pub enum ScanEvent<'a> {
    /// Discovery finished; `to_process` files need reading.
    Discovered {
        files: u64,
        to_process: u64,
    },
    Processed {
        path: &'a Path,
    },
}

/// Directories that are never photo libraries.
const IGNORED_DIRS: &[&str] = &[
    "@eaDir",
    "#recycle",
    "#snapshot",
    "$RECYCLE.BIN",
    "System Volume Information",
    // macOS asks the person at the screen before anything may open these, and the program
    // waits until they answer.
    "Photo Booth Library",
];
const IGNORED_DIR_SUFFIXES: &[&str] = &[
    ".lrdata",
    ".lrcat-data",
    ".photoslibrary",
    ".migratedphotolibrary",
    ".aplibrary",
    ".previews",
];

/// Whether scans skip folders of this name (another program's own files, never photos to
/// catalog).
pub fn skips_folder(name: &str) -> bool {
    name.starts_with('.')
        || IGNORED_DIRS.contains(&name)
        || IGNORED_DIR_SUFFIXES.iter().any(|s| name.ends_with(s))
}

/// Whether scans don't look in `rel_dir` (`/`-separated, below a root).
pub(crate) fn in_skipped_folder(rel_dir: &str) -> bool {
    rel_dir.split('/').any(skips_folder)
}

/// A folder that hasn't answered for this long isn't going to: a network share that's
/// gone, or the system waiting for someone to allow it.
const STALLED: Duration = Duration::from_secs(120);

pub(crate) struct Found {
    pub rel_dir: String,
    pub name: String,
    pub abs: PathBuf,
    pub size: u64,
    pub mtime_ns: i64,
    pub kind: MediaKind,
}

struct Existing {
    file_id: i64,
    photo_id: i64,
    size: u64,
    mtime_ns: i64,
    hash: Vec<u8>,
    missing: bool,
}

enum Job {
    New(ListedFile),
    Changed(ListedFile, Existing),
}

impl Job {
    fn file(&self) -> &ListedFile {
        match self {
            Job::New(f) | Job::Changed(f, _) => f,
        }
    }
}

struct Processed {
    job: Job,
    result: std::result::Result<(FileReading, Vec<String>), String>,
}

/// A file's reading, or why it couldn't be read, with warnings.
pub type Reading = std::result::Result<(FileReading, Vec<String>), String>;

/// Where a root's files are and how they're read: on this computer's disks
/// ([`LocalFiles`]), or on another computer, through its agent.
pub trait FileSource: Sync {
    /// Every photo and video below the root, outside `excluded`.
    fn list(&self, excluded: &[PathBuf], report: &mut ScanReport) -> Result<Vec<ListedFile>>;

    /// Read `files`, each with the hash it must have to count as unchanged (`None`: a
    /// file new to the catalog, unchanged if its hash is in `known`). `done` gets each
    /// file's reading as it's ready, in any order and from any thread. Stop early when
    /// `cancel` is set.
    fn read(
        &self,
        files: Vec<(ListedFile, Option<[u8; 32]>)>,
        known: &HashSet<[u8; 32]>,
        opts: &ScanOptions,
        done: &(dyn Fn(ListedFile, Reading) + Sync),
        cancel: &AtomicBool,
    );
}

/// A root on this computer.
pub struct LocalFiles {
    pub root: PathBuf,
}

impl FileSource for LocalFiles {
    fn list(&self, excluded: &[PathBuf], report: &mut ScanReport) -> Result<Vec<ListedFile>> {
        if !self.root.is_dir() {
            return Err(CatalogError::RootUnavailable(self.root.clone()));
        }
        Ok(discover(&self.root, excluded, report)?
            .into_iter()
            .map(|f| f.listed())
            .collect())
    }

    fn read(
        &self,
        files: Vec<(ListedFile, Option<[u8; 32]>)>,
        known: &HashSet<[u8; 32]>,
        opts: &ScanOptions,
        done: &(dyn Fn(ListedFile, Reading) + Sync),
        cancel: &AtomicBool,
    ) {
        files.into_par_iter().for_each(|(file, expect)| {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let result = read_file(&self.root, &file, expect, known, opts);
            done(file, result);
        });
    }
}

impl Found {
    pub(crate) fn listed(&self) -> ListedFile {
        ListedFile {
            rel_dir: self.rel_dir.clone(),
            name: self.name.clone(),
            size: self.size,
            mtime_ns: self.mtime_ns,
            kind: self.kind,
        }
    }
}

/// `root/rel`, for a `/`-separated `rel`.
pub fn below(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    p.extend(rel.split('/').filter(|p| !p.is_empty()));
    p
}

/// `root/rel_dir/name`.
pub fn listed_path(root: &Path, file: &ListedFile) -> PathBuf {
    below(root, &file.rel_dir).join(&file.name)
}

/// Every photo and video below `root` (what an agent reports for a root of its own),
/// outside `excluded` (folders relative to `root`, `/`-separated; `""` is all of it):
/// the files, then `(path, why)` for warnings and failures.
#[allow(clippy::type_complexity)]
pub fn list_files(
    root: &Path,
    excluded: &[String],
) -> Result<(Vec<ListedFile>, Vec<(String, String)>)> {
    if excluded.iter().any(String::is_empty) {
        return Ok((Vec::new(), Vec::new()));
    }
    let excluded: Vec<PathBuf> = excluded.iter().map(|rel| below(root, rel)).collect();
    let mut report = ScanReport::default();
    let files = discover(root, &excluded, &mut report)?
        .into_iter()
        .map(|f| f.listed())
        .collect();
    let problems = report
        .warnings
        .into_iter()
        .chain(report.failed)
        .map(|(p, e)| (p.display().to_string(), e))
        .collect();
    Ok((files, problems))
}

impl Catalog {
    /// Scan the root at (or containing) `path`. Adds the root first if `path` isn't
    /// inside one.
    pub fn scan(
        &mut self,
        path: &Path,
        opts: &ScanOptions,
        progress: &mut dyn FnMut(ScanEvent),
    ) -> Result<ScanReport> {
        let root = match self.root_for_path(path)? {
            Some(r) => r,
            None => self.add_root(path)?,
        };
        if !root.path.is_dir() {
            return Err(CatalogError::RootUnavailable(root.path));
        }
        let files = LocalFiles {
            root: root.path.clone(),
        };
        self.scan_with(&root, &files, opts, progress)
    }

    /// Scan `root`, its files reached through `source`.
    pub fn scan_with(
        &mut self,
        root: &crate::RootInfo,
        source: &dyn FileSource,
        opts: &ScanOptions,
        progress: &mut dyn FnMut(ScanEvent),
    ) -> Result<ScanReport> {
        let started = Instant::now();
        let mut report = ScanReport {
            root: root.path.clone(),
            ..Default::default()
        };

        let excluded = self.excluded_folders()?;
        let found = source.list(&excluded, &mut report)?;
        let existing = load_existing(&self.conn, root.id)?;
        let seen: HashSet<(String, String)> = found
            .iter()
            .map(|f| (f.rel_dir.clone(), f.name.clone()))
            .collect();
        report.files_seen = found.len() as u64;

        let mut jobs = Vec::new();
        let mut recovered = Vec::new();
        let mut existing = existing;
        for f in found {
            match existing.remove(&(f.rel_dir.clone(), f.name.clone())) {
                Some(e) if !opts.force && e.size == f.size && e.mtime_ns == f.mtime_ns => {
                    report.unchanged += 1;
                    if e.missing {
                        recovered.push(e.file_id);
                    }
                }
                Some(e) => jobs.push(Job::Changed(f, e)),
                None => jobs.push(Job::New(f)),
            }
        }
        // (Folders that are skipped weren't looked in: what's cataloged there stays.)
        recovered.extend(
            existing
                .iter()
                .filter(|((dir, _), e)| e.missing && in_skipped_folder(dir))
                .map(|(_, e)| e.file_id),
        );
        progress(ScanEvent::Discovered {
            files: report.files_seen,
            to_process: jobs.len() as u64,
        });

        if !recovered.is_empty() {
            let tx = self.conn.transaction()?;
            for id in &recovered {
                tx.execute("UPDATE files SET missing = 0 WHERE id = ?1", [id])?;
            }
            tx.commit()?;
            report.recovered = recovered.len() as u64;
        }

        // Hashes already in the catalog: a worker that finds one of these skips decoding,
        // because the writer will attach the file to the existing photo.
        let known_hashes: HashSet<[u8; 32]> = {
            let mut stmt = self.conn.prepare("SELECT DISTINCT hash FROM files")?;
            stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?
                .filter_map(|h| h.ok().and_then(|h| h.try_into().ok()))
                .collect()
        };

        // What each file needs to be to count as unchanged; the jobs wait here for
        // their readings.
        let requests: Vec<(ListedFile, Option<[u8; 32]>)> = jobs
            .iter()
            .map(|j| match j {
                Job::New(f) => (f.clone(), None),
                Job::Changed(f, e) => (f.clone(), e.hash.as_slice().try_into().ok()),
            })
            .collect();
        let waiting: std::sync::Mutex<HashMap<(String, String), Job>> = std::sync::Mutex::new(
            jobs.into_iter()
                .map(|j| ((j.file().rel_dir.clone(), j.file().name.clone()), j))
                .collect(),
        );

        let cancel = AtomicBool::new(false);
        let (sender, receiver) = crossbeam_channel::bounded::<Processed>(16);
        let previews_dir = self.previews_dir.clone();
        let (root_id, root_path) = (root.id, root.path.clone());
        let conn = &mut self.conn;
        let write_result: Result<()> = std::thread::scope(|s| {
            let known = &known_hashes;
            let cancel = &cancel;
            let waiting = &waiting;
            s.spawn(move || {
                let done = |file: ListedFile, result: Reading| {
                    let job = waiting
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&(file.rel_dir.clone(), file.name.clone()));
                    if let Some(job) = job {
                        let _ = sender.send(Processed { job, result });
                    }
                };
                source.read(requests, known, opts, &done, cancel);
                drop(sender);
            });

            let outcome = write_all(
                conn,
                root_id,
                &seen,
                &root_path,
                &previews_dir,
                receiver,
                &mut report,
                progress,
            );
            if outcome.is_err() {
                cancel.store(true, Ordering::Relaxed);
            }
            outcome
        });
        write_result?;

        report.missing = mark_missing(&mut self.conn, root.id, &seen)?;
        self.conn.execute(
            "UPDATE roots SET last_scan_at = ?1 WHERE id = ?2",
            params![now(), root.id],
        )?;
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(report)
    }
}

fn is_ignored(entry: &DirEntry) -> bool {
    if entry.depth() == 0 {
        return false;
    }
    let Some(name) = entry.file_name().to_str() else {
        return true;
    };
    name.starts_with('.') || (entry.file_type().is_dir() && skips_folder(name))
}

/// Every photo and video below `root`, outside `excluded`. An error if a folder stops
/// answering: what's there isn't known then, and nothing may count as gone.
pub(crate) fn discover(
    root: &Path,
    excluded: &[PathBuf],
    report: &mut ScanReport,
) -> Result<Vec<Found>> {
    let (root, excluded) = (root.to_path_buf(), excluded.to_vec());
    let (found, warnings) = unless_stalled(STALLED, root.clone(), move |at| {
        let mut report = ScanReport::default();
        let found = walk(&root, &excluded, &mut report, at);
        (found, report)
    })?;
    report.warnings.extend(warnings.warnings);
    report.failed.extend(warnings.failed);
    Ok(found)
}

/// Where a walk is, and since when.
type Heartbeat = Mutex<(Instant, PathBuf)>;

/// Run `f` on a thread of its own and wait for it, for as long as its heartbeat moves. (A
/// call the system never answers can't be interrupted: the thread is left behind.)
fn unless_stalled<T: Send + 'static>(
    limit: Duration,
    start: PathBuf,
    f: impl FnOnce(&Heartbeat) -> T + Send + 'static,
) -> Result<T> {
    let at = Arc::new(Mutex::new((Instant::now(), start)));
    let (tx, rx) = crossbeam_channel::bounded(1);
    let theirs = at.clone();
    std::thread::Builder::new()
        .name("safelight-walk".into())
        .spawn(move || {
            let _ = tx.send(f(&theirs));
        })?;
    loop {
        match rx.recv_timeout(limit.min(Duration::from_secs(1))) {
            Ok(done) => return Ok(done),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                return Err(CatalogError::Invalid("listing the folder failed".into()));
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                let (since, path) = &*at.lock().unwrap_or_else(PoisonError::into_inner);
                if since.elapsed() >= limit {
                    return Err(CatalogError::Invalid(format!(
                        "{} isn't answering. If it's on this computer, the system may be \
                         asking on its screen whether Safelight may open it; exclude the \
                         folder to skip it",
                        path.display()
                    )));
                }
            }
        }
    }
}

fn walk(root: &Path, excluded: &[PathBuf], report: &mut ScanReport, at: &Heartbeat) -> Vec<Found> {
    let mut out = Vec::new();
    for entry in WalkDir::new(root)
        .follow_links(true)
        .into_iter()
        .filter_entry(|e| !is_ignored(e) && !crate::exclude::is_under(e.path(), excluded))
    {
        if let Ok(e) = &entry {
            *at.lock().unwrap_or_else(PoisonError::into_inner) =
                (Instant::now(), e.path().to_path_buf());
        }
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                let path = e
                    .path()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| root.to_path_buf());
                // Usually an OS-protected folder (e.g. macOS's Photo Booth Library).
                report
                    .warnings
                    .push((path, format!("skipped unreadable folder: {e}")));
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some(kind) = path
            .extension()
            .and_then(|e| e.to_str())
            .and_then(MediaKind::from_extension)
        else {
            continue;
        };
        let (Some(name), Some(rel_dir)) = (
            path.file_name().and_then(|n| n.to_str()),
            path.parent()
                .and_then(|p| p.strip_prefix(root).ok())
                .and_then(|p| p.to_str()),
        ) else {
            report.warnings.push((
                path.to_path_buf(),
                "skipped: path is not valid UTF-8".into(),
            ));
            continue;
        };
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                report.failed.push((path.to_path_buf(), e.to_string()));
                continue;
            }
        };
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        out.push(Found {
            rel_dir: rel_dir.replace(std::path::MAIN_SEPARATOR, "/"),
            name: name.to_owned(),
            abs: path.to_path_buf(),
            size: meta.len(),
            mtime_ns,
            kind,
        });
    }
    out
}

fn load_existing(conn: &Connection, root_id: i64) -> Result<HashMap<(String, String), Existing>> {
    let mut stmt = conn.prepare(
        "SELECT d.rel_path, f.name, f.id, f.photo_id, f.size, f.mtime_ns, f.hash, f.missing
         FROM files f JOIN folders d ON d.id = f.folder_id WHERE d.root_id = ?1",
    )?;
    let rows = stmt.query_map([root_id], |r| {
        Ok((
            (r.get::<_, String>(0)?, r.get::<_, String>(1)?),
            Existing {
                file_id: r.get(2)?,
                photo_id: r.get(3)?,
                size: r.get(4)?,
                mtime_ns: r.get(5)?,
                hash: r.get(6)?,
                missing: r.get(7)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Read one file once: hash it, and (only if the content is new) read its metadata,
/// render previews and pick up its XMP sidecar. `expect`: the hash it must have to be
/// unchanged; `None` for a file new to the catalog (unchanged if its hash is `known`).
pub fn read_file(
    root: &Path,
    file: &ListedFile,
    expect: Option<[u8; 32]>,
    known: &HashSet<[u8; 32]>,
    opts: &ScanOptions,
) -> Reading {
    let abs = listed_path(root, file);
    // Videos can be gigabytes: hash them from disk, never hold them in memory.
    let (data, hash) = if file.kind.is_video() {
        let mut hasher = blake3::Hasher::new();
        hasher
            .update_mmap_rayon(&abs)
            .map_err(|e| format!("read: {e}"))?;
        (Arc::new(Vec::new()), *hasher.finalize().as_bytes())
    } else {
        let data = Arc::new(fs::read(&abs).map_err(|e| format!("read: {e}"))?);
        let hash = *blake3::hash(&data).as_bytes();
        (data, hash)
    };

    let unchanged = match expect {
        Some(e) => e == hash,
        None => known.contains(&hash),
    };
    if unchanged {
        return Ok((FileReading::Unchanged { hash }, Vec::new()));
    }

    let made = make_previews(
        &abs,
        file.kind,
        data,
        opts,
        &safelight_pipeline::DevelopSettings::default(),
    )?;
    let sidecar = crate::xmp::sidecar_path(&abs).and_then(|p| fs::read_to_string(p).ok());
    Ok((
        FileReading::Read {
            hash,
            metadata: Box::new(made.metadata),
            previews: made.previews,
            preview_edge: made.preview_edge,
            sidecar,
        },
        made.warnings,
    ))
}

pub(crate) struct MadePreviews {
    pub metadata: PhotoMetadata,
    pub previews: Vec<(u32, Vec<u8>)>,
    pub preview_edge: Option<u32>,
    pub warnings: Vec<String>,
}

/// Read metadata and produce preview JPEGs for one file already in memory, developing
/// raw files with Safelight's pipeline when the policy calls for it.
pub(crate) fn make_previews(
    path: &Path,
    kind: MediaKind,
    data: Arc<Vec<u8>>,
    opts: &ScanOptions,
    settings: &safelight_pipeline::DevelopSettings,
) -> std::result::Result<MadePreviews, String> {
    let probe = safelight_decode::probe(path, kind, data.clone()).map_err(|e| e.to_string())?;
    let mut warnings = probe.warnings;
    let mut preview = probe.preview;
    let want = opts.preview_edges.iter().copied().max().unwrap_or(0);
    let edited = !settings.is_default();
    // Develop enough pixels that a crop still fills the largest preview.
    let develop_edge = (want as f32 / settings.crop.coverage()).round() as usize;
    // Already-rendered images (JPEG...) with an edit: develop them from linear sRGB.
    if edited
        && !kind.is_raw()
        && let Some(img) = preview.take()
    {
        let rgb = img.to_rgb8();
        let scene = safelight_pipeline::SceneImage::from_srgb8(
            rgb.width() as usize,
            rgb.height() as usize,
            rgb.as_raw(),
            probe.metadata.orientation.unwrap_or(1),
        )
        .downscale(develop_edge);
        preview = Some(image::DynamicImage::ImageRgb8(
            safelight_pipeline::render_srgb8(&scene, settings),
        ));
    }
    // An edited raw always needs Safelight's develop: embedded previews don't show edits.
    let develop = kind.is_raw()
        && (edited
            || match opts.raw_previews {
                RawPreviews::Embedded => false,
                RawPreviews::Always => true,
                RawPreviews::WhenSmall => preview
                    .as_ref()
                    .is_none_or(|p| p.width().max(p.height()) < want),
            });
    if develop {
        // The sensor size, for lens profiles measured on another.
        let format = safelight_decode::crop_factor_in(&data, &probe.metadata);
        match safelight_pipeline::raw::decode(data, safelight_pipeline::raw::Demosaicing::HalfSize)
        {
            Ok(scene) => {
                // Shrink in linear light first: develop only the pixels we'll keep.
                let scene = scene.downscale(develop_edge);
                let scene = match lens_model(settings, &probe.metadata) {
                    Some(m) => m.for_photo(format).correct(&scene),
                    None => scene,
                };
                let rgb = safelight_pipeline::render_srgb8(&scene, settings);
                preview = Some(image::DynamicImage::ImageRgb8(rgb));
            }
            // Keep the embedded preview (if any) rather than failing the import.
            Err(e) => warnings.push(format!("raw develop: {e}")),
        }
    }
    // Sharpening/noise reduction at this preview's scale (developed previews only:
    // an unedited embedded preview has nothing to apply).
    if edited && let Some(img) = preview.take() {
        let full_long = probe
            .metadata
            .width
            .zip(probe.metadata.height)
            .map(|(w, h)| w.max(h))
            .unwrap_or(img.width().max(img.height()))
            .max(1);
        let scale = img.width().max(img.height()) as f32 / full_long as f32;
        preview = Some(safelight_pipeline::detail::apply_detail_dynamic(
            img,
            &settings.detail,
            scale,
        ));
    }
    // Crop applies to the upright photo: orient it here, then crop.
    let mut orientation = probe.metadata.orientation;
    if !settings.crop.is_identity()
        && let Some(img) = preview.take()
    {
        let upright = safelight_decode::apply_orientation(img, orientation);
        preview = Some(safelight_pipeline::geometry::apply_crop_dynamic(
            upright,
            &settings.crop,
        ));
        orientation = None;
    }
    let (previews, preview_edge) = match &preview {
        Some(img) => {
            match safelight_decode::render_jpegs(
                img,
                orientation,
                &opts.preview_edges,
                opts.jpeg_quality,
            ) {
                Ok(p) => {
                    let long = img.width().max(img.height());
                    (p, Some(want.min(long)))
                }
                Err(e) => {
                    warnings.push(format!("preview render: {e}"));
                    (Vec::new(), None)
                }
            }
        }
        None => (Vec::new(), None),
    };
    Ok(MadePreviews {
        metadata: probe.metadata,
        previews,
        preview_edge,
        warnings,
    })
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct RebuildReport {
    pub rebuilt: u64,
    pub skipped_missing: u64,
    pub failed: Vec<(PathBuf, String)>,
    pub elapsed_ms: u64,
}

impl Catalog {
    /// Regenerate previews (e.g. after changing the raw preview policy or improving the
    /// pipeline) for `ids`, or for every photo.
    pub fn rebuild_previews(
        &mut self,
        ids: Option<&[i64]>,
        opts: &ScanOptions,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<RebuildReport> {
        let started = Instant::now();
        let filter = safelight_core::PhotoFilter {
            ids: ids.map(<[i64]>::to_vec),
            ..Default::default()
        };
        type Target = (
            i64,
            PathBuf,
            MediaKind,
            safelight_pipeline::DevelopSettings,
            Option<crate::detect::DetectSource>,
        );
        let mut report = RebuildReport::default();
        let mut targets: Vec<Target> = Vec::new();
        for p in self.query(&filter)? {
            let settings = self.develop_settings(p.id)?;
            // Detected masks need their detections (made here if not cached), a
            // profile look its data.
            let source = if !settings.needs_attachments() {
                None
            } else {
                self.detect_source(p.id).ok()
            };
            // Kept on another computer: fetched (and skipped if that can't be done now).
            let path = if p.path.starts_with("agent:") {
                match self.original(p.id) {
                    Ok(path) => path,
                    Err(e) => {
                        tracing::info!("photo {}: previews not rebuilt: {e}", p.id);
                        report.skipped_missing += 1;
                        continue;
                    }
                }
            } else {
                PathBuf::from(p.path)
            };
            targets.push((p.id, path, p.kind, settings, source));
        }
        let total = targets.len();
        let (sender, receiver) = crossbeam_channel::bounded(16);
        let previews_dir = self.previews_dir.clone();
        let conn = &mut self.conn;
        let result: Result<()> = std::thread::scope(|s| {
            s.spawn(move || {
                targets.into_par_iter().for_each_with(
                    sender,
                    |tx, (id, path, kind, mut settings, source)| {
                        let made = (if kind.is_video() {
                            Ok(Vec::new())
                        } else {
                            fs::read(&path)
                        })
                        .map_err(|e| format!("read: {e}"))
                        .and_then(|data| {
                            let data = Arc::new(data);
                            if let Some(source) = &source {
                                for problem in
                                    crate::detect::attach(source, &mut settings, Some(&data))
                                {
                                    tracing::warn!("photo {id}: {problem}");
                                }
                            }
                            make_previews(&path, kind, data, opts, &settings)
                        });
                        let _ = tx.send((id, path, made));
                    },
                );
            });
            let mut done = 0;
            for (id, path, made) in receiver {
                done += 1;
                match made {
                    Ok(m) if !m.previews.is_empty() => {
                        write_previews(&previews_dir, id, &m.previews)?;
                        bump_preview_rev(conn, id, &m.previews)?;
                        conn.execute(
                            "UPDATE photos SET preview_edge = ?2 WHERE id = ?1",
                            params![id, m.preview_edge],
                        )?;
                        conn.execute("DELETE FROM stale_previews WHERE photo_id = ?1", [id])?;
                        report.rebuilt += 1;
                    }
                    Ok(m) => {
                        conn.execute("DELETE FROM stale_previews WHERE photo_id = ?1", [id])?;
                        report.failed.push((path, m.warnings.join("; ")))
                    }
                    Err(e) if !path.exists() => {
                        let _ = e;
                        report.skipped_missing += 1;
                    }
                    Err(e) => report.failed.push((path, e)),
                }
                progress(done, total);
            }
            Ok(())
        });
        result?;
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(report)
    }

    /// Up to `limit` photos whose previews are out of date (their default look changed),
    /// with ids above `after`.
    pub fn stale_previews(&self, after: i64, limit: usize) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT photo_id FROM stale_previews WHERE photo_id > ?1 ORDER BY photo_id LIMIT ?2",
        )?;
        let ids = stmt.query_map(params![after, limit as i64], |r| r.get(0))?;
        Ok(ids.collect::<rusqlite::Result<_>>()?)
    }
}

/// Writer side: apply worker results to the database in batched transactions.
#[allow(clippy::too_many_arguments)]
fn write_all(
    conn: &mut Connection,
    root_id: i64,
    seen: &HashSet<(String, String)>,
    root_path: &Path,
    previews_dir: &Path,
    receiver: crossbeam_channel::Receiver<Processed>,
    report: &mut ScanReport,
    progress: &mut dyn FnMut(ScanEvent),
) -> Result<()> {
    const BATCH: usize = 100;
    let mut folders: HashMap<String, i64> = HashMap::new();
    let mut tx = conn.transaction()?;
    let mut pending = 0;
    for Processed { job, result } in receiver {
        let path = listed_path(root_path, job.file());
        match result {
            Err(e) => report.failed.push((path.clone(), e)),
            Ok((outcome, warnings)) => {
                report.bytes_read += job.file().size;
                for w in warnings {
                    report.warnings.push((path.clone(), w));
                }
                apply(
                    &tx,
                    root_id,
                    seen,
                    &path,
                    previews_dir,
                    &mut folders,
                    job,
                    outcome,
                    report,
                )?;
            }
        }
        progress(ScanEvent::Processed { path: &path });
        pending += 1;
        if pending >= BATCH {
            tx.commit()?;
            tx = conn.transaction()?;
            pending = 0;
        }
    }
    tx.commit()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply(
    tx: &Connection,
    root_id: i64,
    seen: &HashSet<(String, String)>,
    path: &Path,
    previews_dir: &Path,
    folders: &mut HashMap<String, i64>,
    job: Job,
    outcome: FileReading,
    report: &mut ScanReport,
) -> Result<()> {
    match (job, outcome) {
        (Job::Changed(f, e), FileReading::Unchanged { .. }) => {
            // Touched but identical.
            tx.execute(
                "UPDATE files SET size = ?1, mtime_ns = ?2, missing = 0 WHERE id = ?3",
                params![f.size, f.mtime_ns, e.file_id],
            )?;
            report.unchanged += 1;
        }
        (
            Job::Changed(f, e),
            FileReading::Read {
                hash,
                metadata,
                previews,
                preview_edge,
                ..
            },
        ) => {
            tx.execute(
                "UPDATE files SET size = ?1, mtime_ns = ?2, hash = ?3, missing = 0 WHERE id = ?4",
                params![f.size, f.mtime_ns, &hash[..], e.file_id],
            )?;
            update_photo_metadata(tx, e.photo_id, &metadata, preview_edge)?;
            write_previews(previews_dir, e.photo_id, &previews)?;
            bump_preview_rev(tx, e.photo_id, &previews)?;
            fts::refresh(tx, e.photo_id)?;
            report.updated += 1;
        }
        (Job::New(f), outcome) => {
            let hash = match &outcome {
                FileReading::Unchanged { hash } | FileReading::Read { hash, .. } => *hash,
            };
            let folder_id = ensure_folder(tx, folders, root_id, &f.rel_dir)?;

            if let Some((file_id, photo_id, gone)) = find_by_hash(tx, &hash, root_id, seen)? {
                if gone {
                    tx.execute(
                        "UPDATE files SET folder_id = ?1, name = ?2, size = ?3, mtime_ns = ?4, missing = 0 WHERE id = ?5",
                        params![folder_id, f.name, f.size, f.mtime_ns, file_id],
                    )?;
                    report.moved += 1;
                } else {
                    insert_file(tx, photo_id, folder_id, &f, &hash)?;
                    report.duplicates += 1;
                }
                fts::refresh(tx, photo_id)?;
                return Ok(());
            }

            let FileReading::Read {
                metadata,
                previews,
                preview_edge,
                sidecar,
                ..
            } = outcome
            else {
                // Hash was known when the worker looked, but the file row is gone now
                // (e.g. removed mid-scan). Rare; the next scan will pick it up.
                report.warnings.push((
                    path.to_path_buf(),
                    "content changed during scan; rescan to import".into(),
                ));
                return Ok(());
            };
            let photo_id = insert_photo(tx, f.kind, &metadata, preview_edge)?;
            insert_file(tx, photo_id, folder_id, &f, &hash)?;
            write_previews(previews_dir, photo_id, &previews)?;
            bump_preview_rev(tx, photo_id, &previews)?;
            // Its XMP sidecar's rating, keywords... (and Camera Raw settings).
            if let Some(xml) = &sidecar {
                crate::xmp::take_in_text(tx, photo_id, xml)?;
            }
            fts::refresh(tx, photo_id)?;
            report.added += 1;
        }
    }
    Ok(())
}

fn ensure_folder(
    tx: &Connection,
    cache: &mut HashMap<String, i64>,
    root_id: i64,
    rel: &str,
) -> Result<i64> {
    if let Some(&id) = cache.get(rel) {
        return Ok(id);
    }
    tx.execute(
        "INSERT OR IGNORE INTO folders (root_id, rel_path) VALUES (?1, ?2)",
        params![root_id, rel],
    )?;
    let id = tx.query_row(
        "SELECT id FROM folders WHERE root_id = ?1 AND rel_path = ?2",
        params![root_id, rel],
        |r| r.get(0),
    )?;
    cache.insert(rel.to_owned(), id);
    Ok(id)
}

/// A cataloged file with this content: `(file_id, photo_id, its_path_is_gone)`.
/// Prefers a file whose path no longer exists (so moves are detected as moves).
/// For files on other computers, that's known only of the root being scanned
/// (`root_id`, where `seen` are the files there now); elsewhere they're taken to be
/// where they were.
fn find_by_hash(
    tx: &Connection,
    hash: &[u8; 32],
    root_id: i64,
    seen: &HashSet<(String, String)>,
) -> Result<Option<(i64, i64, bool)>> {
    let mut stmt = tx.prepare_cached(
        "SELECT f.id, f.photo_id, r.path, d.rel_path, f.name, f.missing, r.id
         FROM files f JOIN folders d ON d.id = f.folder_id JOIN roots r ON r.id = d.root_id
         WHERE f.hash = ?1 ORDER BY f.missing DESC, f.id",
    )?;
    let rows = stmt.query_map([&hash[..]], |r| {
        let (root, dir, name): (String, String, String) = (r.get(2)?, r.get(3)?, r.get(4)?);
        let gone = r.get::<_, bool>(5)?
            || if crate::parse_agent_root(&root).is_some() {
                r.get::<_, i64>(6)? == root_id && !seen.contains(&(dir, name))
            } else {
                !join_file_path(&root, &dir, &name).exists()
            };
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, gone))
    })?;
    let mut first_present = None;
    for row in rows {
        let (file_id, photo_id, gone) = row?;
        if gone {
            return Ok(Some((file_id, photo_id, true)));
        }
        first_present.get_or_insert((file_id, photo_id, false));
    }
    Ok(first_present)
}

fn insert_file(
    tx: &Connection,
    photo_id: i64,
    folder_id: i64,
    f: &ListedFile,
    hash: &[u8; 32],
) -> Result<()> {
    tx.execute(
        "INSERT INTO files (photo_id, folder_id, name, size, mtime_ns, hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![photo_id, folder_id, f.name, f.size, f.mtime_ns, &hash[..]],
    )?;
    Ok(())
}

fn insert_photo(
    tx: &Connection,
    kind: MediaKind,
    m: &PhotoMetadata,
    preview_edge: Option<u32>,
) -> Result<i64> {
    let ts = now();
    tx.execute(
        "INSERT INTO photos (kind, rating, imported_at, updated_at) VALUES (?1, ?2, ?3, ?3)",
        params![kind.as_str(), m.rating.unwrap_or(0), ts],
    )?;
    let id = tx.last_insert_rowid();
    update_photo_metadata(tx, id, m, preview_edge)?;
    Ok(id)
}

/// Overwrite technical metadata; never touches user data (rating, flag, keywords, ...).
fn update_photo_metadata(
    tx: &Connection,
    id: i64,
    m: &PhotoMetadata,
    preview_edge: Option<u32>,
) -> Result<()> {
    tx.execute(
        "UPDATE photos SET width = ?2, height = ?3, orientation = ?4, capture_time = ?5, capture_offset = ?6,
             camera_make = ?7, camera_model = ?8, camera_serial = ?9, lens = ?10, focal_length = ?11,
             aperture = ?12, exposure_time = ?13, iso = ?14, exposure_bias = ?15, gps_lat = ?16,
             gps_lon = ?17, artist = ?18, copyright = ?19, preview_edge = ?20, updated_at = ?21,
             duration = ?22
         WHERE id = ?1",
        params![
            id,
            m.width,
            m.height,
            m.orientation,
            m.capture_time,
            m.capture_offset,
            m.camera_make,
            m.camera_model,
            m.camera_serial,
            m.lens,
            m.focal_length_mm,
            m.aperture,
            m.exposure_time,
            m.iso,
            m.exposure_bias,
            m.gps_lat,
            m.gps_lon,
            m.artist,
            m.copyright,
            preview_edge,
            now(),
            m.duration,
        ],
    )?;
    Ok(())
}

fn bump_preview_rev(tx: &Connection, photo_id: i64, previews: &[(u32, Vec<u8>)]) -> Result<()> {
    if !previews.is_empty() {
        tx.execute(
            "UPDATE photos SET preview_rev = preview_rev + 1, updated_at = ?2 WHERE id = ?1",
            params![photo_id, now()],
        )?;
    }
    Ok(())
}

fn write_previews(dir: &Path, photo_id: i64, previews: &[(u32, Vec<u8>)]) -> Result<()> {
    for (edge, bytes) in previews {
        let path = preview_path(dir, photo_id, *edge);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("jpg.tmp");
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, &path)?;
    }
    Ok(())
}

fn mark_missing(
    conn: &mut Connection,
    root_id: i64,
    seen: &HashSet<(String, String)>,
) -> Result<u64> {
    let tx = conn.transaction()?;
    let gone: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT f.id, d.rel_path, f.name FROM files f JOIN folders d ON d.id = f.folder_id
             WHERE d.root_id = ?1 AND NOT f.missing",
        )?;
        stmt.query_map([root_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .filter_map(|r| r.ok())
        .filter(|(_, d, n)| !seen.contains(&(d.clone(), n.clone())) && !in_skipped_folder(d))
        .map(|(id, _, _)| id)
        .collect()
    };
    for id in &gone {
        tx.execute("UPDATE files SET missing = 1 WHERE id = ?1", [id])?;
    }
    tx.commit()?;
    Ok(gone.len() as u64)
}

/// Look up the photo for an absolute file path, if cataloged.
pub(crate) fn photo_for_path(conn: &Connection, path: &Path) -> Result<Option<i64>> {
    Ok(file_for_path(conn, path)?.map(|(_, photo)| photo))
}

/// `(file_id, photo_id)` for an absolute file path, if cataloged.
pub(crate) fn file_for_path(conn: &Connection, path: &Path) -> Result<Option<(i64, i64)>> {
    let path_str = path_to_str(path)?;
    let mut stmt = conn.prepare_cached("SELECT id, path FROM roots")?;
    let roots: Vec<(i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (root_id, root) in roots {
        let Some(rest) = path_str.strip_prefix(&root) else {
            continue;
        };
        let rest = rest.trim_start_matches('/');
        let (rel_dir, name) = rest.rsplit_once('/').unwrap_or(("", rest));
        let found = conn
            .query_row(
                "SELECT f.id, f.photo_id FROM files f JOIN folders d ON d.id = f.folder_id
                 WHERE d.root_id = ?1 AND d.rel_path = ?2 AND f.name = ?3",
                params![root_id, rel_dir, name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

/// The lens correction an edit asks for, if the lens's profile is installed.
pub(crate) fn lens_model(
    settings: &safelight_pipeline::DevelopSettings,
    meta: &safelight_core::PhotoMetadata,
) -> Option<safelight_pipeline::lens::LensModel> {
    if !settings.lens_correction {
        return None;
    }
    safelight_pipeline::lens::model_for(meta.lens.as_deref()?, meta.focal_length_mm, meta.aperture)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::write_jpeg;

    fn scan(cat: &mut Catalog, root: &Path) -> ScanReport {
        cat.scan(root, &ScanOptions::default(), &mut |_| {})
            .unwrap()
    }

    #[test]
    fn add_rescan_move_duplicate_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        write_jpeg(&lib.join("2025/a.jpg"), 1);
        write_jpeg(&lib.join("2025/b.jpg"), 2);
        write_jpeg(&lib.join(".hidden/c.jpg"), 3);
        fs::write(lib.join("2025/notes.txt"), "not a photo").unwrap();
        let mut cat = Catalog::open(tmp.path().join("cat.sqlite")).unwrap();

        let r = scan(&mut cat, &lib);
        assert_eq!((r.files_seen, r.added), (2, 2), "{r:?}");
        assert!(r.failed.is_empty(), "{:?}", r.failed);
        let a_id = photo_for_path(&cat.conn, &lib.canonicalize().unwrap().join("2025/a.jpg"))
            .unwrap()
            .unwrap();
        assert!(cat.preview_path(a_id, 512).exists());
        assert!(cat.best_preview(a_id, 256).is_some());

        // Nothing changed: nothing re-read.
        let r = scan(&mut cat, &lib);
        assert_eq!((r.unchanged, r.added, r.bytes_read), (2, 0, 0));

        // Rate it, then move it: the rating must follow.
        cat.set_rating(&[a_id], 4).unwrap();
        fs::create_dir_all(lib.join("sorted")).unwrap();
        fs::rename(lib.join("2025/a.jpg"), lib.join("sorted/a-renamed.jpg")).unwrap();
        let r = scan(&mut cat, &lib);
        assert_eq!((r.moved, r.added, r.missing), (1, 0, 0), "{r:?}");
        let moved = photo_for_path(
            &cat.conn,
            &lib.canonicalize().unwrap().join("sorted/a-renamed.jpg"),
        )
        .unwrap();
        assert_eq!(moved, Some(a_id));
        assert_eq!(cat.photo(a_id).unwrap().summary.rating, 4);

        // Copy it: same photo, two files.
        fs::copy(lib.join("sorted/a-renamed.jpg"), lib.join("2025/copy.jpg")).unwrap();
        let r = scan(&mut cat, &lib);
        assert_eq!((r.duplicates, r.added), (1, 0), "{r:?}");
        assert_eq!(cat.photo(a_id).unwrap().files.len(), 2);

        // Delete one: flagged missing, photo kept.
        fs::remove_file(lib.join("2025/b.jpg")).unwrap();
        let r = scan(&mut cat, &lib);
        assert_eq!(r.missing, 1);
        assert_eq!(cat.stats().unwrap().photos, 2);

        // Modify content in place: re-read, same photo id, metadata refreshed.
        write_jpeg(&lib.join("2025/copy.jpg"), 9);
        let r = scan(&mut cat, &lib);
        assert_eq!(r.updated, 1, "{r:?}");
    }

    #[test]
    fn unmounted_root_is_an_error_not_a_mass_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("share");
        write_jpeg(&lib.join("x.jpg"), 1);
        let mut cat = Catalog::open(tmp.path().join("cat.sqlite")).unwrap();
        scan(&mut cat, &lib);
        let canonical = lib.canonicalize().unwrap();
        fs::rename(&lib, tmp.path().join("share-offline")).unwrap();
        let err = cat
            .scan(&canonical, &ScanOptions::default(), &mut |_| {})
            .unwrap_err();
        assert!(matches!(err, CatalogError::RootUnavailable(_)), "{err}");
        assert_eq!(cat.stats().unwrap().missing_files, 0);
    }

    #[test]
    fn nested_roots_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("a/b")).unwrap();
        let mut cat = Catalog::open(tmp.path().join("cat.sqlite")).unwrap();
        cat.add_root(tmp.path().join("a")).unwrap();
        assert!(cat.add_root(tmp.path().join("a/b")).is_err());
        assert!(cat.add_root(tmp.path()).is_err());
    }

    /// Files reached some other way (as through an agent): here, a folder whose path
    /// the catalog never sees.
    struct Elsewhere(PathBuf);

    impl FileSource for Elsewhere {
        fn list(&self, excluded: &[PathBuf], report: &mut ScanReport) -> Result<Vec<ListedFile>> {
            LocalFiles {
                root: self.0.clone(),
            }
            .list(excluded, report)
        }

        fn read(
            &self,
            files: Vec<(ListedFile, Option<[u8; 32]>)>,
            _known: &HashSet<[u8; 32]>,
            opts: &ScanOptions,
            done: &(dyn Fn(ListedFile, Reading) + Sync),
            _cancel: &AtomicBool,
        ) {
            // Like an agent: no known hashes there.
            for (f, expect) in files {
                let r = read_file(&self.0, &f, expect, &HashSet::new(), opts);
                done(f, r);
            }
        }
    }

    #[test]
    fn folders_on_another_computer_scan_like_local_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let there = tmp.path().join("laptop/Pictures");
        write_jpeg(&there.join("2026/a.jpg"), 1);
        write_jpeg(&there.join("2026/b.jpg"), 2);
        std::fs::write(
            there.join("2026/b.xmp"),
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="4"/></rdf:RDF></x:xmpmeta>"#,
        )
        .unwrap();
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();

        let root = cat.add_agent_root(7, "C:\\Users\\ana\\Pictures\\").unwrap();
        assert_eq!(root.agent, Some(7));
        assert!(!root.available, "only the server knows when it's connected");
        assert_eq!(root.path, PathBuf::from("agent:7:C:\\Users\\ana\\Pictures"));
        assert!(
            cat.add_agent_root(7, "C:\\Users\\ana\\Pictures\\2026")
                .is_err()
        );
        assert!(cat.add_agent_root(7, "C:\\Users").is_err());
        assert_eq!(
            cat.add_agent_root(7, "C:\\Users\\ana\\Pictures")
                .unwrap()
                .id,
            root.id
        );
        // Another computer's same-named folder is its own root.
        assert_ne!(
            cat.add_agent_root(8, "C:\\Users\\ana\\Pictures")
                .unwrap()
                .id,
            root.id
        );

        let source = Elsewhere(there.clone());
        let report = cat
            .scan_with(&root, &source, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        assert_eq!(report.added, 2);
        let folders = cat.folders().unwrap();
        assert!(
            folders
                .iter()
                .any(|f| f.root_path == "agent:7:C:\\Users\\ana\\Pictures" && f.rel_path == "2026")
        );
        let rated = cat
            .grid(&safelight_core::PhotoFilter {
                rating: Some(safelight_core::RatingFilter::AtLeast(4)),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rated.len(), 1, "the sidecar came along");

        // Unchanged files aren't read again; a deleted one goes missing.
        std::fs::remove_file(there.join("2026/a.jpg")).unwrap();
        let again = cat
            .scan_with(&root, &source, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        assert_eq!((again.added, again.unchanged, again.missing), (0, 1, 1));
    }

    #[test]
    fn copies_and_moves_on_another_computer_are_told_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let there = tmp.path().join("laptop");
        write_jpeg(&there.join("a.jpg"), 1);
        write_jpeg(&there.join("copy.jpg"), 1);
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        let root = cat.add_agent_root(7, "/there").unwrap();
        let source = Elsewhere(there.clone());
        let opts = ScanOptions::default();
        let scan = |cat: &mut Catalog| {
            let r = cat.scan_with(&root, &source, &opts, &mut |_| {}).unwrap();
            (r.added, r.moved, r.duplicates, r.unchanged, r.missing)
        };
        // One photo, two files; and it stays that way.
        assert_eq!(scan(&mut cat), (1, 0, 1, 0, 0));
        assert_eq!(scan(&mut cat), (0, 0, 0, 2, 0));
        // A rename there is a move.
        std::fs::rename(there.join("copy.jpg"), there.join("renamed.jpg")).unwrap();
        assert_eq!(scan(&mut cat), (0, 1, 0, 1, 0));

        // The same photo here is another file of it, taking nothing from there.
        let here = tmp.path().join("here");
        write_jpeg(&here.join("a.jpg"), 1);
        let r = cat.scan(&here, &opts, &mut |_| {}).unwrap();
        assert_eq!((r.added, r.moved, r.duplicates), (0, 0, 1));
        assert_eq!(scan(&mut cat), (0, 0, 0, 2, 0));
        let photos = cat.query(&Default::default()).unwrap();
        assert_eq!(photos.len(), 1);
        assert_eq!(cat.photo(photos[0].id).unwrap().files.len(), 3);
    }

    #[test]
    fn other_programs_libraries_are_never_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("Pictures");
        write_jpeg(&lib.join("a.jpg"), 1);
        write_jpeg(&lib.join("Photo Booth Library/Pictures/b.jpg"), 2);
        write_jpeg(&lib.join("Photos Library.photoslibrary/originals/c.jpg"), 3);
        let mut cat = Catalog::open(tmp.path().join("cat.sqlite")).unwrap();
        assert_eq!(scan(&mut cat, &lib).files_seen, 1);
        // One cataloged there before (it was looked into once) isn't gone.
        cat.conn
            .execute(
                "UPDATE folders SET rel_path = 'Photo Booth Library/Pictures'",
                [],
            )
            .unwrap();
        write_jpeg(&lib.join("other.jpg"), 4);
        fs::remove_file(lib.join("a.jpg")).unwrap();
        assert_eq!(scan(&mut cat, &lib).missing, 0);
        cat.conn
            .execute("UPDATE files SET missing = 1", [])
            .unwrap();
        assert_eq!(scan(&mut cat, &lib).recovered, 2);
    }

    #[test]
    fn a_folder_that_never_answers_is_given_up_on() {
        let limit = Duration::from_millis(80);
        let e = unless_stalled(limit, "/share".into(), |at| {
            *at.lock().unwrap() = (Instant::now(), "/share/2026".into());
            std::thread::sleep(Duration::from_secs(5));
        })
        .unwrap_err();
        assert!(
            e.to_string().starts_with("/share/2026 isn't answering"),
            "{e}"
        );
        // Slow, but getting somewhere: that's waited for.
        let n = unless_stalled(limit, "/share".into(), |at| {
            for i in 0..8 {
                std::thread::sleep(Duration::from_millis(25));
                *at.lock().unwrap() = (Instant::now(), format!("/share/{i}").into());
            }
            8
        });
        assert_eq!(n.unwrap(), 8);
    }
}
