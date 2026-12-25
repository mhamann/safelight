//! Photos uploaded from a browser (a phone's camera roll, a laptop's card), imported as
//! they arrive.
//!
//! The page asks which files the library has (`HaveFiles`, from the start of each), says
//! `StartUpload`, and PUTs the rest in parts to `/upload/{job}/{index}`, reading each file
//! once: its hash comes with its last part. Whole files are put on the upload's shelf,
//! and a task takes what's there every few seconds and runs the usual import on it, so
//! photos can be looked at while more are on their way, and a connection that's lost for
//! good loses only what hadn't arrived.
//!
//! An upload's folder (in the staging folder beside the catalog) says where its photos
//! are to go, so whatever a stopped server left there is imported by the next one.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response as HttpResponse};
use safelight_protocol::{Event, Response, WorkProgress};
use tokio::io::AsyncWriteExt;

use crate::AppState;
use crate::import::import_failed;
use crate::remote_import::{lock, megabytes, staged_path, staging_root, store};
use crate::shelf::Shelf;

/// The page has gone quiet: don't say it's sending any more.
const QUIET: Duration = Duration::from_secs(45);
/// It isn't coming back: finish with what arrived.
const ABANDONED: Duration = Duration::from_secs(30 * 60);
/// In an upload's folder: its destination, and whether raws become DNG.
const JOB_FILE: &str = ".job";
const DNG: &str = "dng";

#[derive(Debug, Clone, PartialEq)]
enum Phase {
    Sending,
    /// Nothing more comes (all sent, or stopped).
    Over,
    /// What arrived couldn't be imported.
    Failed(String),
}

#[derive(Default)]
pub(crate) struct Uploads {
    /// Under way, by job. (One that failed stays until its account starts another, so
    /// the page hears why.)
    active: Mutex<HashMap<String, Arc<Incoming>>>,
    /// Held while uploads left behind are imported.
    left_behind: tokio::sync::Mutex<()>,
}

pub(crate) struct Incoming {
    user: i64,
    username: String,
    dir: PathBuf,
    destination: String,
    convert_to_dng: bool,
    /// About how many files and bytes the page has.
    files: u32,
    bytes: u64,
    done_bytes: AtomicU64,
    /// Files that arrived whole.
    stored: Mutex<HashSet<u32>>,
    phase: Mutex<Phase>,
    last_heard: Mutex<Instant>,
    last_report: Mutex<Instant>,
    /// Held while a part is written.
    receiving: tokio::sync::Mutex<()>,
    shelf: Shelf,
}

/// A chosen file's name as it may be staged: its last path part, never hidden.
fn upload_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    let clean: String = base
        .chars()
        .map(|c| if c.is_control() || c == ':' { '_' } else { c })
        .collect();
    let clean = clean.trim_start_matches('.');
    if clean.is_empty() {
        "photo".into()
    } else {
        clean.into()
    }
}

impl Incoming {
    fn phase(&self) -> Phase {
        lock(&self.phase).clone()
    }

    fn set_phase(&self, phase: Phase) {
        *lock(&self.phase) = phase;
        self.shelf.wake.notify_one();
    }

    fn report(&self, state: &AppState, force: bool) {
        {
            let mut last = lock(&self.last_report);
            if !force && last.elapsed() < Duration::from_millis(400) {
                return;
            }
            *last = Instant::now();
        }
        let done = self.done_bytes.load(Ordering::Relaxed);
        state.set_work(Some(WorkProgress {
            label: format!(
                "Receiving photos from {}: {} of {} ({} of {})",
                self.username,
                lock(&self.stored).len(),
                self.files,
                megabytes(done),
                megabytes(self.bytes)
            ),
            fraction: Some((done as f64 / self.bytes.max(1) as f64).min(1.0) as f32),
            remaining_s: None,
            cancellable: true,
        }));
    }
}

impl AppState {
    pub(crate) async fn have_files(
        self: &Arc<Self>,
        files: Vec<safelight_catalog::Head>,
    ) -> Result<Response, String> {
        self.read(move |c| c.have(&files)).await.map(Response::Have)
    }

    pub(crate) async fn start_upload(
        self: &Arc<Self>,
        user: &crate::auth::AuthUser,
        files: u32,
        bytes: u64,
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
        let job = crate::auth::new_token();
        let dir = staging_root(&self.catalog_path).join(format!("upload-{}", &job[..16]));
        let said = |e: std::io::Error| format!("{}: {e}", dir.display());
        tokio::fs::create_dir_all(&dir).await.map_err(said)?;
        let how = if convert_to_dng { DNG } else { "" };
        tokio::fs::write(dir.join(JOB_FILE), format!("{destination}\n{how}\n"))
            .await
            .map_err(said)?;
        let upload = Arc::new(Incoming {
            user: user.user_id,
            username: user.username.clone(),
            shelf: Shelf::new(&dir),
            dir,
            destination,
            convert_to_dng,
            files,
            bytes,
            done_bytes: AtomicU64::new(0),
            stored: Default::default(),
            phase: Mutex::new(Phase::Sending),
            last_heard: Mutex::new(Instant::now()),
            last_report: Mutex::new(Instant::now()),
            receiving: Default::default(),
        });
        self.cancel.store(false, Ordering::Relaxed);
        {
            let mut active = lock(&self.incoming.active);
            active.retain(|_, u| u.user != user.user_id || !matches!(u.phase(), Phase::Failed(_)));
            active.insert(job.clone(), upload.clone());
        }
        let (state, id) = (self.clone(), job.clone());
        tokio::spawn(async move {
            // (What couldn't be imported before may be now.)
            state.import_left_behind().await;
            let finished = state.import_arrivals(&upload).await;
            if !matches!(upload.phase(), Phase::Failed(_)) {
                lock(&state.incoming.active).remove(&id);
            }
            state.set_work(None);
            state.emit(finished);
        });
        Ok(Response::UploadStarted { job })
    }

    /// Import what arrives, until it's over.
    async fn import_arrivals(self: &Arc<Self>, upload: &Incoming) -> Event {
        let mut quiet = false;
        let result = self
            .import_from_shelf(
                &upload.shelf,
                &upload.destination,
                upload.convert_to_dng,
                || upload.phase() != Phase::Sending,
                || {
                    let heard = lock(&upload.last_heard).elapsed();
                    if heard > ABANDONED {
                        upload.set_phase(Phase::Over);
                    } else if heard > QUIET && !quiet {
                        self.set_work(None);
                    }
                    quiet = heard > QUIET;
                },
            )
            .await;
        let totals = match result {
            Ok(totals) => totals,
            Err(e) => {
                // (What's there is kept: see `import_left_behind`.)
                tracing::error!("importing {}'s upload: {e}", upload.username);
                upload.set_phase(Phase::Failed(e.clone()));
                return import_failed(e);
            }
        };
        // (A part still being written fails, and says so.)
        let _receiving = upload.receiving.lock().await;
        remove_upload(&self.catalog_path, &upload.dir).await;
        tracing::info!(
            "imported {} from {}'s upload ({} converted, {} already in library, {} failed)",
            totals.imported,
            upload.username,
            totals.converted,
            totals.already_in_library,
            totals.failed
        );
        totals.finished()
    }

    /// Import what an earlier run of the server received but didn't get to.
    pub(crate) async fn import_left_behind(self: &Arc<Self>) {
        let _one_at_a_time = self.incoming.left_behind.lock().await;
        let root = staging_root(&self.catalog_path);
        let Ok(mut entries) = tokio::fs::read_dir(&root).await else {
            return;
        };
        let mut left = Vec::new();
        while let Ok(Some(e)) = entries.next_entry().await {
            let dir = e.path();
            let active = lock(&self.incoming.active).values().any(|u| u.dir == dir);
            if !active && e.file_name().to_string_lossy().starts_with("upload-") {
                left.push(dir);
            }
        }
        for dir in left {
            let Ok(job) = tokio::fs::read_to_string(dir.join(JOB_FILE)).await else {
                continue;
            };
            let mut lines = job.lines();
            let destination = lines.next().unwrap_or_default();
            let dng = lines.next() == Some(DNG);
            let shelf = Shelf::new(&dir);
            match self
                .import_from_shelf(&shelf, destination, dng, || true, || {})
                .await
            {
                Ok(totals) => {
                    remove_upload(&self.catalog_path, &dir).await;
                    if totals.imported > 0 {
                        tracing::info!("imported {} left from an upload", totals.imported);
                        self.emit(totals.finished());
                    }
                }
                Err(e) => tracing::error!("importing what was left in {}: {e}", dir.display()),
            }
        }
    }

    fn upload_of(&self, user_id: i64, job: &str) -> Option<Arc<Incoming>> {
        lock(&self.incoming.active)
            .get(job)
            .filter(|u| u.user == user_id)
            .cloned()
    }

    pub(crate) fn finish_upload(
        &self,
        user: &crate::auth::AuthUser,
        job: &str,
    ) -> Result<Response, String> {
        let upload = self
            .upload_of(user.user_id, job)
            .ok_or("no such upload (finished, or stopped)")?;
        if let Phase::Failed(e) = upload.phase() {
            return Err(e);
        }
        upload.set_phase(Phase::Over);
        Ok(Response::ImportStarted)
    }

    pub(crate) fn cancel_upload(&self, user: &crate::auth::AuthUser, job: &str) -> Response {
        let upload = self.upload_of(user.user_id, job);
        if let Some(upload) = &upload {
            upload.set_phase(Phase::Over);
        }
        Response::Changed {
            count: upload.is_some() as u64,
        }
    }
}

/// Clear an upload's folder away (and the staging folder once nothing waits there).
async fn remove_upload(catalog: &Path, dir: &Path) {
    if let Err(e) = tokio::fs::remove_dir_all(dir).await {
        tracing::warn!("removing {}: {e}", dir.display());
    }
    let _ = tokio::fs::remove_dir(staging_root(catalog)).await;
}

fn text(status: StatusCode, body: impl Into<String>) -> HttpResponse {
    (status, [(header::CACHE_CONTROL, "no-store")], body.into()).into_response()
}

/// See [`safelight_protocol::UploadPart`].
#[derive(serde::Deserialize)]
pub(crate) struct PartQuery {
    offset: u64,
    size: u64,
    name: String,
    #[serde(default)]
    modified: i64,
    hash: Option<String>,
}

fn parse_hash(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// `PUT /upload/{job}/{index}`: the next part of a file.
pub(crate) async fn put_part(
    user: crate::auth::AuthUser,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    axum::extract::Path((job, index)): axum::extract::Path<(String, u32)>,
    axum::extract::Query(part): axum::extract::Query<PartQuery>,
    body: axum::body::Bytes,
) -> HttpResponse {
    if !crate::auth::same_origin(&headers) || user.viewer {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(upload) = state.upload_of(user.user_id, &job) else {
        return text(StatusCode::NOT_FOUND, "no such upload");
    };
    *lock(&upload.last_heard) = Instant::now();
    if state.cancel.load(Ordering::Relaxed) {
        upload.set_phase(Phase::Over);
        return text(StatusCode::GONE, "Cancelled.");
    }
    let _receiving = upload.receiving.lock().await;
    match upload.phase() {
        Phase::Sending => {}
        Phase::Over => return text(StatusCode::GONE, "This upload is over."),
        Phase::Failed(e) => return text(StatusCode::SERVICE_UNAVAILABLE, e),
    }
    match receive(&state, &upload, index, &part, &body).await {
        Ok(answer) => answer,
        Err(e) => text(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn receive(
    state: &AppState,
    upload: &Incoming,
    index: u32,
    part: &PartQuery,
    body: &[u8],
) -> Result<HttpResponse, String> {
    if lock(&upload.stored).contains(&index) {
        // (The answer to its last part got lost.)
        return Ok(text(StatusCode::CREATED, part.size.to_string()));
    }
    let name = upload_name(&part.name);
    if staged_path(&upload.dir, &name).is_none() {
        return Ok(text(StatusCode::BAD_REQUEST, "unusable file name"));
    }
    let growing = upload.dir.join(format!("{index}.part"));
    let held = tokio::fs::metadata(&growing).await.map_or(0, |m| m.len());
    if part.offset != 0 && part.offset != held {
        return Ok(text(StatusCode::CONFLICT, held.to_string()));
    }
    let now_held = part.offset + body.len() as u64;
    if now_held > part.size || (body.is_empty() && part.size > 0) {
        return Ok(text(StatusCode::BAD_REQUEST, "that isn't the file's size"));
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&growing)
        .await
        .map_err(|e| e.to_string())?;
    if part.offset == 0 && held > 0 {
        file.set_len(0).await.map_err(|e| e.to_string())?;
        upload.done_bytes.fetch_sub(held, Ordering::Relaxed);
    }
    file.write_all(body).await.map_err(|e| e.to_string())?;
    file.flush().await.map_err(|e| e.to_string())?;
    upload
        .done_bytes
        .fetch_add(body.len() as u64, Ordering::Relaxed);
    if now_held < part.size {
        upload.report(state, false);
        return Ok(text(StatusCode::OK, now_held.to_string()));
    }
    let Some(hash) = part.hash.as_deref().and_then(parse_hash) else {
        return Ok(text(StatusCode::BAD_REQUEST, "the last part needs a hash"));
    };
    file.sync_all().await.map_err(|e| e.to_string())?;
    drop(file);
    let arrived = upload.dir.join(format!("{index}.whole"));
    // (A file from a camera may come without its date: now, then. The import goes by the
    // capture time first.)
    let modified_ns = if part.modified > 0 {
        part.modified.saturating_mul(1_000_000)
    } else {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as i64)
    };
    if !store(&growing, &arrived, hash, modified_ns).await? {
        upload.done_bytes.fetch_sub(part.size, Ordering::Relaxed);
        return Ok(text(
            StatusCode::UNPROCESSABLE_ENTITY,
            "it arrived different from the file chosen",
        ));
    }
    upload
        .shelf
        .put(&arrived, Path::new(&name), &index.to_string())
        .map_err(|e| e.to_string())?;
    lock(&upload.stored).insert(index);
    upload.report(state, true);
    Ok(text(StatusCode::CREATED, part.size.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_hashes_from_a_page_are_checked() {
        assert_eq!(upload_name("DCIM/../IMG_1.CR2"), "IMG_1.CR2");
        assert_eq!(upload_name("C:\\x\\.hidden.jpg"), "hidden.jpg");
        assert_eq!(upload_name(".."), "photo");
        assert_eq!(upload_name("a:b\n.jpg"), "a_b_.jpg");
        assert_eq!(parse_hash(&"0f".repeat(32)), Some([15; 32]));
        for bad in ["", "zz", &"0g".repeat(32), &"é".repeat(32)] {
            assert_eq!(parse_hash(bad), None);
        }
    }
}
