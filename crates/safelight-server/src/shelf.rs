//! Importing files as they arrive from elsewhere (a browser, a paired computer): each one
//! that came whole is put on a shelf, and every few seconds what's there is taken and
//! imported, so photos can be looked at while more are on their way.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use safelight_protocol::Event;

use crate::AppState;
use crate::remote_import::lock;

/// Batches are at least this far apart: everyone's grid is refreshed after each.
const BATCH_EVERY: Duration = Duration::from_secs(4);

/// Where files that arrived wait, in a transfer's folder.
pub(crate) struct Shelf {
    dir: PathBuf,
    /// Held while it's added to or cleared.
    moving: Mutex<()>,
    /// Something was put on it, or no more will be.
    pub(crate) wake: tokio::sync::Notify,
}

/// What a transfer's batches came to.
#[derive(Default)]
pub(crate) struct Totals {
    pub(crate) imported: u64,
    pub(crate) converted: u64,
    pub(crate) already_in_library: u64,
    pub(crate) failed: u64,
}

impl Totals {
    fn add(&mut self, r: &safelight_catalog::ImportReport) {
        self.imported += r.imported;
        self.converted += r.converted;
        self.already_in_library += r.already_in_library;
        self.failed += r.failed.len() as u64;
    }

    pub(crate) fn finished(self) -> Event {
        Event::ImportFinished {
            imported: self.imported,
            converted: self.converted,
            already_in_library: self.already_in_library,
            failed: self.failed,
            error: None,
        }
    }
}

impl Shelf {
    pub(crate) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            moving: Default::default(),
            wake: tokio::sync::Notify::new(),
        }
    }

    /// (Hidden: a transfer's own files are beside them.)
    fn waiting(&self) -> PathBuf {
        self.dir.join(".shelf")
    }

    fn batch(&self) -> PathBuf {
        self.dir.join(".batch")
    }

    /// Put the file at `arrived` on it as `rel` (a path below it, already vetted), or in a
    /// folder `other` if that's taken.
    pub(crate) fn put(&self, arrived: &Path, rel: &Path, other: &str) -> std::io::Result<()> {
        {
            let _moving = lock(&self.moving);
            let mut to = self.waiting().join(rel);
            if to.exists() {
                to = self.waiting().join(other).join(rel);
            }
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(arrived, to)?;
        }
        self.wake.notify_one();
        Ok(())
    }

    /// Clear it for an import: whether there is a batch now (perhaps one an earlier try
    /// didn't finish).
    fn take(&self) -> std::io::Result<bool> {
        let _moving = lock(&self.moving);
        if self.batch().is_dir() {
            return Ok(true);
        }
        if !self.waiting().is_dir() {
            return Ok(false);
        }
        std::fs::rename(self.waiting(), self.batch())?;
        Ok(true)
    }
}

impl AppState {
    /// Import what's put on `shelf` until `over` says no more will be. `idle` runs now and
    /// then while there's nothing. On an error what's there stays, for a next try.
    pub(crate) async fn import_from_shelf(
        self: &Arc<Self>,
        shelf: &Shelf,
        destination: &str,
        convert_to_dng: bool,
        over: impl Fn() -> bool,
        mut idle: impl FnMut(),
    ) -> Result<Totals, String> {
        let mut totals = Totals::default();
        let mut next_batch = Instant::now();
        loop {
            while Instant::now() < next_batch && !over() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            // (Asked first: what's put there before it's over is still taken.)
            let last = over();
            if shelf.take().map_err(|e| e.to_string())? {
                let began = Instant::now();
                let report = self
                    .import_batch(&shelf.batch(), destination, convert_to_dng)
                    .await?;
                totals.add(&report);
                // Less often where looking through the library's folder takes long.
                let scan = report.scan.map_or(0, |s| s.elapsed_ms);
                next_batch = began + BATCH_EVERY.max(Duration::from_millis(scan * 8));
            } else if last {
                return Ok(totals);
            } else {
                let _ = tokio::time::timeout(Duration::from_secs(5), shelf.wake.notified()).await;
                idle();
            }
        }
    }

    async fn import_batch(
        self: &Arc<Self>,
        batch: &Path,
        destination: &str,
        convert_to_dng: bool,
    ) -> Result<safelight_catalog::ImportReport, String> {
        // (Cancelling stops the transfer; photos that are here are imported.)
        let turn = loop {
            match self.library_turn("Import").await {
                Ok(turn) => break turn,
                Err(_) => tokio::time::sleep(Duration::from_millis(300)).await,
            }
        };
        let opts = safelight_catalog::ImportOptions {
            destination: PathBuf::from(destination),
            convert_to_dng,
            dry_run: false,
            scan: Default::default(),
        };
        let (catalog, folder) = (self.catalog_path.clone(), batch.to_path_buf());
        let report = tokio::task::spawn_blocking(move || {
            safelight_catalog::Catalog::open(&catalog)
                .and_then(|mut cat| cat.import_from(&folder, &opts, &mut |_| {}))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        drop(turn);
        for (path, why) in &report.failed {
            // (Its original is where it came from.)
            tracing::warn!("{}: {why}", path.display());
        }
        if let Err(e) = tokio::fs::remove_dir_all(batch).await {
            return Err(format!("{}: {e}", batch.display()));
        }
        if report.imported > 0 {
            self.scene_cache.clear();
            self.emit(Event::LibraryChanged);
        }
        Ok(report)
    }
}
