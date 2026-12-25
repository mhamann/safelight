//! Importing from a paired computer: its agent surveys the folder (hash and date of every
//! photo) and uploads what's wanted on `/agent/upload`. (Uploads from a browser:
//! `incoming`.)
//!
//! The server plans against the library so only photos it doesn't have
//! travel, files land in a staging folder (resumable: an interrupted file picks up where
//! it stopped, and each is checked against its hash before it counts), and then the
//! usual import runs on them: date folders, DNG conversion, verified copies, remembered
//! sources.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response as HttpResponse};
use safelight_catalog::Survey;
use safelight_protocol::agent::{AgentCall, AgentReply, UploadDown, UploadUp};
use safelight_protocol::{Event, Response, WorkProgress, decode, encode};
use tokio::io::AsyncWriteExt;

use crate::AppState;
use crate::agents::{Progress, bearer};
use crate::auth::token_hash;
use crate::import::import_failed;
use crate::shelf::Shelf;

/// How long a survey (hashing a whole card) may take.
const SURVEY_TIMEOUT: Duration = Duration::from_secs(2 * 3600);
/// How long one round of uploads may take.
const SEND_TIMEOUT: Duration = Duration::from_secs(24 * 3600);
const PICTURE_TIMEOUT: Duration = Duration::from_secs(60);
/// Reconnects waited for during a transfer, and for how long each.
const MAX_ATTEMPTS: u32 = 20;
const RECONNECT_WAIT: Duration = Duration::from_secs(10 * 60);

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A file to be sent.
pub(crate) struct Wanted {
    pub(crate) size: u64,
    /// BLAKE3 of the whole file, if it must be a particular one.
    pub(crate) hash: Option<[u8; 32]>,
    pub(crate) mtime_ns: i64,
}

/// Files an import is waiting for.
pub(crate) struct Upload {
    agent: i64,
    dir: PathBuf,
    files: HashMap<String, Wanted>,
    /// Those that arrived whole.
    arrived: Mutex<HashSet<String>>,
    /// Where those go to be imported (`None`: they stay in `dir`).
    shelf: Option<Shelf>,
    label: String,
    total_bytes: u64,
    done_bytes: AtomicU64,
    started: Instant,
    last_report: Mutex<Instant>,
    /// Bumped by each upload connection; an older one still receiving stops at its next
    /// chunk, so two never write the same file.
    generation: AtomicU64,
    /// Held while a file is being received.
    receiving: tokio::sync::Mutex<()>,
}

/// Where uploads wait to be imported: hidden beside the catalog
/// (`catalog.sqlite` → `.catalog.staging/`), so scans never pick them up.
pub(crate) fn staging_root(catalog: &Path) -> PathBuf {
    let stem = catalog
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "catalog".into());
    catalog
        .parent()
        .unwrap_or(Path::new("."))
        .join(format!(".{stem}.staging"))
}

/// `dir/rel` for a `/`-separated path from an agent, refusing anything that could
/// step outside `dir` or hide from the import.
pub(crate) fn staged_path(dir: &Path, rel: &str) -> Option<PathBuf> {
    let mut path = dir.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.starts_with('.')
            || part.contains(['\\', ':', '\0'])
        {
            return None;
        }
        path.push(part);
    }
    Some(path)
}

/// Where a file grows while it arrives (hidden, so the import never sees it).
fn part_path(staged: &Path) -> PathBuf {
    let name = staged
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    staged.with_file_name(format!(".{name}.part"))
}

pub(crate) fn hash_file(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_mmap_rayon(path)?;
    Ok(*hasher.finalize().as_bytes())
}

impl Upload {
    fn report(&self, state: &AppState, force: bool) {
        {
            let mut last = lock(&self.last_report);
            if !force && last.elapsed() < Duration::from_millis(250) {
                return;
            }
            *last = Instant::now();
        }
        let done = self.done_bytes.load(Ordering::Relaxed);
        let fraction = if self.total_bytes == 0 {
            1.0
        } else {
            done as f64 / self.total_bytes as f64
        };
        let elapsed = self.started.elapsed().as_secs_f64();
        let remaining_s = (elapsed > 3.0 && done > 0).then(|| {
            let rate = done as f64 / elapsed;
            (self.total_bytes.saturating_sub(done) as f64 / rate).round() as u32
        });
        state.set_work(Some(WorkProgress {
            label: format!(
                "{}: {} of {} ({} of {})",
                self.label,
                lock(&self.arrived).len(),
                self.files.len(),
                megabytes(done),
                megabytes(self.total_bytes)
            ),
            fraction: Some(fraction.min(1.0) as f32),
            remaining_s,
            cancellable: true,
        }));
    }
}

impl Upload {
    pub(crate) fn new(
        agent: i64,
        dir: PathBuf,
        files: HashMap<String, Wanted>,
        shelf: Option<Shelf>,
        label: String,
    ) -> Self {
        Self {
            total_bytes: files.values().map(|f| f.size).sum(),
            agent,
            dir,
            files,
            arrived: Default::default(),
            shelf,
            label,
            done_bytes: AtomicU64::new(0),
            started: Instant::now(),
            last_report: Mutex::new(Instant::now()),
            generation: AtomicU64::new(0),
            receiving: tokio::sync::Mutex::new(()),
        }
    }
}

/// Remove `dir` if there are only empty folders in it.
async fn remove_empty_folders(dir: PathBuf) -> std::io::Result<()> {
    fn go(dir: &Path) -> std::io::Result<()> {
        for e in std::fs::read_dir(dir)?.flatten() {
            if e.file_type()?.is_dir() {
                let _ = go(&e.path());
            }
        }
        std::fs::remove_dir(dir)
    }
    tokio::task::spawn_blocking(move || go(&dir))
        .await
        .map_err(std::io::Error::other)?
}

/// A part file that has all its bytes: check it against `hash`, give it its date, and
/// move it into place. `Ok(false)`: the content was wrong (the part is deleted).
pub(crate) async fn store(
    part: &Path,
    staged: &Path,
    hash: [u8; 32],
    mtime_ns: i64,
) -> Result<bool, String> {
    let check = part.to_path_buf();
    let got = tokio::task::spawn_blocking(move || hash_file(&check))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    if got != hash {
        let _ = tokio::fs::remove_file(part).await;
        return Ok(false);
    }
    // Keep its date (the import falls back to it when there's no capture date).
    let modified = SystemTime::UNIX_EPOCH + Duration::from_nanos(mtime_ns.max(0) as u64);
    let dated = part.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        std::fs::File::options()
            .write(true)
            .open(&dated)
            .and_then(|f| f.set_modified(modified))
    })
    .await;
    tokio::fs::rename(part, staged)
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

pub(crate) fn megabytes(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64)
    } else {
        format!("{:.0} MB", bytes as f64 / (1u64 << 20) as f64)
    }
}

impl AppState {
    async fn agent_name(self: &Arc<Self>, id: i64) -> Result<String, String> {
        self.read(|c| c.agents())
            .await?
            .into_iter()
            .find(|a| a.id == id)
            .map(|a| a.name)
            .ok_or_else(|| "no such computer".to_owned())
    }

    /// Look at the photos in `source` on agent `id`.
    pub(crate) async fn survey_on(
        self: &Arc<Self>,
        id: i64,
        source: &str,
    ) -> Result<Survey, String> {
        let name = self.agent_name(id).await?;
        let label = format!("Looking at photos on {name}");
        let state = self.clone();
        let progress: Progress = Arc::new(move |done, total| {
            state.set_work(Some(WorkProgress {
                label: format!("{label}: {done} of {total}"),
                fraction: (total > 0).then(|| done as f32 / total as f32),
                remaining_s: None,
                cancellable: false,
            }));
        });
        let call = AgentCall::Survey {
            path: source.to_owned(),
        };
        let reply = self
            .call_agent_with(id, call, SURVEY_TIMEOUT, Some(progress))
            .await;
        self.set_work(None);
        match reply? {
            AgentReply::Survey { files, failed } => Ok(Survey { files, failed }),
            _ => Err("unexpected answer from that computer".into()),
        }
    }

    /// A small picture of `path` in `folder` on agent `id`.
    pub(crate) async fn picture_on(
        self: &Arc<Self>,
        id: i64,
        folder: &str,
        path: &str,
    ) -> Option<Vec<u8>> {
        // (Its own separators are its business: it takes `/` too.)
        let call = AgentCall::Picture {
            path: format!("{}/{path}", folder.trim_end_matches(['/', '\\'])),
        };
        match self.call_agent_with(id, call, PICTURE_TIMEOUT, None).await {
            Ok(AgentReply::Picture(p)) => p,
            _ => None,
        }
    }

    /// `Import` from a paired computer (see the module docs).
    pub(crate) async fn import_from_agent(
        self: &Arc<Self>,
        id: i64,
        source: String,
        destination: String,
        convert_to_dng: bool,
    ) -> Result<Response, String> {
        let dest = PathBuf::from(&destination);
        let inside_library = self
            .read(move |c| c.root_for_path(&dest).map(|r| r.is_some()))
            .await?;
        if !inside_library {
            return Err(format!(
                "{destination} is not inside a Safelight library folder"
            ));
        }
        let name = self.agent_name(id).await?;
        let Ok(_free) = self.agent_import.try_lock() else {
            return Err("photos are being copied from a computer already".into());
        };
        let state = self.clone();
        self.cancel.store(false, Ordering::Relaxed);
        tokio::spawn(async move {
            let _one_at_a_time = state.agent_import.lock().await;
            let result = state
                .run_agent_import(id, &name, &source, &destination, convert_to_dng)
                .await;
            state.set_work(None);
            let finished = match result {
                Ok(finished) => finished,
                Err(e) => {
                    tracing::warn!("import from {name} failed: {e}");
                    import_failed(e)
                }
            };
            state.emit(finished);
        });
        Ok(Response::ImportStarted)
    }

    async fn run_agent_import(
        self: &Arc<Self>,
        id: i64,
        name: &str,
        source: &str,
        destination: &str,
        convert_to_dng: bool,
    ) -> Result<Event, String> {
        // Staging is per computer and source folder, so a later try resumes.
        let key = blake3::hash(format!("{id}\n{source}").as_bytes()).to_hex();
        let dir = staging_root(&self.catalog_path).join(format!("agent-{id}-{}", &key[..16]));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        // What an earlier try got but didn't import.
        let mut totals = self
            .import_from_shelf(
                &Shelf::new(&dir),
                destination,
                convert_to_dng,
                || true,
                || {},
            )
            .await?;

        let survey = Arc::new(self.survey_on(id, source).await?);
        let asked = survey.clone();
        let new = self.read(move |c| c.new_among(&asked.files)).await?;
        let wanted: Vec<&safelight_protocol::agent::SourceFile> = survey
            .files
            .iter()
            .zip(new)
            .filter_map(|(f, new)| new.then_some(f))
            .collect();
        totals.already_in_library += (survey.files.len() - wanted.len()) as u64;
        totals.failed += survey.failed.len() as u64;
        if !wanted.is_empty() {
            let files = wanted
                .iter()
                .map(|f| {
                    let w = Wanted {
                        size: f.size,
                        hash: None,
                        mtime_ns: f.mtime_ns,
                    };
                    (f.rel_path.clone(), w)
                })
                .collect();
            let upload = Arc::new(Upload::new(
                id,
                dir.clone(),
                files,
                Some(Shelf::new(&dir)),
                format!("Copying from {name}"),
            ));
            let shelf = upload.shelf.as_ref().expect("given above");
            let job = crate::auth::new_token();
            lock(&self.agents.uploads).insert(job.clone(), upload.clone());
            let over = AtomicBool::new(false);
            let sending = async {
                let sent = self
                    .send_all(id, name, source, &job, &upload, &wanted)
                    .await;
                over.store(true, Ordering::SeqCst);
                shelf.wake.notify_one();
                sent
            };
            let importing = self.import_from_shelf(
                shelf,
                destination,
                convert_to_dng,
                || over.load(Ordering::SeqCst),
                || {},
            );
            // (If importing fails, sending stops; if sending does, what came is imported.)
            let result = {
                tokio::pin!(sending, importing);
                tokio::select! {
                    sent = &mut sending => (sent, importing.await),
                    failed = &mut importing => (Ok(0), failed),
                }
            };
            lock(&self.agents.uploads).remove(&job);
            // (A connection still sending notices.)
            upload.generation.fetch_add(1, Ordering::SeqCst);
            let (sent, imported) = result;
            let imported = imported?;
            totals.imported += imported.imported;
            totals.converted += imported.converted;
            totals.already_in_library += imported.already_in_library;
            totals.failed += imported.failed + sent?;
        }
        // (Left alone if something's still there: parts of files to go on with.)
        let _ = remove_empty_folders(dir).await;
        let _ = tokio::fs::remove_dir(staging_root(&self.catalog_path)).await;
        tracing::info!(
            "imported {} from {name}:{source} ({} converted, {} already in library, {} failed)",
            totals.imported,
            totals.converted,
            totals.already_in_library,
            totals.failed
        );
        Ok(totals.finished())
    }

    /// Have the agent upload every wanted file, asking again for what's missing after a
    /// dropped connection. Returns how many files it couldn't send.
    async fn send_all(
        self: &Arc<Self>,
        id: i64,
        name: &str,
        source: &str,
        job: &str,
        upload: &Arc<Upload>,
        wanted: &[&safelight_protocol::agent::SourceFile],
    ) -> Result<u64, String> {
        let mut attempts = 0;
        loop {
            let (mut remaining, mut arrived) = (Vec::new(), 0);
            {
                let have = lock(&upload.arrived);
                for f in wanted {
                    if have.contains(&f.rel_path) {
                        arrived += f.size;
                    } else {
                        remaining.push(f.rel_path.clone());
                    }
                }
            }
            if remaining.is_empty() {
                return Ok(0);
            }
            if self.cancel.load(Ordering::Relaxed) {
                return Err("Cancelled.".into());
            }
            upload.done_bytes.store(arrived, Ordering::Relaxed);
            upload.report(self, true);
            if !self.agents.is_online(id) {
                let since = Instant::now();
                while !self.agents.is_online(id) {
                    if since.elapsed() > RECONNECT_WAIT {
                        return Err(format!(
                            "lost the connection to {name}; import again to pick up where it stopped"
                        ));
                    }
                    if self.cancel.load(Ordering::Relaxed) {
                        return Err("Cancelled.".into());
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
            let call = AgentCall::Send {
                job: job.to_owned(),
                folder: source.to_owned(),
                files: remaining,
            };
            match self.call_agent_with(id, call, SEND_TIMEOUT, None).await {
                Ok(AgentReply::Sent { failed, .. }) => {
                    for (path, why) in &failed {
                        tracing::warn!("{name}: couldn't send {path}: {why}");
                    }
                    if self.cancel.load(Ordering::Relaxed) {
                        return Err("Cancelled.".into());
                    }
                    return Ok(failed.len() as u64);
                }
                Ok(_) => return Err("unexpected answer from that computer".into()),
                Err(e) => {
                    attempts += 1;
                    if self.cancel.load(Ordering::Relaxed) {
                        return Err("Cancelled.".into());
                    }
                    if attempts >= MAX_ATTEMPTS {
                        return Err(format!("copying from {name} kept failing: {e}"));
                    }
                    tracing::info!("copying from {name} interrupted ({e}); resuming");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Upload socket

pub(crate) async fn upload_socket(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
) -> HttpResponse {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(token) = bearer(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let hash = token_hash(token);
    let agent = match state.read(move |c| c.agent_by_token(&hash)).await {
        Ok(Some(a)) => a,
        Ok(None) => return StatusCode::UNAUTHORIZED.into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    ws.max_message_size(4 << 20)
        .on_upgrade(move |socket| async move {
            if let Err(e) = upload_session(socket, &state, agent.id).await {
                tracing::info!("upload from agent {} ended: {e}", agent.id);
            }
        })
        .into_response()
}

async fn reply(socket: &mut WebSocket, down: &UploadDown) -> Result<(), String> {
    socket
        .send(Message::Binary(encode(down).into()))
        .await
        .map_err(|e| e.to_string())
}

/// The next frame from the agent (`None`: it hung up).
async fn next_frame(socket: &mut WebSocket) -> Result<Option<UploadUp>, String> {
    loop {
        match tokio::time::timeout(Duration::from_secs(120), socket.recv()).await {
            Err(_) => return Err("no data for two minutes".into()),
            Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(Message::Close(_)))) => return Ok(None),
            Ok(Some(Ok(Message::Binary(b)))) => {
                return decode::<UploadUp>(&b).map(Some).map_err(|e| e.to_string());
            }
            Ok(Some(Ok(_))) => {}
        }
    }
}

async fn upload_session(
    mut socket: WebSocket,
    state: &Arc<AppState>,
    agent_id: i64,
) -> Result<(), String> {
    let Some(UploadUp::Begin { job }) = next_frame(&mut socket).await? else {
        return Err("expected Begin".into());
    };
    let upload = lock(&state.agents.uploads)
        .get(&job)
        .filter(|u| u.agent == agent_id)
        .cloned();
    let Some(upload) = upload else {
        reply(
            &mut socket,
            &UploadDown::Stop("no such import (finished or cancelled)".into()),
        )
        .await?;
        return Ok(());
    };
    let generation = upload.generation.fetch_add(1, Ordering::SeqCst) + 1;
    let superseded = || upload.generation.load(Ordering::SeqCst) != generation;
    while let Some(frame) = next_frame(&mut socket).await? {
        let (rel_path, size) = match frame {
            UploadUp::File { rel_path, size } => (rel_path, size),
            UploadUp::Done => break,
            UploadUp::Begin { .. } | UploadUp::Chunk(_) | UploadUp::Hash(_) => {
                return Err("unexpected frame".into());
            }
        };
        let Some(want) = upload.files.get(&rel_path) else {
            reply(
                &mut socket,
                &UploadDown::Failed("not part of this import".into()),
            )
            .await?;
            continue;
        };
        let Some(staged) = staged_path(&upload.dir, &rel_path) else {
            reply(
                &mut socket,
                &UploadDown::Failed("unusable file name".into()),
            )
            .await?;
            continue;
        };
        if size != want.size {
            reply(
                &mut socket,
                &UploadDown::Failed("it changed since it was checked; check again".into()),
            )
            .await?;
            continue;
        }
        if lock(&upload.arrived).contains(&rel_path) {
            reply(&mut socket, &UploadDown::Have).await?;
            continue;
        }
        // Wait out an older connection still on a file (it stops at its next chunk,
        // or when its socket times out).
        let _receiving = upload.receiving.lock().await;
        if superseded() {
            return Ok(());
        }
        if lock(&upload.arrived).contains(&rel_path) {
            reply(&mut socket, &UploadDown::Have).await?;
            continue;
        }
        if let Some(parent) = staged.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| e.to_string())?;
        }
        let part = part_path(&staged);
        let mut offset = tokio::fs::metadata(&part).await.map_or(0, |m| m.len());
        if offset > size {
            offset = 0;
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&part)
            .await
            .map_err(|e| format!("{}: {e}", part.display()))?;
        file.set_len(offset).await.map_err(|e| e.to_string())?;
        use tokio::io::AsyncSeekExt;
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| e.to_string())?;
        reply(&mut socket, &UploadDown::Resume { offset }).await?;
        upload.done_bytes.fetch_add(offset, Ordering::Relaxed);
        let mut got = offset;
        while got < size {
            if state.cancel.load(Ordering::Relaxed) {
                reply(&mut socket, &UploadDown::Stop("Cancelled.".into())).await?;
                return Ok(());
            }
            if superseded() {
                let _ = file.flush().await;
                return Ok(());
            }
            match next_frame(&mut socket).await? {
                Some(UploadUp::Chunk(bytes)) => {
                    if got + bytes.len() as u64 > size {
                        return Err(format!("{rel_path}: more data than its size"));
                    }
                    file.write_all(&bytes).await.map_err(|e| e.to_string())?;
                    got += bytes.len() as u64;
                    upload
                        .done_bytes
                        .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    upload.report(state, false);
                }
                // Hung up mid-file: what arrived stays for the next try.
                None => {
                    let _ = file.flush().await;
                    return Ok(());
                }
                Some(_) => return Err("expected file data".into()),
            }
        }
        file.flush().await.map_err(|e| e.to_string())?;
        file.sync_all().await.map_err(|e| e.to_string())?;
        drop(file);
        // Its hash as it was read there (and as it must be, for a particular file).
        let said = match next_frame(&mut socket).await? {
            Some(UploadUp::Hash(h)) => h,
            None => return Ok(()),
            Some(_) => return Err("expected the file's hash".into()),
        };
        let hash = want.hash.unwrap_or(said);
        if !store(&part, &staged, hash, want.mtime_ns).await? {
            upload.done_bytes.fetch_sub(size, Ordering::Relaxed);
            reply(
                &mut socket,
                &UploadDown::Failed("arrived different from what was checked; try again".into()),
            )
            .await?;
            continue;
        }
        if let Some(shelf) = &upload.shelf {
            let rel = staged.strip_prefix(&upload.dir).unwrap_or(&staged);
            shelf
                .put(&staged, rel, "other")
                .map_err(|e| format!("{rel_path}: {e}"))?;
        }
        lock(&upload.arrived).insert(rel_path);
        upload.report(state, true);
        reply(&mut socket, &UploadDown::Stored).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_paths_stay_inside_and_visible() {
        let dir = Path::new("/staging/job");
        assert_eq!(
            staged_path(dir, "DCIM/100CANON/IMG_1.CR3"),
            Some(dir.join("DCIM").join("100CANON").join("IMG_1.CR3"))
        );
        for bad in [
            "../x.jpg",
            "a/../../x.jpg",
            "/abs.jpg",
            "a//b.jpg",
            ".hidden.jpg",
            "C:\\x.jpg",
            "a\\..\\b",
        ] {
            assert_eq!(staged_path(dir, bad), None, "{bad}");
        }
        assert_eq!(
            part_path(&dir.join("a/IMG_1.CR3")),
            dir.join("a/.IMG_1.CR3.part")
        );
        assert_eq!(
            staging_root(Path::new("/lib/catalog.sqlite")),
            Path::new("/lib/.catalog.staging")
        );
    }
}
