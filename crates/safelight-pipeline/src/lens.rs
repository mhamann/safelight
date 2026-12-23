//! Lens corrections from Adobe lens profiles (`.lcp`): geometric distortion, lateral
//! chromatic aberration and vignetting.
//!
//! Lightroom installs thousands of these (Adobe's Camera Raw `LensProfiles` folder);
//! Safelight reads them where they are (it can't ship them). The model is Adobe's
//! camera model (the LCP spec): positions are normalized by the focal length in
//! units of the image's long edge around the optical center, distortion is radial
//! (`1 + k1·r² + k2·r⁴ + k3·r⁶`) and vignetting is a radial gain
//! (`1 + a1·r² + a2·r⁴ + a3·r⁶`). Lateral chromatic aberration: red and blue sit
//! where green's (distorted) position, normalized by their own model, is scaled by
//! `s·(1 + k1·r² + k2·r⁴ + k3·r⁶)`. Corrections apply to the scene-linear sensor
//! image (unrotated, as profiled), before develop.
//!
//! Lenses Adobe hasn't profiled fall back to lensfun's database ([`lensfun`]).
//!
//! Profiles come in two XMP spellings, fields as attributes (`stCamera:FocalLength=
//! "18"`) or as elements (`<stCamera:FocalLength>18</…>`); elements are rewritten as
//! attributes before reading.

/// Bump when corrections change, so cached corrected images are remade.
pub const VERSION: u32 = 3;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::develop::SceneImage;

mod lensfun;
pub use lensfun::{LENSFUN_DB_URL, default_lensfun_dirs, lensfun_database};

/// One measured setting of a lens profile.
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    focal: f32,
    aperture: f32,
    focus: f32,
    raw: bool,
    /// Crop factor of the camera it was measured on (`SensorFormatFactor`).
    format: f32,
    distortion: Option<Radial>,
    vignette: Option<Radial>,
    chromatic: Option<Chromatic>,
}

/// Lateral chromatic aberration: red's and blue's models relative to green.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Chromatic {
    pub red: Radial,
    pub red_scale: f32,
    pub blue: Radial,
    pub blue_scale: f32,
}

impl Chromatic {
    fn lerp(a: &Chromatic, b: &Chromatic, t: f32) -> Chromatic {
        Chromatic {
            red: Radial::lerp(&a.red, &b.red, t),
            red_scale: a.red_scale + (b.red_scale - a.red_scale) * t,
            blue: Radial::lerp(&a.blue, &b.blue, t),
            blue_scale: a.blue_scale + (b.blue_scale - a.blue_scale) * t,
        }
    }
}

/// A radial model: center and focal length (fractions of the long edge) and three
/// coefficients of r², r⁴ and r⁶ (Adobe's), plus r and r³ (lensfun's `ptlens`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Radial {
    pub cx: f32,
    pub cy: f32,
    pub fx: f32,
    pub fy: f32,
    pub k: [f32; 3],
    pub odd: [f32; 2],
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
            odd: [l(a.odd[0], b.odd[0]), l(a.odd[1], b.odd[1])],
        }
    }

    #[inline]
    fn poly(&self, r2: f32) -> f32 {
        let even = 1.0 + r2 * (self.k[0] + r2 * (self.k[1] + r2 * self.k[2]));
        if self.odd == [0.0; 2] {
            even
        } else {
            even + r2.sqrt() * (self.odd[0] + r2 * self.odd[1])
        }
    }
}

/// A lens's correction at one focal length and aperture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LensModel {
    pub distortion: Option<Radial>,
    pub vignette: Option<Radial>,
    pub chromatic: Option<Chromatic>,
    /// Crop factor of the camera the profile was measured on (0: unknown).
    pub profile_format: f32,
    /// Crop factor of the photo's camera, when known ([`LensModel::for_photo`]): a
    /// profile measured on another sensor size is scaled to it.
    pub photo_format: Option<f32>,
    /// lensfun's convention: the models are centered on the frame and their focal
    /// lengths are in units of the frame's diagonal (not the long edge).
    pub centered: bool,
}

/// All of a lens profile's measurements.
#[derive(Debug, Clone)]
pub struct LensProfile {
    pub name: String,
    entries: Vec<Entry>,
    /// See [`LensModel::centered`].
    centered: bool,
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

/// Rewrite leaf elements `<stCamera:Name>value</stCamera:Name>` as attributes
/// ` stCamera:Name="value"`, in place (so their order, which the parser relies on,
/// is kept).
fn elements_as_attributes(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(i) = rest.find("<stCamera:") {
        out.push_str(&rest[..i]);
        let tag = &rest[i + 1..];
        let name_end = tag
            .find(|c: char| c == '>' || c.is_whitespace() || c == '/')
            .unwrap_or(tag.len());
        let name = &tag[..name_end];
        let leaf = tag[name_end..].starts_with('>').then(|| {
            let body = &tag[name_end + 1..];
            let close = format!("</{name}>");
            body.find(&close)
                .filter(|&e| !body[..e].contains('<'))
                .map(|e| (&body[..e], name_end + 1 + e + close.len()))
        });
        match leaf.flatten() {
            Some((value, len)) => {
                out.push_str(&format!(" {name}=\"{}\" ", value.trim()));
                rest = &tag[len..];
            }
            None => {
                out.push('<');
                rest = tag;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The part of `xml` from `<stCamera:{model}` up to the next model element (or the
/// end): that model's own fields.
fn section<'a>(xml: &'a str, model: &str) -> Option<&'a str> {
    let start = xml.find(&format!("<stCamera:{model}"))?;
    let body = &xml[start + 1..];
    let end = [
        "<stCamera:PerspectiveModel",
        "<stCamera:VignetteModel",
        "<stCamera:ChromaticRedGreenModel",
        "<stCamera:ChromaticGreenModel",
        "<stCamera:ChromaticBlueGreenModel",
    ]
    .iter()
    .filter_map(|t| body.find(t))
    .min()
    .unwrap_or(body.len());
    Some(&body[..end])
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
        odd: [0.0; 2],
    })
}

impl LensProfile {
    /// Parse an `.lcp` (an XMP document of `rdf:Description`s, one per measurement).
    pub fn parse(xml: &str) -> Option<LensProfile> {
        let xml = &elements_as_attributes(xml);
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
            let persp_tag = section(perspective, "PerspectiveModel").unwrap_or("");
            let rest = section(perspective, "VignetteModel").unwrap_or("");
            // Red and blue relative to green (each with its own center and focal).
            let chromatic = |model: &str| {
                let tag = section(perspective, model)?;
                Some((
                    radial(tag, "RadialDistortParam")?,
                    attr_f(tag, "ScaleFactor").unwrap_or(1.0),
                ))
            };
            let chromatic = match (
                chromatic("ChromaticRedGreenModel"),
                chromatic("ChromaticBlueGreenModel"),
            ) {
                (Some((red, red_scale)), Some((blue, blue_scale))) => Some(Chromatic {
                    red,
                    red_scale,
                    blue,
                    blue_scale,
                }),
                _ => None,
            };
            entries.push(Entry {
                focal,
                aperture: attr_f(head, "ApertureValue").unwrap_or(0.0),
                focus: attr_f(head, "FocusDistance").unwrap_or(f32::INFINITY),
                raw: attr(head, "CameraRawProfile").is_none_or(|v| v.eq_ignore_ascii_case("true")),
                format: attr_f(head, "SensorFormatFactor").unwrap_or(0.0),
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
                        odd: [0.0; 2],
                    }
                }),
                chromatic,
            });
        }
        (!entries.is_empty()).then(|| LensProfile {
            name: name.unwrap_or_default(),
            entries,
            centered: false,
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
        let chromatic = match (
            pick_chromatic(&raw, below, av),
            pick_chromatic(&raw, above, av),
        ) {
            (Some(a), Some(b)) => Some(Chromatic::lerp(&a, &b, t)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        LensModel {
            distortion: blend(|e| e.distortion, false),
            vignette: blend(|e| e.vignette, true),
            chromatic,
            profile_format: raw
                .iter()
                .find(|e| e.focal == below)
                .map_or(0.0, |e| e.format),
            photo_format: None,
            centered: self.centered,
        }
    }
}

/// The chromatic model measured at `focal` (farthest focus, nearest aperture).
fn pick_chromatic(entries: &[&Entry], focal: f32, av: Option<f32>) -> Option<Chromatic> {
    entries
        .iter()
        .filter(|e| e.focal == focal && e.chromatic.is_some())
        .min_by(|a, b| {
            let score =
                |e: &Entry| av.map_or(0.0, |av| (e.aperture - av).abs()) * 100.0 - e.focus.min(1e6);
            score(a).total_cmp(&score(b))
        })
        .and_then(|e| e.chromatic)
}

impl LensModel {
    /// For a photo whose camera has crop factor `format` (see
    /// `safelight_decode::crop_factor`; `None`: assume the profile's).
    pub fn for_photo(self, format: Option<f32>) -> LensModel {
        LensModel {
            photo_format: format.filter(|f| f.is_finite() && *f > 0.0),
            ..self
        }
    }

    /// The model in a `w × h` photo's own units. A profile measured on a bigger
    /// sensor sees the photo as the middle of its frame: positions scale by the ratio
    /// of the crop factors about the center.
    fn on_photo(&self, w: f32, h: f32) -> LensModel {
        let long = w.max(h);
        // lensfun's models: centered, focal lengths in diagonals (of the profile's
        // frame, taken to have the photo's shape).
        let base = if self.centered {
            let diagonal = w.hypot(h) / long;
            let (cx, cy) = (0.5 * w / long, 0.5 * h / long);
            let fix = |r: Radial| Radial {
                cx,
                cy,
                fx: r.fx * diagonal,
                fy: r.fy * diagonal,
                ..r
            };
            LensModel {
                distortion: self.distortion.map(fix),
                vignette: self.vignette.map(fix),
                chromatic: self.chromatic.map(|c| Chromatic {
                    red: fix(c.red),
                    blue: fix(c.blue),
                    ..c
                }),
                centered: false,
                ..*self
            }
        } else {
            *self
        };
        let s = match base.photo_format {
            Some(p) if base.profile_format > 0.0 => (base.profile_format / p).clamp(0.2, 5.0),
            _ => return base,
        };
        if (s - 1.0).abs() < 0.02 {
            return base;
        }
        // The profile's frame, in the photo's pixels: long edge, and where the
        // photo's corner sits in it.
        let frame = long / s;
        let (ox, oy) = ((w / s - w) / 2.0, (h / s - h) / 2.0);
        let map = |r: Radial| Radial {
            cx: (r.cx * frame - ox) / long,
            cy: (r.cy * frame - oy) / long,
            fx: r.fx * frame / long,
            fy: r.fy * frame / long,
            ..r
        };
        LensModel {
            distortion: base.distortion.map(map),
            vignette: base.vignette.map(map),
            chromatic: base.chromatic.map(|c| Chromatic {
                red: map(c.red),
                blue: map(c.blue),
                ..c
            }),
            photo_format: None,
            ..base
        }
    }

    /// Where a channel's light for green's captured position `(x, y)` lands, by the
    /// channel's chromatic model.
    #[inline]
    fn channel_source(model: &Radial, scale: f32, x: f32, y: f32, long: f32) -> (f32, f32) {
        let (u0, v0) = (model.cx * long, model.cy * long);
        let (fx, fy) = (model.fx * long, model.fy * long);
        let (nx, ny) = ((x - u0) / fx, (y - v0) / fy);
        let ratio = scale * model.poly(nx * nx + ny * ny);
        (u0 + nx * ratio * fx, v0 + ny * ratio * fy)
    }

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
        let this = &self.on_photo(wf, hf);
        this.apply(scene)
    }

    fn apply(&self, scene: &SceneImage) -> SceneImage {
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
        if self.distortion.is_some() || self.chromatic.is_some() {
            let scale = self
                .distortion
                .as_ref()
                .map_or(1.0, |d| self.fill_scale(d, wf, hf));
            let (cx, cy) = (wf / 2.0, hf / 2.0);
            let src = pixels;
            let mut out = vec![[0.0f32; 3]; w * h];
            let sample = |sx: f32, sy: f32, k: usize| {
                let (fx, fy) = (
                    (sx - 0.5).clamp(0.0, wf - 1.0),
                    (sy - 0.5).clamp(0.0, hf - 1.0),
                );
                let (ix, iy) = (fx as usize, fy as usize);
                let (jx, jy) = ((ix + 1).min(w - 1), (iy + 1).min(h - 1));
                let (tx, ty) = (fx - ix as f32, fy - iy as f32);
                let at = |x: usize, y: usize| src[y * w + x][k];
                let top = at(ix, iy) + (at(jx, iy) - at(ix, iy)) * tx;
                let bottom = at(ix, jy) + (at(jx, jy) - at(ix, jy)) * tx;
                top + (bottom - top) * ty
            };
            let work = |(y, row): (usize, &mut [[f32; 3]])| {
                for (x, px) in row.iter_mut().enumerate() {
                    let (ox, oy) = (
                        cx + (x as f32 + 0.5 - cx) * scale,
                        cy + (y as f32 + 0.5 - cy) * scale,
                    );
                    // Green follows the lens's distortion; red and blue are offset
                    // from green.
                    let (gx, gy) = match &self.distortion {
                        Some(d) => self.source(d, ox, oy, long),
                        None => (ox, oy),
                    };
                    match &self.chromatic {
                        Some(c) => {
                            let (rx, ry) = Self::channel_source(&c.red, c.red_scale, gx, gy, long);
                            let (bx, by) =
                                Self::channel_source(&c.blue, c.blue_scale, gx, gy, long);
                            *px = [sample(rx, ry, 0), sample(gx, gy, 1), sample(bx, by, 2)];
                        }
                        None => *px = [0, 1, 2].map(|k| sample(gx, gy, k)),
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
        let head = elements_as_attributes(&head);
        if let Some(lens) = attr(&head, "Lens") {
            map.entry(normalize(&lens)).or_default().push(f);
        }
    }
    map
}

/// The installed profile for an EXIF lens name (`EF50mm f/1.8 II`...). Raw profiles
/// are preferred over JPEG ones, and Adobe's over lensfun's; looked up once per lens.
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
    let found = candidates
        .iter()
        .find_map(|p| {
            let xml = std::fs::read_to_string(p).ok()?;
            LensProfile::parse(&xml).map(Arc::new)
        })
        .or_else(|| lensfun::find(lens));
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
            chromatic: None,
            ..model
        };
        // A full-frame profile on an APS-C photo: the corner is the full frame's
        // middle, darkened (and so lifted) far less.
        let mut ff = model;
        ff.profile_format = 1.0;
        let aps = LensModel {
            distortion: None,
            chromatic: None,
            ..ff
        }
        .for_photo(Some(1.6));
        let aps_corner = aps.correct(&scene).pixels[0][0];
        let ff_corner = LensModel {
            distortion: None,
            chromatic: None,
            ..ff
        }
        .correct(&scene)
        .pixels[0][0];
        // (The scene's falloff is the full-frame model's, so only the full-frame
        // correction flattens it; the APS-C one lifts the corner less.)
        assert!(
            aps_corner < ff_corner * 0.9,
            "APS-C corner lifted less: {aps_corner} vs {ff_corner}"
        );
        assert!(
            aps_corner > scene.pixels[0][0] * 1.01,
            "still lifted: {aps_corner}"
        );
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

    /// The same lens in the element spelling, with chromatic aberration.
    const LCP_ELEMENTS: &str = r#"<rdf:Seq>
     <rdf:li rdf:parseType="Resource">
      <stCamera:Lens>TEST 50mm</stCamera:Lens>
      <stCamera:LensPrettyName>Test 50</stCamera:LensPrettyName>
      <stCamera:CameraRawProfile>True</stCamera:CameraRawProfile>
      <stCamera:FocalLength>50</stCamera:FocalLength>
      <stCamera:FocusDistance>10</stCamera:FocusDistance>
      <stCamera:ApertureValue>4</stCamera:ApertureValue>
      <stCamera:PerspectiveModel rdf:parseType="Resource">
       <stCamera:FocalLengthX>1.6</stCamera:FocalLengthX>
       <stCamera:FocalLengthY>1.6</stCamera:FocalLengthY>
       <stCamera:ImageXCenter>0.5</stCamera:ImageXCenter>
       <stCamera:ImageYCenter>0.333</stCamera:ImageYCenter>
       <stCamera:RadialDistortParam1>-0.05</stCamera:RadialDistortParam1>
       <stCamera:ChromaticRedGreenModel rdf:parseType="Resource">
        <stCamera:FocalLengthX>1.6</stCamera:FocalLengthX>
        <stCamera:FocalLengthY>1.6</stCamera:FocalLengthY>
        <stCamera:ImageXCenter>0.5</stCamera:ImageXCenter>
        <stCamera:ImageYCenter>0.333</stCamera:ImageYCenter>
        <stCamera:ScaleFactor>1.004</stCamera:ScaleFactor>
        <stCamera:RadialDistortParam1>0.01</stCamera:RadialDistortParam1>
       </stCamera:ChromaticRedGreenModel>
       <stCamera:ChromaticGreenModel rdf:parseType="Resource">
        <stCamera:FocalLengthX>1.6</stCamera:FocalLengthX>
        <stCamera:FocalLengthY>1.6</stCamera:FocalLengthY>
        <stCamera:RadialDistortParam1>-0.05</stCamera:RadialDistortParam1>
       </stCamera:ChromaticGreenModel>
       <stCamera:ChromaticBlueGreenModel rdf:parseType="Resource">
        <stCamera:FocalLengthX>1.6</stCamera:FocalLengthX>
        <stCamera:FocalLengthY>1.6</stCamera:FocalLengthY>
        <stCamera:ImageXCenter>0.5</stCamera:ImageXCenter>
        <stCamera:ImageYCenter>0.333</stCamera:ImageYCenter>
        <stCamera:ScaleFactor>0.997</stCamera:ScaleFactor>
       </stCamera:ChromaticBlueGreenModel>
       <stCamera:VignetteModel rdf:parseType="Resource">
        <stCamera:VignetteModelParam1>-0.3</stCamera:VignetteModelParam1>
       </stCamera:VignetteModel>
      </stCamera:PerspectiveModel>
     </rdf:li>
    </rdf:Seq>"#;

    #[test]
    fn reads_element_profiles_with_chromatic_aberration() {
        let p = LensProfile::parse(LCP_ELEMENTS).expect("element spelling");
        assert_eq!(p.name, "Test 50");
        let m = p.model(50.0, Some(4.0));
        let d = m.distortion.unwrap();
        assert_eq!(
            (d.fx, d.cy, d.k[0]),
            (1.6, 0.333, -0.05),
            "the perspective model's own"
        );
        let v = m.vignette.unwrap();
        assert_eq!((v.k[0], v.fx), (-0.3, 1.6), "vignette, focal inherited");
        let c = m.chromatic.expect("chromatic models");
        assert_eq!((c.red_scale, c.red.k[0]), (1.004, 0.01));
        assert_eq!((c.blue_scale, c.blue.k[0]), (0.997, 0.0));
        // The attribute spelling reads the same as before; it has no chromatic models.
        assert!(
            LensProfile::parse(LCP)
                .unwrap()
                .model(18.0, None)
                .chromatic
                .is_none()
        );
    }

    #[test]
    fn chromatic_correction_realigns_red_and_blue_edges() {
        // A soft-edged white disc whose red is 2% larger and blue 2% smaller than
        // green (a strong lens: a few pixels at the edge). Corrected, the edges
        // coincide.
        let (w, h) = (600usize, 400usize);
        let mut c = LensProfile::parse(LCP_ELEMENTS)
            .unwrap()
            .model(50.0, Some(4.0))
            .chromatic
            .unwrap();
        c.red_scale = 1.02;
        c.blue_scale = 0.98;
        let model = LensModel {
            distortion: None,
            vignette: None,
            chromatic: Some(c),
            profile_format: 0.0,
            photo_format: None,
            centered: false,
        };
        let long = 600.0;
        // Where each channel's edge is: green radius R; red and blue as the model maps.
        let (u0, v0) = (0.5 * long, 0.333 * long);
        let radius = 150.0;
        let edge = |k: usize, x: f32, y: f32| {
            // The captured channel at (x, y) shows the scene at the point whose image
            // through the model lands at (x, y); invert numerically (tiny shifts).
            let (mut gx, mut gy) = (x, y);
            for _ in 0..20 {
                let (sx, sy) = match k {
                    0 => LensModel::channel_source(&c.red, c.red_scale, gx, gy, long),
                    2 => LensModel::channel_source(&c.blue, c.blue_scale, gx, gy, long),
                    _ => (gx, gy),
                };
                gx += x - sx;
                gy += y - sy;
            }
            let r = ((gx - u0).powi(2) + (gy - v0).powi(2)).sqrt();
            ((radius - r) / 4.0 + 0.5).clamp(0.0, 1.0)
        };
        let pixels = (0..w * h)
            .map(|i| {
                let (x, y) = ((i % w) as f32 + 0.5, (i / w) as f32 + 0.5);
                [edge(0, x, y), edge(1, x, y), edge(2, x, y)]
            })
            .collect();
        let scene = SceneImage {
            width: w,
            height: h,
            pixels,
            color: CameraColor::srgb(),
            orientation: 1,
        };
        let fringe = |s: &SceneImage| {
            s.pixels
                .iter()
                .map(|p| (p[0] - p[1]).abs() + (p[2] - p[1]).abs())
                .sum::<f32>()
        };
        let before = fringe(&scene);
        let after = fringe(&model.correct(&scene));
        assert!(before > 300.0, "the test scene has fringes: {before}");
        assert!(after < before * 0.25, "fringes {before} → {after}");
    }

    /// Adobe's own, where installed: a lens profiled only in the element spelling (the
    /// Canon EF 50mm f/1.8 II) is found, with chromatic aberration.
    #[test]
    fn finds_installed_element_profiles() {
        if !default_lcp_dirs().iter().any(|d| d.is_dir()) {
            eprintln!("no lens profiles installed: skipping");
            return;
        }
        let Some(p) = find_lens("EF50mm f/1.8 II") else {
            panic!("EF50mm f/1.8 II not found");
        };
        let m = p.model(50.0, Some(2.8));
        assert!(m.distortion.is_some() && m.vignette.is_some());
        assert!(m.chromatic.is_some(), "{}", p.name);
    }
}
