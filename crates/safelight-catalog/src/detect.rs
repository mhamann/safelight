//! Detections for detected masks (subject, sky): computed once per photo content (and
//! lens correction), cached as small 8-bit alpha maps next to the previews, and kept
//! in memory for the photos being edited.
//!
//! A detection is made on the photo developed with default settings at 512 px,
//! display-oriented, so it doesn't change as the photo is edited. Lens correction
//! moves pixels, so it gets its own.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use image::DynamicImage;
use safelight_core::{MediaKind, PhotoId, PhotoMetadata};
use safelight_pipeline::DevelopSettings;
use safelight_pipeline::masks::{Alpha, Target};
use safelight_pipeline::raw::{self, Demosaicing};

use crate::{Catalog, CatalogError, Result};

/// Long edge of the image detections are made on (and of the stored maps).
pub const DETECT_EDGE: usize = 512;
/// Bump when detection changes, so stale cached maps are recomputed.
const VERSION: u32 = 1;
/// Detections kept in memory (~256 KB each).
const MEMORY: usize = 24;

/// What's needed to detect things in a photo, without the catalog.
#[derive(Debug, Clone)]
pub struct DetectSource {
    pub id: PhotoId,
    pub path: PathBuf,
    pub kind: MediaKind,
    /// Content hash (hex): the cache key.
    pub hash: String,
    pub metadata: PhotoMetadata,
    /// Where cached maps go.
    pub cache_dir: PathBuf,
}

impl Catalog {
    pub fn detect_source(&self, id: PhotoId) -> Result<DetectSource> {
        let detail = self.photo(id)?;
        let file =
            detail.files.iter().find(|f| !f.missing).ok_or_else(|| {
                CatalogError::NotFound(format!("photo {id}: every copy is missing"))
            })?;
        let (hash, _) = self.pixel_source(id)?;
        Ok(DetectSource {
            id,
            path: PathBuf::from(&file.path),
            kind: detail.summary.kind,
            hash,
            metadata: detail.metadata,
            cache_dir: self.previews_dir.join("detect"),
        })
    }

    /// Attach the detections `settings`' masks use (see [`attach`]).
    pub fn attach_detections(
        &self,
        id: PhotoId,
        settings: &mut DevelopSettings,
    ) -> Result<Vec<String>> {
        if settings.detections_needed().is_empty() {
            return Ok(Vec::new());
        }
        let source = self.detect_source(id)?;
        Ok(attach(&source, settings, None))
    }
}

/// Give `settings`' detected masks their detections, computing any not cached yet
/// (`data`: the file's bytes, if already read). Returns why any couldn't be made; those
/// masks then cover only what's painted on them.
pub fn attach(
    source: &DetectSource,
    settings: &mut DevelopSettings,
    data: Option<&Arc<Vec<u8>>>,
) -> Vec<String> {
    let mut problems = Vec::new();
    let lens = settings.lens_correction;
    settings.attach_detections(|target| match detection(source, target, lens, data) {
        Ok(a) => Some(a),
        Err(e) => {
            problems.push(format!("{} mask: {e}", target.name()));
            None
        }
    });
    problems
}

/// Which detector makes a target's maps (part of the cache key).
fn detector(target: Target) -> std::result::Result<&'static str, String> {
    match target {
        Target::Subject => safelight_segment::subject_model()
            .map(|m| m.name)
            .ok_or_else(|| {
                safelight_segment::SegmentError::NoModel(safelight_segment::models_dir())
                    .to_string()
            }),
        Target::Sky => Ok("sky1"),
        _ if safelight_segment::people::installed(&safelight_segment::models_dir()) => {
            Ok("people1")
        }
        _ => Err(format!(
            "no people models installed (run `safelight models fetch people`, or put them in {})",
            safelight_segment::models_dir().display()
        )),
    }
}

/// Long edge of the image a target is detected on: people parts are small (teeth in a
/// group photo), so they get more pixels.
fn detect_edge(target: Target) -> usize {
    if target.is_people() {
        PEOPLE_EDGE
    } else {
        DETECT_EDGE
    }
}

/// Long edge of the image people are detected on.
pub const PEOPLE_EDGE: usize = 2048;

/// A photo's detection of `target` (lens-corrected if `lens` and its profile is
/// installed): from memory, the disk cache, or made now (~0.5–2 s).
pub fn detection(
    source: &DetectSource,
    target: Target,
    lens: bool,
    data: Option<&Arc<Vec<u8>>>,
) -> std::result::Result<Arc<Alpha>, String> {
    static MEMO: Mutex<VecDeque<(PathBuf, Arc<Alpha>)>> = Mutex::new(VecDeque::new());
    static MAKING: Mutex<()> = Mutex::new(());
    let lens_model = if lens && source.kind.is_raw() {
        lens_model(&source.metadata)
    } else {
        None
    };
    let detector = detector(target)?;
    let path_for = |t: Target| {
        let key = format!(
            "{}-{}-{}{}-v{VERSION}.alpha",
            source.hash,
            t.name(),
            detector,
            if lens_model.is_some() { "-lens" } else { "" }
        );
        source.cache_dir.join(&key[..2]).join(&key)
    };
    let path = path_for(target);
    let remembered = || {
        let memo = MEMO.lock().unwrap_or_else(PoisonError::into_inner);
        memo.iter()
            .find(|(p, _)| *p == path)
            .map(|(_, a)| a.clone())
    };
    let remember = |a: Arc<Alpha>| {
        let mut memo = MEMO.lock().unwrap_or_else(PoisonError::into_inner);
        memo.retain(|(p, _)| *p != path);
        memo.push_front((path.clone(), a.clone()));
        memo.truncate(MEMORY);
        a
    };
    let cached = || {
        std::fs::read(&path)
            .ok()
            .and_then(|b| Alpha::from_bytes(&b))
    };
    if let Some(a) = remembered() {
        return Ok(a);
    }
    if let Some(a) = cached() {
        return Ok(remember(Arc::new(a)));
    }
    // One at a time: a second request for the same photo waits and finds it cached.
    let _making = MAKING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(a) = cached() {
        return Ok(remember(Arc::new(a)));
    }
    let started = std::time::Instant::now();
    let data = match data {
        Some(d) => d.clone(),
        None => Arc::new(
            std::fs::read(&source.path).map_err(|e| format!("{}: {e}", source.path.display()))?,
        ),
    };
    let rgb = detection_image(
        data,
        source.kind,
        &source.metadata,
        lens_model,
        detect_edge(target),
    )?;
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    let write = |path: &std::path::Path, alpha: &Alpha| {
        if let Some(dir) = path.parent() {
            let tmp = path.with_extension("tmp");
            let written = std::fs::create_dir_all(dir)
                .and_then(|_| std::fs::write(&tmp, alpha.to_bytes()))
                .and_then(|_| std::fs::rename(&tmp, path));
            if let Err(e) = written {
                tracing::warn!("caching {}: {e}", path.display());
            }
        }
    };
    let alpha = match target {
        Target::Subject => {
            safelight_segment::subject(rgb.as_raw(), w, h).map_err(|e| e.to_string())?
        }
        Target::Sky => safelight_segment::sky::sky(rgb.as_raw(), w, h),
        // People: every part at once; cache the others for later.
        _ => {
            let (parts, _) =
                safelight_segment::people::people(rgb.as_raw(), w, h).map_err(|e| e.to_string())?;
            let mut wanted = None;
            for (part, alpha) in parts {
                if part == target {
                    wanted = Some(alpha);
                } else {
                    write(&path_for(part), &alpha);
                }
            }
            wanted.ok_or("people detection missed a part")?
        }
    };
    tracing::debug!(
        "{} for photo {}: {:?}",
        target.name(),
        source.id,
        started.elapsed()
    );
    write(&path, &alpha);
    // What's served and rendered is what's cached (8-bit), so every path agrees.
    let alpha = Alpha::from_bytes(&alpha.to_bytes()).expect("round trip");
    Ok(remember(Arc::new(alpha)))
}

fn lens_model(meta: &PhotoMetadata) -> Option<safelight_pipeline::lens::LensModel> {
    safelight_pipeline::lens::model_for(meta.lens.as_deref()?, meta.focal_length_mm, meta.aperture)
}

/// The photo as detections see it: default develop, display orientation, long edge
/// `edge`.
fn detection_image(
    data: Arc<Vec<u8>>,
    kind: MediaKind,
    meta: &PhotoMetadata,
    lens: Option<safelight_pipeline::lens::LensModel>,
    edge: usize,
) -> std::result::Result<image::RgbImage, String> {
    let img = if kind.is_raw() {
        let scene = raw::decode(data, Demosaicing::HalfSize)
            .map_err(|e| e.to_string())?
            .downscale(edge);
        let scene = match lens {
            Some(m) => m.correct(&scene),
            None => scene,
        };
        DynamicImage::ImageRgb8(safelight_pipeline::render_srgb8(
            &scene,
            &DevelopSettings::default(),
        ))
    } else {
        let img = image::load_from_memory(&data).map_err(|e| e.to_string())?;
        safelight_decode::resize_to_fit(img, edge as u32).map_err(|e| e.to_string())?
    };
    Ok(safelight_decode::apply_orientation(img, meta.orientation).to_rgb8())
}

#[cfg(test)]
mod tests {
    use super::*;
    use safelight_pipeline::masks::{LocalAdjust, Mask, MaskShape};

    /// A blue sky over textured green ground.
    fn write_landscape(path: &std::path::Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let img = image::RgbImage::from_fn(240, 160, |x, y| {
            if y < 80 {
                let t = y as f32 / 80.0;
                image::Rgb([
                    (70.0 + 80.0 * t) as u8,
                    (120.0 + 70.0 * t) as u8,
                    (220.0 + 20.0 * t) as u8,
                ])
            } else {
                let n = ((x * 7 + y * 13) % 11) as u8 * 6;
                image::Rgb([40 + n, 90 + n, 30 + n])
            }
        });
        img.save(path).unwrap();
    }

    #[test]
    fn sky_is_detected_cached_and_rendered() {
        let tmp = tempfile::tempdir().unwrap();
        write_landscape(&tmp.path().join("lib/land.png"));
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&tmp.path().join("lib"), &Default::default(), &mut |_| {})
            .unwrap();
        let id = cat.query(&Default::default()).unwrap()[0].id;
        let mut settings = DevelopSettings {
            masks: vec![Mask {
                shape: MaskShape::detected(Target::Sky),
                invert: false,
                adjust: LocalAdjust {
                    exposure: -2.0,
                    ..Default::default()
                },
            }],
            ..Default::default()
        };
        let problems = cat.attach_detections(id, &mut settings).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        let MaskShape::Detected { detection, .. } = &settings.masks[0].shape else {
            unreachable!()
        };
        let sky = detection.0.clone().expect("attached");
        // At the photo's size (smaller than 512 px; never enlarged): sky on top only.
        assert_eq!((sky.width, sky.height), (240, 160));
        assert!(sky.data[10 * 240 + 120] > 0.9);
        assert!(sky.data[140 * 240 + 120] < 0.1);
        // Cached on disk, and the same map comes back.
        let cached = walkdir::WalkDir::new(cat.previews_dir().join("detect"))
            .into_iter()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("-sky-sky1-v"))
            .count();
        assert_eq!(cached, 1);
        let again = cat.detect_source(id).unwrap();
        assert!(Arc::ptr_eq(
            &super::detection(&again, Target::Sky, false, None).unwrap(),
            &sky
        ));

        // The edit's preview darkens the sky only.
        cat.set_develop(&[id], &settings, None).unwrap();
        cat.rebuild_previews(Some(&[id]), &Default::default(), &mut |_, _| {})
            .unwrap();
        let path = cat.best_preview(id, 0).unwrap();
        let preview = image::open(path).unwrap().to_rgb8();
        let (w, h) = preview.dimensions();
        let top = preview.get_pixel(w / 2, h / 10)[2];
        assert!(top < 150, "sky darkened: {top}");
        let ground = preview.get_pixel(w / 2, h * 9 / 10)[1];
        assert!(ground > 80, "ground kept: {ground}");
    }
}
