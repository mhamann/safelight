//! Importing from a memory card (or any folder) into the library: copy, or convert
//! proprietary raws to DNG, into `<destination>/YYYY/YYYY-MM-DD/`, then catalog.
//!
//! Safety rules:
//! - The source is only ever read. Nothing is moved or deleted.
//! - Every written file is fsynced, read back and re-hashed before it gets its final
//!   name, so a flaky card reader or network share can't leave a corrupt photo behind.
//! - Existing library files are never overwritten: a different photo with the same name
//!   gets a `-2`, `-3`... suffix.
//! - Re-importing the same card is a no-op: source files are recognized by content hash,
//!   including after DNG conversion (the `import_sources` table remembers them).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use chrono::{Datelike, NaiveDate};
use rayon::prelude::*;
use rusqlite::params;
use safelight_core::{MediaKind, SourceFile};

use crate::scan::{ScanReport, discover, file_for_path};
use crate::{Catalog, CatalogError, Result, ScanOptions, now};

#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// Library folder to import into (photos land in `YYYY/YYYY-MM-DD/` below it).
    pub destination: PathBuf,
    /// Convert proprietary raws (CR3, NEF, ARW...) to lossless DNG on the way in.
    pub convert_to_dng: bool,
    /// Plan only: report what would happen, write nothing.
    pub dry_run: bool,
    /// How the imported files are cataloged afterwards.
    pub scan: ScanOptions,
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct ImportReport {
    pub found: u64,
    pub imported: u64,
    pub converted: u64,
    /// Already in the library (same content), so skipped.
    pub already_in_library: u64,
    pub bytes_written: u64,
    /// `(source, destination)` for every file imported (or, in a dry run, to be imported).
    pub planned: Vec<(PathBuf, PathBuf)>,
    pub failed: Vec<(PathBuf, String)>,
    pub scan: Option<ScanReport>,
    pub elapsed_ms: u64,
}

/// A source file ready to be written.
struct Ready {
    source: PathBuf,
    source_hash: [u8; 32],
    dest_dir: String,
    dest_name: String,
    bytes: Arc<Vec<u8>>,
    converted: bool,
    /// Copied from `source` file to file (videos: too big to hold in memory).
    stream: bool,
}

enum Prepared {
    Ready(Ready),
    Known,
}

fn date_folder(date: NaiveDate) -> String {
    format!(
        "{:04}/{:04}-{:02}-{:02}",
        date.year(),
        date.year(),
        date.month(),
        date.day()
    )
}

fn file_date(path: &Path) -> Option<NaiveDate> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(chrono::DateTime::<chrono::Local>::from(modified).date_naive())
}

fn to_dng(data: Arc<Vec<u8>>, name: &str) -> std::result::Result<Vec<u8>, String> {
    use rawler::dng::convert::{ConvertParams, convert_raw_source};
    let params = ConvertParams {
        embedded: false,
        software: concat!("Safelight ", env!("CARGO_PKG_VERSION")).into(),
        ..Default::default()
    };
    let source = rawler::rawsource::RawSource::new_from_shared_vec(data);
    let mut out = Cursor::new(Vec::new());
    convert_raw_source(&source, &mut out, name, &params)
        .map_err(|e| format!("DNG conversion: {e}"))?;
    Ok(out.into_inner())
}

fn prepare(
    found: &crate::scan::Found,
    known: &HashSet<[u8; 32]>,
    opts: &ImportOptions,
) -> std::result::Result<Prepared, String> {
    let stream = found.kind.is_video();
    let (data, source_hash) = if stream {
        (Arc::new(Vec::new()), hash_file(&found.abs)?)
    } else {
        let data = Arc::new(fs::read(&found.abs).map_err(|e| format!("read: {e}"))?);
        let hash = *blake3::hash(&data).as_bytes();
        (data, hash)
    };
    if known.contains(&source_hash) {
        return Ok(Prepared::Known);
    }
    let meta =
        safelight_decode::read_metadata(&found.abs, found.kind, data.clone()).unwrap_or_default();
    let date = meta
        .capture_time
        .map(|t| t.date())
        .or_else(|| file_date(&found.abs))
        .ok_or("no capture date and no file date")?;
    let convert = opts.convert_to_dng && found.kind == MediaKind::Raw;
    let (dest_name, bytes) = if convert {
        let stem = Path::new(&found.name)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        // Dry runs only plan; skip the (expensive) conversion.
        let bytes = if opts.dry_run {
            Arc::new(Vec::new())
        } else {
            Arc::new(to_dng(data, &found.name)?)
        };
        (format!("{stem}.dng"), bytes)
    } else {
        (found.name.clone(), data)
    };
    Ok(Prepared::Ready(Ready {
        source: found.abs.clone(),
        source_hash,
        dest_dir: date_folder(date),
        dest_name,
        bytes,
        converted: convert,
        stream,
    }))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// `dir/name`, or the first free `stem-N.ext` beside it.
fn free_name(dir: &Path, name: &str) -> PathBuf {
    let (stem, ext) = name
        .rsplit_once('.')
        .map(|(s, e)| (s, format!(".{e}")))
        .unwrap_or((name, String::new()));
    std::iter::once(dir.join(name))
        .chain((2..).map(|n| dir.join(format!("{stem}-{n}{ext}"))))
        .find(|p| !p.exists())
        .expect("some name is free")
}

/// A file's content hash, read from disk (memory-mapped) rather than into memory.
fn hash_file(path: &Path) -> std::result::Result<[u8; 32], String> {
    let mut hasher = blake3::Hasher::new();
    hasher
        .update_mmap_rayon(path)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(*hasher.finalize().as_bytes())
}

/// [`write_verified`] for a big file: copied file to file and checked by hash.
fn copy_verified(
    dir: &Path,
    name: &str,
    source: &Path,
    hash: &[u8; 32],
) -> std::result::Result<Option<PathBuf>, String> {
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let (stem, ext) = name
        .rsplit_once('.')
        .map(|(s, e)| (s, format!(".{e}")))
        .unwrap_or((name, String::new()));
    let mut target = dir.join(name);
    let mut n = 1;
    while target.exists() {
        if hash_file(&target).is_ok_and(|h| h == *hash) {
            return Ok(None);
        }
        n += 1;
        target = dir.join(format!("{stem}-{n}{ext}"));
    }
    let tmp = dir.join(format!(".{name}.safelight-import"));
    if let Err(e) = fs::copy(source, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("copy to {}: {e}", tmp.display()));
    }
    if hash_file(&tmp).ok() != Some(*hash) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "verification failed writing {}: content differs after copy",
            target.display()
        ));
    }
    fs::rename(&tmp, &target).map_err(|e| format!("rename to {}: {e}", target.display()))?;
    Ok(Some(target))
}

/// Write `bytes` to `dir/name` (or a suffixed name if a different file is there).
/// Returns the final path, or `None` if an identical file already exists.
fn write_verified(
    dir: &Path,
    name: &str,
    bytes: &[u8],
) -> std::result::Result<Option<PathBuf>, String> {
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let hash = blake3::hash(bytes);
    let (stem, ext) = name
        .rsplit_once('.')
        .map(|(s, e)| (s, format!(".{e}")))
        .unwrap_or((name, String::new()));
    let mut target = dir.join(name);
    let mut n = 1;
    while target.exists() {
        if fs::read(&target).is_ok_and(|existing| blake3::hash(&existing) == hash) {
            return Ok(None);
        }
        n += 1;
        target = dir.join(format!("{stem}-{n}{ext}"));
    }
    // Hidden temp name: scans ignore dotfiles, so a crash never catalogs a partial file.
    let tmp = dir.join(format!(".{name}.safelight-import"));
    let result = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("write {}: {e}", tmp.display()));
    }
    match fs::read(&tmp) {
        Ok(back) if blake3::hash(&back) == hash => {}
        Ok(_) => {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "verification failed writing {}: content differs after write",
                target.display()
            ));
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(format!("verify {}: {e}", tmp.display()));
        }
    }
    fs::rename(&tmp, &target).map_err(|e| format!("rename to {}: {e}", target.display()))?;
    Ok(Some(target))
}

impl Catalog {
    pub fn import_from(
        &mut self,
        source: &Path,
        opts: &ImportOptions,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<ImportReport> {
        let started = Instant::now();
        if !source.is_dir() {
            return Err(CatalogError::RootUnavailable(source.to_path_buf()));
        }
        let source = source.canonicalize()?;
        if !opts.dry_run {
            fs::create_dir_all(&opts.destination)?;
        }
        let dest = opts
            .destination
            .canonicalize()
            .unwrap_or_else(|_| opts.destination.clone());
        if source.starts_with(&dest) || dest.starts_with(&source) {
            return Err(CatalogError::Invalid(format!(
                "source {} and destination {} overlap",
                source.display(),
                dest.display()
            )));
        }
        // The destination must be inside a library root so the new files get cataloged.
        let root = match self.root_for_path(&dest)? {
            Some(r) => Some(r),
            None if opts.dry_run => None,
            None => Some(self.add_root(&dest)?),
        };

        let mut report = ImportReport::default();
        let mut walk = ScanReport::default();
        let found = discover(&source, &self.excluded_folders()?, &mut walk)?;
        report.failed.extend(walk.failed);
        report.found = found.len() as u64;
        let total = report.found;

        let known: HashSet<[u8; 32]> = {
            let mut stmt = self
                .conn
                .prepare("SELECT hash FROM files UNION SELECT source_hash FROM import_sources")?;
            stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?
                .filter_map(|h| h.ok().and_then(|h| h.try_into().ok()))
                .collect()
        };

        let mut imported: Vec<([u8; 32], String, PathBuf)> = Vec::new();
        let (sender, receiver) =
            crossbeam_channel::bounded::<(PathBuf, std::result::Result<Prepared, String>)>(8);
        std::thread::scope(|s| {
            let known = &known;
            s.spawn(move || {
                found.into_par_iter().for_each_with(sender, |tx, f| {
                    let result = prepare(&f, known, opts);
                    let _ = tx.send((f.abs, result));
                });
            });

            // Identical files on one card (e.g. copied folders) are imported once. Workers
            // finish in any order, so the copy that keeps its name is decided by source
            // path order, not by timing: if a later-arriving duplicate has an earlier
            // path, the already-written library file is renamed to its name.
            struct Winner {
                source: PathBuf,
                planned: usize,
                imported: Option<usize>,
            }
            let mut winners: HashMap<[u8; 32], Winner> = HashMap::new();
            let mut done = 0;
            for (path, result) in receiver {
                done += 1;
                match result {
                    Err(e) => report.failed.push((path, e)),
                    Ok(Prepared::Known) => report.already_in_library += 1,
                    Ok(Prepared::Ready(r)) if winners.contains_key(&r.source_hash) => {
                        report.already_in_library += 1;
                        let w = winners.get_mut(&r.source_hash).expect("checked");
                        if r.source < w.source {
                            let target = dest.join(&r.dest_dir).join(&r.dest_name);
                            let current = report.planned[w.planned].1.clone();
                            let renamed = if opts.dry_run || current == target {
                                Ok(target)
                            } else {
                                let free = free_name(&dest.join(&r.dest_dir), &r.dest_name);
                                fs::rename(&current, &free).map(|_| free)
                            };
                            match renamed {
                                Ok(target) => {
                                    report.planned[w.planned] = (r.source.clone(), target.clone());
                                    if let Some(i) = w.imported {
                                        imported[i].1 = file_name(&r.source);
                                        imported[i].2 = target;
                                    }
                                    w.source = r.source;
                                }
                                Err(e) => report.failed.push((r.source, format!("rename: {e}"))),
                            }
                        }
                    }
                    Ok(Prepared::Ready(r)) => {
                        let dir = dest.join(&r.dest_dir);
                        if opts.dry_run {
                            winners.insert(
                                r.source_hash,
                                Winner {
                                    source: r.source.clone(),
                                    planned: report.planned.len(),
                                    imported: None,
                                },
                            );
                            report.planned.push((r.source, dir.join(&r.dest_name)));
                            report.imported += 1;
                            report.converted += r.converted as u64;
                        } else {
                            let written = if r.stream {
                                copy_verified(&dir, &r.dest_name, &r.source, &r.source_hash)
                            } else {
                                write_verified(&dir, &r.dest_name, &r.bytes)
                            };
                            match written {
                                Ok(Some(target)) => {
                                    report.bytes_written += if r.stream {
                                        fs::metadata(&target).map_or(0, |m| m.len())
                                    } else {
                                        r.bytes.len() as u64
                                    };
                                    report.imported += 1;
                                    report.converted += r.converted as u64;
                                    winners.insert(
                                        r.source_hash,
                                        Winner {
                                            source: r.source.clone(),
                                            planned: report.planned.len(),
                                            imported: Some(imported.len()),
                                        },
                                    );
                                    imported.push((
                                        r.source_hash,
                                        file_name(&r.source),
                                        target.clone(),
                                    ));
                                    report.planned.push((r.source, target));
                                }
                                Ok(None) => report.already_in_library += 1,
                                Err(e) => report.failed.push((r.source, e)),
                            }
                        }
                    }
                }
                progress(done, total);
            }
        });

        if let Some(root) = root.filter(|_| !opts.dry_run && report.imported > 0) {
            report.scan = Some(self.scan(&root.path, &opts.scan, &mut |_| {})?);
            let tx = self.conn.transaction()?;
            for (hash, name, path) in &imported {
                let file_id = file_for_path(&tx, path)?.map(|(file, _)| file);
                tx.execute(
                    "INSERT OR IGNORE INTO import_sources (source_hash, source_name, file_id, imported_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![&hash[..], name, file_id, now()],
                )?;
            }
            tx.commit()?;
        }
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(report)
    }
}

/// What another computer's folder holds, for [`Catalog::plan_remote`].
#[derive(Debug, Default, Clone)]
pub struct Survey {
    pub files: Vec<SourceFile>,
    /// `(path below the folder, why)` for files that couldn't be read.
    pub failed: Vec<(String, String)>,
}

/// Hash every photo and video in `folder` and find when each was taken, reading each
/// file once (what an agent does before an import; nothing is written). `permits`
/// vets each file's real path (links are followed), so links can't reach past what's
/// shared. `progress(done, total)` is called from worker threads.
pub fn survey(
    folder: &Path,
    permits: &(dyn Fn(&Path) -> bool + Sync),
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<Survey> {
    if !folder.is_dir() {
        return Err(CatalogError::RootUnavailable(folder.to_path_buf()));
    }
    let folder = crate::browse::canonical(folder)?;
    let mut walk = ScanReport::default();
    let found = discover(&folder, &[], &mut walk)?;
    let total = found.len() as u64;
    let done = std::sync::atomic::AtomicU64::new(0);
    progress(0, total);
    let results: Vec<(String, std::result::Result<SourceFile, String>)> = found
        .into_par_iter()
        .map(|f| {
            let rel_path = if f.rel_dir.is_empty() {
                f.name.clone()
            } else {
                format!("{}/{}", f.rel_dir.replace('\\', "/"), f.name)
            };
            let result = (|| {
                let real = crate::browse::canonical(&f.abs).map_err(|e| e.to_string())?;
                if !permits(&real) {
                    return Err("links outside the shared folders".to_owned());
                }
                let (data, hash) = if f.kind.is_video() {
                    (Arc::new(Vec::new()), hash_file(&f.abs)?)
                } else {
                    let data = Arc::new(fs::read(&f.abs).map_err(|e| format!("read: {e}"))?);
                    let hash = *blake3::hash(&data).as_bytes();
                    (data, hash)
                };
                let date = safelight_decode::read_metadata(&f.abs, f.kind, data)
                    .ok()
                    .and_then(|m| m.capture_time)
                    .map(|t| t.date())
                    .or_else(|| file_date(&f.abs));
                Ok(SourceFile {
                    rel_path: rel_path.clone(),
                    size: f.size,
                    mtime_ns: f.mtime_ns,
                    hash,
                    date,
                })
            })();
            let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            progress(n, total);
            (rel_path, result)
        })
        .collect();
    let mut out = Survey::default();
    for (rel, r) in results {
        match r {
            Ok(f) => out.files.push(f),
            Err(e) => out.failed.push((rel, e)),
        }
    }
    out.failed.extend(walk.failed.into_iter().map(|(p, e)| {
        let rel = p.strip_prefix(&folder).unwrap_or(&p).display().to_string();
        (rel, e)
    }));
    out.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(out)
}

/// What importing a surveyed folder would do.
#[derive(Debug, Default, Clone)]
pub struct RemotePlan {
    /// Indices into the survey's files of those to bring over: content the library
    /// doesn't have, each once (the first by path when a folder holds copies).
    pub wanted: Vec<usize>,
    pub already_in_library: u64,
    pub to_convert: u64,
    /// `(source path, destination)` for some of `wanted` (the destination's final name
    /// may get a `-2` if taken).
    pub sample: Vec<(String, String)>,
}

impl Catalog {
    /// Plan importing a folder on another computer into `destination`.
    pub fn plan_remote(
        &self,
        files: &[SourceFile],
        destination: &Path,
        convert_to_dng: bool,
    ) -> Result<RemotePlan> {
        let known: HashSet<[u8; 32]> = {
            let mut stmt = self
                .conn
                .prepare("SELECT hash FROM files UNION SELECT source_hash FROM import_sources")?;
            stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?
                .filter_map(|h| h.ok().and_then(|h| h.try_into().ok()))
                .collect()
        };
        let mut plan = RemotePlan::default();
        let mut seen = HashSet::new();
        for (i, f) in files.iter().enumerate() {
            if known.contains(&f.hash) || !seen.insert(f.hash) {
                plan.already_in_library += 1;
                continue;
            }
            let name = f.rel_path.rsplit('/').next().unwrap_or(&f.rel_path);
            let kind = Path::new(name)
                .extension()
                .and_then(|x| x.to_str())
                .and_then(MediaKind::from_extension);
            let convert = convert_to_dng && kind == Some(MediaKind::Raw);
            plan.to_convert += convert as u64;
            if plan.sample.len() < 50 {
                let dest_name = if convert {
                    let stem = Path::new(name)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    format!("{stem}.dng")
                } else {
                    name.to_owned()
                };
                let folder = f
                    .date
                    .map(date_folder)
                    .unwrap_or_else(|| "(undated)".into());
                plan.sample.push((
                    f.rel_path.clone(),
                    destination
                        .join(folder)
                        .join(dest_name)
                        .display()
                        .to_string(),
                ));
            }
            plan.wanted.push(i);
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDateTime;
    use safelight_core::PhotoMetadata;

    /// A JPEG with an EXIF capture time, like a camera would write.
    fn camera_jpeg(path: &Path, seed: u8, taken: &str) {
        crate::test_util::write_jpeg(path, seed);
        let taken = NaiveDateTime::parse_from_str(taken, "%Y-%m-%d %H:%M:%S").unwrap();
        let meta = PhotoMetadata {
            capture_time: Some(taken),
            ..Default::default()
        };
        let exif = safelight_decode::exif_out::exif_block(&meta, "test camera").unwrap();
        let bytes = safelight_decode::exif_out::jpeg_with_exif(fs::read(path).unwrap(), &exif);
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn imports_into_dated_folders_once() {
        let tmp = tempfile::tempdir().unwrap();
        let card = tmp.path().join("EOS_DIGITAL/DCIM/100CANON");
        camera_jpeg(&card.join("IMG_0001.JPG"), 1, "2025-12-25 09:30:00");
        camera_jpeg(&card.join("IMG_0002.JPG"), 2, "2025-12-25 10:00:00");
        camera_jpeg(&card.join("IMG_0003.JPG"), 3, "2025-12-26 08:00:00");
        fs::copy(card.join("IMG_0001.JPG"), card.join("copy-of-0001.JPG")).unwrap();
        let library = tmp.path().join("Pictures");
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        let opts = ImportOptions {
            destination: library.clone(),
            convert_to_dng: true, // JPEGs are never converted
            dry_run: true,
            scan: Default::default(),
        };

        // Dry run: a plan, nothing written.
        let plan = cat
            .import_from(&tmp.path().join("EOS_DIGITAL"), &opts, &mut |_, _| {})
            .unwrap();
        assert_eq!((plan.found, plan.imported, plan.converted), (4, 3, 0));
        assert!(!library.exists());

        let opts = ImportOptions {
            dry_run: false,
            ..opts
        };
        let r = cat
            .import_from(&tmp.path().join("EOS_DIGITAL"), &opts, &mut |_, _| {})
            .unwrap();
        assert_eq!((r.imported, r.already_in_library), (3, 1), "{r:?}");
        assert!(r.failed.is_empty(), "{:?}", r.failed);
        let lib = library.canonicalize().unwrap();
        assert!(lib.join("2025/2025-12-25/IMG_0001.JPG").is_file());
        assert!(lib.join("2025/2025-12-25/IMG_0002.JPG").is_file());
        assert!(lib.join("2025/2025-12-26/IMG_0003.JPG").is_file());
        assert_eq!(r.scan.as_ref().unwrap().added, 3);
        assert_eq!(cat.stats().unwrap().photos, 3);
        let leftovers = walkdir::WalkDir::new(&lib)
            .into_iter()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .ends_with(".safelight-import")
            })
            .count();
        assert_eq!(leftovers, 0, "no temp files left behind");

        // Same card again: nothing to do.
        let again = cat
            .import_from(&tmp.path().join("EOS_DIGITAL"), &opts, &mut |_, _| {})
            .unwrap();
        assert_eq!((again.imported, again.already_in_library), (0, 4));

        // A different photo with a clashing name gets a suffix, never an overwrite.
        let card2 = tmp.path().join("card2");
        camera_jpeg(&card2.join("IMG_0001.JPG"), 9, "2025-12-25 11:00:00");
        let r = cat.import_from(&card2, &opts, &mut |_, _| {}).unwrap();
        assert_eq!(r.imported, 1);
        assert!(lib.join("2025/2025-12-25/IMG_0001-2.JPG").is_file());
        assert_eq!(cat.stats().unwrap().photos, 4);

        // Importing the library into itself is refused.
        assert!(cat.import_from(&library, &opts, &mut |_, _| {}).is_err());
    }

    #[test]
    fn duplicate_names_are_resolved_by_path_order_not_timing() {
        for round in 0..10 {
            let tmp = tempfile::tempdir().unwrap();
            let card = tmp.path().join("card");
            // Identical content under names that sort in reverse of creation order, plus
            // other files so worker completion order varies between runs.
            camera_jpeg(&card.join("z-last.JPG"), 7, "2025-12-25 09:00:00");
            for i in 0..6 {
                camera_jpeg(
                    &card.join(format!("other-{i}.JPG")),
                    20 + i,
                    "2025-12-25 10:00:00",
                );
            }
            fs::copy(card.join("z-last.JPG"), card.join("m-middle.JPG")).unwrap();
            fs::copy(card.join("z-last.JPG"), card.join("a-first.JPG")).unwrap();
            let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
            let opts = ImportOptions {
                destination: tmp.path().join("lib"),
                convert_to_dng: false,
                dry_run: round % 2 == 1,
                scan: Default::default(),
            };
            let r = cat.import_from(&card, &opts, &mut |_, _| {}).unwrap();
            assert_eq!(
                (r.imported, r.already_in_library),
                (7, 2),
                "round {round}: {r:?}"
            );
            let names: Vec<String> = r.planned.iter().map(|(_, to)| file_name(to)).collect();
            assert!(
                names.contains(&"a-first.JPG".to_string()),
                "round {round}: {names:?}"
            );
            assert!(
                !names
                    .iter()
                    .any(|n| n.starts_with("z-last") || n.starts_with("m-middle")),
                "{names:?}"
            );
            if !opts.dry_run {
                let dir = tmp
                    .path()
                    .join("lib/2025/2025-12-25")
                    .canonicalize()
                    .unwrap();
                assert!(dir.join("a-first.JPG").is_file());
                assert!(!dir.join("z-last.JPG").exists() && !dir.join("m-middle.JPG").exists());
                assert_eq!(cat.stats().unwrap().photos, 7);
            }
        }
    }

    /// Converts real raw files when `SAFELIGHT_SAMPLES` points at some.
    #[test]
    fn converts_real_raws_to_dng() {
        let Ok(dir) = std::env::var("SAFELIGHT_SAMPLES") else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let card = tmp.path().join("card");
        fs::create_dir_all(&card).unwrap();
        let mut copied = 0;
        for e in fs::read_dir(dir).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.to_lowercase().ends_with(".cr3") {
                fs::copy(e.path(), card.join(&name)).unwrap();
                copied += 1;
            }
        }
        if copied == 0 {
            return;
        }
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        let opts = ImportOptions {
            destination: tmp.path().join("lib"),
            convert_to_dng: true,
            dry_run: false,
            scan: Default::default(),
        };
        let r = cat.import_from(&card, &opts, &mut |_, _| {}).unwrap();
        assert_eq!(
            (r.imported, r.converted),
            (copied, copied),
            "{:?}",
            r.failed
        );
        let photos = cat.query(&Default::default()).unwrap();
        assert!(
            photos
                .iter()
                .all(|p| p.kind == MediaKind::Dng && p.path.ends_with(".dng"))
        );
        assert!(photos.iter().all(|p| p.capture_time.is_some()));
        // Re-import recognizes the CR3s even though the library holds DNGs.
        let again = cat.import_from(&card, &opts, &mut |_, _| {}).unwrap();
        assert_eq!((again.imported, again.already_in_library), (0, copied));
    }

    /// With ffmpeg: a phone video on a card is copied file to file (not read into
    /// memory), byte for byte, into its dated folder and cataloged.
    #[test]
    fn imports_videos_by_copying_the_file() {
        let Some(ffmpeg) = safelight_decode::video::find_tool("ffmpeg") else {
            eprintln!("no ffmpeg: skipping");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let card = tmp.path().join("card/DCIM");
        fs::create_dir_all(&card).unwrap();
        let clip = card.join("IMG_0100.MOV");
        let made = std::process::Command::new(ffmpeg)
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10",
                "-t",
                "2",
            ])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .args(["-metadata", "creation_time=2025-12-25T15:00:00Z", "-y"])
            .arg(&clip)
            .status()
            .unwrap();
        if !made.success() {
            eprintln!("this ffmpeg can't make the test clip: skipping");
            return;
        }
        let library = tmp.path().join("Pictures");
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        let opts = ImportOptions {
            destination: library.clone(),
            convert_to_dng: false,
            dry_run: false,
            scan: Default::default(),
        };
        let report = cat
            .import_from(&tmp.path().join("card"), &opts, &mut |_, _| {})
            .unwrap();
        assert_eq!(report.imported, 1, "{report:?}");
        let copied = library.join("2025/2025-12-25/IMG_0100.MOV");
        assert_eq!(fs::read(&copied).unwrap(), fs::read(&clip).unwrap());
        assert_eq!(report.bytes_written, fs::metadata(&clip).unwrap().len());
        let items = cat.grid(&Default::default()).unwrap();
        assert!(items.len() == 1 && items[0].duration.is_some());
    }

    #[test]
    fn surveys_and_plans_what_another_computer_would_send() {
        let tmp = tempfile::tempdir().unwrap();
        let library = tmp.path().join("Pictures");
        camera_jpeg(&library.join("old.jpg"), 1, "2024-05-01 12:00:00");
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&library, &Default::default(), &mut |_| {})
            .unwrap();

        let card = tmp.path().join("card");
        camera_jpeg(&card.join("DCIM/IMG_1.JPG"), 1, "2024-05-01 12:00:00"); // in library
        camera_jpeg(&card.join("DCIM/IMG_2.JPG"), 2, "2025-12-25 09:30:00");
        fs::copy(card.join("DCIM/IMG_2.JPG"), card.join("DCIM/copy.JPG")).unwrap();
        fs::write(card.join("DCIM/IMG_3.CR3"), b"not really a raw").unwrap();
        let calls = std::sync::atomic::AtomicU64::new(0);
        let progress = |_, _| {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        };
        let s = survey(&card, &|_| true, &progress).unwrap();
        assert_eq!(s.files.len(), 4);
        assert!(calls.load(std::sync::atomic::Ordering::Relaxed) >= 4);
        let two = s
            .files
            .iter()
            .find(|f| f.rel_path == "DCIM/IMG_2.JPG")
            .unwrap();
        assert_eq!(two.date, NaiveDate::from_ymd_opt(2025, 12, 25));
        assert_eq!(
            two.hash,
            *blake3::hash(&fs::read(card.join("DCIM/IMG_2.JPG")).unwrap()).as_bytes()
        );

        let dest = library.canonicalize().unwrap();
        let plan = cat.plan_remote(&s.files, &dest, true).unwrap();
        let wanted: Vec<&str> = plan
            .wanted
            .iter()
            .map(|&i| s.files[i].rel_path.as_str())
            .collect();
        // The library's copy and the card's second copy stay behind.
        assert_eq!(wanted, ["DCIM/IMG_2.JPG", "DCIM/IMG_3.CR3"]);
        assert_eq!(plan.already_in_library, 2);
        assert_eq!(plan.to_convert, 1);
        assert!(
            plan.sample[0].1.ends_with("2025/2025-12-25/IMG_2.JPG"),
            "{:?}",
            plan.sample
        );
        assert!(plan.sample[1].1.ends_with("IMG_3.dng"), "{:?}", plan.sample);

        // Nothing outside what's permitted is read.
        let none = survey(&card, &|p| !p.ends_with("IMG_2.JPG"), &|_, _| {}).unwrap();
        assert_eq!(none.files.len(), 3);
        assert_eq!(none.failed.len(), 1);
    }
}
