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
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageEncoder};
use safelight_core::PhotoId;
use safelight_pipeline::SettingGroups;
use safelight_pipeline::lens::LensModel;
use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, Guided, SceneImage, ToneGuide, render_srgb8_guided};
use safelight_protocol::{DevelopInfo, Event, HistoryItem, PresetInfo, Response, SnapshotInfo};

use crate::AppState;
use crate::auth::AuthUser;

const FULL_EDGE: usize = 2560;
const SMALL_EDGE: usize = 1280;
const CACHE_PHOTOS: usize = 6;
/// History entries sent to the Develop panel.
const HISTORY_LIMIT: u32 = 200;

pub struct Scenes {
    pub full: SceneImage,
    pub small: SceneImage,
    /// Local tone mapping's guide (from `full`; also used for 100% zoom regions, so
    /// they match the fitted view).
    pub guide: ToneGuide,
    /// Long edge of the photo at full resolution (sizes the detail pass).
    pub full_long: usize,
    /// EXIF orientation of the source (applied when encoding the render).
    pub orientation: Option<u16>,
    /// The lens's correction, if its profile is installed (and its name).
    pub lens: Option<LensModel>,
    pub lens_name: Option<String>,
    /// `full`/`small`/`guide` with the lens corrected, made on first use.
    corrected: std::sync::OnceLock<Option<Arc<Variant>>>,
}

/// One version of a photo's scenes (plain or lens-corrected).
pub struct Variant {
    pub full: SceneImage,
    pub small: SceneImage,
    pub guide: ToneGuide,
}

impl Scenes {
    /// `(full, small, guide)`, lens-corrected if asked and possible.
    pub fn pick(&self, lens_correction: bool) -> (&SceneImage, &SceneImage, &ToneGuide) {
        if lens_correction && let Some(v) = self.corrected() {
            return (&v.full, &v.small, &v.guide);
        }
        (&self.full, &self.small, &self.guide)
    }

    fn corrected(&self) -> Option<&Arc<Variant>> {
        self.corrected
            .get_or_init(|| {
                let model = self.lens?;
                let full = model.correct(&self.full);
                let small = full.clone().downscale(SMALL_EDGE);
                let guide = ToneGuide::compute(&full);
                Some(Arc::new(Variant { full, small, guide }))
            })
            .as_ref()
    }
}

/// One photo at full resolution, for 100% zoom (a 45 MP raw is ~540 MB as f32).
pub struct FullScene {
    pub scene: SceneImage,
    pub orientation: Option<u16>,
    pub lens: Option<LensModel>,
    corrected: std::sync::OnceLock<Option<SceneImage>>,
}

impl FullScene {
    /// The scene, lens-corrected if asked and possible.
    pub fn pick(&self, lens_correction: bool) -> &SceneImage {
        if lens_correction
            && let Some(c) = self
                .corrected
                .get_or_init(|| self.lens.map(|m| m.correct(&self.scene)))
        {
            return c;
        }
        &self.scene
    }
}

/// The correction for a photo's lens, if Adobe's profile for it is installed.
fn lens_for(
    meta: &safelight_core::PhotoMetadata,
    path: &std::path::Path,
) -> (Option<LensModel>, Option<String>) {
    let Some(lens) = meta.lens.as_deref() else {
        return (None, None);
    };
    // Scaled to the photo's sensor size when the profile was measured on another.
    let model = safelight_pipeline::lens::model_for(lens, meta.focal_length_mm, meta.aperture)
        .map(|m| m.for_photo(safelight_decode::crop_factor_of(path, meta)));
    let name = model.and(safelight_pipeline::lens::profile_name(lens));
    (model, name)
}

#[derive(Default)]
pub struct SceneCache {
    entries: Mutex<VecDeque<(PhotoId, Arc<Scenes>)>>,
    /// Serializes decodes so a burst of requests for one photo decodes it once.
    loading: tokio::sync::Mutex<()>,
    /// The last photo zoomed to 100% (only one: they're big).
    full: Mutex<Option<(PhotoId, Arc<FullScene>)>>,
    full_loading: tokio::sync::Mutex<()>,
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
        *self.full.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn get_full(&self, id: PhotoId) -> Option<Arc<FullScene>> {
        self.full
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|(i, _)| *i == id)
            .map(|(_, f)| f.clone())
    }
}

fn decode_scene(path: &str, is_raw: bool) -> Result<SceneImage, String> {
    Ok(decode_at(path, is_raw, Demosaicing::HalfSize)?.downscale(FULL_EDGE))
}

fn decode_at(path: &str, is_raw: bool, demosaic: Demosaicing) -> Result<SceneImage, String> {
    let data = Arc::new(std::fs::read(path).map_err(|e| format!("{path}: {e}"))?);
    let scene = if is_raw {
        raw::decode(data, demosaic).map_err(|e| e.to_string())?
    } else {
        let rgb = safelight_decode::load_bitmap(&data)
            .map_err(|e| e.to_string())?
            .to_rgb8();
        SceneImage::from_srgb8(rgb.width() as usize, rgb.height() as usize, rgb.as_raw(), 1)
    };
    Ok(scene)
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
        // (Fetched from the computer it's kept on, if it's only there.)
        let path = self
            .read(move |c| c.original(id))
            .await?
            .display()
            .to_string();
        let is_raw = detail.summary.kind.is_raw();
        let orientation = detail.metadata.orientation;
        let metadata = detail.metadata.clone();
        let known_long = detail
            .summary
            .width
            .zip(detail.summary.height)
            .map(|(w, h)| w.max(h) as usize);
        let scenes = tokio::task::spawn_blocking(move || {
            let mut full = decode_scene(&path, is_raw)?;
            // The orientation renders are shown in (masks are drawn on that).
            full.orientation = orientation.unwrap_or(full.orientation);
            let full_long = known_long.unwrap_or(full.width.max(full.height));
            let small = full.clone().downscale(SMALL_EDGE);
            let guide = ToneGuide::compute(&full);
            // Raw files only: rendered ones (JPEG...) were usually corrected in camera.
            let (lens, lens_name) = if is_raw {
                lens_for(&metadata, std::path::Path::new(&path))
            } else {
                (None, None)
            };
            Ok::<_, String>(Scenes {
                full,
                small,
                guide,
                full_long,
                orientation,
                lens,
                lens_name,
                corrected: Default::default(),
            })
        })
        .await
        .map_err(|e| e.to_string())??;
        let scenes = Arc::new(scenes);
        self.scene_cache.insert(id, scenes.clone());
        Ok(scenes)
    }

    /// The photo decoded at full resolution (decoding replaces the previous one).
    pub(crate) async fn full_scene(
        self: &Arc<Self>,
        id: PhotoId,
    ) -> Result<Arc<FullScene>, String> {
        if let Some(f) = self.scene_cache.get_full(id) {
            return Ok(f);
        }
        let _guard = self.scene_cache.full_loading.lock().await;
        if let Some(f) = self.scene_cache.get_full(id) {
            return Ok(f);
        }
        // Free the previous one before decoding the next (they're hundreds of MB).
        *self
            .scene_cache
            .full
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        let detail = self.read(move |c| c.photo(id)).await?;
        // (Fetched from the computer it's kept on, if it's only there.)
        let path = self
            .read(move |c| c.original(id))
            .await?
            .display()
            .to_string();
        let is_raw = detail.summary.kind.is_raw();
        let orientation = detail.metadata.orientation;
        let lens = if is_raw {
            lens_for(&detail.metadata, std::path::Path::new(&path)).0
        } else {
            None
        };
        let started = std::time::Instant::now();
        let mut scene =
            tokio::task::spawn_blocking(move || decode_at(&path, is_raw, Demosaicing::Full))
                .await
                .map_err(|e| e.to_string())??;
        scene.orientation = orientation.unwrap_or(scene.orientation);
        tracing::debug!(
            "full-resolution decode of photo {id}: {}×{} in {:?}",
            scene.width,
            scene.height,
            started.elapsed()
        );
        let full = Arc::new(FullScene {
            scene,
            orientation,
            lens,
            corrected: Default::default(),
        });
        *self
            .scene_cache
            .full
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((id, full.clone()));
        Ok(full)
    }

    /// Auto white balance and/or tone for a photo, from its cached 1280 px scene.
    pub(crate) async fn auto(
        self: &Arc<Self>,
        id: PhotoId,
        settings: DevelopSettings,
        white_balance: bool,
        tone: bool,
    ) -> Result<Response, String> {
        let scenes = self.scenes(id).await?;
        let settings = tokio::task::spawn_blocking(move || {
            let mut s = settings;
            if white_balance {
                s.white_balance = safelight_pipeline::auto::auto_white_balance(&scenes.small);
            }
            if tone {
                s = safelight_pipeline::auto::auto_tone(&scenes.small, &s);
            }
            s
        })
        .await
        .map_err(|e| e.to_string())?;
        Ok(Response::AutoSettings { id, settings })
    }

    pub(crate) async fn get_develop(self: &Arc<Self>, id: PhotoId) -> Result<Response, String> {
        let settings = self.read(move |c| c.develop_settings(id)).await?;
        let summary = self.read(move |c| c.photo(id)).await?.summary;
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
            full_width: summary.width.unwrap_or(width),
            full_height: summary.height.unwrap_or(height),
            profile_name: color.profile.as_ref().map(|p| p.name.clone()),
            // Looks go on the camera profile.
            looks: if color.profile.is_some() {
                safelight_catalog::looks::names()
            } else {
                Vec::new()
            },
            lens_profile: scenes.lens_name.clone(),
        }))
    }

    /// `settings` with its detected masks' detections attached (made now if needed).
    /// A detection that can't be made leaves its mask covering only what's painted.
    pub(crate) async fn with_detections(
        self: &Arc<Self>,
        id: PhotoId,
        mut settings: DevelopSettings,
    ) -> DevelopSettings {
        if !settings.needs_attachments() {
            return settings;
        }
        let Ok(source) = self.read(move |c| c.detect_source(id)).await else {
            return settings;
        };
        tokio::task::spawn_blocking(move || {
            for problem in safelight_catalog::detect::attach(&source, &mut settings, None) {
                tracing::warn!("photo {id}: {problem}");
            }
            settings
        })
        .await
        .unwrap_or_default()
    }

    pub(crate) async fn set_develop(
        self: &Arc<Self>,
        ids: Vec<PhotoId>,
        settings: DevelopSettings,
        label: Option<String>,
    ) -> Result<Response, String> {
        self.develop_edit(ids, move |c, ids| {
            c.set_develop(ids, &settings, label.as_deref())
        })
        .await
    }

    pub(crate) async fn apply_develop(
        self: &Arc<Self>,
        ids: Vec<PhotoId>,
        settings: DevelopSettings,
        groups: SettingGroups,
        label: Option<String>,
    ) -> Result<Response, String> {
        self.develop_edit(ids, move |c, ids| {
            c.apply_develop(ids, &settings, groups, label.as_deref())
        })
        .await
    }

    /// Run an edit that reports which photos changed; regenerate only their previews.
    async fn develop_edit<F>(self: &Arc<Self>, ids: Vec<PhotoId>, f: F) -> Result<Response, String>
    where
        F: FnOnce(
                &mut safelight_catalog::Catalog,
                &[PhotoId],
            ) -> safelight_catalog::Result<Vec<PhotoId>>
            + Send
            + 'static,
    {
        let changed = Arc::new(Mutex::new(Vec::new()));
        let out = changed.clone();
        let response = self
            .edit(ids, false, move |c, ids| {
                let ids = f(c, ids)?;
                let n = ids.len() as u64;
                *out.lock().unwrap_or_else(PoisonError::into_inner) = ids;
                Ok(n)
            })
            .await?;
        let changed = std::mem::take(&mut *changed.lock().unwrap_or_else(PoisonError::into_inner));
        if !changed.is_empty() {
            self.rebuild_previews_after_edit(changed);
        }
        Ok(response)
    }

    pub(crate) async fn history(self: &Arc<Self>, id: PhotoId) -> Result<Response, String> {
        let (entries, snapshots) = self
            .read(move |c| Ok((c.develop_history(id, HISTORY_LIMIT)?, c.snapshots(id)?)))
            .await?;
        Ok(Response::History {
            id,
            entries: entries
                .into_iter()
                .map(|h| HistoryItem {
                    id: h.id,
                    label: h.label,
                    created_at: h.created_at,
                    settings: h.settings,
                })
                .collect(),
            snapshots: snapshots
                .into_iter()
                .map(|s| SnapshotInfo {
                    id: s.id,
                    name: s.name,
                    created_at: s.created_at,
                    settings: s.settings,
                })
                .collect(),
        })
    }

    async fn preset_list(self: &Arc<Self>) -> Result<Vec<PresetInfo>, String> {
        let presets = self.read(|c| c.presets()).await?;
        Ok(presets
            .into_iter()
            .map(|p| PresetInfo {
                id: p.id,
                name: p.name,
                settings: p.settings,
                groups: p.groups,
            })
            .collect())
    }

    pub(crate) async fn presets(self: &Arc<Self>) -> Result<Response, String> {
        Ok(Response::Presets(self.preset_list().await?))
    }

    /// After a preset change: answer with the list and tell every client.
    pub(crate) async fn presets_changed(self: &Arc<Self>) -> Result<Response, String> {
        let list = self.preset_list().await?;
        self.emit(Event::PresetsChanged(list.clone()));
        Ok(Response::Presets(list))
    }

    /// Regenerate previews off the request path; clients get the new revisions as
    /// `PhotosChanged` when done.
    fn rebuild_previews_after_edit(self: &Arc<Self>, ids: Vec<PhotoId>) {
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
    }

    /// Make the previews again that an update made out of date (photos whose default look
    /// changed), a few at a time in the background. What can't be read now (a computer
    /// or drive that isn't there) waits for the next start.
    pub(crate) fn refresh_stale_previews(self: &Arc<Self>) {
        const BATCH: usize = 16;
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            let refresh = || -> safelight_catalog::Result<usize> {
                let mut cat = safelight_catalog::Catalog::open(&state.catalog_path)?;
                let (mut after, mut rebuilt) = (0, 0);
                loop {
                    let ids = cat.stale_previews(after, BATCH)?;
                    let Some(&last) = ids.last() else {
                        return Ok(rebuilt);
                    };
                    after = last;
                    let report =
                        cat.rebuild_previews(Some(&ids), &Default::default(), &mut |_, _| {})?;
                    for (path, e) in &report.failed {
                        tracing::warn!("{}: preview not made again: {e}", path.display());
                    }
                    rebuilt += report.rebuilt as usize;
                    if report.rebuilt > 0 {
                        state.emit(Event::PhotosChanged(cat.grid(
                            &safelight_core::PhotoFilter {
                                ids: Some(ids),
                                include_missing: true,
                                ..Default::default()
                            },
                        )?));
                    }
                }
            };
            match refresh() {
                Ok(0) => {}
                Ok(n) => tracing::info!("made {n} previews again with the current default look"),
                Err(e) => tracing::error!("making out-of-date previews again: {e}"),
            }
        });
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
    let settings = state.with_detections(id, settings).await;
    if let Some(region) = query.get("region") {
        return render_region(&state, id, region, settings).await;
    }
    let scenes = match state.scenes(id).await {
        Ok(s) => s,
        Err(e) if e.contains("not found") => return (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let jpeg = tokio::task::spawn_blocking(move || {
        let (full, small, guide) = scenes.pick(settings.lens_correction);
        let source = if width <= SMALL_EDGE { small } else { full };
        let long = source.width.max(source.height);
        let guided = Some(Guided::whole(guide));
        let rgb = if long > width {
            render_srgb8_guided(&source.clone().downscale(width), &settings, guided)
        } else {
            render_srgb8_guided(source, &settings, guided)
        };
        let scale = rgb.width().max(rgb.height()) as f32 / scenes.full_long.max(1) as f32;
        let img = safelight_pipeline::detail::apply_detail_dynamic(
            DynamicImage::ImageRgb8(rgb),
            &settings.detail,
            scale,
        );
        let img = safelight_decode::apply_orientation(img, scenes.orientation);
        let img = safelight_pipeline::geometry::apply_crop_dynamic(img, &settings.crop);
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

/// Largest region rendered at 100% (pixels): a 6K display's worth.
const MAX_REGION_PIXELS: usize = 6144 * 3456;

pub(crate) fn parse_region(s: &str) -> Option<(f64, f64, f64, f64)> {
    let v: Vec<f64> = s
        .split(',')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let [x, y, w, h] = v[..] else { return None };
    let ok = |v: f64| v.is_finite() && (0.0..=1.0).contains(&v);
    (ok(x) && ok(y) && ok(w) && ok(h) && w > 0.0 && h > 0.0).then_some((x, y, w, h))
}

/// The source-pixel rectangle `(x, y, w, h)` for a region given in fractions of the
/// *displayed* (oriented) photo, clamped to it and limited to [`MAX_REGION_PIXELS`].
pub(crate) fn region_source_rect(
    scene: &SceneImage,
    orientation: Option<u16>,
    (x, y, w, h): (f64, f64, f64, f64),
) -> Result<(usize, usize, usize, usize), String> {
    let orientation = orientation.unwrap_or(1);
    let (dw, dh) = if (5..=8).contains(&orientation) {
        (scene.height, scene.width)
    } else {
        (scene.width, scene.height)
    };
    // Pixel rectangle in the displayed image, clamped.
    let px = |f: f64, n: usize| ((f * n as f64).round() as usize).min(n);
    let (rx, ry) = (px(x, dw).min(dw - 1), px(y, dh).min(dh - 1));
    let (rw, rh) = (px(w, dw).clamp(1, dw - rx), px(h, dh).clamp(1, dh - ry));
    if rw * rh > MAX_REGION_PIXELS {
        return Err("region too large".to_owned());
    }
    Ok(safelight_pipeline::proxy::display_rect_to_source(
        (rx, ry, rw, rh),
        scene.width,
        scene.height,
        orientation,
    ))
}

/// `GET /render/{id}?s=...&region=x,y,w,h`: part of the photo at full resolution
/// (fractions of the displayed image), for 100% zoom.
async fn render_region(
    state: &Arc<AppState>,
    id: PhotoId,
    region: &str,
    settings: DevelopSettings,
) -> HttpResponse {
    let Some((x, y, w, h)) = parse_region(region) else {
        return (StatusCode::BAD_REQUEST, "bad region").into_response();
    };
    let full = match state.full_scene(id).await {
        Ok(f) => f,
        Err(e) if e.contains("not found") => return (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    // The whole photo's tone guide, so a zoomed region looks like that part of the whole.
    let scenes = match state.scenes(id).await {
        Ok(s) => s,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let jpeg = tokio::task::spawn_blocking(move || {
        let scene = full.pick(settings.lens_correction);
        let source = region_source_rect(scene, full.orientation, (x, y, w, h))?;
        let (sw, sh) = (scene.width as f32, scene.height as f32);
        let rect = [
            source.0 as f32 / sw,
            source.1 as f32 / sh,
            (source.0 + source.2) as f32 / sw,
            (source.1 + source.3) as f32 / sh,
        ];
        let guided = Guided {
            guide: scenes.pick(settings.lens_correction).2,
            rect,
        };
        // Spots may copy from outside the region: repair them on the whole photo.
        let part = scene.crop_spotted(source, &settings.spots, full.orientation.unwrap_or(1));
        let rgb = render_srgb8_guided(&part, &settings, Some(guided));
        // Full resolution: the detail pass at its intended size.
        let img = safelight_pipeline::detail::apply_detail_dynamic(
            DynamicImage::ImageRgb8(rgb),
            &settings.detail,
            1.0,
        );
        let img = safelight_decode::apply_orientation(img, full.orientation);
        let mut out = Vec::with_capacity(1 << 20);
        JpegEncoder::new_with_quality(&mut out, 90)
            .encode_image(&img.to_rgb8())
            .map_err(|e| e.to_string())?;
        Ok::<_, String>(out)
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
        Ok(Err(e)) if e.contains("too large") => (StatusCode::BAD_REQUEST, e).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// `GET /profile/{id}`: the photo's camera profile (postcard `Option<Profile>`), for
/// rendering it in the browser. Small (~100 KB), revalidated by the photo's content.
pub async fn get_profile(
    _user: AuthUser,
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<PhotoId>,
) -> HttpResponse {
    match state.scenes(id).await {
        Ok(scenes) => {
            let profile: Option<&safelight_pipeline::dcp::Profile> =
                scenes.full.color.profile.as_deref();
            (
                [
                    (header::CONTENT_TYPE, "application/octet-stream"),
                    (header::CACHE_CONTROL, "private, max-age=3600"),
                ],
                safelight_protocol::encode(&profile),
            )
                .into_response()
        }
        Err(e) if e.contains("not found") => (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

/// `GET /video/{id}`: a video file as it is, with range requests (so it can seek and
/// stream). 404 for photos.
pub async fn get_video(
    _user: AuthUser,
    State(state): State<Arc<AppState>>,
    UrlPath(id): UrlPath<PhotoId>,
    request: axum::extract::Request,
) -> HttpResponse {
    use tower::ServiceExt;
    let detail = match state.read(move |c| c.photo(id)).await {
        Ok(d) => d,
        Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
    };
    if !detail.summary.kind.is_video() {
        return (StatusCode::NOT_FOUND, "no such video").into_response();
    }
    let file = state.read(move |c| c.original(id)).await;
    match file.ok() {
        Some(path) => match tower_http::services::ServeFile::new(&path)
            .oneshot(request)
            .await
        {
            Ok(res) => res.into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        },
        None => (StatusCode::NOT_FOUND, "no such video").into_response(),
    }
}

/// `GET /look/{name}`: an installed profile look (postcard `Look`), for rendering it
/// in the browser. 404 when it isn't installed.
pub async fn get_look(
    _user: AuthUser,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> HttpResponse {
    let look = tokio::task::spawn_blocking(move || safelight_catalog::looks::find(&name))
        .await
        .ok()
        .flatten();
    match look {
        Some(look) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CACHE_CONTROL, "private, max-age=3600"),
            ],
            safelight_protocol::encode(&*look),
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "look not installed").into_response(),
    }
}

/// `GET /adaptive/{id}`: the tone an adaptive look sets for this photo
/// ([`safelight_pipeline::look::AdaptiveTone`], postcard). Made on first request
/// (~0.5 s), then cached.
pub async fn get_adaptive(
    _user: AuthUser,
    State(state): State<Arc<AppState>>,
    UrlPath(id): UrlPath<PhotoId>,
) -> HttpResponse {
    let source = match state.read(move |c| c.detect_source(id)).await {
        Ok(s) => s,
        Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
    };
    let made =
        tokio::task::spawn_blocking(move || safelight_catalog::detect::adaptive(&source, None))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
    match made {
        Ok(t) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CACHE_CONTROL, "private, max-age=3600"),
            ],
            safelight_protocol::encode(&t),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

/// `GET /detect/{id}/{target}?lens=1&person=x,y`: what a detected mask selects
/// (`subject`, `sky`, a people part; `person`: just the person at that point),
/// as an 8-bit alpha map on the displayed photo ([`Alpha::to_bytes`]), or with `png=1`
/// as a PNG with it as alpha (for showing it, as a CSS mask). Made on first request (~0.5–2 s), then cached.
/// 409 when there's no subject model installed.
///
/// [`Alpha::to_bytes`]: safelight_pipeline::masks::Alpha::to_bytes
pub async fn get_detection(
    _user: AuthUser,
    State(state): State<Arc<AppState>>,
    UrlPath((id, target)): UrlPath<(PhotoId, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> HttpResponse {
    let Some(target) = safelight_pipeline::masks::Target::from_name(&target) else {
        return (StatusCode::NOT_FOUND, "unknown target").into_response();
    };
    let lens = query.get("lens").is_some_and(|v| v == "1");
    let png = query.get("png").is_some_and(|v| v == "1");
    let person = match query.get("person") {
        None => None,
        Some(p) => match safelight_pipeline::masks::Detect::parse_person(p) {
            Some(p) => Some(p),
            None => return (StatusCode::BAD_REQUEST, "bad person").into_response(),
        },
    };
    let source = match state.read(move |c| c.detect_source(id)).await {
        Ok(s) => s,
        Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
    };
    let made = tokio::task::spawn_blocking(move || {
        let what = safelight_pipeline::masks::Detect { target, person };
        let alpha = safelight_catalog::detect::detection(&source, what, lens, None)?;
        if !png {
            return Ok((alpha.to_bytes(), "application/octet-stream"));
        }
        // White, with the detection as alpha: usable directly as a CSS mask.
        let la: Vec<u8> = alpha
            .data
            .iter()
            .flat_map(|v| [255, (v * 255.0).round() as u8])
            .collect();
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(
                &la,
                alpha.width as u32,
                alpha.height as u32,
                image::ExtendedColorType::La8,
            )
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((out, "image/png"))
    })
    .await;
    match made {
        Ok(Ok((bytes, mime))) => (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "private, max-age=3600"),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(e)) if e.contains("no subject model") => (StatusCode::CONFLICT, e).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
