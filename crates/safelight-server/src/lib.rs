//! The Safelight server: serves the web app, previews over HTTP, and the command/event
//! WebSocket.
//!
//! Concurrency model: SQLite in WAL mode allows many readers alongside one writer, so
//! the server keeps a small pool of read connections (grid queries, photo details) and
//! one write connection (ratings, keywords...). Scans open their own connection and
//! commit in batches, so edits interleave with a running scan instead of waiting for it.
//! All catalog work runs on Tokio's blocking pool.

mod agent_scan;
mod agents;
pub mod auth;
mod develop;
mod embedded;
pub mod originals;
mod remote_import;
mod shelf;

/// Whether this build carries the web app (see `build.rs`).
pub fn embedded_web() -> bool {
    embedded::available()
}
mod external;
mod import;
mod incoming;
mod proxy;
mod watch;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response as HttpResponse};
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use safelight_catalog::{Catalog, CatalogError, ScanEvent, ScanOptions};
use safelight_core::{CollectionKind, Flag, PhotoFilter, PhotoId};
use safelight_protocol::{
    ClientMessage, Event, GRID_EDGE, LOUPE_EDGE, PROTOCOL_VERSION, Request, Response,
    ServerMessage, Sidebar, WorkProgress, decode, encode,
};
use tokio::sync::{broadcast, mpsc};
use tower_http::compression::predicate::{NotForContentType, Predicate};
use tower_http::compression::{CompressionLayer, DefaultPredicate};
use tower_http::services::{ServeDir, ServeFile};

use crate::auth::{Auth, AuthUser};

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub catalog: PathBuf,
    pub addr: SocketAddr,
    /// Built web app (`trunk build` output). Without it only the API is served.
    pub web_dir: Option<PathBuf>,
    /// Read connections in the pool.
    pub readers: usize,
    /// Rescan all roots at startup.
    pub scan_on_start: bool,
    /// Always mark session cookies `Secure` (when serving HTTPS directly; behind a proxy
    /// `X-Forwarded-Proto: https` is detected automatically).
    pub secure_cookies: bool,
    /// Disk budget for editing proxies (`<catalog>.proxies/`).
    pub proxy_cache_bytes: u64,
    /// Watch the library's folders and rescan when files change.
    pub watch: bool,
    /// Write ratings, labels, keywords, titles and captions into XMP sidecars beside
    /// the photos as they change (for other apps).
    pub write_xmp: bool,
    /// A secret the desktop app opens `/auth/local?token=…` with, to be signed in
    /// without a password (from this machine only). `None`: no such sign-in.
    pub local_token: Option<String>,
}

pub struct AppState {
    catalog_path: PathBuf,
    previews_dir: PathBuf,
    readers: Vec<Mutex<Catalog>>,
    next_reader: AtomicUsize,
    writer: Mutex<Catalog>,
    events: broadcast::Sender<Event>,
    scanning: AtomicBool,
    pub(crate) auth: Auth,
    /// Full-resolution develops take ~1 GB for a 45 MP raw; cap how many run at once.
    exports: tokio::sync::Semaphore,
    scene_cache: develop::SceneCache,
    pub(crate) proxies: proxy::ProxyCache,
    /// Long-running work (denoise, merges) runs one job at a time: each saturates the
    /// CPU on its own.
    heavy: tokio::sync::Mutex<()>,
    /// The work under way, for clients that connect while it runs.
    work: Mutex<Option<WorkProgress>>,
    /// When `LibraryChanged` last went out (ms since the epoch), so changes noticed
    /// in the catalog that this server announced itself aren't announced twice.
    library_announced: std::sync::atomic::AtomicU64,
    /// See [`ServerConfig::write_xmp`].
    write_xmp: AtomicBool,
    /// Set by `CancelWork`; the running job checks it.
    cancel: AtomicBool,
    /// Paired computers: pairing codes waiting, and those connected.
    agents: agents::Agents,
    /// Held by the import from a paired computer under way.
    agent_import: tokio::sync::Mutex<()>,
    /// Photos being uploaded from browsers.
    incoming: incoming::Uploads,
    /// One computer's waiting XMP sidecars are written at a time.
    sidecars: tokio::sync::Mutex<()>,
    /// Disk budget for originals fetched from paired computers.
    originals_cap: std::sync::atomic::AtomicU64,
}

/// Where editing proxies are cached: next to the catalog, like previews
/// (`catalog.sqlite` → `catalog.proxies/`).
pub fn proxies_dir(catalog: &Path) -> PathBuf {
    catalog.with_extension("proxies")
}

type CatResult<T> = safelight_catalog::Result<T>;

/// One long-running library job (scan or import) at a time: whoever holds this. It ends
/// when dropped, also if the job panicked.
pub(crate) struct LibraryTurn(Arc<AppState>);

impl Drop for LibraryTurn {
    fn drop(&mut self) {
        self.0.scanning.store(false, Ordering::SeqCst);
    }
}

impl AppState {
    pub fn open(catalog: &Path, readers: usize) -> CatResult<Arc<Self>> {
        Self::open_with(catalog, readers, false)
    }

    pub fn open_with(catalog: &Path, readers: usize, secure_cookies: bool) -> CatResult<Arc<Self>> {
        let mut writer = Catalog::open(catalog)?;
        writer.purge_expired_sessions()?;
        let previews_dir = writer.previews_dir().to_path_buf();
        let readers = (0..readers.max(1))
            .map(|_| Catalog::open(catalog).map(Mutex::new))
            .collect::<CatResult<_>>()?;
        let (events, _) = broadcast::channel(1024);
        let state = Arc::new(Self {
            catalog_path: catalog.to_path_buf(),
            previews_dir,
            readers,
            next_reader: AtomicUsize::new(0),
            writer: Mutex::new(writer),
            events,
            scanning: AtomicBool::new(false),
            auth: Auth::new(secure_cookies),
            exports: tokio::sync::Semaphore::new(2),
            scene_cache: develop::SceneCache::default(),
            proxies: proxy::ProxyCache::new(proxies_dir(catalog)),
            heavy: tokio::sync::Mutex::new(()),
            work: Mutex::new(None),
            library_announced: std::sync::atomic::AtomicU64::new(0),
            write_xmp: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            agents: Default::default(),
            agent_import: Default::default(),
            incoming: Default::default(),
            sidecars: Default::default(),
            originals_cap: std::sync::atomic::AtomicU64::new(originals::DEFAULT_CAP_BYTES),
        });
        // Photos kept on paired computers: their originals come through this server.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            safelight_catalog::originals::register(
                catalog,
                Arc::new(originals::AgentOriginals {
                    state: Arc::downgrade(&state),
                    handle,
                    fetching: Mutex::new(()),
                }),
            );
        }
        Ok(state)
    }

    /// See [`ServerConfig::write_xmp`].
    pub fn set_write_xmp(&self, on: bool) {
        self.write_xmp.store(on, Ordering::Relaxed);
    }

    /// Cap the editing-proxy cache (default 4 GB, about 500 photos).
    pub fn set_proxy_cache_bytes(&self, cap: u64) {
        self.proxies.set_cap_bytes(cap);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    fn emit(&self, event: Event) {
        if event == Event::LibraryChanged {
            self.library_announced
                .store(external::now_ms(), Ordering::SeqCst);
        }
        // No receivers is fine: nobody is connected.
        let _ = self.events.send(event);
    }

    /// Report long-running work (`None`: it's over) to everyone.
    fn set_work(&self, work: Option<WorkProgress>) {
        *self.work.lock().unwrap_or_else(PoisonError::into_inner) = work.clone();
        self.emit(Event::Work(work));
    }

    /// Run heavy work `f` (blocking, on its own thread) after any already running,
    /// reporting it as `label` meanwhile.
    async fn heavy<T: Send + 'static>(
        self: &Arc<Self>,
        label: String,
        f: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let _turn = self.heavy.lock().await;
        self.set_work(Some(WorkProgress {
            label,
            fraction: None,
            remaining_s: None,
            cancellable: false,
        }));
        let result = tokio::task::spawn_blocking(f)
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
        self.set_work(None);
        result
    }

    /// Denoise photos one after another into new photos, reporting progress (with an
    /// estimate of the time left) and stopping on `CancelWork`.
    async fn denoise(self: &Arc<Self>, ids: Vec<PhotoId>, amount: f32) -> Result<Response, String> {
        let files = self.read(move |c| c.hdr_sources(&ids)).await?;
        let _turn = self.heavy.lock().await;
        self.cancel.store(false, Ordering::Relaxed);
        let count = files.len();
        let (mut new_ids, mut names) = (Vec::new(), Vec::new());
        let mut result = Ok(());
        // Seconds per photo, from those done (for the estimate across photos).
        let mut per_photo: Option<f64> = None;
        for (i, file) in files.into_iter().enumerate() {
            let name = file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let label = if count == 1 {
                format!("Denoising {name}")
            } else {
                format!("Denoising {name} ({} of {count})", i + 1)
            };
            // `estimate`: this photo's (time left, time in all), once known; photos
            // after it are taken to be like those done (or this one).
            let report = move |fraction: f64, estimate: Option<(f64, f64)>| WorkProgress {
                label: label.clone(),
                fraction: Some(((i as f64 + fraction) / count as f64) as f32),
                remaining_s: estimate.or(per_photo.map(|t| (t, t))).map(|(left, all)| {
                    let rest = per_photo.unwrap_or(all) * (count - i - 1) as f64;
                    (left + rest).round() as u32
                }),
                cancellable: true,
            };
            self.set_work(Some(report(0.0, None)));
            let state = self.clone();
            let started = Instant::now();
            // (Last report, first tile done): the rate is timed from the first tile,
            // so decoding the raw doesn't skew it.
            let clock = Mutex::new((Instant::now(), None::<(Instant, usize)>));
            let progress = move |done: usize, total: usize| -> bool {
                let mut clock = clock.lock().unwrap_or_else(PoisonError::into_inner);
                let (last, first) = &mut *clock;
                let (first_at, first_done) = *first.get_or_insert((Instant::now(), done));
                if last.elapsed() >= Duration::from_millis(250) || done == total {
                    *last = Instant::now();
                    let fraction = done as f64 / total.max(1) as f64;
                    let timed = first_at.elapsed().as_secs_f64();
                    let tiles = done - first_done;
                    // Once there's a fair sample: the rate so far.
                    let estimate = (tiles >= (total / 30).max(3) && timed >= 2.0).then(|| {
                        let per_tile = timed / tiles as f64;
                        let left = per_tile * (total - done) as f64;
                        (left, started.elapsed().as_secs_f64() + left)
                    });
                    state.set_work(Some(report(fraction, estimate)));
                }
                !state.cancel.load(Ordering::Relaxed)
            };
            let made = tokio::task::spawn_blocking(move || {
                safelight_catalog::enhance::denoise_file(&file, amount, &progress)
            })
            .await
            .map_err(|e| e.to_string());
            let made = match made {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    result = Err(e.to_string());
                    break;
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            };
            per_photo = Some(started.elapsed().as_secs_f64());
            let path = made.path.clone();
            match self.write(move |c| c.add_file(&path)).await {
                Ok(id) => new_ids.push(id),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
            names.push(
                made.path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
            self.emit(Event::LibraryChanged);
        }
        self.set_work(None);
        match result {
            // Photos finished before a failure (or cancel) stay; say what happened.
            Err(e) if e == "cancelled" && names.is_empty() => Err("Cancelled.".into()),
            Err(e) if e == "cancelled" => Err(format!("Cancelled; kept {}.", names.join(", "))),
            Err(e) if !names.is_empty() => Err(format!("{e} (made {})", names.join(", "))),
            Err(e) => Err(e),
            Ok(()) => Ok(Response::Denoised {
                ids: new_ids,
                names,
            }),
        }
    }

    /// Run `f` on an idle read connection (or wait for one).
    async fn read<T, F>(self: &Arc<Self>, f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&Catalog) -> CatResult<T> + Send + 'static,
    {
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            let n = state.readers.len();
            let start = state.next_reader.fetch_add(1, Ordering::Relaxed);
            let guard = (0..n)
                .find_map(|i| state.readers[(start + i) % n].try_lock().ok())
                .unwrap_or_else(|| {
                    state.readers[start % n]
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                });
            f(&guard)
        })
        .await
        .map_err(|e| format!("internal error: {e}"))?
        .map_err(|e| e.to_string())
    }

    async fn write<T, F>(self: &Arc<Self>, f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&mut Catalog) -> CatResult<T> + Send + 'static,
    {
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = state.writer.lock().unwrap_or_else(PoisonError::into_inner);
            f(&mut guard)
        })
        .await
        .map_err(|e| format!("internal error: {e}"))?
        .map_err(|e| e.to_string())
    }

    /// Apply an edit to `ids`, then tell every client what those photos look like now.
    async fn edit<F>(
        self: &Arc<Self>,
        ids: Vec<PhotoId>,
        structural: bool,
        f: F,
    ) -> Result<Response, String>
    where
        F: FnOnce(&mut Catalog, &[PhotoId]) -> CatResult<u64> + Send + 'static,
    {
        let (count, items) = self
            .write(move |c| {
                let count = f(c, &ids)?;
                let items = c.grid(&PhotoFilter {
                    ids: Some(ids),
                    include_missing: true,
                    ..Default::default()
                })?;
                Ok((count, items))
            })
            .await?;
        if self.write_xmp.load(Ordering::Relaxed) {
            let ids: Vec<PhotoId> = items.iter().map(|i| i.id).collect();
            let state = self.clone();
            tokio::spawn(async move {
                let kept_elsewhere = state
                    .read(move |cat| {
                        let mut kept_elsewhere = Vec::new();
                        for id in ids {
                            if !cat.has_local_file(id)? {
                                kept_elsewhere.push(id);
                            } else if let Err(e) = cat.write_sidecar(id) {
                                tracing::warn!("photo {id}: writing its XMP sidecar: {e}");
                            }
                        }
                        Ok(kept_elsewhere)
                    })
                    .await;
                match kept_elsewhere {
                    Ok(ids) if !ids.is_empty() => state.queue_sidecars(ids).await,
                    Ok(_) => {}
                    Err(e) => tracing::warn!("writing XMP sidecars: {e}"),
                }
            });
        }
        if !items.is_empty() {
            self.emit(Event::PhotosChanged(items));
        }
        if structural {
            self.emit(Event::LibraryChanged);
        }
        Ok(Response::Changed { count })
    }

    /// Rescan every reachable root in the background, streaming progress as events.
    pub fn start_rescan(self: &Arc<Self>) -> Result<Response, String> {
        self.start_rescan_of(None)
    }

    /// Rescan some roots (`None`: all of them) in the background.
    pub(crate) fn start_rescan_of(
        self: &Arc<Self>,
        only: Option<Vec<PathBuf>>,
    ) -> Result<Response, String> {
        let turn = self.try_turn().ok_or("a scan is already running")?;
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            let result = state.rescan_blocking(only.as_deref());
            drop(turn);
            match result {
                Ok(finished) => {
                    state.scene_cache.clear();
                    state.emit(finished);
                    state.emit(Event::LibraryChanged);
                }
                Err(e) => tracing::error!("scan failed: {e}"),
            }
        });
        Ok(Response::ScanStarted)
    }

    /// The library to oneself, if no scan or import has it.
    fn try_turn(self: &Arc<Self>) -> Option<LibraryTurn> {
        (!self.scanning.swap(true, Ordering::SeqCst)).then(|| LibraryTurn(self.clone()))
    }

    /// The library to oneself, after the scan or import that has it now (said as
    /// `label`, which can be cancelled).
    pub(crate) async fn library_turn(self: &Arc<Self>, label: &str) -> Result<LibraryTurn, String> {
        let mut said = false;
        let turn = loop {
            if let Some(turn) = self.try_turn() {
                break Ok(turn);
            }
            if self.cancel.load(Ordering::Relaxed) {
                break Err("Cancelled.".into());
            }
            if !said {
                said = true;
                self.set_work(Some(WorkProgress {
                    label: format!("{label}: waiting for the scan or import before it"),
                    fraction: None,
                    remaining_s: None,
                    cancellable: true,
                }));
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        if said {
            self.set_work(None);
        }
        turn
    }

    /// Whether a scan is running.
    pub(crate) fn is_scanning(&self) -> bool {
        self.scanning.load(Ordering::SeqCst)
    }

    fn rescan_blocking(self: &Arc<Self>, only: Option<&[PathBuf]>) -> CatResult<Event> {
        // Own connection: commits in batches, so edits from clients interleave.
        let mut cat = Catalog::open(&self.catalog_path)?;
        let (mut added, mut updated, mut moved, mut missing, mut failed) = (0, 0, 0, 0, 0);
        for root in cat.roots()? {
            if only.is_some_and(|o| !o.contains(&root.path)) {
                continue;
            }
            let remote = match root.agent {
                Some(agent) if self.agents.is_online(agent) => {
                    let there = safelight_catalog::parse_agent_root(&root.path.to_string_lossy())
                        .map(|(_, p)| p)
                        .unwrap_or_default();
                    Some(agent_scan::AgentFiles {
                        state: self.clone(),
                        agent,
                        root: there,
                        excluded: cat.exclusions_in(&root.path)?,
                        handle: tokio::runtime::Handle::current(),
                    })
                }
                Some(_) => {
                    tracing::info!(
                        "skipping {} (its computer isn't connected)",
                        root.path.display()
                    );
                    continue;
                }
                None if !root.available => {
                    tracing::warn!("skipping offline root {}", root.path.display());
                    continue;
                }
                None => None,
            };
            let name = root.path.display().to_string();
            let (mut done, mut total, mut last) = (0u64, 0u64, Instant::now());
            let mut progress = |event: ScanEvent| match event {
                ScanEvent::Discovered { to_process, .. } => {
                    total = to_process;
                    self.emit(Event::ScanProgress {
                        root: name.clone(),
                        done,
                        total,
                    });
                }
                ScanEvent::Processed { .. } => {
                    done += 1;
                    if done == total || last.elapsed() > Duration::from_millis(100) {
                        last = Instant::now();
                        self.emit(Event::ScanProgress {
                            root: name.clone(),
                            done,
                            total,
                        });
                    }
                }
            };
            let scanned = match &remote {
                Some(files) => cat.scan_with(&root, files, &ScanOptions::default(), &mut progress),
                None => cat.scan(&root.path, &ScanOptions::default(), &mut progress),
            };
            let report = match scanned {
                Ok(r) => r,
                // A computer that went away mid-scan: the others still get scanned.
                Err(e) if remote.is_some() => {
                    tracing::warn!("scanning {name}: {e}");
                    failed += 1;
                    continue;
                }
                Err(e) => return Err(e),
            };
            tracing::info!(
                "scanned {}: {} new, {} updated, {} moved, {} missing in {} ms",
                name,
                report.added,
                report.updated,
                report.moved,
                report.missing,
                report.elapsed_ms
            );
            added += report.added;
            updated += report.updated;
            moved += report.moved;
            missing += report.missing;
            failed += report.failed.len() as u64;
        }
        Ok(Event::ScanFinished {
            added,
            updated,
            moved,
            missing,
            failed,
        })
    }
}

async fn handle(
    state: &Arc<AppState>,
    user: &AuthUser,
    request: Request,
) -> Result<Response, String> {
    if user.viewer && !request.allowed_to_viewers() {
        return Err("This account can view the library but not change it.".into());
    }
    match request {
        Request::Sessions => {
            let (id, current) = (user.user_id, user.token_hash);
            state.read(move |c| c.sessions_of(id)).await.map(|list| {
                Response::Sessions(
                    list.into_iter()
                        .map(|s| safelight_protocol::DeviceSession {
                            key: session_key(&s.token_hash),
                            user_agent: s.user_agent,
                            created_at: s.created_at,
                            last_seen_at: s.last_seen_at,
                            current: s.token_hash == current,
                        })
                        .collect(),
                )
            })
        }
        Request::SignOutSession { key } => {
            let id = user.user_id;
            let gone = state
                .read(move |c| c.sessions_of(id))
                .await?
                .into_iter()
                .find(|s| session_key(&s.token_hash) == key)
                .map(|s| s.token_hash);
            let Some(hash) = gone else {
                return Err("no such device".into());
            };
            state.write(move |c| c.delete_session(&hash)).await?;
            state.auth.forget(&hash);
            Ok(Response::Changed { count: 1 })
        }
        Request::SignOutOthers => {
            let (id, keep) = (user.user_id, user.token_hash);
            let others: Vec<[u8; 32]> = state
                .read(move |c| c.sessions_of(id))
                .await?
                .into_iter()
                .map(|s| s.token_hash)
                .filter(|h| *h != keep)
                .collect();
            let count = state
                .write(move |c| c.delete_other_sessions(id, &keep))
                .await?;
            for h in &others {
                state.auth.forget(h);
            }
            Ok(Response::Changed { count })
        }
        Request::Hello { protocol } => {
            if protocol != PROTOCOL_VERSION {
                return Err(format!(
                    "protocol mismatch: server {PROTOCOL_VERSION}, client {protocol}; reload the page"
                ));
            }
            Ok(Response::Welcome {
                server_version: env!("CARGO_PKG_VERSION").into(),
                protocol: PROTOCOL_VERSION,
                can_edit: !user.viewer,
            })
        }
        Request::Grid { filter } => state
            .read(move |c| c.grid(&filter))
            .await
            .map(|items| Response::Grid { items }),
        Request::Photo { id } => state
            .read(move |c| c.photo(id))
            .await
            .map(|p| Response::Photo(Box::new(p))),
        Request::Sidebar => state
            .read(|c| {
                let stats = c.stats()?;
                let rejects = c.count(&PhotoFilter {
                    flag: Some(Flag::Reject),
                    ..Default::default()
                })?;
                Ok(Sidebar {
                    total: c.count(&PhotoFilter::default())?,
                    picks: stats.picks,
                    rejects,
                    // (Import destinations: this server's folders only.)
                    roots: c
                        .roots()?
                        .into_iter()
                        .filter(|r| r.agent.is_none())
                        .map(|r| r.path.display().to_string())
                        .collect(),
                    folders: c.folders()?,
                    collections: c.collections()?,
                    keywords: c.keywords()?,
                    excluded: c
                        .excluded_folders()?
                        .into_iter()
                        .map(|p| p.display().to_string())
                        .collect(),
                })
            })
            .await
            .map(Response::Sidebar),
        Request::SetRating { ids, rating } => {
            state
                .edit(ids, false, move |c, ids| c.set_rating(ids, rating))
                .await
        }
        Request::SetFlag { ids, flag } => {
            state
                .edit(ids, false, move |c, ids| c.set_flag(ids, flag))
                .await
        }
        Request::SetColorLabel { ids, label } => {
            state
                .edit(ids, false, move |c, ids| c.set_color_label(ids, label))
                .await
        }
        Request::SetCaption { ids, caption } => {
            state
                .edit(ids, false, move |c, ids| {
                    c.set_caption(ids, caption.as_deref())
                })
                .await
        }
        Request::Tag { ids, keyword } => {
            state
                .edit(ids, true, move |c, ids| {
                    let k = c.ensure_keyword(&keyword)?;
                    c.tag(ids, k)
                })
                .await
        }
        Request::Untag { ids, keyword } => {
            state
                .edit(ids, true, move |c, ids| {
                    let mut n = 0;
                    for k in c.keyword_ids_matching(&keyword)? {
                        n += c.untag(ids, k)?;
                    }
                    Ok(n)
                })
                .await
        }
        Request::AddToCollection { ids, collection } => {
            state
                .edit(ids, true, move |c, ids| {
                    let id = match c.find_collection(&collection)? {
                        Some(id) => id,
                        None => c.ensure_collection(&collection, CollectionKind::Manual)?,
                    };
                    c.add_to_collection(id, ids)
                })
                .await
        }
        Request::SaveSmartCollection { path, filter } => {
            let id = state
                .write(move |c| c.save_smart_collection(&path, &filter))
                .await?;
            state.emit(Event::LibraryChanged);
            Ok(Response::Changed { count: id as u64 })
        }
        Request::DeleteCollection { collection } => {
            state
                .write(move |c| c.delete_collection(collection))
                .await?;
            state.emit(Event::LibraryChanged);
            Ok(Response::Changed { count: 1 })
        }
        Request::RemoveFromCollection { ids, collection } => {
            state
                .edit(ids, true, move |c, ids| {
                    c.remove_from_collection(collection, ids)
                })
                .await
        }
        Request::Rescan => state.start_rescan(),
        Request::Browse { path, agent: None } => state.browse(path).await,
        Request::Browse {
            path,
            agent: Some(id),
        } => match state
            .call_agent(id, safelight_protocol::agent::AgentCall::Browse { path })
            .await?
        {
            safelight_protocol::agent::AgentReply::Directory(d) => Ok(Response::Directory(d)),
            _ => Err("unexpected answer from that computer".into()),
        },
        Request::Agents => state.agent_list().await.map(Response::Agents),
        Request::PairAgent { code } => state.pair_agent(user, &code).await,
        Request::RenameAgent { id, name } => {
            if name.trim().is_empty() {
                return Err("give the computer a name".into());
            }
            let changed = state.write(move |c| c.rename_agent(id, &name)).await?;
            state.emit(Event::AgentsChanged);
            Ok(Response::Changed {
                count: changed as u64,
            })
        }
        Request::ForgetAgent { id } => state.forget_agent(id).await,
        Request::AddAgentFolder { agent, path } => state.add_agent_folder(agent, path).await,
        Request::HaveFiles { files } => state.have_files(files).await,
        Request::StartUpload {
            files,
            bytes,
            destination,
            convert_to_dng,
        } => {
            state
                .start_upload(user, files, bytes, destination, convert_to_dng)
                .await
        }
        Request::FinishUpload { job } => state.finish_upload(user, &job),
        Request::CancelUpload { job } => Ok(state.cancel_upload(user, &job)),
        Request::LookInto { path, agent } => state.look_into(path, agent).await,
        Request::Import {
            source,
            destination,
            convert_to_dng,
            agent: None,
        } => state.import(source, destination, convert_to_dng).await,
        Request::Import {
            source,
            destination,
            convert_to_dng,
            agent: Some(id),
        } => {
            state
                .import_from_agent(id, source, destination, convert_to_dng)
                .await
        }
        Request::GetDevelop { id } => state.get_develop(id).await,
        Request::Auto {
            id,
            settings,
            white_balance,
            tone,
        } => state.auto(id, settings, white_balance, tone).await,
        Request::SetDevelop {
            ids,
            settings,
            label,
        } => state.set_develop(ids, settings, label).await,
        Request::ApplyDevelop {
            ids,
            settings,
            groups,
            label,
        } => state.apply_develop(ids, settings, groups, label).await,
        Request::GetHistory { id } => state.history(id).await,
        Request::SaveSnapshot { id, name, settings } => {
            state
                .write(move |c| c.save_snapshot(id, &name, &settings))
                .await?;
            state.history(id).await
        }
        Request::DeleteSnapshot { snapshot } => {
            let id = state.write(move |c| c.delete_snapshot(snapshot)).await?;
            state.history(id).await
        }
        Request::Presets => state.presets().await,
        Request::SavePreset {
            name,
            settings,
            groups,
        } => {
            state
                .write(move |c| c.save_preset(&name, &settings, groups))
                .await?;
            state.presets_changed().await
        }
        Request::ImportPresets { files } => {
            let report = state.write(move |c| c.import_presets(&files)).await?;
            // Tell everyone (including the requester's other tabs) about the new list.
            state.presets_changed().await?;
            Ok(Response::PresetsImported {
                imported: report.imported,
                skipped: report.skipped,
                unsupported: report.unsupported.into_iter().collect(),
            })
        }
        Request::MergeHdr { ids } => {
            let files = state.read(move |c| c.hdr_sources(&ids)).await?;
            // The merge is seconds of CPU: off the database.
            let label = format!("Merging {} exposures into HDR", files.len());
            let result = state
                .heavy(label, move || {
                    safelight_catalog::hdr::merge_files(&files).map_err(|e| e.to_string())
                })
                .await?;
            let path = result.path.clone();
            let id = state.write(move |c| c.add_file(&path)).await?;
            state.emit(Event::LibraryChanged);
            Ok(Response::HdrMerged {
                id,
                name: result
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                stops: {
                    let mut stops: Vec<f32> = result.exposures.iter().map(|e| e.log2()).collect();
                    stops.sort_by(f32::total_cmp);
                    stops
                },
            })
        }
        Request::Denoise { ids, amount } => state.denoise(ids, amount).await,
        Request::ExclusionImpact { path } => state
            .read(move |c| c.exclusion_impact(std::path::Path::new(&path)))
            .await
            .map(|i| Response::ExclusionImpact {
                photos: i.photos,
                edited: i.edited,
            }),
        Request::ExcludeFolder { path } => {
            let excluded = path.clone();
            let count = state
                .write(move |c| c.exclude_folder(std::path::Path::new(&excluded)))
                .await?;
            state.exclusions_changed(&path).await;
            state.emit(Event::LibraryChanged);
            Ok(Response::Changed { count })
        }
        Request::IncludeFolder { path } => {
            let included = path.clone();
            state
                .write(move |c| c.include_folder(std::path::Path::new(&included)))
                .await?;
            state.exclusions_changed(&path).await;
            state.emit(Event::LibraryChanged);
            state.start_rescan()
        }
        Request::Faces { id, lens } => {
            let source = state.read(move |c| c.detect_source(id)).await?;
            let (faces, aspect) = tokio::task::spawn_blocking(move || {
                safelight_catalog::detect::faces(&source, lens)
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(Response::Faces { id, faces, aspect })
        }
        Request::CancelWork => {
            state.cancel.store(true, Ordering::Relaxed);
            Ok(Response::Changed { count: 0 })
        }
        Request::MergePano { ids } => {
            let files = state.read(move |c| c.hdr_sources(&ids)).await?;
            let label = format!("Stitching {} photos into a panorama", files.len());
            let result = state
                .heavy(label, move || {
                    safelight_catalog::pano::stitch_files(&files).map_err(|e| e.to_string())
                })
                .await?;
            let path = result.path.clone();
            let id = state.write(move |c| c.add_file(&path)).await?;
            state.emit(Event::LibraryChanged);
            Ok(Response::Merged {
                id,
                name: result
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                width: result.crop.0 as u32,
                height: result.crop.1 as u32,
            })
        }
        Request::DeletePreset { preset } => {
            state.write(move |c| c.delete_preset(preset)).await?;
            state.presets_changed().await
        }
    }
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    user: AuthUser,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
) -> HttpResponse {
    // Cookies ride along on cross-site WebSocket handshakes; refuse other origins.
    if !auth::same_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.max_message_size(16 << 20)
        .on_upgrade(move |socket| client_session(socket, state, user))
        .into_response()
}

async fn client_session(socket: WebSocket, state: Arc<AppState>, user: AuthUser) {
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(256);
    let mut events = state.subscribe();
    // Work already under way: say so first.
    let work = state
        .work
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();

    // One task owns the socket's write half: responses and broadcast events both go here.
    let writer = tokio::spawn(async move {
        loop {
            let bytes = tokio::select! {
                bytes = out_rx.recv() => match bytes {
                    Some(bytes) => bytes,
                    // Reader finished (client left or session revoked): close politely.
                    None => {
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                },
                event = events.recv() => match event {
                    Ok(event) => encode(&ServerMessage::Event(event)),
                    // Fell behind: tell the client to resync rather than replaying.
                    Err(broadcast::error::RecvError::Lagged(_)) => encode(&ServerMessage::Event(Event::LibraryChanged)),
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            };
            if sink.send(Message::Binary(bytes.into())).await.is_err() {
                break;
            }
        }
    });

    if work.is_some() {
        let _ = out_tx
            .send(encode(&ServerMessage::Event(Event::Work(work))))
            .await;
    }
    while let Some(Ok(message)) = stream.next().await {
        match message {
            Message::Binary(bytes) => match decode::<ClientMessage>(&bytes) {
                Ok(ClientMessage { id, request }) => {
                    // Signed out (or password changed) since connecting: hang up.
                    if state.authenticate(user.token_hash).await.is_none() {
                        let body = Err("unauthorized: sign in again".to_owned());
                        let _ = out_tx
                            .send(encode(&ServerMessage::Response { id, body }))
                            .await;
                        break;
                    }
                    // Requests run concurrently; a slow query never blocks a rating change.
                    let (state, out_tx, user) = (state.clone(), out_tx.clone(), user.clone());
                    tokio::spawn(async move {
                        let body = handle(&state, &user, request).await;
                        let _ = out_tx
                            .send(encode(&ServerMessage::Response { id, body }))
                            .await;
                    });
                }
                Err(e) => tracing::warn!("undecodable client message: {e}"),
            },
            Message::Close(_) => break,
            _ => {}
        }
    }
    // Let the writer flush pending responses and send a close frame; don't wait forever.
    drop(out_tx);
    let abort = writer.abort_handle();
    if tokio::time::timeout(Duration::from_secs(2), writer)
        .await
        .is_err()
    {
        abort.abort();
    }
}

async fn preview(
    _user: AuthUser,
    State(state): State<Arc<AppState>>,
    UrlPath((id, edge)): UrlPath<(PhotoId, u32)>,
    Query(query): Query<HashMap<String, String>>,
) -> HttpResponse {
    // Serve the requested size, else the other one (e.g. a small original only got one).
    let candidates = match edge {
        GRID_EDGE => [GRID_EDGE, LOUPE_EDGE],
        LOUPE_EDGE => [LOUPE_EDGE, GRID_EDGE],
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    for e in candidates {
        let path = safelight_catalog::preview_path(&state.previews_dir, id, e);
        if let Ok(bytes) = tokio::fs::read(&path).await {
            // Versioned URLs never change content, so browsers can skip revalidation.
            let cache = if query.contains_key("r") {
                // Private: these are personal photos; no shared/proxy caching.
                "private, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            return (
                [
                    (header::CONTENT_TYPE, "image/jpeg"),
                    (header::CACHE_CONTROL, cache),
                ],
                bytes,
            )
                .into_response();
        }
    }
    StatusCode::NOT_FOUND.into_response()
}

/// `GET /export/{id}?size=2048&format=jpeg|tiff`: develop and download a finished image.
async fn export(
    _user: AuthUser,
    State(state): State<Arc<AppState>>,
    UrlPath(id): UrlPath<PhotoId>,
    Query(query): Query<HashMap<String, String>>,
) -> HttpResponse {
    let format = match query.get("format").map(String::as_str) {
        None | Some("jpeg") | Some("jpg") => safelight_catalog::ExportFormat::Jpeg,
        Some("tiff") | Some("tif") => safelight_catalog::ExportFormat::Tiff16,
        Some(other) => {
            return (StatusCode::BAD_REQUEST, format!("unknown format {other:?}")).into_response();
        }
    };
    let max_edge = query
        .get("size")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|s| *s > 0);
    let opts = safelight_catalog::ExportOptions {
        format,
        max_edge,
        ..Default::default()
    };
    let Ok(_permit) = state.exports.acquire().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match state.read(move |c| c.export_photo(id, &opts)).await {
        Ok(out) => {
            // Quote-safe ASCII file name for Content-Disposition.
            let name: String = out
                .file_name
                .chars()
                .map(|c| {
                    if c.is_ascii_graphic() && c != '"' && c != '\\' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            // (Videos export as they are.)
            let mime = if name
                .to_ascii_lowercase()
                .ends_with(&format!(".{}", format.extension()))
            {
                format.mime().to_owned()
            } else {
                mime_guess::from_path(&name)
                    .first_or_octet_stream()
                    .to_string()
            };
            (
                [
                    (header::CONTENT_TYPE, mime),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{name}\""),
                    ),
                    (header::CACHE_CONTROL, "no-store".to_owned()),
                ],
                out.bytes,
            )
                .into_response()
        }
        Err(e) if e.starts_with("not found") => (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

const NO_WEB_UI: &str = "<!doctype html><meta charset=utf-8><title>Safelight</title>\
<body style='font:16px system-ui;margin:3em'><h1>Safelight server is running</h1>\
<p>The web app isn't built yet. Run <code>trunk build --release</code> in \
<code>crates/safelight-web</code>, then restart with <code>--web-dir</code> pointing at its \
<code>dist</code> folder.</p>";

pub fn router(state: Arc<AppState>, web_dir: Option<&Path>) -> Router {
    let api = Router::new()
        .route("/ws", get(ws_handler))
        .route("/preview/{id}/{edge}", get(preview))
        .route("/export/{id}", get(export))
        .route("/render/{id}", get(develop::render))
        .route("/proxy/{id}", get(proxy::get_proxy))
        .route("/proxy/{id}/region", get(proxy::get_region_proxy))
        .route("/profile/{id}", get(develop::get_profile))
        .route("/look/{name}", get(develop::get_look))
        .route("/video/{id}", get(develop::get_video))
        .route("/source-picture", get(import::source_picture))
        .route("/adaptive/{id}", get(develop::get_adaptive))
        .route("/detect/{id}/{target}", get(develop::get_detection))
        .route("/health", get(|| async { "ok" }))
        .route("/agent/pair", get(agents::pair_socket))
        .route("/agent/ws", get(agents::agent_socket))
        .route("/agent/upload", get(remote_import::upload_socket))
        .route(
            "/upload/{job}/{index}",
            axum::routing::put(incoming::put_part).layer(axum::extract::DefaultBodyLimit::max(
                safelight_protocol::UPLOAD_CHUNK as usize + (1 << 20),
            )),
        )
        .route("/auth/status", get(auth::status))
        .route("/auth/login", post(auth::login))
        .route("/auth/local", get(auth::local))
        .route("/auth/setup", post(auth::setup))
        .route("/auth/logout", post(auth::logout))
        .with_state(state);
    let app = match web_dir.filter(|d| d.join("index.html").is_file()) {
        Some(dir) => api
            .fallback_service(ServeDir::new(dir).fallback(ServeFile::new(dir.join("index.html")))),
        None if embedded::available() => api.fallback(embedded::serve),
        None => api.fallback(|| async { Html(NO_WEB_UI) }),
    };
    // Proxies are already compressed (JPEG + zstd); gzipping 8 MB again only burns CPU.
    let predicate = DefaultPredicate::new().and(NotForContentType::const_new(proxy::CONTENT_TYPE));
    app.layer(CompressionLayer::new().compress_when(predicate))
}

/// A short public name for a session (never its secret): the start of its hash.
fn session_key(hash: &[u8; 32]) -> String {
    hash[..8].iter().map(|b| format!("{b:02x}")).collect()
}

impl AppState {
    /// The desktop app's sign-in secret ([`ServerConfig::local_token`]).
    pub fn set_local_token(&self, token: Option<&str>) {
        self.auth.set_local_token(token);
    }
}

pub async fn serve(config: ServerConfig) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(config.addr).await?;
    serve_on(config, listener, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

/// [`serve`] on a listener already bound (`config.addr` is ignored), until `stop`.
pub async fn serve_on(
    config: ServerConfig,
    listener: tokio::net::TcpListener,
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let state = AppState::open_with(&config.catalog, config.readers, config.secure_cookies)
        .map_err(|e: CatalogError| anyhow::anyhow!(e))?;
    state.set_proxy_cache_bytes(config.proxy_cache_bytes);
    let users = state
        .read(|c| c.user_count())
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    if users == 0 {
        tracing::warn!(
            "no accounts yet: open Safelight in a browser on this computer to create one, or run `safelight user add`"
        );
    }
    if config.watch {
        watch::spawn(state.clone());
    }
    external::spawn(state.clone());
    let left = state.clone();
    tokio::spawn(async move { left.import_left_behind().await });
    state.refresh_stale_previews();
    if config.scan_on_start {
        let _ = state.start_rescan();
    }
    if config
        .web_dir
        .as_deref()
        .is_none_or(|d| !d.join("index.html").is_file())
        && !embedded::available()
    {
        tracing::warn!("web app not found; serving the API only");
    }
    state.auth.set_local_token(config.local_token.as_deref());
    state.set_write_xmp(config.write_xmp);
    let app = router(state, config.web_dir.as_deref());
    tracing::info!("Safelight listening on http://{}", listener.local_addr()?);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(stop)
    .await?;
    Ok(())
}
