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
use safelight_pipeline::masks::{Alpha, Detect, Target};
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
        if !settings.needs_attachments() {
            return Ok(Vec::new());
        }
        let source = self.detect_source(id)?;
        Ok(attach(&source, settings, None))
    }
}

/// Give `settings`' detected masks their detections, computing any not cached yet
/// (`data`: the file's bytes, if already read), and its profile look its data.
/// Returns why any detection couldn't be made; those masks then cover only what's
/// painted on them.
pub fn attach(
    source: &DetectSource,
    settings: &mut DevelopSettings,
    data: Option<&Arc<Vec<u8>>>,
) -> Vec<String> {
    let mut problems = Vec::new();
    // The profile look too (not installed: rendered without it, like a lens profile).
    settings.attach_look(|name| {
        let look = crate::looks::find(name);
        if look.is_none() {
            tracing::warn!("photo {}: profile look {name:?} isn't installed", source.id);
        }
        look
    });
    // An adaptive look's tone for this photo.
    settings.attach_adaptive(|| match adaptive(source, data) {
        Ok(t) => Some(t),
        Err(e) => {
            problems.push(format!("adaptive profile: {e}"));
            None
        }
    });
    let lens = settings.lens_correction;
    settings.attach_detections(|what| match detection(source, what, lens, data) {
        Ok(a) => Some(a),
        Err(e) => {
            problems.push(format!("{} mask: {e}", what.target.name()));
            None
        }
    });
    problems
}

/// Bump when adaptive tone is made differently (part of its cache key).
const ADAPTIVE: &str = "auto1";

/// A photo's adaptive tone ([`safelight_pipeline::auto::adaptive_tone`], at its
/// as-shot white balance): from memory, the disk cache, or made now (~0.5 s).
/// Rendered files (JPEG...) have none: looks don't apply to them.
pub fn adaptive(
    source: &DetectSource,
    data: Option<&Arc<Vec<u8>>>,
) -> std::result::Result<safelight_pipeline::look::AdaptiveTone, String> {
    use safelight_pipeline::look::AdaptiveTone;
    static MEMO: Mutex<Vec<(PathBuf, AdaptiveTone)>> = Mutex::new(Vec::new());
    if !source.kind.is_raw() {
        return Ok(AdaptiveTone::default());
    }
    let path = cache_path(source, "adaptive", ADAPTIVE, false, "json");
    if let Some((_, t)) = MEMO
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(p, _)| *p == path)
    {
        return Ok(*t);
    }
    let tone = match std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<AdaptiveTone>(&b).ok())
    {
        Some(t) => t,
        None => {
            let scene = raw::decode(read(source, data)?, Demosaicing::HalfSize)
                .map_err(|e| e.to_string())?
                .downscale(512);
            let t = safelight_pipeline::auto::adaptive_tone(
                &scene,
                safelight_pipeline::WhiteBalance::AsShot,
            );
            if let Ok(json) = serde_json::to_vec(&t) {
                write_cached(&path, &json);
            }
            t
        }
    };
    let mut memo = MEMO.lock().unwrap_or_else(PoisonError::into_inner);
    memo.retain(|(p, _)| *p != path);
    memo.insert(0, (path, tone));
    memo.truncate(256);
    Ok(tone)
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
        t if t.is_landscape() => Ok("landscape1"),
        // (Whether the models are installed matters only when detecting.)
        _ => Ok("people1"),
    }
}

/// Long edge of the image people are detected on.
pub const PEOPLE_EDGE: usize = 2048;

/// A photo's detection for a mask (lens-corrected if `lens` and its profile is
/// installed): from memory, the disk cache, or made now (~0.5–5 s). For one person,
/// everyone's map weighted by who owns each pixel ([`Owners`]); nobody when no faces
/// were found.
///
/// [`Owners`]: safelight_segment::people::Owners
pub fn detection(
    source: &DetectSource,
    what: Detect,
    lens: bool,
    data: Option<&Arc<Vec<u8>>>,
) -> std::result::Result<Arc<Alpha>, String> {
    let everyone = detection_of(source, what.target, lens, data)?;
    let Some(point) = what.person.filter(|_| what.target.is_people()) else {
        return Ok(everyone);
    };
    let key = format!(
        "{}@{}{}",
        what.target.name(),
        what.person_key().unwrap_or_default(),
        if lens { "-lens" } else { "" }
    );
    let memo_key = source.cache_dir.join(&source.hash).join(key);
    if let Some(a) = memo_get(&memo_key) {
        return Ok(a);
    }
    let owners = owners(source, lens, data)?;
    let (w, h) = (everyone.width, everyone.height);
    let alpha = match owners.at(point) {
        Some(label) => {
            let weight = owners.weight(label, w, h);
            Alpha {
                width: w,
                height: h,
                data: everyone
                    .data
                    .iter()
                    .zip(&weight.data)
                    .map(|(a, b)| a * b)
                    .collect(),
            }
        }
        None => Alpha {
            width: w,
            height: h,
            data: vec![0.0; w * h],
        },
    };
    // Served and rendered at 8 bits, like the rest.
    let alpha = Alpha::from_bytes(&alpha.to_bytes()).expect("round trip");
    Ok(memo_put(memo_key, Arc::new(alpha)))
}

/// The faces found in a photo (`[x, y, w, h]` as fractions of the displayed photo,
/// left to right) and the photo's aspect ratio (width / height), detecting people if
/// not done yet.
pub fn faces(
    source: &DetectSource,
    lens: bool,
) -> std::result::Result<(Vec<[f32; 4]>, f32), String> {
    let o = owners(source, lens, None)?;
    Ok((o.faces.clone(), o.width as f32 / o.height as f32))
}

static MEMO: Mutex<VecDeque<(PathBuf, Arc<Alpha>)>> = Mutex::new(VecDeque::new());
/// Detections are made one at a time: a second request for the same photo waits and
/// finds it cached.
static MAKING: Mutex<()> = Mutex::new(());

fn memo_get(key: &std::path::Path) -> Option<Arc<Alpha>> {
    let memo = MEMO.lock().unwrap_or_else(PoisonError::into_inner);
    memo.iter().find(|(p, _)| p == key).map(|(_, a)| a.clone())
}

fn memo_put(key: PathBuf, a: Arc<Alpha>) -> Arc<Alpha> {
    let mut memo = MEMO.lock().unwrap_or_else(PoisonError::into_inner);
    memo.retain(|(p, _)| *p != key);
    memo.push_front((key, a.clone()));
    memo.truncate(MEMORY);
    a
}

/// Where a cached map goes: `{hash}-{what}-{detector}[-lens]-v{VERSION}.{ext}`.
fn cache_path(source: &DetectSource, what: &str, detector: &str, lens: bool, ext: &str) -> PathBuf {
    let key = format!(
        "{}-{what}-{detector}{}-v{VERSION}.{ext}",
        source.hash,
        if lens { "-lens" } else { "" }
    );
    source.cache_dir.join(&key[..2]).join(&key)
}

fn write_cached(path: &std::path::Path, bytes: &[u8]) {
    if let Some(dir) = path.parent() {
        let tmp = path.with_extension("tmp");
        let written = std::fs::create_dir_all(dir)
            .and_then(|_| std::fs::write(&tmp, bytes))
            .and_then(|_| std::fs::rename(&tmp, path));
        if let Err(e) = written {
            tracing::warn!("caching {}: {e}", path.display());
        }
    }
}

/// Lens model to correct with, if `lens` is on and the photo's is installed.
fn lens_for(source: &DetectSource, lens: bool) -> Option<safelight_pipeline::lens::LensModel> {
    if lens && source.kind.is_raw() {
        lens_model(&source.metadata)
    } else {
        None
    }
}

/// Who owns each pixel (people), from the disk cache or by detecting people.
fn owners(
    source: &DetectSource,
    lens: bool,
    data: Option<&Arc<Vec<u8>>>,
) -> std::result::Result<Arc<safelight_segment::people::Owners>, String> {
    use safelight_segment::people::Owners;
    static OWNERS: Mutex<VecDeque<(PathBuf, Arc<Owners>)>> = Mutex::new(VecDeque::new());
    let detector = detector(Target::Person)?;
    let lens_model = lens_for(source, lens);
    let path = cache_path(source, "owners", detector, lens_model.is_some(), "owners");
    let remember = |o: Owners| {
        let o = Arc::new(o);
        let mut memo = OWNERS.lock().unwrap_or_else(PoisonError::into_inner);
        memo.retain(|(p, _)| *p != path);
        memo.push_front((path.clone(), o.clone()));
        memo.truncate(MEMORY);
        o
    };
    if let Some(o) = OWNERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(p, _)| *p == path)
    {
        return Ok(o.1.clone());
    }
    let cached = || {
        std::fs::read(&path)
            .ok()
            .and_then(|b| Owners::from_bytes(&b))
    };
    if let Some(o) = cached() {
        return Ok(remember(o));
    }
    let _making = MAKING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(o) = cached() {
        return Ok(remember(o));
    }
    // (Maps cached before owners were: detect again, rewriting all of it.)
    let found = detect_people(source, lens_model, data)?;
    Ok(remember(found.owners))
}

/// Detect people and cache every part's map and the owners.
fn detect_people(
    source: &DetectSource,
    lens_model: Option<safelight_pipeline::lens::LensModel>,
    data: Option<&Arc<Vec<u8>>>,
) -> std::result::Result<safelight_segment::people::People, String> {
    let detector = detector(Target::Person)?;
    if !safelight_segment::people::installed(&safelight_segment::models_dir()) {
        return Err(format!(
            "no people models installed (run `safelight models fetch people`, or put them in {})",
            safelight_segment::models_dir().display()
        ));
    }
    let started = std::time::Instant::now();
    let rgb = detection_image(
        read(source, data)?,
        source.kind,
        &source.metadata,
        lens_model,
        PEOPLE_EDGE,
    )?;
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    let found = safelight_segment::people::people(rgb.as_raw(), w, h).map_err(|e| e.to_string())?;
    let lens = lens_model.is_some();
    for (part, alpha) in &found.parts {
        write_cached(
            &cache_path(source, part.name(), detector, lens, "alpha"),
            &alpha.to_bytes(),
        );
    }
    write_cached(
        &cache_path(source, "owners", detector, lens, "owners"),
        &found.owners.to_bytes(),
    );
    tracing::debug!(
        "people for photo {}: {} faces in {:?}",
        source.id,
        found.faces.len(),
        started.elapsed()
    );
    Ok(found)
}

/// Every landscape category at once (all cached).
fn detect_landscape(
    source: &DetectSource,
    lens_model: Option<safelight_pipeline::lens::LensModel>,
    data: Option<&Arc<Vec<u8>>>,
) -> std::result::Result<Vec<(Target, Alpha)>, String> {
    if !safelight_segment::landscape::installed(&safelight_segment::models_dir()) {
        return Err(format!(
            "no landscape model installed (run `safelight models fetch landscape`, or put it in {})",
            safelight_segment::models_dir().display()
        ));
    }
    let rgb = detection_image(
        read(source, data)?,
        source.kind,
        &source.metadata,
        lens_model,
        DETECT_EDGE,
    )?;
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    let found =
        safelight_segment::landscape::landscape(rgb.as_raw(), w, h).map_err(|e| e.to_string())?;
    let lens = lens_model.is_some();
    for (category, alpha) in &found {
        write_cached(
            &cache_path(source, category.name(), "landscape1", lens, "alpha"),
            &alpha.to_bytes(),
        );
    }
    Ok(found)
}

fn read(
    source: &DetectSource,
    data: Option<&Arc<Vec<u8>>>,
) -> std::result::Result<Arc<Vec<u8>>, String> {
    match data {
        Some(d) => Ok(d.clone()),
        None => Ok(Arc::new(
            std::fs::read(&source.path).map_err(|e| format!("{}: {e}", source.path.display()))?,
        )),
    }
}

/// A target's detection covering everyone.
fn detection_of(
    source: &DetectSource,
    target: Target,
    lens: bool,
    data: Option<&Arc<Vec<u8>>>,
) -> std::result::Result<Arc<Alpha>, String> {
    let lens_model = lens_for(source, lens);
    let detector = detector(target)?;
    let path = cache_path(
        source,
        target.name(),
        detector,
        lens_model.is_some(),
        "alpha",
    );
    let cached = || {
        std::fs::read(&path)
            .ok()
            .and_then(|b| Alpha::from_bytes(&b))
    };
    if let Some(a) = memo_get(&path) {
        return Ok(a);
    }
    if let Some(a) = cached() {
        return Ok(memo_put(path, Arc::new(a)));
    }
    let _making = MAKING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(a) = cached() {
        return Ok(memo_put(path, Arc::new(a)));
    }
    let started = std::time::Instant::now();
    let alpha = match target {
        Target::Subject | Target::Sky => {
            let rgb = detection_image(
                read(source, data)?,
                source.kind,
                &source.metadata,
                lens_model,
                DETECT_EDGE,
            )?;
            let (w, h) = (rgb.width() as usize, rgb.height() as usize);
            let alpha = if target == Target::Subject {
                safelight_segment::subject(rgb.as_raw(), w, h).map_err(|e| e.to_string())?
            } else {
                safelight_segment::sky::sky(rgb.as_raw(), w, h)
            };
            write_cached(&path, &alpha.to_bytes());
            alpha
        }
        // Landscape: every category at once (all cached).
        t if t.is_landscape() => detect_landscape(source, lens_model, data)?
            .into_iter()
            .find(|(c, _)| *c == t)
            .map(|(_, a)| a)
            .ok_or("landscape detection missed a category")?,
        // People: every part at once (all cached).
        _ => detect_people(source, lens_model, data)?
            .parts
            .into_iter()
            .find(|(part, _)| *part == target)
            .map(|(_, a)| a)
            .ok_or("people detection missed a part")?,
    };
    tracing::debug!(
        "{} for photo {}: {:?}",
        target.name(),
        source.id,
        started.elapsed()
    );
    // What's served and rendered is what's cached (8-bit), so every path agrees.
    let alpha = Alpha::from_bytes(&alpha.to_bytes()).expect("round trip");
    Ok(memo_put(path, Arc::new(alpha)))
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
        let format = safelight_decode::crop_factor_in(&data, meta);
        let scene = raw::decode(data, Demosaicing::HalfSize)
            .map_err(|e| e.to_string())?
            .downscale(edge);
        let scene = match lens {
            Some(m) => m.for_photo(format).correct(&scene),
            None => scene,
        };
        DynamicImage::ImageRgb8(safelight_pipeline::render_srgb8(
            &scene,
            &DevelopSettings::default(),
        ))
    } else {
        let img = safelight_decode::load_bitmap(&data).map_err(|e| e.to_string())?;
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
            &super::detection(&again, Detect::all(Target::Sky), false, None).unwrap(),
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

    #[test]
    fn one_persons_parts_are_theirs() {
        let tmp = tempfile::tempdir().unwrap();
        write_landscape(&tmp.path().join("lib/two.png"));
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&tmp.path().join("lib"), &Default::default(), &mut |_| {})
            .unwrap();
        let id = cat.query(&Default::default()).unwrap()[0].id;
        let source = cat.detect_source(id).unwrap();
        // Cached as if detected (no models needed): teeth everywhere; two people, left
        // and right.
        let (w, h) = (240, 160);
        let teeth = Alpha {
            width: w,
            height: h,
            data: vec![1.0; w * h],
        };
        write_cached(
            &cache_path(&source, "teeth", "people1", false, "alpha"),
            &teeth.to_bytes(),
        );
        let face = |x: f32| safelight_segment::people::Face {
            rect: [x, 20.0, 30.0, 30.0],
            score: 1.0,
        };
        let owners = safelight_segment::people::Owners::new(
            &vec![1.0; w * h],
            w,
            h,
            &[face(30.0), face(180.0)],
        );
        write_cached(
            &cache_path(&source, "owners", "people1", false, "owners"),
            &owners.to_bytes(),
        );

        let get = |person| {
            detection(
                &source,
                Detect {
                    target: Target::Teeth,
                    person,
                },
                false,
                None,
            )
            .unwrap()
        };
        let everyone = get(None);
        assert!(everyone.data.iter().all(|v| *v > 0.99));
        let left = get(Some([0.15, 0.2]));
        assert!(left.data[80 * w + 20] > 0.99, "left person's");
        assert!(left.data[80 * w + 220] < 0.01, "not the right one's");
        let right = get(Some([0.8, 0.9]));
        assert!(right.data[80 * w + 220] > 0.99 && right.data[80 * w + 20] < 0.01);
        // Remembered.
        assert!(Arc::ptr_eq(&left, &get(Some([0.15, 0.2]))));
        // The faces, for picking.
        let (faces, aspect) = super::faces(&source, false).unwrap();
        assert_eq!(faces.len(), 2);
        assert!((faces[0][0] - 30.0 / 240.0).abs() < 1e-6);
        assert!((aspect - 1.5).abs() < 1e-6);
    }
}
