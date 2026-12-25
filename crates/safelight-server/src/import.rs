//! Folder browsing (to pick an import source; see `safelight_catalog::browse`) and
//! background imports.
//!
//! Browsing lists directory names on the server to signed-in users. Safelight treats
//! every account as trusted (it's a household app); per-user permissions come later.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use safelight_catalog::browse::{Places, browse};
use safelight_catalog::{Catalog, ImportOptions};
use safelight_protocol::{Event, ImportPlan, Response};

use crate::AppState;

impl AppState {
    pub(crate) async fn browse(self: &Arc<Self>, path: Option<String>) -> Result<Response, String> {
        let roots: Vec<PathBuf> = self
            .read(|c| c.roots())
            .await?
            .into_iter()
            .map(|r| r.path)
            .collect();
        let places = Places {
            libraries: roots,
            home: true,
            ..Default::default()
        };
        tokio::task::spawn_blocking(move || browse(path.as_deref(), &places))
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
