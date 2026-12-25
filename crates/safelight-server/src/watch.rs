//! Watching the library's folders: when files change in a root (photos copied in,
//! moved, deleted), that root is rescanned once things settle, so new photos appear
//! without pressing Rescan. Scans are incremental, so a rescan with nothing new is
//! cheap.
//!
//! Hidden files, excluded folders and Safelight's own files are ignored. The watched
//! roots are refreshed every minute (roots added or removed elsewhere). Network shares
//! may not report changes; Rescan still works for them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use notify::{RecursiveMode, Watcher};
use safelight_catalog::Catalog;

use crate::AppState;

/// Rescan once a root has been quiet this long...
const SETTLE: Duration = Duration::from_secs(3);
/// ...or at the latest this long after its first change (a long copy).
const MAX_WAIT: Duration = Duration::from_secs(30);
/// How often the set of watched roots is refreshed.
const RESYNC: Duration = Duration::from_secs(60);

/// Whether a change at `path` (in `root`) can matter to the library.
pub(crate) fn relevant(path: &Path, root: &Path, excluded: &[PathBuf], own: &[PathBuf]) -> bool {
    let skipped = path
        .strip_prefix(root)
        .unwrap_or(path)
        .components()
        .any(|c| safelight_catalog::skips_folder(&c.as_os_str().to_string_lossy()));
    !skipped
        && !excluded.iter().any(|e| path.starts_with(e))
        && !own.iter().any(|o| path.starts_with(o))
}

/// The root containing `path`, if any.
pub(crate) fn root_of<'a>(path: &Path, roots: &'a [PathBuf]) -> Option<&'a PathBuf> {
    roots
        .iter()
        .filter(|r| path.starts_with(r))
        .max_by_key(|r| r.as_os_str().len())
}

/// Start watching in the background (for the life of the server).
pub fn spawn(state: Arc<AppState>) {
    let runtime = tokio::runtime::Handle::current();
    let spawned = std::thread::Builder::new()
        .name("safelight-watch".into())
        .spawn(move || {
            if let Err(e) = run(&state, &runtime) {
                tracing::warn!("folder watching stopped: {e}");
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("couldn't start folder watching: {e}");
    }
}

fn run(state: &Arc<AppState>, runtime: &tokio::runtime::Handle) -> anyhow::Result<()> {
    let (tx, rx) = channel::<PathBuf>();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(event) = res
            && !event.kind.is_access()
        {
            for p in event.paths {
                let _ = tx.send(p);
            }
        }
    })?;
    let catalog = Catalog::open(&state.catalog_path)?;
    let own = [
        state.catalog_path.clone(),
        state.previews_dir.clone(),
        crate::proxies_dir(&state.catalog_path),
    ];
    let mut watched: Vec<PathBuf> = Vec::new();
    let mut excluded: Vec<PathBuf> = Vec::new();
    let mut last_sync = Instant::now() - RESYNC;
    // Roots with changes waiting: (first change, last change).
    let mut pending: Vec<(PathBuf, Instant, Instant)> = Vec::new();
    loop {
        if last_sync.elapsed() >= RESYNC {
            last_sync = Instant::now();
            let roots: Vec<PathBuf> = catalog
                .roots()?
                .into_iter()
                .filter(|r| r.available)
                .map(|r| r.path)
                .collect();
            for gone in watched.iter().filter(|w| !roots.contains(w)) {
                let _ = watcher.unwatch(gone);
            }
            for new in roots.iter().filter(|r| !watched.contains(r)) {
                match watcher.watch(new, RecursiveMode::Recursive) {
                    Ok(()) => tracing::info!("watching {}", new.display()),
                    Err(e) => tracing::warn!("can't watch {}: {e}", new.display()),
                }
            }
            watched = roots;
            excluded = catalog.excluded_folders()?;
        }
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(path) => {
                if let Some(root) = root_of(&path, &watched)
                    && relevant(&path, root, &excluded, &own)
                {
                    let now = Instant::now();
                    match pending.iter_mut().find(|(r, _, _)| r == root) {
                        Some(p) => p.2 = now,
                        None => pending.push((root.clone(), now, now)),
                    }
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Err(RecvTimeoutError::Timeout) => {}
        }
        // Settled roots get rescanned (one scan at a time; others wait their turn).
        let ready: HashSet<PathBuf> = pending
            .iter()
            .filter(|(_, first, last)| last.elapsed() >= SETTLE || first.elapsed() >= MAX_WAIT)
            .map(|(r, _, _)| r.clone())
            .collect();
        if ready.is_empty() || state.is_scanning() {
            continue;
        }
        let roots: Vec<PathBuf> = ready.into_iter().collect();
        let _guard = runtime.enter();
        if state.start_rescan_of(Some(roots.clone())).is_ok() {
            tracing::info!("files changed: rescanning {roots:?}");
            pending.retain(|(r, _, _)| !roots.contains(r));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_hidden_excluded_and_own_files() {
        let excluded = [PathBuf::from("/p/cache")];
        let own = [PathBuf::from("/p/lib.previews")];
        assert!(relevant(
            Path::new("/p/2026/a.dng"),
            Path::new("/p"),
            &excluded,
            &own
        ));
        assert!(!relevant(
            Path::new("/p/2026/.a.dng.tmp"),
            Path::new("/p"),
            &excluded,
            &own
        ));
        assert!(!relevant(
            Path::new("/p/.Trashes/a.dng"),
            Path::new("/p"),
            &excluded,
            &own
        ));
        assert!(!relevant(
            Path::new("/p/cache/x.jpg"),
            Path::new("/p"),
            &excluded,
            &own
        ));
        assert!(!relevant(
            Path::new("/p/lib.previews/1/2.jpg"),
            Path::new("/p"),
            &excluded,
            &own
        ));
        // Other programs' libraries: scans never look inside.
        for apple in [
            "/p/Photos Library.photoslibrary/originals/1/a.heic",
            "/p/Photo Booth Library/Pictures/a.jpg",
        ] {
            assert!(!relevant(Path::new(apple), Path::new("/p"), &[], &[]));
        }
        // Only what's below the root counts as hidden.
        assert!(relevant(
            Path::new("/x/.tmp1/p/a.jpg"),
            Path::new("/x/.tmp1/p"),
            &[],
            &[]
        ));
        let roots = [PathBuf::from("/p"), PathBuf::from("/p/nested")];
        assert_eq!(
            root_of(Path::new("/p/nested/a.jpg"), &roots),
            Some(&roots[1])
        );
        assert_eq!(root_of(Path::new("/q/a.jpg"), &roots), None);
    }
}
