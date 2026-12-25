//! Watching this computer's folders that are kept in the library, so the server rescans
//! one (incrementally) soon after photos land in it, without a Rescan. Changes are
//! reported once a folder has been quiet for a few seconds (or half a minute into a long
//! copy). Hidden files are ignored; while disconnected nothing is watched, and the
//! server catches up when the agent connects again.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use notify::{RecursiveMode, Watcher};

const SETTLE: Duration = Duration::from_secs(3);
const MAX_WAIT: Duration = Duration::from_secs(30);

/// The folders to watch, as the server spells them, shared with the watching thread.
#[derive(Clone, Default)]
pub struct Roots(Arc<Mutex<(u64, Vec<String>)>>);

impl Roots {
    pub fn set(&self, roots: Vec<String>) {
        let mut r = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        r.0 += 1;
        r.1 = roots;
    }

    fn get(&self) -> (u64, Vec<String>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn relevant(path: &Path, root: &Path) -> bool {
    !path
        .strip_prefix(root)
        .unwrap_or(path)
        .components()
        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
}

/// Watch `roots` until `changed` is closed, sending a folder (as given) once its changes
/// settle.
pub fn spawn(roots: Roots, changed: tokio::sync::mpsc::Sender<String>) {
    let spawned = std::thread::Builder::new()
        .name("safelight-agent-watch".into())
        .spawn(move || {
            if let Err(e) = run(&roots, &changed) {
                tracing::warn!("watching folders stopped: {e}");
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("couldn't watch folders: {e}");
    }
}

fn run(roots: &Roots, changed: &tokio::sync::mpsc::Sender<String>) -> notify::Result<()> {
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
    let mut generation = u64::MAX;
    // (as given, canonical here)
    let mut watched: Vec<(String, PathBuf)> = Vec::new();
    // Folders with changes waiting: (folder as given, first change, last change).
    let mut pending: Vec<(String, Instant, Instant)> = Vec::new();
    while !changed.is_closed() {
        let (now_gen, wanted) = roots.get();
        if now_gen != generation {
            generation = now_gen;
            for (_, path) in &watched {
                let _ = watcher.unwatch(path);
            }
            watched.clear();
            for root in wanted {
                let Ok(path) = safelight_catalog::browse::canonical(Path::new(&root)) else {
                    continue;
                };
                match watcher.watch(&path, RecursiveMode::Recursive) {
                    Ok(()) => {
                        tracing::info!("watching {}", path.display());
                        watched.push((root, path));
                    }
                    Err(e) => tracing::warn!("can't watch {}: {e}", path.display()),
                }
            }
        }
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(path) => {
                let root = watched
                    .iter()
                    .filter(|(_, p)| path.starts_with(p))
                    .max_by_key(|(_, p)| p.as_os_str().len());
                if let Some((given, root)) = root
                    && relevant(&path, root)
                {
                    let now = Instant::now();
                    match pending.iter_mut().find(|(g, _, _)| g == given) {
                        Some(p) => p.2 = now,
                        None => pending.push((given.clone(), now, now)),
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let ready: Vec<String> = pending
            .iter()
            .filter(|(_, first, last)| last.elapsed() >= SETTLE || first.elapsed() >= MAX_WAIT)
            .map(|(g, _, _)| g.clone())
            .collect();
        for root in ready {
            pending.retain(|(g, _, _)| *g != root);
            let _ = changed.try_send(root);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_files_below_the_root_dont_count() {
        let root = Path::new("/home/a/.photos/Pictures");
        assert!(relevant(&root.join("2026/a.jpg"), root));
        assert!(!relevant(&root.join("2026/.a.jpg.part"), root));
        assert!(!relevant(&root.join(".thumbs/a.jpg"), root));
    }
}
