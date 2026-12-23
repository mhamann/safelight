//! Local tone mapping for Highlights and Shadows (process version 2).
//!
//! Process version 1 moved bands of the global tone curve, so pulling Highlights down
//! flattened every bright pixel, including the detail inside a bright sky. Version 2
//! adjusts by *neighborhood* brightness instead: each pixel is scaled by a gain chosen
//! from a smooth, edge-aware "base layer" of the image's log luminance, so a bright
//! region gets darker as a whole while the texture within it stays intact (the classic
//! base/detail split of Durand & Dorsey, with a guided filter for the base).
//!
//! The base layer is the *fast guided filter* (He & Sun 2015): a self-guided filter
//! runs on a small copy of the image (long edge [`GUIDE_EDGE`]), and its per-pixel
//! linear coefficients `(a, b)` are upsampled and applied to each full-resolution
//! pixel's own log luminance, `base = a·log₂Y + b`. Edges stay sharp at any output size,
//! and the expensive part costs the same for a 2560 px proxy and a 60 MP raw. Renderers
//! (CPU here, the GPU shader in the browser) only need the [`ToneGuide`] coefficients,
//! a bilinear lookup and a few flops per pixel.
//!
//! The guide is a property of the scene, not of the edit: its luminance uses the
//! camera's as-shot white balance and no exposure (exposure is a constant offset in
//! log space, added per render), so moving sliders never recomputes it.

use crate::color;
use crate::develop::{CameraColor, SceneImage};

/// Long edge of the image the guided filter runs on.
pub const GUIDE_EDGE: usize = 256;
/// Box radius of the guided filter, in guide pixels (a window ~1/10 of the long edge).
const RADIUS: usize = 12;
/// Guided-filter regularization in (log₂ luminance)²: steps much bigger than
/// √EPS ≈ 0.4 EV count as edges and are kept; texture below it is smoothed away.
const EPS: f32 = 0.16;
/// Darkest luminance considered (log₂), so black pixels don't reach −∞.
const FLOOR_LOG2: f32 = -20.0;

/// Low-resolution guided-filter coefficients for one image.
#[derive(Debug, Clone, PartialEq)]
pub struct ToneGuide {
    pub width: usize,
    pub height: usize,
    /// Row-major `(a, b, ha, hb)`: base log₂ luminance = `a · log₂Y + b`, and haze
    /// transmission (for dehaze) = `ha · Y + hb` (linear guide luminance).
    pub coeffs: Vec<[f32; 4]>,
    /// The haze's color in camera RGB (dark-channel prior's atmospheric light).
    pub atmosphere: [f32; 3],
}

/// Dehaze: the dark channel's neighborhood (guide pixels) and how much haze it
/// assumes even the clearest pixel has.
const DARK_RADIUS: usize = 6;
const HAZE_OMEGA: f32 = 0.95;
/// Guided-filter regularization for the transmission map (luminance relative to the
/// haze's).
const HAZE_EPS: f32 = 0.01;

/// Camera RGB → the guide's luminance: Rec.2020 Y after the as-shot white balance
/// (normalized like the render's, smallest multiplier 1), without exposure.
pub fn guide_luma(color: &CameraColor) -> [f32; 3] {
    let wb = color.as_shot;
    let min = wb
        .iter()
        .copied()
        .filter(|v| *v > 0.0 && v.is_finite())
        .fold(f32::INFINITY, f32::min);
    let wb = if min.is_finite() {
        wb.map(|v| v / min)
    } else {
        [1.0; 3]
    };
    let to_working = color::camera_to_space(&color.xyz_to_cam, &color::REC2020_TO_XYZ)
        .unwrap_or(color::IDENTITY);
    let y = color::REC2020_TO_XYZ[1];
    let mut out = [0.0; 3];
    for (j, o) in out.iter_mut().enumerate() {
        // Y = y · M · diag(wb) · cam
        *o = (0..3).map(|i| y[i] * to_working[i][j]).sum::<f32>() * wb[j];
    }
    out
}

/// log₂ of the guide luminance of one camera pixel.
#[inline]
pub fn log_luma(luma: [f32; 3], cam: [f32; 3]) -> f32 {
    let y = luma[0] * cam[0] + luma[1] * cam[1] + luma[2] * cam[2];
    if y > 0.0 {
        y.log2().max(FLOOR_LOG2)
    } else {
        FLOOR_LOG2
    }
}

impl ToneGuide {
    pub fn compute(scene: &SceneImage) -> ToneGuide {
        Self::from_pixels(
            scene.width,
            scene.height,
            &scene.color,
            scene.pixels.iter().copied(),
        )
    }

    /// From row-major camera RGB pixels without materializing a [`SceneImage`] (e.g.
    /// straight from a proxy's half floats).
    pub fn from_pixels(
        w0: usize,
        h0: usize,
        color: &CameraColor,
        pixels: impl Iterator<Item = [f32; 3]>,
    ) -> ToneGuide {
        let luma = guide_luma(color);
        let long = w0.max(h0).max(1);
        let scale = (GUIDE_EDGE as f64 / long as f64).min(1.0);
        let (w, h) = (
            ((w0 as f64 * scale).round() as usize).max(1),
            ((h0 as f64 * scale).round() as usize).max(1),
        );
        // Average camera RGB over each guide pixel's area.
        let rgb: Vec<[f32; 3]> = pixels.map(|p| p.map(|c| c.max(0.0))).collect();
        let small = crate::develop::area_resample(&rgb, w0, h0, w, h);
        let y: Vec<f32> = small
            .iter()
            .map(|p| luma[0] * p[0] + luma[1] * p[1] + luma[2] * p[2])
            .collect();
        let log_y: Vec<f32> = y
            .iter()
            .map(|v| {
                if *v > 0.0 {
                    v.log2().max(FLOOR_LOG2)
                } else {
                    FLOOR_LOG2
                }
            })
            .collect();
        let tone = guided_coefficients(&log_y, w, h, RADIUS, EPS);
        let (atmosphere, haze) = haze_coefficients(&small, &y, luma, w, h);
        ToneGuide {
            width: w,
            height: h,
            coeffs: tone
                .into_iter()
                .zip(haze)
                .map(|(t, hz)| [t[0], t[1], hz[0], hz[1]])
                .collect(),
            atmosphere,
        }
    }

    /// Bilinear lookup at guide pixel coordinates (pixel centers at `n + 0.5` map to
    /// `n`), clamped at the borders. The GPU shader does exactly this.
    #[inline]
    pub fn sample(&self, gx: f32, gy: f32) -> [f32; 4] {
        let (w, h) = (self.width, self.height);
        let x = gx.clamp(0.0, (w - 1) as f32);
        let y = gy.clamp(0.0, (h - 1) as f32);
        let (x0, y0) = (x as usize, y as usize);
        let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
        let (tx, ty) = (x - x0 as f32, y - y0 as f32);
        let at = |x: usize, y: usize| self.coeffs[y * w + x];
        let lerp = |a: [f32; 4], b: [f32; 4], t: f32| -> [f32; 4] {
            std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t)
        };
        lerp(
            lerp(at(x0, y0), at(x1, y0), tx),
            lerp(at(x0, y1), at(x1, y1), tx),
            ty,
        )
    }

    /// How pixel `(x, y)` of a `width × height` render maps into this guide, when the
    /// render shows `rect` (`[x0, y0, x1, y1]` in fractions of the image the guide was
    /// computed from; `[0, 0, 1, 1]` for the whole image): guide coordinate =
    /// `(x + 0.5) · scale + offset`, per axis.
    pub fn map(&self, width: usize, height: usize, rect: [f32; 4]) -> GuideMap {
        let (gw, gh) = (self.width as f32, self.height as f32);
        GuideMap {
            scale: [
                (rect[2] - rect[0]) * gw / width.max(1) as f32,
                (rect[3] - rect[1]) * gh / height.max(1) as f32,
            ],
            offset: [rect[0] * gw - 0.5, rect[1] * gh - 0.5],
            atmosphere: self.atmosphere,
        }
    }
}

/// See [`ToneGuide::map`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GuideMap {
    pub scale: [f32; 2],
    pub offset: [f32; 2],
    /// The guide's haze color (camera RGB), for dehaze.
    pub atmosphere: [f32; 3],
}

impl GuideMap {
    #[inline]
    pub fn at(&self, x: usize, y: usize) -> (f32, f32) {
        (
            (x as f32 + 0.5) * self.scale[0] + self.offset[0],
            (y as f32 + 0.5) * self.scale[1] + self.offset[1],
        )
    }
}

/// Dark-channel-prior haze (He et al. 2009) at guide resolution: the atmospheric light
/// (camera RGB) and guided-filter coefficients of the transmission map against linear
/// guide luminance, so a full-resolution pixel's transmission is `ha · Y + hb`.
fn haze_coefficients(
    rgb: &[[f32; 3]],
    y: &[f32],
    luma: [f32; 3],
    w: usize,
    h: usize,
) -> ([f32; 3], Vec<[f32; 2]>) {
    let n = w * h;
    let dark_raw: Vec<f32> = min_filter(
        &rgb.iter()
            .map(|p| p[0].min(p[1]).min(p[2]))
            .collect::<Vec<_>>(),
        w,
        h,
        DARK_RADIUS,
    );
    // Atmospheric light: the mean color of the haziest 0.1% (highest dark channel).
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| dark_raw[b].total_cmp(&dark_raw[a]));
    let top = (n / 1000).max(1);
    let mut a = [0.0f32; 3];
    for &i in &order[..top] {
        for c in 0..3 {
            a[c] += rgb[i][c] / top as f32;
        }
    }
    let a = a.map(|c| c.max(1e-4));
    let dark = min_filter(
        &rgb.iter()
            .map(|p| (p[0] / a[0]).min(p[1] / a[1]).min(p[2] / a[2]))
            .collect::<Vec<_>>(),
        w,
        h,
        DARK_RADIUS,
    );
    let t: Vec<f32> = dark
        .iter()
        .map(|d| (1.0 - HAZE_OMEGA * d).clamp(0.0, 1.0))
        .collect();
    // Refine with luminance relative to the haze's, then fold that scale into `a`.
    let y_a = (luma[0] * a[0] + luma[1] * a[1] + luma[2] * a[2]).max(1e-6);
    let guide: Vec<f32> = y.iter().map(|v| v / y_a).collect();
    let coeffs = guided_filter(&guide, &t, w, h, RADIUS, HAZE_EPS)
        .into_iter()
        .map(|[ca, cb]| [ca / y_a, cb])
        .collect();
    (a, coeffs)
}

/// Minimum over the `(2r+1)²` window (separable).
fn min_filter(v: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let mut rows = vec![0.0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let (x0, x1) = (x.saturating_sub(r), (x + r + 1).min(w));
            rows[y * w + x] = v[y * w + x0..y * w + x1]
                .iter()
                .copied()
                .fold(f32::INFINITY, f32::min);
        }
    }
    let mut out = vec![0.0f32; w * h];
    for y in 0..h {
        let (y0, y1) = (y.saturating_sub(r), (y + r + 1).min(h));
        for x in 0..w {
            out[y * w + x] = (y0..y1)
                .map(|yy| rows[yy * w + x])
                .fold(f32::INFINITY, f32::min);
        }
    }
    out
}

/// Guided filter of `p` by guide `i` (He et al. 2010): per-pixel `(a, b)` with
/// `q = a · I + b`, box-averaged.
pub fn guided_filter(
    i: &[f32],
    p: &[f32],
    w: usize,
    h: usize,
    r: usize,
    eps: f32,
) -> Vec<[f32; 2]> {
    let ip: Vec<f32> = i.iter().zip(p).map(|(a, b)| a * b).collect();
    let ii: Vec<f32> = i.iter().map(|v| v * v).collect();
    let (mean_i, mean_p) = (box_filter(i, w, h, r), box_filter(p, w, h, r));
    let (mean_ip, mean_ii) = (box_filter(&ip, w, h, r), box_filter(&ii, w, h, r));
    let (mut a, mut b) = (vec![0.0f32; w * h], vec![0.0f32; w * h]);
    for k in 0..w * h {
        let cov = mean_ip[k] - mean_i[k] * mean_p[k];
        let var = (mean_ii[k] - mean_i[k] * mean_i[k]).max(0.0);
        a[k] = cov / (var + eps);
        b[k] = mean_p[k] - a[k] * mean_i[k];
    }
    let (a, b) = (box_filter(&a, w, h, r), box_filter(&b, w, h, r));
    a.into_iter().zip(b).map(|(a, b)| [a, b]).collect()
}

/// Self-guided filter coefficients (He et al. 2010, eqs. 5–6), with the coefficients
/// themselves box-averaged as in the paper.
fn guided_coefficients(i: &[f32], w: usize, h: usize, r: usize, eps: f32) -> Vec<[f32; 2]> {
    let ii: Vec<f32> = i.iter().map(|v| v * v).collect();
    let mean_i = box_filter(i, w, h, r);
    let mean_ii = box_filter(&ii, w, h, r);
    let (mut a, mut b) = (vec![0.0f32; w * h], vec![0.0f32; w * h]);
    for k in 0..w * h {
        let var = (mean_ii[k] - mean_i[k] * mean_i[k]).max(0.0);
        a[k] = var / (var + eps);
        b[k] = mean_i[k] - a[k] * mean_i[k];
    }
    let (a, b) = (box_filter(&a, w, h, r), box_filter(&b, w, h, r));
    a.into_iter().zip(b).map(|(a, b)| [a, b]).collect()
}

/// Mean over the `(2r+1)²` window around each pixel, shrunk at the borders (summed-area
/// table in f64, so long sums don't lose precision).
pub fn box_filter(v: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let stride = w + 1;
    let mut sat = vec![0.0f64; stride * (h + 1)];
    for y in 0..h {
        let mut row = 0.0f64;
        for x in 0..w {
            row += v[y * w + x] as f64;
            sat[(y + 1) * stride + x + 1] = sat[y * stride + x + 1] + row;
        }
    }
    let mut out = vec![0.0f32; w * h];
    for y in 0..h {
        let (y0, y1) = (y.saturating_sub(r), (y + r + 1).min(h));
        for x in 0..w {
            let (x0, x1) = (x.saturating_sub(r), (x + r + 1).min(w));
            let sum = sat[y1 * stride + x1] - sat[y0 * stride + x1] - sat[y1 * stride + x0]
                + sat[y0 * stride + x0];
            out[y * w + x] = (sum / ((x1 - x0) * (y1 - y0)) as f64) as f32;
        }
    }
    out
}

/// Hermite step from 0 at `e0` to 1 at `e1` (WGSL's `smoothstep`).
#[inline]
pub fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// How much of the Shadows adjustment a neighborhood of display brightness `t` (0–1,
/// encoded) gets: all of it in deep shadows, fading out through the mid-tones.
#[inline]
pub fn shadow_weight(t: f32) -> f32 {
    1.0 - smoothstep(0.05, 0.6, t)
}

/// How much of the Highlights adjustment a neighborhood gets: none below the
/// mid-tones, all of it near white.
#[inline]
pub fn highlight_weight(t: f32) -> f32 {
    smoothstep(0.4, 0.95, t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_filter_averages_and_handles_borders() {
        let v: Vec<f32> = (0..20).map(|i| i as f32).collect(); // 5 × 4
        let out = box_filter(&v, 5, 4, 1);
        // Interior pixel (2, 1): mean of rows 0–2, cols 1–3.
        let expect = [1., 2., 3., 6., 7., 8., 11., 12., 13.].iter().sum::<f32>() / 9.0;
        assert!((out[7] - expect).abs() < 1e-5);
        // Corner (0, 0): mean of the 2 × 2 block.
        assert!((out[0] - (0. + 1. + 5. + 6.) / 4.0).abs() < 1e-5);
        // Constant in, constant out.
        let c = box_filter(&[3.5; 20], 5, 4, 2);
        assert!(c.iter().all(|v| (v - 3.5).abs() < 1e-6));
    }

    #[test]
    fn guided_filter_keeps_edges_and_smooths_texture() {
        let (w, h) = (64, 32);
        // Left half 2 EV darker than the right, plus fine ±0.1 EV texture.
        let i: Vec<f32> = (0..w * h)
            .map(|k| {
                let (x, y) = (k % w, k / w);
                let step = if x < w / 2 { -2.0 } else { 0.0 };
                step + if (x + y) % 2 == 0 { 0.1 } else { -0.1 }
            })
            .collect();
        let c = guided_coefficients(&i, w, h, 4, EPS);
        let base = |x: usize, y: usize| c[y * w + x][0] * i[y * w + x] + c[y * w + x][1];
        // Far from the edge the texture is (mostly) smoothed out of the base...
        let (a, b) = (base(8, 10), base(9, 10));
        assert!((a - b).abs() < 0.07, "texture leaks: {a} vs {b}");
        assert!((a + 2.0).abs() < 0.1 && (base(50, 10)).abs() < 0.1);
        // ...while the 2 EV step stays a step (not a ramp) right at the edge.
        let jump = base(w / 2, 10) - base(w / 2 - 1, 10);
        assert!(jump > 1.0, "edge blurred: jump {jump}");
    }

    #[test]
    fn guide_of_a_flat_image_is_flat_and_maps_rects() {
        let color = CameraColor::srgb();
        let scene = SceneImage {
            width: 600,
            height: 400,
            pixels: vec![[0.18; 3]; 600 * 400],
            color,
            orientation: 1,
        };
        let g = ToneGuide::compute(&scene);
        assert_eq!((g.width, g.height), (GUIDE_EDGE, 171));
        let luma = guide_luma(&scene.color);
        let l = log_luma(luma, [0.18; 3]);
        let [a, b, _, _] = g.sample(100.3, 50.7);
        assert!(
            (a * l + b - l).abs() < 1e-3,
            "flat base should equal the input"
        );
        // Whole image: pixel centers spread across the guide.
        let m = g.map(600, 400, [0.0, 0.0, 1.0, 1.0]);
        let (x, y) = m.at(0, 0);
        assert!((x - (0.5 * 256.0 / 600.0 - 0.5)).abs() < 1e-5 && y < 0.0);
        // The right half of the image at 300 px wide: pixel 0 lands mid-guide.
        let m = g.map(300, 400, [0.5, 0.0, 1.0, 1.0]);
        let (x, _) = m.at(0, 0);
        assert!((x - (128.0 + 0.5 * 128.0 / 300.0 - 0.5)).abs() < 1e-4);
    }

    #[test]
    fn weights_cover_their_tones() {
        assert_eq!(shadow_weight(0.0), 1.0);
        assert_eq!(shadow_weight(0.8), 0.0);
        assert_eq!(highlight_weight(0.3), 0.0);
        assert_eq!(highlight_weight(1.0), 1.0);
        assert!(shadow_weight(0.3) > 0.4 && highlight_weight(0.75) > 0.5);
    }
}
