//! Editing proxies for in-browser (GPU) develop: `GET /proxy/{id}`.
//!
//! A proxy is the photo's scene-linear data at 2560 px (~8 MB, see
//! [`safelight_pipeline::proxy`]). They're built on demand when a photo is opened in
//! Develop and kept on disk next to the catalog (`<catalog>.proxies/`) in a size-capped
//! cache, least recently used first out. Files are named by content hash, so moves and
//! renames keep them valid and changed files never serve stale pixels.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response as HttpResponse};
use safelight_core::PhotoId;
use safelight_pipeline::proxy;

use crate::AppState;
use crate::auth::AuthUser;

pub const CONTENT_TYPE: &str = "application/x-safelight-proxy";
pub const DEFAULT_CAP_BYTES: u64 = 4 << 30;

pub struct ProxyCache {
    dir: PathBuf,
    cap_bytes: AtomicU64,
    /// One build at a time: each holds a decoded raw (~0.5 GB for 45 MP) briefly.
    building: tokio::sync::Mutex<()>,
}

impl ProxyCache {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            cap_bytes: AtomicU64::new(DEFAULT_CAP_BYTES),
            building: tokio::sync::Mutex::new(()),
        }
    }

    pub fn set_cap_bytes(&self, cap: u64) {
        self.cap_bytes.store(cap, Ordering::Relaxed);
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.slpx"))
    }

    /// Delete least recently used proxies until the cache fits its cap (never `keep`).
    fn evict(&self, keep: &Path) {
        let cap = self.cap_bytes.load(Ordering::Relaxed);
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "slpx"))
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                Some((meta.modified().ok()?, meta.len(), e.path()))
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
}

fn cache_key(hash: &str, orientation: u16, lens: bool) -> String {
    // Corrected proxies also depend on how corrections are made.
    let lens = if lens {
        format!("-lens{}", safelight_pipeline::lens::VERSION)
    } else {
        String::new()
    };
    format!("{hash}-o{orientation}{lens}-v{}", proxy::VERSION)
}

/// `?lens=1`: the lens-corrected version.
fn wants_lens(query: &std::collections::HashMap<String, String>) -> bool {
    query.get("lens").is_some_and(|v| v == "1")
}

/// Mark a cached proxy as used (the LRU order is file modification time).
fn touch(path: &Path) {
    if let Ok(f) = std::fs::File::options().append(true).open(path) {
        let _ = f.set_modified(SystemTime::now());
    }
}

impl AppState {
    /// A photo's proxy bytes, from the cache or built now.
    pub(crate) async fn proxy_bytes(
        self: &Arc<Self>,
        id: PhotoId,
        lens: bool,
    ) -> Result<(String, Vec<u8>), String> {
        let (hash, orientation) = self.read(move |c| c.pixel_source(id)).await?;
        let key = cache_key(&hash, orientation, lens);
        let path = self.proxies.path(&key);
        if let Ok(bytes) = tokio::fs::read(&path).await {
            let p = path.clone();
            tokio::task::spawn_blocking(move || touch(&p));
            return Ok((key, bytes));
        }
        let _building = self.proxies.building.lock().await;
        if let Ok(bytes) = tokio::fs::read(&path).await {
            return Ok((key, bytes)); // built while we waited
        }
        let scenes = self.scenes(id).await?;
        let state = self.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            let bytes =
                proxy::encode(scenes.pick(lens).0, orientation).map_err(|e| e.to_string())?;
            std::fs::create_dir_all(&state.proxies.dir).map_err(|e| e.to_string())?;
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, &bytes)
                .and_then(|_| std::fs::rename(&tmp, &path))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            state.proxies.evict(&path);
            tracing::debug!(
                "proxy for photo {id}: {:.1} MB in {:?}",
                bytes.len() as f64 / 1e6,
                started.elapsed()
            );
            Ok::<_, String>(bytes)
        })
        .await
        .map_err(|e| e.to_string())??;
        Ok((key, bytes))
    }
}

/// `GET /proxy/{id}`: the photo's editing proxy. Revalidated by ETag (the content hash),
/// so a browser downloads each proxy once.
pub async fn get_proxy(
    _user: AuthUser,
    State(state): State<Arc<AppState>>,
    UrlPath(id): UrlPath<PhotoId>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> HttpResponse {
    let lens = wants_lens(&query);
    // Cheap check first: a browser revalidating doesn't need the proxy built or read.
    if let Some(tag) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        && let Ok((hash, orientation)) = state.read(move |c| c.pixel_source(id)).await
        && tag == format!("\"{}\"", cache_key(&hash, orientation, lens))
    {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    match state.proxy_bytes(id, lens).await {
        Ok((key, bytes)) => (
            [
                (header::CONTENT_TYPE, CONTENT_TYPE.to_owned()),
                (header::CACHE_CONTROL, "private, no-cache".to_owned()),
                (header::ETAG, format!("\"{key}\"")),
            ],
            bytes,
        )
            .into_response(),
        Err(e) if e.contains("not found") => (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

/// `GET /proxy/{id}/region?r=x,y,w,h`: part of the photo at full resolution, as a proxy
/// (fractions of the displayed photo, like `/render?region=`), so 100% zoom renders on
/// the GPU too. Not cached: tiles follow the viewport.
pub async fn get_region_proxy(
    _user: AuthUser,
    State(state): State<Arc<AppState>>,
    UrlPath(id): UrlPath<PhotoId>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> HttpResponse {
    let lens = wants_lens(&query);
    let Some(region) = query.get("r").and_then(|r| crate::develop::parse_region(r)) else {
        return (StatusCode::BAD_REQUEST, "bad region").into_response();
    };
    let spots = match query.get("spots") {
        Some(q) => match safelight_protocol::spots_from_query(q) {
            Some(s) => s,
            None => return (StatusCode::BAD_REQUEST, "bad spots").into_response(),
        },
        None => Vec::new(),
    };
    let full = match state.full_scene(id).await {
        Ok(f) => f,
        Err(e) if e.contains("not found") => return (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let bytes = tokio::task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        let scene = full.pick(lens);
        let source = crate::develop::region_source_rect(scene, full.orientation, region)?;
        // Spot removal is baked in (from the whole photo: sources may lie outside).
        let tile = scene.crop_spotted(source, &spots, full.orientation.unwrap_or(1));
        let bytes =
            proxy::encode(&tile, full.orientation.unwrap_or(1)).map_err(|e| e.to_string())?;
        tracing::debug!(
            "region proxy for photo {id}: {}×{} in {:?}",
            tile.width,
            tile.height,
            started.elapsed()
        );
        Ok::<_, String>(bytes)
    })
    .await;
    match bytes {
        Ok(Ok(bytes)) => (
            [
                (header::CONTENT_TYPE, CONTENT_TYPE),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(e)) if e.contains("too large") => (StatusCode::BAD_REQUEST, e).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
