//! Server-side develop: render any photo with any settings, fast enough for live sliders.
//!
//! Decoding a raw is the slow part (~100–400 ms), so the last few photos opened in
//! Develop stay decoded in memory as scene-linear images at two sizes: 2560 px for
//! settled renders and 1280 px for renders while a slider is moving. A render is then
//! just develop + JPEG encode.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response as HttpResponse};
use image::DynamicImage;
use image::codecs::jpeg::JpegEncoder;
use safelight_core::PhotoId;
use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, SceneImage, render_srgb8};
use safelight_protocol::{DevelopInfo, Event, Response};

use crate::AppState;
use crate::auth::AuthUser;

const FULL_EDGE: usize = 2560;
const SMALL_EDGE: usize = 1280;
const CACHE_PHOTOS: usize = 6;

pub struct Scenes {
    pub full: SceneImage,
    pub small: SceneImage,
    /// EXIF orientation of the source (applied when encoding the render).
    pub orientation: Option<u16>,
}

#[derive(Default)]
pub struct SceneCache {
    entries: Mutex<VecDeque<(PhotoId, Arc<Scenes>)>>,
    /// Serializes decodes so a burst of requests for one photo decodes it once.
    loading: tokio::sync::Mutex<()>,
}

impl SceneCache {
    fn get(&self, id: PhotoId) -> Option<Arc<Scenes>> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let pos = entries.iter().position(|(i, _)| *i == id)?;
        let entry = entries.remove(pos)?;
        let scenes = entry.1.clone();
        entries.push_front(entry); // most recently used first
        Some(scenes)
    }

    fn insert(&self, id: PhotoId, scenes: Arc<Scenes>) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.retain(|(i, _)| *i != id);
        entries.push_front((id, scenes));
        entries.truncate(CACHE_PHOTOS);
    }

    /// Forget everything (files may have changed after a scan or import).
    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

fn decode_scene(path: &str, is_raw: bool) -> Result<SceneImage, String> {
    let data = Arc::new(std::fs::read(path).map_err(|e| format!("{path}: {e}"))?);
    let scene = if is_raw {
        raw::decode(data, Demosaicing::HalfSize).map_err(|e| e.to_string())?
    } else {
        let rgb = image::load_from_memory(&data)
            .map_err(|e| e.to_string())?
            .to_rgb8();
        SceneImage::from_srgb8(rgb.width() as usize, rgb.height() as usize, rgb.as_raw(), 1)
    };
    Ok(scene.downscale(FULL_EDGE))
}

fn oriented_size(scene: &SceneImage, orientation: Option<u16>) -> (u32, u32) {
    let (w, h) = (scene.width as u32, scene.height as u32);
    if orientation.is_some_and(|o| (5..=8).contains(&o)) {
        (h, w)
    } else {
        (w, h)
    }
}

impl AppState {
    pub(crate) async fn scenes(self: &Arc<Self>, id: PhotoId) -> Result<Arc<Scenes>, String> {
        if let Some(s) = self.scene_cache.get(id) {
            return Ok(s);
        }
        let _guard = self.scene_cache.loading.lock().await;
        if let Some(s) = self.scene_cache.get(id) {
            return Ok(s); // loaded while we waited
        }
        let detail = self.read(move |c| c.photo(id)).await?;
        let path = detail
            .files
            .iter()
            .find(|f| !f.missing)
            .map(|f| f.path.clone())
            .ok_or_else(|| format!("photo {id}: every copy is missing"))?;
        let is_raw = detail.summary.kind.is_raw();
        let orientation = detail.metadata.orientation;
        let scenes = tokio::task::spawn_blocking(move || {
            let full = decode_scene(&path, is_raw)?;
            let small = full.clone().downscale(SMALL_EDGE);
            Ok::<_, String>(Scenes {
                full,
                small,
                orientation,
            })
        })
        .await
        .map_err(|e| e.to_string())??;
        let scenes = Arc::new(scenes);
        self.scene_cache.insert(id, scenes.clone());
        Ok(scenes)
    }

    pub(crate) async fn get_develop(self: &Arc<Self>, id: PhotoId) -> Result<Response, String> {
        let settings = self.read(move |c| c.develop_settings(id)).await?;
        let scenes = self.scenes(id).await?;
        let color = &scenes.full.color;
        let (as_shot_kelvin, as_shot_tint) =
            safelight_pipeline::wb::estimate(&color.xyz_to_cam, color.as_shot);
        let (width, height) = oriented_size(&scenes.full, scenes.orientation);
        Ok(Response::Develop(DevelopInfo {
            id,
            settings,
            as_shot_kelvin,
            as_shot_tint,
            width,
            height,
        }))
    }

    pub(crate) async fn set_develop(
        self: &Arc<Self>,
        ids: Vec<PhotoId>,
        settings: DevelopSettings,
        label: Option<String>,
    ) -> Result<Response, String> {
        let response = self
            .edit(ids.clone(), false, move |c, ids| {
                c.set_develop(ids, &settings, label.as_deref())
            })
            .await?;
        // Regenerate previews off the request path; clients get the new revisions as
        // PhotosChanged when done.
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            let result =
                safelight_catalog::Catalog::open(&state.catalog_path).and_then(|mut cat| {
                    cat.rebuild_previews(Some(&ids), &Default::default(), &mut |_, _| {})?;
                    cat.grid(&safelight_core::PhotoFilter {
                        ids: Some(ids),
                        include_missing: true,
                        ..Default::default()
                    })
                });
            match result {
                Ok(items) => state.emit(Event::PhotosChanged(items)),
                Err(e) => tracing::error!("preview rebuild after edit failed: {e}"),
            }
        });
        Ok(response)
    }
}

/// `GET /render/{id}?w=1280&s=<settings>`: the photo developed with `s` (or its saved
/// edit), oriented, as JPEG. Not cached: settings change with every slider move.
pub async fn render(
    _user: AuthUser,
    State(state): State<Arc<AppState>>,
    UrlPath(id): UrlPath<PhotoId>,
    Query(query): Query<HashMap<String, String>>,
) -> HttpResponse {
    let width = query
        .get("w")
        .and_then(|w| w.parse::<usize>().ok())
        .unwrap_or(FULL_EDGE)
        .clamp(64, FULL_EDGE);
    let settings = match query.get("s") {
        Some(s) => match safelight_protocol::settings_from_query(s) {
            Some(s) => s,
            None => return (StatusCode::BAD_REQUEST, "bad settings").into_response(),
        },
        None => match state.read(move |c| c.develop_settings(id)).await {
            Ok(s) => s,
            Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
        },
    };
    let scenes = match state.scenes(id).await {
        Ok(s) => s,
        Err(e) if e.contains("not found") => return (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let jpeg = tokio::task::spawn_blocking(move || {
        let source = if width <= SMALL_EDGE {
            &scenes.small
        } else {
            &scenes.full
        };
        let long = source.width.max(source.height);
        let rgb = if long > width {
            render_srgb8(&source.clone().downscale(width), &settings)
        } else {
            render_srgb8(source, &settings)
        };
        let img =
            safelight_decode::apply_orientation(DynamicImage::ImageRgb8(rgb), scenes.orientation);
        let mut out = Vec::with_capacity(512 * 1024);
        JpegEncoder::new_with_quality(&mut out, 88)
            .encode_image(&img.to_rgb8())
            .map(|_| out)
    })
    .await;
    match jpeg {
        Ok(Ok(bytes)) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
