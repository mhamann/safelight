//! Originals of photos kept on paired computers, fetched when something needs their
//! pixels (Develop, export, detection, merges, previews after an edit) into a
//! size-capped cache beside the catalog (`catalog.originals/`, named by content hash,
//! least recently used out first). A fetch is an upload from the agent like an
//! import's, so it's resumable and checked against the hash.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, SystemTime};

use safelight_catalog::originals::Originals;
use safelight_protocol::agent::{AgentCall, AgentReply, SourceFile};

use crate::AppState;
use crate::remote_import::{Sender, Upload};

/// Disk budget for fetched originals.
pub const DEFAULT_CAP_BYTES: u64 = 20 << 30;
const FETCH_TIMEOUT: Duration = Duration::from_secs(3600);

/// Where fetched originals are kept (`catalog.sqlite` → `catalog.originals/`).
pub fn cache_dir(catalog: &Path) -> PathBuf {
    catalog.with_extension("originals")
}

pub(crate) struct AgentOriginals {
    pub state: Weak<AppState>,
    pub handle: tokio::runtime::Handle,
    /// One fetch at a time (each is a whole file over the network).
    pub fetching: Mutex<()>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `(folder, name)` of a path as another computer spells it.
fn split(path: &str) -> Option<(&str, &str)> {
    let at = path.rfind(['/', '\\'])?;
    Some((&path[..at.max(1)], &path[at + 1..]))
}

/// Delete least recently used originals until the cache fits `cap` (never `keep`).
fn evict(dir: &Path, cap: u64, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            meta.is_file()
                .then(|| Some((meta.modified().ok()?, meta.len(), e.path())))?
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort();
    for (_, len, path) in files {
        if total <= cap {
            break;
        }
        if path != keep && std::fs::remove_file(&path).is_ok() {
            total -= len;
        }
    }
}

impl Originals for AgentOriginals {
    fn fetch(&self, agent: i64, path: &str, hash: [u8; 32], size: u64) -> Result<PathBuf, String> {
        let state = self.state.upgrade().ok_or("the server is shutting down")?;
        let dir = cache_dir(&state.catalog_path);
        let ext = Path::new(split(path).map_or(path, |(_, n)| n))
            .extension()
            .map(|x| x.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let cached = dir.join(format!("{}.{ext}", hex(&hash)));
        let touch = |p: &Path| {
            let _ = std::fs::File::options()
                .write(true)
                .open(p)
                .and_then(|f| f.set_modified(SystemTime::now()));
        };
        if cached.is_file() {
            touch(&cached);
            return Ok(cached);
        }
        let _one = self.fetching.lock().unwrap_or_else(PoisonError::into_inner);
        if cached.is_file() {
            touch(&cached);
            return Ok(cached);
        }
        self.handle
            .block_on(state.fetch_original(agent, path, hash, size, &cached))?;
        touch(&cached);
        evict(&dir, state.originals_cap.load(Ordering::Relaxed), &cached);
        Ok(cached)
    }
}

impl AppState {
    async fn fetch_original(
        self: &Arc<Self>,
        agent: i64,
        path: &str,
        hash: [u8; 32],
        size: u64,
        to: &Path,
    ) -> Result<(), String> {
        let (folder, name) = split(path).ok_or_else(|| format!("{path}: no file name"))?;
        // (No catalog reads here: the caller holds a connection while it waits.)
        let Some(computer) = self.agents.name_of(agent) else {
            return Err(format!(
                "{name} is kept on another computer that isn't connected: connect it to work on this photo"
            ));
        };
        let dir = to
            .parent()
            .ok_or("no cache folder")?
            .join(format!(".fetch-{}", hex(&hash[..8])));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let now_ns = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as i64);
        let wanted = SourceFile {
            rel_path: name.to_owned(),
            size,
            mtime_ns: now_ns,
            hash,
            date: None,
        };
        let upload = Arc::new(Upload::new(
            Sender::Agent(agent),
            dir.clone(),
            &[&wanted],
            Vec::new(),
            format!("Fetching {name} from {computer}"),
            "",
            false,
        ));
        let job = crate::auth::new_token();
        self.agents
            .uploads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(job.clone(), upload);
        let call = AgentCall::Send {
            job: job.clone(),
            folder: folder.to_owned(),
            files: vec![name.to_owned()],
        };
        let reply = self.call_agent_with(agent, call, FETCH_TIMEOUT, None).await;
        self.agents
            .uploads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&job);
        self.set_work(None);
        let staged = dir.join(name);
        let result = match reply {
            Ok(AgentReply::Sent { .. }) if staged.is_file() => tokio::fs::rename(&staged, to)
                .await
                .map_err(|e| format!("{}: {e}", to.display())),
            Ok(AgentReply::Sent { failed, .. }) => Err(failed.into_iter().next().map_or_else(
                || format!("{name} didn't arrive"),
                |(_, why)| format!("{name}: {why}"),
            )),
            Ok(_) => Err("unexpected answer from that computer".into()),
            Err(e) => Err(format!("fetching {name} from {computer}: {e}")),
        };
        let _ = tokio::fs::remove_dir_all(&dir).await;
        result
    }

    /// Cap the fetched-originals cache (default 20 GB).
    pub fn set_originals_cache_bytes(&self, cap: u64) {
        self.originals_cap.store(cap, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_from_any_computer_split_into_folder_and_name() {
        assert_eq!(
            split("/Users/a/Pictures/2026/IMG_1.CR3"),
            Some(("/Users/a/Pictures/2026", "IMG_1.CR3"))
        );
        assert_eq!(
            split("C:\\Users\\a\\Pictures/2026/IMG_1.CR3"),
            Some(("C:\\Users\\a\\Pictures/2026", "IMG_1.CR3"))
        );
        assert_eq!(split("D:\\IMG_1.CR3"), Some(("D:", "IMG_1.CR3")));
        assert_eq!(split("IMG_1.CR3"), None);
    }

    #[test]
    fn eviction_keeps_the_newest_within_the_cap() {
        let tmp = tempfile::tempdir().unwrap();
        for (i, name) in ["a.cr3", "b.cr3", "c.cr3"].iter().enumerate() {
            let p = tmp.path().join(name);
            std::fs::write(&p, vec![0u8; 100]).unwrap();
            let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + i as u64);
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        }
        std::fs::create_dir(tmp.path().join(".fetch-x")).unwrap();
        evict(tmp.path(), 200, &tmp.path().join("a.cr3"));
        assert!(tmp.path().join("a.cr3").exists(), "kept: just fetched");
        assert!(!tmp.path().join("b.cr3").exists());
        assert!(tmp.path().join("c.cr3").exists());
        assert!(tmp.path().join(".fetch-x").exists());
    }
}
