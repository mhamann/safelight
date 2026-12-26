//! HDR merge: several exposures of one scene → one scene-linear image with the
//! highlights of the darkest and the shadows of the brightest, written as a
//! floating-point linear DNG so it develops like any raw.
//!
//! 1. **Align** each frame to the reference (the middle exposure): a homography from
//!    matched features (as panoramas do; hand-held brackets turn and roll a little),
//!    accepted if it's a small move; otherwise a translation from median threshold
//!    bitmaps (Ward 2003: exposure-invariant, coarse to fine, up to ±64 px).
//! 2. **Measure** each frame's exposure against the reference from the pixels both
//!    expose well (median ratio): no trust in EXIF needed.
//! 3. **Merge** per pixel: each frame's value scaled to the reference's exposure,
//!    weighted away from clipping and from the noise floor, and more for longer
//!    exposures (more light, less noise). Where a frame disagrees with a well-exposed
//!    reference (moving subjects), a grown and softened ghost map leaves it out.
//! 4. **Normalize** so the darkest frame's clip point is 1 (nothing clips), and
//!    record `BaselineExposure` to bring the reference's brightness back.

use std::sync::Arc;

use crate::SceneImage;

#[derive(Debug, thiserror::Error)]
pub enum HdrError {
    #[error("HDR merge needs 2 to 9 photos, got {0}")]
    Count(usize),
    #[error("the photos differ in size ({0})")]
    Size(String),
    #[error("couldn't measure the exposures (the photos may not overlap): {0}")]
    Exposure(String),
    #[error("DNG: {0}")]
    Dng(String),
}

/// The merge result.
pub struct Merged {
    /// Camera RGB, 1.0 = the darkest frame's clip point; the reference's color.
    pub scene: SceneImage,
    /// EV to add (on top of the reference's own baseline) to look like the reference.
    pub baseline_ev: f32,
    /// Which input is the reference (middle exposure).
    pub reference: usize,
    /// Per input: shift applied (pixels, x/y) and exposure relative to the reference
    /// (2 = one stop brighter).
    pub shifts: Vec<[i32; 2]>,
    pub exposures: Vec<f32>,
}

/// Brightness used for alignment and exposure matching: green-weighted camera RGB.
fn luma(p: [f32; 3]) -> f32 {
    0.25 * p[0] + 0.5 * p[1] + 0.25 * p[2]
}

/// Halve an image (2 × 2 means).
fn half(v: &[f32], w: usize, h: usize) -> (Vec<f32>, usize, usize) {
    let (hw, hh) = ((w / 2).max(1), (h / 2).max(1));
    let mut out = vec![0.0; hw * hh];
    for y in 0..hh {
        for x in 0..hw {
            let at =
                |dx: usize, dy: usize| v[((2 * y + dy).min(h - 1)) * w + (2 * x + dx).min(w - 1)];
            out[y * hw + x] = (at(0, 0) + at(1, 0) + at(0, 1) + at(1, 1)) / 4.0;
        }
    }
    (out, hw, hh)
}

/// Median threshold bitmap and exclusion mask (pixels too near the median to trust).
fn mtb(v: &[f32]) -> (Vec<bool>, Vec<bool>) {
    let mut sorted: Vec<f32> = v.to_vec();
    sorted.sort_unstable_by(f32::total_cmp);
    let median = sorted[sorted.len() / 2];
    // Too near the median to trust: relative, so dark frames count too.
    let tol = (median * 0.08).max(1e-4);
    (
        v.iter().map(|x| *x > median).collect(),
        v.iter().map(|x| (x - median).abs() > tol).collect(),
    )
}

/// Translation (pixels) that best lines `img` up with `reference` (both brightness,
/// encoded as √ so a threshold means similar things in shadows and highlights).
fn align(reference: &[f32], img: &[f32], w: usize, h: usize) -> [i32; 2] {
    const LEVELS: usize = 6;
    let mut pyramid = vec![(reference.to_vec(), img.to_vec(), w, h)];
    for _ in 0..LEVELS {
        let (r, i, w, h) = pyramid.last().expect("pyramid");
        if (*w).min(*h) < 64 {
            break;
        }
        let (r2, w2, h2) = half(r, *w, *h);
        let (i2, _, _) = half(i, *w, *h);
        pyramid.push((r2, i2, w2, h2));
    }
    let mut shift = [0i32; 2];
    for (r, i, w, h) in pyramid.iter().rev() {
        shift = [shift[0] * 2, shift[1] * 2];
        let (rb, re) = mtb(r);
        let (ib, ie) = mtb(i);
        let (w, h) = (*w as i32, *h as i32);
        let mut best = (u64::MAX, shift);
        for dy in -1..=1 {
            for dx in -1..=1 {
                let s = [shift[0] + dx, shift[1] + dy];
                let mut errors = 0u64;
                // Sample every other pixel on big levels: plenty for a count.
                let step = if w * h > 1_000_000 { 2 } else { 1 };
                for y in (0..h).step_by(step) {
                    let sy = y + s[1];
                    if sy < 0 || sy >= h {
                        continue;
                    }
                    for x in (0..w).step_by(step) {
                        let sx = x + s[0];
                        if sx < 0 || sx >= w {
                            continue;
                        }
                        let (a, b) = ((y * w + x) as usize, (sy * w + sx) as usize);
                        if re[a] && ie[b] && rb[a] != ib[b] {
                            errors += 1;
                        }
                    }
                }
                if errors < best.0 {
                    best = (errors, s);
                }
            }
        }
        shift = best.1;
    }
    shift
}

/// Merge exposures of one scene (same camera and size). `frames` in any order.
pub fn merge(frames: &[SceneImage]) -> Result<Merged, HdrError> {
    if !(2..=9).contains(&frames.len()) {
        return Err(HdrError::Count(frames.len()));
    }
    let (w, h) = (frames[0].width, frames[0].height);
    if let Some(f) = frames.iter().find(|f| (f.width, f.height) != (w, h)) {
        return Err(HdrError::Size(format!(
            "{}×{} and {}×{}",
            w, h, f.width, f.height
        )));
    }
    // Brightness in each frame's own normalization (1 = its white balance-free
    // clip point).
    let lumas: Vec<Vec<f32>> = frames
        .iter()
        .map(|f| f.pixels.iter().map(|p| luma(*p)).collect())
        .collect();
    // Reference: the middle exposure, by median brightness.
    let mut order: Vec<usize> = (0..frames.len()).collect();
    let median = |v: &[f32]| {
        let mut s: Vec<f32> = v.iter().step_by(97).copied().collect();
        s.sort_unstable_by(f32::total_cmp);
        s[s.len() / 2]
    };
    let medians: Vec<f32> = lumas.iter().map(|l| median(l)).collect();
    order.sort_by(|a, b| medians[*a].total_cmp(&medians[*b]));
    let reference = order[order.len() / 2];

    // Align on √ brightness (downscaled for speed: the shift is scaled back up).
    let scale = (w.max(h) / 1600).max(1);
    let small = |l: &[f32]| -> (Vec<f32>, usize, usize) {
        let mut v: Vec<f32> = l.iter().map(|x| x.max(0.0).sqrt()).collect();
        let (mut sw, mut sh) = (w, h);
        let mut s = 1;
        while s < scale {
            let (v2, w2, h2) = half(&v, sw, sh);
            v = v2;
            sw = w2;
            sh = h2;
            s *= 2;
        }
        (v, sw, sh)
    };
    let (ref_small, sw, sh) = small(&lumas[reference]);
    let mtb_shift = |i: usize| -> [i32; 2] {
        let (img, _, _) = small(&lumas[i]);
        let s = align(&ref_small, &img, sw, sh);
        let k = (w / sw) as i32;
        [s[0] * k, s[1] * k]
    };
    // Per frame: reference pixel → this frame's pixel. Features give a homography
    // (hand-held: turn, roll, a little perspective); it must be a small move, or the
    // bitmaps' translation is used instead.
    type Mat3 = crate::pano::Mat3;
    let translation = |s: [i32; 2]| -> Mat3 {
        [
            [1.0, 0.0, s[0] as f64],
            [0.0, 1.0, s[1] as f64],
            [0.0, 0.0, 1.0],
        ]
    };
    let corners = [
        [0.0, 0.0],
        [w as f64, 0.0],
        [0.0, h as f64],
        [w as f64, h as f64],
    ];
    let center = [w as f64 / 2.0, h as f64 / 2.0];
    let small_move = |g: &Mat3| {
        let limit = 0.1 * w.max(h) as f64;
        corners.iter().all(|c| {
            crate::pano::apply(g, *c)
                .is_some_and(|p| (p[0] - c[0]).abs() < limit && (p[1] - c[1]).abs() < limit)
        })
    };
    let maps: Vec<Mat3> = (0..frames.len())
        .map(|i| {
            if i == reference {
                return translation([0, 0]);
            }
            let g = crate::pano::register(&frames[reference], &frames[i], 2000)
                .and_then(|(h, _)| crate::pano::invert(&h))
                .filter(small_move)
                .unwrap_or_else(|| translation(mtb_shift(i)));
            // Within a hair of a whole-pixel shift everywhere (a tripod): use exactly
            // that, so nothing gets resampled.
            let snapped = crate::pano::apply(&g, center).map(|p| {
                [
                    (p[0] - center[0]).round() as i32,
                    (p[1] - center[1]).round() as i32,
                ]
            });
            match snapped {
                Some(s)
                    if corners.iter().all(|c| {
                        crate::pano::apply(&g, *c).is_some_and(|p| {
                            (p[0] - c[0] - s[0] as f64).abs() < 0.15
                                && (p[1] - c[1] - s[1] as f64).abs() < 0.15
                        })
                    }) =>
                {
                    translation(s)
                }
                _ => g,
            }
        })
        .collect();
    // Reported: how far each frame's center moved.
    let shifts: Vec<[i32; 2]> = maps
        .iter()
        .map(|g| {
            let p = crate::pano::apply(g, center).unwrap_or(center);
            [
                (p[0] - center[0]).round() as i32,
                (p[1] - center[1]).round() as i32,
            ]
        })
        .collect();

    // Value of frame `i` at reference pixel (x, y) (bilinear), if inside it.
    let at = |i: usize, x: usize, y: usize| -> Option<[f32; 3]> {
        let f = &frames[i];
        let p = crate::pano::apply(&maps[i], [x as f64 + 0.5, y as f64 + 0.5])?;
        if p[0] < 0.0 || p[1] < 0.0 || p[0] >= w as f64 || p[1] >= h as f64 {
            return None;
        }
        let (fx, fy) = (
            (p[0] - 0.5).clamp(0.0, (w - 1) as f64),
            (p[1] - 0.5).clamp(0.0, (h - 1) as f64),
        );
        let (x0, y0) = (fx as usize, fy as usize);
        let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
        let (tx, ty) = ((fx - x0 as f64) as f32, (fy - y0 as f64) as f32);
        let px = |x: usize, y: usize| f.pixels[y * w + x];
        let (a, b, c, d) = (px(x0, y0), px(x1, y0), px(x0, y1), px(x1, y1));
        Some([0, 1, 2].map(|k| {
            let top = a[k] + (b[k] - a[k]) * tx;
            let bottom = c[k] + (d[k] - c[k]) * tx;
            top + (bottom - top) * ty
        }))
    };

    // Exposure of each frame relative to the reference: median of reference ÷ frame
    // where both are well exposed.
    let mut exposures = vec![1.0f32; frames.len()];
    for (i, exposure) in exposures.iter_mut().enumerate() {
        if i == reference {
            continue;
        }
        let mut ratios = Vec::new();
        for y in (0..h).step_by(3) {
            for x in (0..w).step_by(3) {
                let (Some(a), Some(b)) = (at(reference, x, y), at(i, x, y)) else {
                    continue;
                };
                let (la, lb) = (luma(a), luma(b));
                let ok = |l: f32, p: [f32; 3]| l > 0.02 && p.iter().all(|v| *v < 0.85);
                if ok(la, a) && ok(lb, b) {
                    ratios.push(lb / la);
                }
            }
        }
        if ratios.len() < 500 {
            return Err(HdrError::Exposure(format!(
                "only {} usable pixels in photo {}",
                ratios.len(),
                i + 1
            )));
        }
        ratios.sort_unstable_by(f32::total_cmp);
        *exposure = ratios[ratios.len() / 2];
    }
    // The darkest frame's clip point, in reference units: where output 1.0 goes.
    let darkest = exposures.iter().copied().fold(f32::INFINITY, f32::min);
    let ceiling = 1.0 / darkest;
    let brightest = (0..frames.len())
        .max_by(|a, b| exposures[*a].total_cmp(&exposures[*b]))
        .unwrap_or(reference);
    let darkest_i = (0..frames.len())
        .min_by(|a, b| exposures[*a].total_cmp(&exposures[*b]))
        .unwrap_or(reference);

    let smooth = |e0: f32, e1: f32, x: f32| {
        let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    // Ghosts: where a frame disagrees with a trustworthy reference (something moved),
    // found on an 8 px grid, grown and softened, so a moving subject comes from the
    // reference alone without speckle at its edges.
    const GRID: usize = 8;
    let (gw, gh) = (w.div_ceil(GRID), h.div_ceil(GRID));
    let trusted = |p: [f32; 3]| luma(p) > 0.02 && p.iter().all(|v| *v < 0.85);
    let ghosts: Vec<Vec<f32>> = (0..frames.len())
        .map(|i| {
            let mut g = vec![0.0f32; gw * gh];
            if i == reference {
                return g;
            }
            for cy in 0..gh {
                for cx in 0..gw {
                    let (mut r, mut f, mut n) = (0.0f32, 0.0f32, 0);
                    for (dx, dy) in [(2, 2), (6, 2), (2, 6), (6, 6)] {
                        let (x, y) = ((cx * GRID + dx).min(w - 1), (cy * GRID + dy).min(h - 1));
                        if let (Some(a), Some(b)) = (at(reference, x, y), at(i, x, y))
                            && trusted(a)
                            && trusted(b)
                        {
                            r += luma(a);
                            f += luma(b) / exposures[i];
                            n += 1;
                        }
                    }
                    if n > 0 {
                        g[cy * gw + cx] = smooth(0.35, 0.7, (f / r).log2().abs());
                    }
                }
            }
            // Grow (max over ±2 cells), then soften (mean over ±2 cells).
            let grow: Vec<f32> = (0..gw * gh)
                .map(|k| {
                    let (cx, cy) = ((k % gw) as i32, (k / gw) as i32);
                    let mut m = 0.0f32;
                    for dy in -2..=2 {
                        for dx in -2..=2 {
                            let (x, y) = (cx + dx, cy + dy);
                            if x >= 0 && y >= 0 && (x as usize) < gw && (y as usize) < gh {
                                m = m.max(g[y as usize * gw + x as usize]);
                            }
                        }
                    }
                    m
                })
                .collect();
            crate::local::box_filter(&grow, gw, gh, 2)
        })
        .collect();
    let ghost_at = |i: usize, x: usize, y: usize| -> f32 {
        let g = &ghosts[i];
        let fx = ((x as f32 + 0.5) / GRID as f32 - 0.5).clamp(0.0, (gw - 1) as f32);
        let fy = ((y as f32 + 0.5) / GRID as f32 - 0.5).clamp(0.0, (gh - 1) as f32);
        let (x0, y0) = (fx as usize, fy as usize);
        let (x1, y1) = ((x0 + 1).min(gw - 1), (y0 + 1).min(gh - 1));
        let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
        let top = g[y0 * gw + x0] + (g[y0 * gw + x1] - g[y0 * gw + x0]) * tx;
        let bottom = g[y1 * gw + x0] + (g[y1 * gw + x1] - g[y1 * gw + x0]) * tx;
        top + (bottom - top) * ty
    };
    let merge_px = |x: usize, y: usize| -> [f32; 3] {
        let reference_px = at(reference, x, y).unwrap_or([0.0; 3]);
        let mut acc = [0.0f32; 3];
        let mut total = 0.0f32;
        for (i, &exposure) in exposures.iter().enumerate() {
            let Some(p) = at(i, x, y) else { continue };
            let max = p[0].max(p[1]).max(p[2]);
            let l = luma(p);
            // Away from clipping and from the noise floor; more light, more weight.
            let mut weight = (1.0 - smooth(0.85, 0.97, max)) * smooth(0.001, 0.02, l) * exposure;
            if i != reference && weight > 0.0 {
                weight *= 1.0 - ghost_at(i, x, y);
            }
            if weight > 0.0 {
                (0..3).for_each(|k| acc[k] += weight * p[k] / exposure);
                total += weight;
            }
        }
        let radiance = if total > 1e-6 {
            acc.map(|v| v / total)
        } else {
            // Nothing usable: clipped everywhere (take the darkest) or black (the
            // brightest).
            let i = if luma(reference_px) > 0.5 {
                darkest_i
            } else {
                brightest
            };
            at(i, x, y)
                .or(at(reference, x, y))
                .unwrap_or([0.0; 3])
                .map(|v| v / exposures[i])
        };
        radiance.map(|v| (v / ceiling).clamp(0.0, 1.0))
    };

    let mut pixels = vec![[0.0f32; 3]; w * h];
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        pixels.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            row.iter_mut()
                .enumerate()
                .for_each(|(x, p)| *p = merge_px(x, y))
        });
    }
    #[cfg(not(feature = "parallel"))]
    for y in 0..h {
        for x in 0..w {
            pixels[y * w + x] = merge_px(x, y);
        }
    }
    let r = &frames[reference];
    let mut color = r.color.clone();
    let baseline_ev = ceiling.log2();
    color.baseline_exposure += baseline_ev;
    Ok(Merged {
        scene: SceneImage {
            width: w,
            height: h,
            pixels,
            color,
            orientation: r.orientation,
        },
        baseline_ev,
        reference,
        shifts,
        exposures,
    })
}

/// Write a merge as a linear DNG (16-bit lossless), with the reference raw's camera,
/// color matrices, white balance and metadata (capture time, exposure...).
/// `preview` is embedded for other apps.
pub fn write_dng(
    reference_raw: Arc<Vec<u8>>,
    merged: &Merged,
    preview: Option<&image::DynamicImage>,
) -> Result<Vec<u8>, HdrError> {
    write_dng_with(reference_raw, merged, preview, true)
}

/// [`write_dng`], choosing 16-bit lossless (`compact`) or 32-bit float samples.
pub fn write_dng_with(
    reference_raw: Arc<Vec<u8>>,
    merged: &Merged,
    preview: Option<&image::DynamicImage>,
    compact: bool,
) -> Result<Vec<u8>, HdrError> {
    write_linear_dng(
        reference_raw,
        &merged.scene,
        &LinearDng {
            preview,
            compact,
            software: "Safelight HDR merge",
            ..Default::default()
        },
    )
    .map_err(HdrError::Dng)
}

/// How to write a linear DNG ([`write_linear_dng`]).
#[derive(Default)]
pub struct LinearDng<'a> {
    pub preview: Option<&'a image::DynamicImage>,
    /// 16-bit lossless (else 32-bit float, uncompressed).
    pub compact: bool,
    /// The image is upright already (orientation 1), whatever the reference's was.
    pub upright: bool,
    /// Default crop `(x, y, w, h)`: what readers show (the rest stays in the file).
    pub crop: Option<(usize, usize, usize, usize)>,
    pub software: &'a str,
}

/// A scene-linear image (camera RGB of the reference raw's camera, 0–1, its
/// exposure recorded) as a linear DNG carrying the reference raw's
/// camera, color matrices, white balance and metadata.
pub fn write_linear_dng(
    reference_raw: Arc<Vec<u8>>,
    s: &SceneImage,
    opts: &LinearDng,
) -> Result<Vec<u8>, String> {
    use rawler::RawImageData;
    use rawler::decoders::{RawDecodeParams, RawPhotometricInterpretation, WhiteLevel};
    use rawler::dng::writer::DngWriter;
    use rawler::dng::{CropMode, DNG_VERSION_V1_4, DngCompression, DngPhotometricConversion};
    use rawler::formats::tiff::SRational;
    use rawler::imgop::xyz::Illuminant;
    use rawler::rawsource::RawSource;
    use rawler::tags::{DngTag, ExifTag, TiffCommonTag};
    let src = RawSource::new_from_shared_vec(reference_raw);
    let decoder = rawler::get_decoder(&src).map_err(|e| e.to_string())?;
    let params = RawDecodeParams::default();
    let mut raw = decoder
        .raw_image(&src, &params, true)
        .map_err(|e| e.to_string())?;
    let metadata = decoder
        .raw_metadata(&src, &params)
        .map_err(|e| e.to_string())?;
    raw.width = s.width;
    raw.height = s.height;
    raw.cpp = 3;
    raw.bps = 32;
    raw.active_area = None;
    raw.crop_area = opts.crop.map(|(x, y, w, h)| {
        use rawler::imgop::{Dim2, Point, Rect};
        Rect::new(Point::new(x, y), Dim2::new(w, h))
    });
    if opts.upright {
        raw.orientation = rawler::Orientation::Normal;
    }
    raw.blackareas.clear();
    raw.whitelevel = WhiteLevel::new([1, 1, 1]);
    raw.blacklevel = rawler::decoders::BlackLevel::zero(1, 1, 3);
    raw.photometric = RawPhotometricInterpretation::LinearRaw;
    raw.data = RawImageData::Float(s.pixels.iter().flatten().copied().collect());
    // Keep at least one color matrix (a camera rawler doesn't know has none).
    if raw.color_matrix.is_empty() {
        let m = s.color.xyz_to_cam;
        raw.color_matrix
            .insert(Illuminant::D65, m.iter().flatten().copied().collect());
    }

    let mut out = std::io::Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut out, DNG_VERSION_V1_4).map_err(|e| e.to_string())?;
    {
        let mut sub = dng.subframe(0);
        sub.raw_image(
            &raw,
            if opts.crop.is_some() {
                CropMode::Best
            } else {
                CropMode::None
            },
            if opts.compact {
                DngCompression::Lossless
            } else {
                DngCompression::Uncompressed
            },
            DngPhotometricConversion::Original,
            1,
        )
        .map_err(|e| e.to_string())?;
        sub.finalize().map_err(|e| e.to_string())?;
    }
    if let Some(p) = opts.preview {
        let mut sub = dng.subframe(1);
        sub.preview(p, 0.85).map_err(|e| e.to_string())?;
        sub.finalize().map_err(|e| e.to_string())?;
        dng.thumbnail(p).map_err(|e| e.to_string())?;
    }
    dng.load_base_tags(&raw).map_err(|e| e.to_string())?;
    dng.load_metadata(&metadata).map_err(|e| e.to_string())?;
    if opts.upright || !dng.root_ifd().contains(ExifTag::Orientation) {
        dng.root_ifd_mut()
            .add_tag(ExifTag::Orientation, raw.orientation.to_u16());
    }
    // (With the tag, readers don't look the camera up.)
    let baseline = s.color.baseline_exposure + s.color.model_exposure;
    dng.root_ifd_mut().add_tag(
        DngTag::BaselineExposure,
        SRational::new((baseline * 1000.0).round() as i32, 1000),
    );
    dng.root_ifd_mut()
        .add_tag(TiffCommonTag::Software, opts.software);
    dng.close().map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scene with a bright window and dark corners, as camera RGB radiance.
    fn radiance(w: usize, h: usize) -> Vec<[f32; 3]> {
        (0..w * h)
            .map(|i| {
                let (x, y) = ((i % w) as f32 / w as f32, (i / w) as f32 / h as f32);
                // Blocky texture (an 8 px pseudo-random pattern) over a gradient.
                let (bx, by) = ((i % w) / 8, (i / w) / 8);
                let n = ((bx * 7919 + by * 104_729) % 97) as f32 / 97.0;
                let base = 0.02 + 0.2 * x * y + 0.15 * n;
                let window = if (0.6..0.85).contains(&x) && (0.15..0.4).contains(&y) {
                    6.0
                } else {
                    0.0
                };
                [base + window, (base + window) * 0.9, (base + window) * 0.8]
            })
            .collect()
    }

    fn frame(rad: &[[f32; 3]], w: usize, h: usize, exposure: f32, shift: [i32; 2]) -> SceneImage {
        let mut img = SceneImage::from_srgb8(w, h, &vec![0u8; w * h * 3], 1);
        for y in 0..h {
            for x in 0..w {
                // This frame sees the scene moved by −shift: the merge undoes it.
                let sx = (x as i32 - shift[0]).clamp(0, w as i32 - 1) as usize;
                let sy = (y as i32 - shift[1]).clamp(0, h as i32 - 1) as usize;
                img.pixels[y * w + x] = rad[sy * w + sx].map(|v| (v * exposure).min(1.0));
            }
        }
        img
    }

    #[test]
    fn merges_brackets_into_unclipped_radiance() {
        let (w, h) = (320, 240);
        let rad = radiance(w, h);
        let frames = vec![
            frame(&rad, w, h, 0.125, [3, -2]),
            frame(&rad, w, h, 0.5, [0, 0]),
            frame(&rad, w, h, 2.0, [-4, 1]),
        ];
        let m = merge(&frames).unwrap();
        assert_eq!(m.reference, 1);
        assert_eq!(m.shifts[0], [3, -2]);
        assert_eq!(m.shifts[2], [-4, 1]);
        assert!((m.exposures[0] - 0.25).abs() < 0.01, "{:?}", m.exposures);
        assert!((m.exposures[2] - 4.0).abs() < 0.05, "{:?}", m.exposures);
        // Output is radiance × reference exposure ÷ ceiling (= 1 / 0.25), and the
        // window, clipped in the reference, keeps its detail.
        assert!((m.baseline_ev - 2.0).abs() < 0.05, "{}", m.baseline_ev);
        let expect = |x: usize, y: usize| rad[y * w + x][1] * 0.5 / 4.0;
        for (x, y) in [(230, 60), (40, 200), (160, 120), (300, 230)] {
            let got = m.scene.pixels[y * w + x][1];
            let e = expect(x, y);
            assert!(
                (got - e).abs() < 0.02 * e.max(0.01),
                "({x}, {y}): {got} vs {e}"
            );
        }
        assert!(m.scene.pixels.iter().flatten().all(|v| *v <= 1.0));
    }

    /// A frame seeing the scene turned by `angle` (degrees, about the center) and
    /// moved by `shift`, with an optional dark blob (something that moved).
    fn turned(
        rad: &[[f32; 3]],
        w: usize,
        h: usize,
        exposure: f32,
        angle: f32,
        shift: [f32; 2],
        blob: Option<[f32; 2]>,
    ) -> SceneImage {
        let mut img = SceneImage::from_srgb8(w, h, &vec![0u8; w * h * 3], 1);
        let (s, c) = angle.to_radians().sin_cos();
        let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
        for y in 0..h {
            for x in 0..w {
                let (dx, dy) = (
                    x as f32 + 0.5 - cx - shift[0],
                    y as f32 + 0.5 - cy - shift[1],
                );
                let (sx, sy) = (cx + c * dx + s * dy, cy - s * dx + c * dy);
                let (ix, iy) = (
                    (sx.max(0.0) as usize).min(w - 1),
                    (sy.max(0.0) as usize).min(h - 1),
                );
                let mut v = rad[iy * w + ix];
                if let Some(b) = blob
                    && ((x as f32 - b[0]).powi(2) + (y as f32 - b[1]).powi(2)).sqrt() < 25.0
                {
                    v = [0.03, 0.03, 0.03];
                }
                img.pixels[y * w + x] = v.map(|v| (v * exposure).min(1.0));
            }
        }
        img
    }

    #[test]
    fn aligns_turned_brackets_and_leaves_out_moving_things() {
        let (w, h) = (480, 360);
        let rad = radiance(w, h);
        let frames = vec![
            turned(&rad, w, h, 0.125, 1.5, [3.0, -2.0], None),
            turned(&rad, w, h, 0.5, 0.0, [0.0, 0.0], None),
            // Something dark passed through the bright frame, mid-tones.
            turned(&rad, w, h, 2.0, -1.2, [-4.0, 2.0], Some([120.0, 250.0])),
        ];
        let m = merge(&frames).unwrap();
        assert_eq!(m.reference, 1);
        let ref_at = |x: usize, y: usize| rad[y * w + x][1] * 0.5 / 4.0;
        // Away from the edges (turned frames don't cover the corners), the merge is
        // the scene, including where the blob was.
        let mut worst = 0.0f32;
        for (x, y) in [
            (120, 250),
            (110, 240),
            (240, 180),
            (330, 100),
            (360, 290),
            (80, 90),
        ] {
            let got = m.scene.pixels[y * w + x][1];
            let e = ref_at(x, y);
            worst = worst.max((got - e).abs() / e.max(0.01));
        }
        assert!(worst < 0.05, "worst relative error {worst}");
        // Sharp, not doubled: the blocky texture keeps its contrast.
        let row: Vec<f32> = (100..380).map(|x| m.scene.pixels[180 * w + x][1]).collect();
        let truth: Vec<f32> = (100..380).map(|x| ref_at(x, 180)).collect();
        let spread = |v: &[f32]| {
            let mean = v.iter().sum::<f32>() / v.len() as f32;
            (v.iter().map(|x| (x - mean).powi(2)).sum::<f32>() / v.len() as f32).sqrt()
        };
        assert!(
            spread(&row) > 0.9 * spread(&truth),
            "{} vs {}",
            spread(&row),
            spread(&truth)
        );
    }

    #[test]
    fn refuses_mismatched_inputs() {
        let a = SceneImage::from_srgb8(8, 8, &[0u8; 8 * 8 * 3], 1);
        let b = SceneImage::from_srgb8(8, 6, &[0u8; 8 * 6 * 3], 1);
        assert!(matches!(
            merge(std::slice::from_ref(&a)),
            Err(HdrError::Count(1))
        ));
        assert!(matches!(merge(&[a, b]), Err(HdrError::Size(_))));
    }
}
