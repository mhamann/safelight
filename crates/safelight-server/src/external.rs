//! Changes made to the catalog by other programs (the MCP server, the CLI, another
//! server) pushed to connected clients as they happen: SQLite's `data_version` says
//! when another connection has written; photos changed since then go out as
//! `PhotosChanged`, and a changed library structure (photos added, keywords,
//! collections...) as `LibraryChanged`.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use safelight_catalog::Catalog;
use safelight_core::PhotoFilter;
use safelight_protocol::Event;

use crate::AppState;

/// How often the catalog is checked.
const EVERY: Duration = Duration::from_millis(1500);

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub fn spawn(state: Arc<AppState>) {
    let runtime = tokio::runtime::Handle::current();
    let spawned = std::thread::Builder::new()
        .name("safelight-external".into())
        .spawn(move || {
            if let Err(e) = run(&state, &runtime) {
                tracing::warn!("watching the catalog for outside changes stopped: {e}");
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("couldn't watch the catalog for outside changes: {e}");
    }
}

fn run(state: &Arc<AppState>, runtime: &tokio::runtime::Handle) -> anyhow::Result<()> {
    let catalog = Catalog::open(&state.catalog_path)?;
    let mut version = catalog.data_version()?;
    let (_, mut since) = catalog.changed_since(None)?;
    let mut signature = catalog.structure_signature()?;
    let mut sidecars = catalog.sidecars_mark()?;
    loop {
        std::thread::sleep(EVERY);
        let now = catalog.data_version()?;
        if now == version {
            continue;
        }
        version = now;
        let (ids, newest) = catalog.changed_since(since.as_deref())?;
        since = newest.or(since);
        if !ids.is_empty() {
            let items = catalog.grid(&PhotoFilter {
                ids: Some(ids),
                include_missing: true,
                ..Default::default()
            })?;
            if !items.is_empty() {
                // (Re-sending what this server already sent is harmless: clients
                // patch items in place.)
                state.emit(Event::PhotosChanged(items));
            }
        }
        // (`safelight write-xmp` leaves sidecars for other computers to this server.)
        let mark = catalog.sidecars_mark()?;
        if mark != std::mem::replace(&mut sidecars, mark) && mark.0 > 0 {
            let state = state.clone();
            runtime.spawn(async move { state.write_all_waiting_sidecars().await });
        }
        let next = catalog.structure_signature()?;
        if next != signature {
            signature = next;
            let announced = state.library_announced.load(Ordering::SeqCst);
            if now_ms().saturating_sub(announced) > 3 * EVERY.as_millis() as u64 {
                state.emit(Event::LibraryChanged);
            }
        }
    }
}
