//! Folder browsing (to pick an import source) and background imports.
//!
//! Browsing lists directory names on the server to signed-in users. Safelight treats
//! every account as trusted (it's a household app); per-user permissions come later.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use safelight_catalog::{Catalog, ImportOptions};
use safelight_core::MediaKind;
use safelight_protocol::{DirEntry, DirListing, Event, ImportPlan, Response};

use crate::AppState;

const MAX_ENTRIES: usize = 2000;
/// macOS system volumes that show up under /Volumes but never hold photos.
const SYSTEM_VOLUMES: &[&str] = &[
    "Recovery",
    "Preboot",
    "VM",
    "Update",
    "xarts",
    "iSCPreboot",
    "Hardware",
];

fn is_card(path: &Path) -> bool {
    path.join("DCIM").is_dir()
}

/// Mounted removable/external volumes, where camera cards show up.
fn volumes() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut add_children = |dir: &Path, depth: usize| {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            // Skip symlinks: on macOS the boot volume appears in /Volumes as a link to "/".
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            let name = e.file_name().to_string_lossy().into_owned();
            if !is_dir || name.starts_with('.') || SYSTEM_VOLUMES.contains(&name.as_str()) {
                continue;
            }
            if depth == 0 {
                out.push(path);
            } else if let Ok(inner) = std::fs::read_dir(&path) {
                // /media/<user>/<volume>, /run/media/<user>/<volume>
                out.extend(inner.flatten().map(|i| i.path()).filter(|p| p.is_dir()));
            }
        }
    };
    add_children(Path::new("/Volumes"), 0);
    add_children(Path::new("/mnt"), 0);
    add_children(Path::new("/media"), 1);
    add_children(Path::new("/run/media"), 1);
    out
}

fn entry(path: &Path, roots: &[PathBuf], name: Option<String>) -> DirEntry {
    DirEntry {
        name: name.unwrap_or_else(|| {
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string())
        }),
        path: path.display().to_string(),
        is_card: is_card(path),
        is_library: roots.iter().any(|r| r == path),
    }
}

pub fn browse(path: Option<&str>, roots: &[PathBuf]) -> Result<DirListing, String> {
    let Some(path) = path else {
        // Starting points: cards first, then other volumes, libraries, home.
        let mut vols: Vec<DirEntry> = volumes().iter().map(|v| entry(v, roots, None)).collect();
        vols.sort_by_key(|e| (!e.is_card, e.name.to_lowercase()));
        let mut entries = vols;
        entries.extend(
            roots
                .iter()
                .map(|r| entry(r, roots, Some(format!("{} (library)", r.display())))),
        );
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            entries.push(entry(&home, roots, Some("Home".into())));
        }
        return Ok(DirListing {
            path: None,
            parent: None,
            entries,
            photo_count: 0,
        });
    };
    let dir = Path::new(path)
        .canonicalize()
        .map_err(|e| format!("{path}: {e}"))?;
    if !dir.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    let mut entries = Vec::new();
    let mut photo_count = 0;
    for e in std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
    {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_dir() {
            if entries.len() < MAX_ENTRIES {
                entries.push(entry(&e.path(), roots, Some(name)));
            }
        } else if Path::new(&name)
            .extension()
            .and_then(|x| x.to_str())
            .and_then(MediaKind::from_extension)
            .is_some()
        {
            photo_count += 1;
        }
    }
    entries.sort_by_key(|e| e.name.to_lowercase());
    Ok(DirListing {
        parent: dir.parent().map(|p| p.display().to_string()),
        path: Some(dir.display().to_string()),
        entries,
        photo_count,
    })
}

impl AppState {
    pub(crate) async fn browse(self: &Arc<Self>, path: Option<String>) -> Result<Response, String> {
        let roots: Vec<PathBuf> = self
            .read(|c| c.roots())
            .await?
            .into_iter()
            .map(|r| r.path)
            .collect();
        tokio::task::spawn_blocking(move || browse(path.as_deref(), &roots))
            .await
            .map_err(|e| e.to_string())?
            .map(Response::Directory)
    }

    pub(crate) async fn import(
        self: &Arc<Self>,
        source: String,
        destination: String,
        convert_to_dng: bool,
        dry_run: bool,
    ) -> Result<Response, String> {
        // Only into existing libraries: the web UI must not create new roots anywhere.
        let dest = PathBuf::from(&destination);
        let inside_library = self
            .read(move |c| c.root_for_path(&dest).map(|r| r.is_some()))
            .await?;
        if !inside_library {
            return Err(format!(
                "{destination} is not inside a Safelight library folder"
            ));
        }
        let opts = ImportOptions {
            destination: PathBuf::from(destination),
            convert_to_dng,
            dry_run,
            scan: Default::default(),
        };
        let catalog_path = self.catalog_path.clone();

        if dry_run {
            return tokio::task::spawn_blocking(move || {
                let mut cat = Catalog::open(&catalog_path).map_err(|e| e.to_string())?;
                let r = cat
                    .import_from(Path::new(&source), &opts, &mut |_, _| {})
                    .map_err(|e| e.to_string())?;
                Ok(Response::ImportPlan(ImportPlan {
                    found: r.found,
                    to_import: r.imported,
                    to_convert: r.converted,
                    already_in_library: r.already_in_library,
                    sample: r
                        .planned
                        .iter()
                        .take(50)
                        .map(|(a, b)| (a.display().to_string(), b.display().to_string()))
                        .collect(),
                    failed: r
                        .failed
                        .iter()
                        .take(50)
                        .map(|(p, e)| (p.display().to_string(), e.clone()))
                        .collect(),
                }))
            })
            .await
            .map_err(|e| e.to_string())?;
        }

        // One long-running library job at a time (scan or import).
        if self.scanning.swap(true, Ordering::SeqCst) {
            return Err("a scan or import is already running".into());
        }
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut last = Instant::now();
            let result = Catalog::open(&catalog_path).and_then(|mut cat| {
                cat.import_from(Path::new(&source), &opts, &mut |done, total| {
                    if done == total || last.elapsed() > Duration::from_millis(150) {
                        last = Instant::now();
                        state.emit(Event::ImportProgress { done, total });
                    }
                })
            });
            state.scanning.store(false, Ordering::SeqCst);
            state.scene_cache.clear();
            match result {
                Ok(r) => {
                    tracing::info!(
                        "imported {} from {} ({} converted, {} already in library, {} failed)",
                        r.imported,
                        source,
                        r.converted,
                        r.already_in_library,
                        r.failed.len()
                    );
                    state.emit(Event::ImportFinished {
                        imported: r.imported,
                        converted: r.converted,
                        already_in_library: r.already_in_library,
                        failed: r.failed.len() as u64,
                        error: None,
                    });
                }
                Err(e) => state.emit(Event::ImportFinished {
                    imported: 0,
                    converted: 0,
                    already_in_library: 0,
                    failed: 0,
                    error: Some(e.to_string()),
                }),
            }
            state.emit(Event::LibraryChanged);
        });
        Ok(Response::ImportStarted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_folders_counts_photos_and_flags_cards() {
        let tmp = tempfile::tempdir().unwrap();
        let card = tmp.path().join("EOS_DIGITAL");
        std::fs::create_dir_all(card.join("DCIM/100CANON")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".hidden")).unwrap();
        std::fs::write(tmp.path().join("a.CR3"), b"x").unwrap();
        std::fs::write(tmp.path().join("notes.txt"), b"x").unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let listing = browse(Some(root.to_str().unwrap()), std::slice::from_ref(&root)).unwrap();
        assert_eq!(listing.photo_count, 1);
        assert_eq!(listing.entries.len(), 1, "hidden folders are skipped");
        assert!(listing.entries[0].is_card);
        assert!(browse(Some("/definitely/not/here"), &[]).is_err());
        let start = browse(None, std::slice::from_ref(&root)).unwrap();
        assert!(
            start
                .entries
                .iter()
                .any(|e| e.is_library && e.path == root.display().to_string())
        );
    }
}
