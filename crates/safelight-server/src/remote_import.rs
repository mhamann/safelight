//! Importing from elsewhere: a paired computer, or the browser itself (a phone's camera
//! roll).
//!
//! - From a computer, its agent surveys the folder (hash and date of every photo) and
//!   uploads what's wanted on `/agent/upload`.
//! - From a browser, the page hashes the chosen files (`PlanUpload`) and PUTs the wanted
//!   ones to `/upload/{job}/{index}` in chunks, then says `FinishUpload`.
//!
//! Either way the server plans against the library so only photos it doesn't have
//! travel, files land in a staging folder (resumable: an interrupted file picks up where
//! it stopped, and each is checked against its hash before it counts), and then the
//! usual import runs on them: date folders, DNG conversion, verified copies, remembered
//! sources.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response as HttpResponse};
use safelight_catalog::{Catalog, ImportOptions, Survey};
use safelight_protocol::agent::{AgentCall, AgentReply, UploadDown, UploadUp};
use safelight_protocol::{Event, ImportPlan, Response, WorkProgress, decode, encode};
use tokio::io::AsyncWriteExt;

use crate::AppState;
use crate::agents::{Progress, bearer};
use crate::auth::token_hash;

/// How long a survey (hashing a whole card) may take.
const SURVEY_TIMEOUT: Duration = Duration::from_secs(2 * 3600);
/// How long one round of uploads may take.
const SEND_TIMEOUT: Duration = Duration::from_secs(24 * 3600);
/// A survey answers a Preview and, if Import follows soon, the import too.
const SURVEY_REUSE: Duration = Duration::from_secs(15 * 60);
/// Reconnects waited for during a transfer, and for how long each.
const MAX_ATTEMPTS: u32 = 20;
const RECONNECT_WAIT: Duration = Duration::from_secs(10 * 60);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Who sends an upload's files.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sender {
    Agent(i64),
    /// A browser signed in as this account.
    User(i64),
}

/// Files an import is waiting for.
pub(crate) struct Upload {
    sender: Sender,
    dir: PathBuf,
    /// Path below the source folder → (size, hash, modified ns).
    files: HashMap<String, (u64, [u8; 32], i64)>,
    /// Browser uploads: the path for each file the page offered, by its index.
    by_index: Vec<String>,
    destination: String,
    convert_to_dng: bool,
    label: String,
    total_bytes: u64,
    done_bytes: AtomicU64,
    stored: AtomicU64,
    started: Instant,
    last_report: Mutex<Instant>,
    /// Bumped by each upload connection; an older one still receiving stops at its next
    /// chunk, so two never write the same file.
    generation: AtomicU64,
    /// Held while a file is being received.
    receiving: tokio::sync::Mutex<()>,
}

/// A survey of a folder on a computer, and when it was made.
#[derive(Clone)]
struct Surveyed {
    agent: i64,
    folder: String,
    at: Instant,
    survey: Arc<Survey>,
}

/// The last survey, kept briefly so Import after Preview doesn't hash the card again.
#[derive(Default)]
pub(crate) struct SurveyCache(Mutex<Option<Surveyed>>);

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
fn staged_path(dir: &Path, rel: &str) -> Option<PathBuf> {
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

fn hash_file(path: &Path) -> std::io::Result<[u8; 32]> {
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
                self.stored.load(Ordering::Relaxed),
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
        sender: Sender,
        dir: PathBuf,
        wanted: &[&safelight_protocol::agent::SourceFile],
        by_index: Vec<String>,
        label: String,
        destination: &str,
        convert_to_dng: bool,
    ) -> Self {
        Self {
            sender,
            dir,
            files: wanted
                .iter()
                .map(|f| (f.rel_path.clone(), (f.size, f.hash, f.mtime_ns)))
                .collect(),
            by_index,
            destination: destination.to_owned(),
            convert_to_dng,
            label,
            total_bytes: wanted.iter().map(|f| f.size).sum(),
            done_bytes: AtomicU64::new(0),
            stored: AtomicU64::new(0),
            started: Instant::now(),
            last_report: Mutex::new(Instant::now()),
            generation: AtomicU64::new(0),
            receiving: tokio::sync::Mutex::new(()),
        }
    }
}

/// A part file that has all its bytes: check it against `hash`, give it its date, and
/// move it into place. `Ok(false)`: the content was wrong (the part is deleted).
async fn store(part: &Path, staged: &Path, hash: [u8; 32], mtime_ns: i64) -> Result<bool, String> {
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

fn megabytes(bytes: u64) -> String {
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

    /// Survey `source` on agent `id` (or reuse a recent survey of it).
    async fn survey_on(
        self: &Arc<Self>,
        id: i64,
        name: &str,
        source: &str,
    ) -> Result<Arc<Survey>, String> {
        if let Some(last) = lock(&self.survey_cache.0).clone()
            && last.agent == id
            && last.folder == source
            && last.at.elapsed() < SURVEY_REUSE
        {
            return Ok(last.survey);
        }
        let label = format!("Checking photos on {name}");
        let state = self.clone();
        let progress: Progress = Arc::new(move |done, total| {
            state.set_work(Some(WorkProgress {
                label: format!("{label}: {done} of {total}"),
                fraction: (total > 0).then(|| done as f32 / total as f32),
                remaining_s: None,
                cancellable: false,
            }));
        });
        let reply = self
            .call_agent_with(
                id,
                AgentCall::Survey {
                    path: source.to_owned(),
                },
                SURVEY_TIMEOUT,
                Some(progress),
            )
            .await;
        self.set_work(None);
        let AgentReply::Survey { files, failed } = reply? else {
            return Err("unexpected answer from that computer".into());
        };
        let survey = Arc::new(Survey { files, failed });
        *lock(&self.survey_cache.0) = Some(Surveyed {
            agent: id,
            folder: source.to_owned(),
            at: Instant::now(),
            survey: survey.clone(),
        });
        Ok(survey)
    }

    /// `Import` from a paired computer (see the module docs).
    pub(crate) async fn import_from_agent(
        self: &Arc<Self>,
        id: i64,
        source: String,
        destination: String,
        convert_to_dng: bool,
        dry_run: bool,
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
        if dry_run {
            let survey = self.survey_on(id, &name, &source).await?;
            let (files, dest) = (survey.clone(), PathBuf::from(&destination));
            let plan = self
                .read(move |c| c.plan_remote(&files.files, &dest, convert_to_dng))
                .await?;
            return Ok(Response::ImportPlan(ImportPlan {
                found: (survey.files.len() + survey.failed.len()) as u64,
                to_import: plan.wanted.len() as u64,
                to_convert: plan.to_convert,
                already_in_library: plan.already_in_library,
                sample: plan.sample,
                failed: survey.failed.iter().take(50).cloned().collect(),
            }));
        }
        // One long-running library job at a time (scan or import).
        if self.scanning.swap(true, Ordering::SeqCst) {
            return Err("a scan or import is already running".into());
        }
        let state = self.clone();
        tokio::spawn(async move {
            let result = state
                .run_agent_import(id, &name, &source, &destination, convert_to_dng)
                .await;
            state.scanning.store(false, Ordering::SeqCst);
            state.set_work(None);
            state.scene_cache.clear();
            let finished = match result {
                Ok(finished) => finished,
                Err(e) => {
                    tracing::warn!("import from {name} failed: {e}");
                    Event::ImportFinished {
                        imported: 0,
                        converted: 0,
                        already_in_library: 0,
                        failed: 0,
                        error: Some(e),
                    }
                }
            };
            state.emit(finished);
            state.emit(Event::LibraryChanged);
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
        self.cancel.store(false, Ordering::Relaxed);
        let survey = self.survey_on(id, name, source).await?;
        let (files, dest) = (survey.clone(), PathBuf::from(destination));
        let plan = self
            .read(move |c| c.plan_remote(&files.files, &dest, convert_to_dng))
            .await?;
        let mut failed = survey.failed.len() as u64;
        if plan.wanted.is_empty() {
            return Ok(Event::ImportFinished {
                imported: 0,
                converted: 0,
                already_in_library: plan.already_in_library,
                failed,
                error: None,
            });
        }

        // Staging is per computer and source folder, so a later try resumes.
        let key = blake3::hash(format!("{id}\n{source}").as_bytes()).to_hex();
        let dir = staging_root(&self.catalog_path).join(format!("agent-{id}-{}", &key[..16]));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let wanted: Vec<&safelight_protocol::agent::SourceFile> =
            plan.wanted.iter().map(|&i| &survey.files[i]).collect();
        let upload = Arc::new(Upload::new(
            Sender::Agent(id),
            dir.clone(),
            &wanted,
            Vec::new(),
            format!("Copying from {name}"),
            destination,
            convert_to_dng,
        ));
        let job = crate::auth::new_token();
        lock(&self.agents.uploads).insert(job.clone(), upload.clone());
        let sent = self
            .send_all(id, name, source, &job, &upload, &wanted)
            .await;
        lock(&self.agents.uploads).remove(&job);
        let send_failed = sent?;
        failed += send_failed;
        self.set_work(None);

        let report = self
            .import_staged(&dir, destination, convert_to_dng)
            .await?;
        tracing::info!(
            "imported {} from {name}:{source} ({} converted, {} already in library, {} failed)",
            report.imported,
            report.converted,
            plan.already_in_library + report.already_in_library,
            failed + report.failed.len() as u64
        );
        Ok(Event::ImportFinished {
            imported: report.imported,
            converted: report.converted,
            already_in_library: plan.already_in_library + report.already_in_library,
            failed: failed + report.failed.len() as u64,
            error: None,
        })
    }

    /// Import what arrived in `dir`, as from a card, then clear it away.
    async fn import_staged(
        self: &Arc<Self>,
        dir: &Path,
        destination: &str,
        convert_to_dng: bool,
    ) -> Result<safelight_catalog::ImportReport, String> {
        let opts = ImportOptions {
            destination: PathBuf::from(destination),
            convert_to_dng,
            dry_run: false,
            scan: Default::default(),
        };
        let state = self.clone();
        let catalog_path = self.catalog_path.clone();
        let staged = dir.to_path_buf();
        let report = tokio::task::spawn_blocking(move || {
            let mut last = Instant::now();
            Catalog::open(&catalog_path).and_then(|mut cat| {
                cat.import_from(&staged, &opts, &mut |done, total| {
                    if done == total || last.elapsed() > Duration::from_millis(150) {
                        last = Instant::now();
                        state.emit(Event::ImportProgress { done, total });
                    }
                })
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        // Everything staged is in the library now (or was already).
        if report.failed.is_empty()
            && let Err(e) = tokio::fs::remove_dir_all(dir).await
        {
            tracing::warn!("removing {}: {e}", dir.display());
        }
        // (And the staging folder itself once nothing else waits there.)
        let _ = tokio::fs::remove_dir(staging_root(&self.catalog_path)).await;
        Ok(report)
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
            let remaining: Vec<String> = wanted
                .iter()
                .filter(|f| staged_path(&upload.dir, &f.rel_path).is_some_and(|p| !p.is_file()))
                .map(|f| f.rel_path.clone())
                .collect();
            if remaining.is_empty() {
                return Ok(0);
            }
            if self.cancel.load(Ordering::Relaxed) {
                return Err("Cancelled.".into());
            }
            // Bytes already here (earlier tries) count as done.
            let staged: u64 = wanted
                .iter()
                .filter(|f| !remaining.contains(&f.rel_path))
                .map(|f| f.size)
                .sum();
            upload.done_bytes.store(staged, Ordering::Relaxed);
            upload
                .stored
                .store((wanted.len() - remaining.len()) as u64, Ordering::Relaxed);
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
        .filter(|u| u.sender == Sender::Agent(agent_id))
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
            UploadUp::Begin { .. } | UploadUp::Chunk(_) => return Err("unexpected frame".into()),
        };
        let Some(&(want_size, want_hash, mtime_ns)) = upload.files.get(&rel_path) else {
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
        if size != want_size {
            reply(
                &mut socket,
                &UploadDown::Failed("it changed since it was checked; check again".into()),
            )
            .await?;
            continue;
        }
        if staged.is_file() {
            reply(&mut socket, &UploadDown::Have).await?;
            continue;
        }
        // Wait out an older connection still on a file (it stops at its next chunk,
        // or when its socket times out).
        let _receiving = upload.receiving.lock().await;
        if superseded() {
            return Ok(());
        }
        if staged.is_file() {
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
        if !store(&part, &staged, want_hash, mtime_ns).await? {
            upload.done_bytes.fetch_sub(size, Ordering::Relaxed);
            reply(
                &mut socket,
                &UploadDown::Failed("arrived different from what was checked; try again".into()),
            )
            .await?;
            continue;
        }
        upload.stored.fetch_add(1, Ordering::Relaxed);
        upload.report(state, true);
        reply(&mut socket, &UploadDown::Stored).await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// From a browser

/// Browser uploads nobody finished are dropped after this long.
const UPLOAD_IDLE: Duration = Duration::from_secs(24 * 3600);

/// A chosen file's name as it may be staged: its last path part, never hidden.
fn upload_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    let clean: String = base
        .chars()
        .map(|c| if c.is_control() || c == ':' { '_' } else { c })
        .collect();
    let clean = clean.trim_start_matches('.');
    if clean.is_empty() {
        "upload".into()
    } else {
        clean.into()
    }
}

impl AppState {
    /// `PlanUpload`: which of the chosen files the library lacks.
    pub(crate) async fn plan_upload(
        self: &Arc<Self>,
        user: &crate::auth::AuthUser,
        files: Vec<safelight_protocol::UploadFile>,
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
        // Forget uploads left unfinished long ago.
        let stale: Vec<Arc<Upload>> = {
            let mut uploads = lock(&self.agents.uploads);
            let old: Vec<String> = uploads
                .iter()
                .filter(|(_, u)| {
                    matches!(u.sender, Sender::User(_)) && u.started.elapsed() > UPLOAD_IDLE
                })
                .map(|(k, _)| k.clone())
                .collect();
            old.iter().filter_map(|k| uploads.remove(k)).collect()
        };
        for u in stale {
            let _ = tokio::fs::remove_dir_all(&u.dir).await;
        }

        let mut seen = std::collections::HashSet::new();
        let (mut by_index, mut sources, mut source_index) = (Vec::new(), Vec::new(), Vec::new());
        let mut skipped = 0;
        for (i, f) in files.iter().enumerate() {
            let name = upload_name(&f.name);
            let known = Path::new(&name)
                .extension()
                .and_then(|x| x.to_str())
                .and_then(safelight_core::MediaKind::from_extension)
                .is_some();
            if !known || f.size == 0 {
                skipped += 1;
                by_index.push(String::new());
                continue;
            }
            // Two files may share a name (cameras restart numbering).
            let rel = if seen.insert(name.to_lowercase()) {
                name
            } else {
                format!("{i}/{name}")
            };
            by_index.push(rel.clone());
            sources.push(safelight_protocol::agent::SourceFile {
                rel_path: rel,
                size: f.size,
                mtime_ns: f.modified_ms.saturating_mul(1_000_000),
                hash: f.hash,
                date: None,
            });
            source_index.push(i as u32);
        }
        let (planned, dest) = (sources.clone(), PathBuf::from(&destination));
        let plan = self
            .read(move |c| c.plan_remote(&planned, &dest, convert_to_dng))
            .await?;
        let job = crate::auth::new_token();
        let dir = staging_root(&self.catalog_path).join(format!("upload-{}", &job[..16]));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let wanted: Vec<&safelight_protocol::agent::SourceFile> =
            plan.wanted.iter().map(|&k| &sources[k]).collect();
        let upload = Upload::new(
            Sender::User(user.user_id),
            dir,
            &wanted,
            by_index,
            format!("Receiving photos from {}", user.username),
            &destination,
            convert_to_dng,
        );
        self.cancel.store(false, Ordering::Relaxed);
        lock(&self.agents.uploads).insert(job.clone(), Arc::new(upload));
        Ok(Response::UploadPlan {
            job,
            wanted: plan.wanted.iter().map(|&k| source_index[k]).collect(),
            already_in_library: plan.already_in_library,
            skipped,
        })
    }

    fn user_upload(&self, user_id: i64, job: &str) -> Option<Arc<Upload>> {
        lock(&self.agents.uploads)
            .get(job)
            .filter(|u| u.sender == Sender::User(user_id))
            .cloned()
    }

    /// `FinishUpload`: import what arrived.
    pub(crate) async fn finish_upload(
        self: &Arc<Self>,
        user: &crate::auth::AuthUser,
        job: &str,
    ) -> Result<Response, String> {
        let upload = self
            .user_upload(user.user_id, job)
            .ok_or("no such upload (finished, cancelled or expired)")?;
        // One long-running library job at a time (scan or import).
        if self.scanning.swap(true, Ordering::SeqCst) {
            return Err("a scan or import is already running; try again when it's done".into());
        }
        lock(&self.agents.uploads).remove(job);
        let state = self.clone();
        tokio::spawn(async move {
            let not_sent = upload.files.len() as u64 - upload.stored.load(Ordering::Relaxed);
            state.set_work(None);
            let finished = match state
                .import_staged(&upload.dir, &upload.destination, upload.convert_to_dng)
                .await
            {
                Ok(r) => Event::ImportFinished {
                    imported: r.imported,
                    converted: r.converted,
                    already_in_library: r.already_in_library,
                    failed: not_sent + r.failed.len() as u64,
                    error: None,
                },
                Err(e) => Event::ImportFinished {
                    imported: 0,
                    converted: 0,
                    already_in_library: 0,
                    failed: 0,
                    error: Some(e),
                },
            };
            state.scanning.store(false, Ordering::SeqCst);
            state.scene_cache.clear();
            state.emit(finished);
            state.emit(Event::LibraryChanged);
        });
        Ok(Response::ImportStarted)
    }

    /// `CancelUpload`: drop it and what arrived.
    pub(crate) async fn cancel_upload(
        self: &Arc<Self>,
        user: &crate::auth::AuthUser,
        job: &str,
    ) -> Result<Response, String> {
        let Some(upload) = self.user_upload(user.user_id, job) else {
            return Ok(Response::Changed { count: 0 });
        };
        lock(&self.agents.uploads).remove(job);
        let _ = tokio::fs::remove_dir_all(&upload.dir).await;
        let _ = tokio::fs::remove_dir(staging_root(&self.catalog_path)).await;
        self.set_work(None);
        Ok(Response::Changed { count: 1 })
    }
}

fn text(status: StatusCode, body: impl Into<String>) -> HttpResponse {
    (status, [(header::CACHE_CONTROL, "no-store")], body.into()).into_response()
}

/// `PUT /upload/{job}/{index}?offset=N`: the next bytes of a chosen file (see
/// `safelight_protocol::upload_url` for the answers).
pub(crate) async fn put_chunk(
    user: crate::auth::AuthUser,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    axum::extract::Path((job, index)): axum::extract::Path<(String, u32)>,
    axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> HttpResponse {
    if !crate::auth::same_origin(&headers) || user.viewer {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(upload) = state.user_upload(user.user_id, &job) else {
        return text(
            StatusCode::NOT_FOUND,
            "no such upload (finished, cancelled or expired)",
        );
    };
    if state.cancel.load(Ordering::Relaxed) {
        let _ = state.cancel_upload(&user, &job).await;
        return text(StatusCode::GONE, "Cancelled.");
    }
    let Some(offset) = query.get("offset").and_then(|o| o.parse::<u64>().ok()) else {
        return text(StatusCode::BAD_REQUEST, "offset?");
    };
    let Some(rel) = upload
        .by_index
        .get(index as usize)
        .filter(|r| !r.is_empty())
    else {
        return text(StatusCode::NOT_FOUND, "that file isn't wanted");
    };
    let Some(&(size, hash, mtime_ns)) = upload.files.get(rel) else {
        return text(StatusCode::NOT_FOUND, "that file isn't wanted");
    };
    let Some(staged) = staged_path(&upload.dir, rel) else {
        return text(StatusCode::BAD_REQUEST, "unusable file name");
    };
    let _receiving = upload.receiving.lock().await;
    if staged.is_file() {
        return text(StatusCode::CREATED, size.to_string());
    }
    let result: Result<HttpResponse, String> = async {
        if let Some(parent) = staged.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| e.to_string())?;
        }
        let part = part_path(&staged);
        let mut held = tokio::fs::metadata(&part).await.map_or(0, |m| m.len());
        if held > size {
            let _ = tokio::fs::remove_file(&part).await;
            held = 0;
        }
        if offset != held {
            return Ok(text(StatusCode::CONFLICT, held.to_string()));
        }
        if held + body.len() as u64 > size {
            return Ok(text(
                StatusCode::BAD_REQUEST,
                "more data than the file's size",
            ));
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part)
            .await
            .map_err(|e| e.to_string())?;
        file.write_all(&body).await.map_err(|e| e.to_string())?;
        file.flush().await.map_err(|e| e.to_string())?;
        held += body.len() as u64;
        upload
            .done_bytes
            .fetch_add(body.len() as u64, Ordering::Relaxed);
        if held < size {
            upload.report(&state, false);
            return Ok(text(StatusCode::OK, held.to_string()));
        }
        file.sync_all().await.map_err(|e| e.to_string())?;
        drop(file);
        if store(&part, &staged, hash, mtime_ns).await? {
            upload.stored.fetch_add(1, Ordering::Relaxed);
            upload.report(&state, true);
            Ok(text(StatusCode::CREATED, size.to_string()))
        } else {
            upload.done_bytes.fetch_sub(size, Ordering::Relaxed);
            Ok(text(
                StatusCode::UNPROCESSABLE_ENTITY,
                "it arrived different from the file chosen; try again",
            ))
        }
    }
    .await;
    result.unwrap_or_else(|e| text(StatusCode::INTERNAL_SERVER_ERROR, e))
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
