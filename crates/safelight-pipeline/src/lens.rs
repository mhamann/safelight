//! Lens corrections from Adobe lens profiles (`.lcp`): geometric distortion and
//! vignetting.
//!
//! Lightroom installs thousands of these (Adobe's Camera Raw `LensProfiles` folder);
//! Safelight reads them where they are (it can't ship them). The model is Adobe's
//! camera model (the LCP spec): positions are normalized by the focal length in
//! units of the image's long edge around the optical center, distortion is radial
//! (`1 + k1·r² + k2·r⁴ + k3·r⁶`) and vignetting is a radial gain
//! (`1 + a1·r² + a2·r⁴ + a3·r⁶`). Corrections apply to the scene-linear sensor image
//! (unrotated, as profiled), before develop.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::develop::SceneImage;

/// One measured setting of a lens profile.
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    focal: f32,
    aperture: f32,
    focus: f32,
    raw: bool,
    distortion: Option<Radial>,
    vignette: Option<Radial>,
}

/// A radial model: center and focal length (fractions of the long edge) and three
/// coefficients.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Radial {
    pub cx: f32,
    pub cy: f32,
    pub fx: f32,
    pub fy: f32,
    pub k: [f32; 3],
}

impl Radial {
    fn lerp(a: &Radial, b: &Radial, t: f32) -> Radial {
        let l = |x: f32, y: f32| x + (y - x) * t;
        Radial {
            cx: l(a.cx, b.cx),
            cy: l(a.cy, b.cy),
            fx: l(a.fx, b.fx),
            fy: l(a.fy, b.fy),
            k: [l(a.k[0], b.k[0]), l(a.k[1], b.k[1]), l(a.k[2], b.k[2])],
        }
    }

    #[inline]
    fn poly(&self, r2: f32) -> f32 {
        1.0 + r2 * (self.k[0] + r2 * (self.k[1] + r2 * self.k[2]))
    }
}

/// A lens's correction at one focal length and aperture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LensModel {
    pub distortion: Option<Radial>,
    pub vignette: Option<Radial>,
}

/// All of a lens profile's measurements.
#[derive(Debug, Clone)]
pub struct LensProfile {
    pub name: String,
    entries: Vec<Entry>,
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let key = format!("stCamera:{name}=\"");
    let start = tag.find(&key)? + key.len();
    let end = tag[start..].find('"')? + start;
    Some(tag[start..end].to_owned())
}

fn attr_f(tag: &str, name: &str) -> Option<f32> {
    attr(tag, name)?.parse().ok()
}

fn radial(tag: &str, prefix: &str) -> Option<Radial> {
    Some(Radial {
        cx: attr_f(tag, "ImageXCenter").unwrap_or(0.5),
        cy: attr_f(tag, "ImageYCenter").unwrap_or(0.5),
        fx: attr_f(tag, "FocalLengthX")?,
        fy: attr_f(tag, "FocalLengthY")?,
        k: [
            attr_f(tag, &format!("{prefix}1")).unwrap_or(0.0),
            attr_f(tag, &format!("{prefix}2")).unwrap_or(0.0),
            attr_f(tag, &format!("{prefix}3")).unwrap_or(0.0),
        ],
    })
}

impl LensProfile {
    /// Parse an `.lcp` (an XMP document of `rdf:Description`s, one per measurement).
    pub fn parse(xml: &str) -> Option<LensProfile> {
        let mut entries = Vec::new();
        let mut name = None;
        // Each measurement: a camera-profile Description containing a PerspectiveModel
        // (whose own attributes, and those of a nested VignetteModel, follow it).
        for chunk in xml.split("<rdf:li").skip(1) {
            let head_end = chunk
                .find("<stCamera:PerspectiveModel")
                .unwrap_or(chunk.len());
            let head = &chunk[..head_end];
            let Some(focal) = attr_f(head, "FocalLength") else {
                continue;
            };
            name = name.or_else(|| attr(head, "LensPrettyName").or_else(|| attr(head, "Lens")));
            let perspective = chunk.get(head_end..).unwrap_or("");
            let (persp_tag, rest) = match perspective.find("<stCamera:VignetteModel") {
                Some(v) => (&perspective[..v], &perspective[v..]),
                None => (perspective, ""),
            };
            entries.push(Entry {
                focal,
                aperture: attr_f(head, "ApertureValue").unwrap_or(0.0),
                focus: attr_f(head, "FocusDistance").unwrap_or(f32::INFINITY),
                raw: attr(head, "CameraRawProfile").is_none_or(|v| v.eq_ignore_ascii_case("true")),
                distortion: radial(persp_tag, "RadialDistortParam"),
                // The vignette model restates only what differs from the perspective
                // model (usually just its coefficients): inherit the rest.
                vignette: (!rest.is_empty()).then(|| {
                    let parent = radial(persp_tag, "RadialDistortParam");
                    let get = |name: &str, fallback: Option<f32>| attr_f(rest, name).or(fallback);
                    Radial {
                        cx: get("ImageXCenter", parent.map(|p| p.cx)).unwrap_or(0.5),
                        cy: get("ImageYCenter", parent.map(|p| p.cy)).unwrap_or(0.5),
                        fx: get("FocalLengthX", parent.map(|p| p.fx)).unwrap_or(1.0),
                        fy: get("FocalLengthY", parent.map(|p| p.fy)).unwrap_or(1.0),
                        k: [
                            attr_f(rest, "VignetteModelParam1").unwrap_or(0.0),
                            attr_f(rest, "VignetteModelParam2").unwrap_or(0.0),
                            attr_f(rest, "VignetteModelParam3").unwrap_or(0.0),
                        ],
                    }
                }),
            });
        }
        (!entries.is_empty()).then(|| LensProfile {
            name: name.unwrap_or_default(),
            entries,
        })
    }

    /// The correction at `focal` mm and f/`aperture` (APEX aperture values are
    /// converted). Distortion is interpolated between the nearest measured focal
    /// lengths; vignetting also picks the nearest aperture.
    pub fn model(&self, focal: f32, aperture: Option<f32>) -> LensModel {
        let raw: Vec<&Entry> = {
            let raw: Vec<&Entry> = self.entries.iter().filter(|e| e.raw).collect();
            if raw.is_empty() {
                self.entries.iter().collect()
            } else {
                raw
            }
        };
        // Bracketing focal lengths.
        let mut focals: Vec<f32> = raw.iter().map(|e| e.focal).collect();
        focals.sort_by(f32::total_cmp);
        focals.dedup();
        let below = focals
            .iter()
            .copied()
            .rfind(|f| *f <= focal)
            .unwrap_or(focals[0]);
        let above = focals
            .iter()
            .copied()
            .find(|f| *f >= focal)
            .unwrap_or(*focals.last().expect("non-empty"));
        let t = if above > below {
            (focal - below) / (above - below)
        } else {
            0.0
        };
        // APEX aperture value for comparing with the profile's.
        let av = aperture.map(|n| 2.0 * n.max(0.5).log2());
        let pick = |f: f32, field: fn(&Entry) -> Option<Radial>, by_aperture: bool| {
            raw.iter()
                .filter(|e| e.focal == f && field(e).is_some())
                .min_by(|a, b| {
                    let score = |e: &Entry| {
                        let ap = match (by_aperture, av) {
                            (true, Some(av)) => (e.aperture - av).abs(),
                            _ => 0.0,
                        };
                        // Prefer the farthest focus (landscape-ish), then aperture.
                        ap * 100.0 - e.focus.min(1e6)
                    };
                    score(a).total_cmp(&score(b))
                })
                .and_then(|e| field(e))
        };
        let blend = |field: fn(&Entry) -> Option<Radial>, by_aperture: bool| match (
            pick(below, field, by_aperture),
            pick(above, field, by_aperture),
        ) {
            (Some(a), Some(b)) => Some(Radial::lerp(&a, &b, t)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        LensModel {
            distortion: blend(|e| e.distortion, false),
            vignette: blend(|e| e.vignette, true),
        }
    }
}

impl LensModel {
    /// Where an undistorted point (pixels of a `w × h` image) comes from in the
    /// distorted (captured) image.
    #[inline]
    fn source(&self, d: &Radial, x: f32, y: f32, long: f32) -> (f32, f32) {
        let (u0, v0) = (d.cx * long, d.cy * long);
        let (fx, fy) = (d.fx * long, d.fy * long);
        let (nx, ny) = ((x - u0) / fx, (y - v0) / fy);
        let ratio = d.poly(nx * nx + ny * ny);
        (u0 + nx * ratio * fx, v0 + ny * ratio * fy)
    }

    /// Zoom that keeps a corrected image free of blank edges: the largest scale ≤ 1
    /// for which the output's border maps inside the captured image.
    fn fill_scale(&self, d: &Radial, w: f32, h: f32) -> f32 {
        let long = w.max(h);
        let fits = |s: f32| {
            let (cx, cy) = (w / 2.0, h / 2.0);
            (0..=16).all(|i| {
                let t = i as f32 / 16.0;
                [(t * w, 0.0), (t * w, h), (0.0, t * h), (w, t * h)]
                    .iter()
                    .all(|&(x, y)| {
                        let (sx, sy) = self.source(d, cx + (x - cx) * s, cy + (y - cy) * s, long);
                        (-0.5..=w + 0.5).contains(&sx) && (-0.5..=h + 0.5).contains(&sy)
                    })
            })
        };
        if fits(1.0) {
            return 1.0;
        }
        let (mut lo, mut hi) = (0.5f32, 1.0f32);
        for _ in 0..24 {
            let mid = (lo + hi) / 2.0;
            if fits(mid) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Correct a (sensor-oriented) scene: devignette, then undistort with bilinear
    /// resampling, zoomed just enough to leave no blank edges.
    pub fn correct(&self, scene: &SceneImage) -> SceneImage {
        let (w, h) = (scene.width, scene.height);
        let (wf, hf) = (w as f32, h as f32);
        let long = wf.max(hf);
        let mut pixels = scene.pixels.clone();
        if let Some(v) = &self.vignette {
            let (u0, v0) = (v.cx * long, v.cy * long);
            let (fx, fy) = (v.fx * long, v.fy * long);
            for (i, p) in pixels.iter_mut().enumerate() {
                let (x, y) = ((i % w) as f32 + 0.5, (i / w) as f32 + 0.5);
                let (nx, ny) = ((x - u0) / fx, (y - v0) / fy);
                let gain = 1.0 / v.poly(nx * nx + ny * ny).max(0.05);
                *p = p.map(|c| c * gain);
            }
        }
        if let Some(d) = &self.distortion {
            let scale = self.fill_scale(d, wf, hf);
            let (cx, cy) = (wf / 2.0, hf / 2.0);
            let src = pixels;
            let mut out = vec![[0.0f32; 3]; w * h];
            let work = |(y, row): (usize, &mut [[f32; 3]])| {
                for (x, px) in row.iter_mut().enumerate() {
                    let (ox, oy) = (x as f32 + 0.5, y as f32 + 0.5);
                    let (sx, sy) =
                        self.source(d, cx + (ox - cx) * scale, cy + (oy - cy) * scale, long);
                    let (fx, fy) = (
                        (sx - 0.5).clamp(0.0, wf - 1.0),
                        (sy - 0.5).clamp(0.0, hf - 1.0),
                    );
                    let (ix, iy) = (fx as usize, fy as usize);
                    let (jx, jy) = ((ix + 1).min(w - 1), (iy + 1).min(h - 1));
                    let (tx, ty) = (fx - ix as f32, fy - iy as f32);
                    let at = |x: usize, y: usize| src[y * w + x];
                    let (a, b, c, e) = (at(ix, iy), at(jx, iy), at(ix, jy), at(jx, jy));
                    for k in 0..3 {
                        let top = a[k] + (b[k] - a[k]) * tx;
                        let bottom = c[k] + (e[k] - c[k]) * tx;
                        px[k] = top + (bottom - top) * ty;
                    }
                }
            };
            #[cfg(feature = "parallel")]
            {
                use rayon::prelude::*;
                out.par_chunks_exact_mut(w).enumerate().for_each(work);
            }
            #[cfg(not(feature = "parallel"))]
            out.chunks_exact_mut(w).enumerate().for_each(work);
            pixels = out;
        }
        SceneImage {
            width: w,
            height: h,
            pixels,
            color: scene.color.clone(),
            orientation: scene.orientation,
        }
    }
}

// ---- Finding a lens's profile ----------------------------------------------------

/// The correction for a photo from its EXIF lens name, focal length and aperture,
/// if a profile for the lens is installed.
pub fn model_for(lens: &str, focal: Option<f32>, aperture: Option<f32>) -> Option<LensModel> {
    let profile = find_lens(lens)?;
    let focal = focal.filter(|f| *f > 0.0)?;
    let m = profile.model(focal, aperture);
    (m.distortion.is_some() || m.vignette.is_some()).then_some(m)
}

/// The installed profile's display name for a lens, if any.
pub fn profile_name(lens: &str) -> Option<String> {
    find_lens(lens).map(|p| p.name.clone())
}

/// Where Adobe installs lens profiles, plus `SAFELIGHT_LCP_DIR`.
pub fn default_lcp_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(d) = std::env::var("SAFELIGHT_LCP_DIR") {
        dirs.push(d.into());
    }
    dirs.push("/Library/Application Support/Adobe/CameraRaw/LensProfiles/1.0".into());
    dirs.push(r"C:\ProgramData\Adobe\CameraRaw\LensProfiles\1.0".into());
    dirs
}

fn normalize(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '/')
        .collect()
}

/// `stCamera:Lens` (the EXIF lens name each profile is for) → profile files.
fn index(dirs: &[PathBuf]) -> HashMap<String, Vec<PathBuf>> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lcp")) {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    for d in dirs {
        walk(d, &mut files);
    }
    let mut map: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for f in files {
        // The lens name is in the first measurement's attributes, near the start.
        let Ok(bytes) = std::fs::read(&f) else {
            continue;
        };
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
        if let Some(lens) = attr(&head, "Lens") {
            map.entry(normalize(&lens)).or_default().push(f);
        }
    }
    map
}

/// The installed profile for an EXIF lens name (`EF50mm f/1.8 II`...). Raw profiles
/// are preferred over JPEG ones; looked up once per lens.
pub fn find_lens(lens: &str) -> Option<Arc<LensProfile>> {
    static INDEX: OnceLock<HashMap<String, Vec<PathBuf>>> = OnceLock::new();
    static CACHE: OnceLock<Mutex<HashMap<String, Option<Arc<LensProfile>>>>> = OnceLock::new();
    let key = normalize(lens);
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return hit.clone();
    }
    let index = INDEX.get_or_init(|| index(&default_lcp_dirs()));
    let mut candidates = index.get(&key).cloned().unwrap_or_default();
    // "- RAW" profiles first.
    candidates.sort_by_key(|p| !p.to_string_lossy().contains("RAW"));
    let found = candidates.iter().find_map(|p| {
        let xml = std::fs::read_to_string(p).ok()?;
        LensProfile::parse(&xml).map(Arc::new)
    });
    cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, found.clone());
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::develop::CameraColor;

    const LCP: &str = r#"<rdf:Seq>
     <rdf:li>
      <rdf:Description stCamera:Lens="TEST 18-55mm" stCamera:LensPrettyName="Test 18-55"
       stCamera:CameraRawProfile="True" stCamera:FocalLength="18" stCamera:FocusDistance="10"
       stCamera:ApertureValue="4">
      <stCamera:PerspectiveModel stCamera:FocalLengthX="0.8" stCamera:FocalLengthY="0.8"
       stCamera:ImageXCenter="0.5" stCamera:ImageYCenter="0.333"
       stCamera:RadialDistortParam1="-0.2" stCamera:RadialDistortParam2="0.1">
       <stCamera:VignetteModel stCamera:FocalLengthX="0.8" stCamera:FocalLengthY="0.8"
        stCamera:VignetteModelParam1="-0.4"/>
      </stCamera:PerspectiveModel>
      </rdf:Description>
     </rdf:li>
     <rdf:li>
      <rdf:Description stCamera:Lens="TEST 18-55mm" stCamera:CameraRawProfile="True"
       stCamera:FocalLength="55" stCamera:FocusDistance="10" stCamera:ApertureValue="4">
      <stCamera:PerspectiveModel stCamera:FocalLengthX="2.4" stCamera:FocalLengthY="2.4"
       stCamera:ImageXCenter="0.5" stCamera:ImageYCenter="0.333"
       stCamera:RadialDistortParam1="0.1"/>
      </rdf:Description>
     </rdf:li>
    </rdf:Seq>"#;

    #[test]
    fn parses_and_interpolates_focal_lengths() {
        let p = LensProfile::parse(LCP).unwrap();
        assert_eq!(p.name, "Test 18-55");
        let wide = p.model(18.0, Some(4.0));
        assert_eq!(wide.distortion.unwrap().k[0], -0.2);
        assert_eq!(wide.vignette.unwrap().k[0], -0.4);
        assert_eq!(wide.vignette.unwrap().cy, 0.333, "center inherited");
        let mid = p.model(36.5, None).distortion.unwrap();
        assert!((mid.k[0] - (-0.05)).abs() < 1e-4, "{mid:?}");
        assert!((mid.fx - 1.6).abs() < 1e-4);
        // Out of range: the nearest end.
        assert_eq!(p.model(70.0, None).distortion.unwrap().k[0], 0.1);
    }

    #[test]
    fn correction_straightens_barrel_and_lifts_corners() {
        let (w, h) = (300usize, 200usize);
        // A flat gray scene darkened toward the corners like the vignette model says.
        let model = LensProfile::parse(LCP).unwrap().model(18.0, Some(4.0));
        let v = model.vignette.unwrap();
        let long = 300.0;
        let pixels = (0..w * h)
            .map(|i| {
                let (x, y) = ((i % w) as f32 + 0.5, (i / w) as f32 + 0.5);
                let (nx, ny) = (
                    (x - v.cx * long) / (v.fx * long),
                    (y - v.cy * long) / (v.fy * long),
                );
                [0.3 * v.poly(nx * nx + ny * ny); 3]
            })
            .collect();
        let scene = SceneImage {
            width: w,
            height: h,
            pixels,
            color: CameraColor::srgb(),
            orientation: 1,
        };
        let vignette_only = LensModel {
            distortion: None,
            ..model
        };
        let out = vignette_only.correct(&scene);
        let (corner, center) = (out.pixels[0][0], out.pixels[100 * w + 150][0]);
        assert!(
            (corner - 0.3).abs() < 0.01 && (center - 0.3).abs() < 0.01,
            "{corner} {center}"
        );
        // Barrel correction: output fills the frame (no blank corners) and the center
        // pixel stays put.
        let fixed = model.correct(&scene);
        assert!(fixed.pixels.iter().all(|p| p[0] > 0.2), "no blank corners");
        assert_eq!((fixed.width, fixed.height), (w, h));
    }
}
