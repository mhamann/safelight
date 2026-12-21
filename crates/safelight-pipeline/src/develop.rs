//! Rendering scene-linear camera data into a viewable image.
//!
//! This module is the *reference implementation* of Safelight's look: Stage 4 ports
//! these steps to GPU shaders and tests that the two agree.
//!
//! ```text
//! camera RGB (linear, 0..1 = sensor black..white)
//!   × white balance multipliers        (camera space, like a real camera)
//!   clip to 1                          (blown channels become neutral, not magenta)
//!   → linear Rec.2020                  (working space; edits happen here)
//!   × 2^(exposure + baseline exposure)
//!   saturation around luminance
//!   → linear sRGB, clamp negatives     (output gamut)
//!   highlight shoulder → sRGB encode → contrast S-curve   (one lookup table)
//! ```

use image::{ImageBuffer, Rgb, RgbImage};
use serde::{Deserialize, Serialize};

use crate::color::{self, Mat3};

/// Demosaiced, scene-linear camera RGB. Not white-balanced, not rotated.
#[derive(Debug, Clone)]
pub struct SceneImage {
    pub width: usize,
    pub height: usize,
    /// Row-major camera RGB; 1.0 = sensor saturation.
    pub pixels: Vec<[f32; 3]>,
    pub color: CameraColor,
    /// EXIF orientation (1–8) to apply on output.
    pub orientation: u16,
}

impl SceneImage {
    /// Shrink so the long edge is at most `max_edge`, averaging pixel areas exactly.
    /// Done in linear light (before develop), which is both physically correct and
    /// means develop only touches the pixels that will be shown.
    pub fn downscale(self, max_edge: usize) -> SceneImage {
        let long = self.width.max(self.height);
        if max_edge == 0 || long <= max_edge {
            return self;
        }
        let scale = max_edge as f64 / long as f64;
        let (w, h) = (
            ((self.width as f64 * scale).round() as usize).max(1),
            ((self.height as f64 * scale).round() as usize).max(1),
        );
        let horizontal = area_resample_rows(&self.pixels, self.width, self.height, w);
        let transposed = transpose(&horizontal, w, self.height);
        let vertical = area_resample_rows(&transposed, self.height, w, h);
        SceneImage {
            width: w,
            height: h,
            pixels: transpose(&vertical, h, w),
            ..self
        }
    }
}

/// Resample each row from `src_w` to `dst_w` pixels by exact area averaging (dst ≤ src).
fn area_resample_rows(src: &[[f32; 3]], src_w: usize, rows: usize, dst_w: usize) -> Vec<[f32; 3]> {
    let ratio = src_w as f64 / dst_w as f64;
    // Per output column: (first source pixel, weights of the covered source pixels).
    let spans: Vec<(usize, Vec<f32>)> = (0..dst_w)
        .map(|x| {
            let (start, end) = (x as f64 * ratio, ((x + 1) as f64 * ratio).min(src_w as f64));
            let first = start.floor() as usize;
            let last = (end.ceil() as usize).min(src_w);
            let weights = (first..last)
                .map(|i| ((end.min(i as f64 + 1.0) - start.max(i as f64)) / ratio) as f32)
                .collect();
            (first, weights)
        })
        .collect();
    let mut out = vec![[0.0f32; 3]; dst_w * rows];
    let work = |(y, dst_row): (usize, &mut [[f32; 3]])| {
        let src_row = &src[y * src_w..(y + 1) * src_w];
        for (dst, (first, weights)) in dst_row.iter_mut().zip(&spans) {
            let mut acc = [0.0f32; 3];
            for (k, w) in weights.iter().enumerate() {
                let p = src_row[first + k];
                acc[0] += p[0] * w;
                acc[1] += p[1] * w;
                acc[2] += p[2] * w;
            }
            *dst = acc;
        }
    };
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        out.par_chunks_exact_mut(dst_w).enumerate().for_each(work);
    }
    #[cfg(not(feature = "parallel"))]
    out.chunks_exact_mut(dst_w).enumerate().for_each(work);
    out
}

fn transpose(src: &[[f32; 3]], w: usize, h: usize) -> Vec<[f32; 3]> {
    let mut out = vec![[0.0f32; 3]; w * h];
    const BLOCK: usize = 32;
    for by in (0..h).step_by(BLOCK) {
        for bx in (0..w).step_by(BLOCK) {
            for y in by..(by + BLOCK).min(h) {
                for x in bx..(bx + BLOCK).min(w) {
                    out[x * h + y] = src[y * w + x];
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct CameraColor {
    /// XYZ (D65) → camera RGB, i.e. the DNG/Adobe `ColorMatrix` for D65.
    pub xyz_to_cam: Mat3,
    /// As-shot white balance multipliers, green = 1.
    pub as_shot: [f32; 3],
    /// Exposure the camera/converter says to add (DNG `BaselineExposure`), in EV.
    pub baseline_exposure: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub enum WhiteBalance {
    #[default]
    AsShot,
    /// Explicit camera-space multipliers (green normalized to 1 on use).
    Multipliers([f32; 3]),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DevelopSettings {
    pub white_balance: WhiteBalance,
    /// Exposure adjustment in EV, on top of the file's baseline exposure.
    pub exposure: f32,
    /// 0 = flat sRGB, 1 = strong S-curve.
    pub contrast: f32,
    /// 1 = unchanged.
    pub saturation: f32,
    #[serde(default)]
    pub highlights: Highlights,
}

/// What to do with pixels where white balance pushed a channel past sensor clipping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Highlights {
    /// Clip every channel at sensor white: blown areas go neutral, detail is lost.
    Clip,
    /// dcraw's "blend": keep the brightness of the unclipped data and limit color to
    /// what the clipped data supports. Recovers detail where only some channels blew.
    #[default]
    Blend,
}

impl Default for DevelopSettings {
    /// Safelight's default look for an unedited photo.
    fn default() -> Self {
        Self {
            white_balance: WhiteBalance::AsShot,
            exposure: 0.0,
            contrast: 0.45,
            saturation: 1.12,
            highlights: Highlights::Blend,
        }
    }
}

/// Where highlights start rolling off toward white, in linear output units.
const SHOULDER_START: f32 = 0.75;
const LUT_SIZE: usize = 4096;

/// Map linear `[0, white]` onto `[0, 1]`: identity below the knee, then an ease-out that
/// reaches exactly 1 at `white` (the brightest value the image can hold, i.e. sensor
/// saturation after exposure gain) with a continuous slope at the knee. So sensor white
/// is display white at any exposure, and pushed highlights roll off instead of clipping.
#[inline]
fn shoulder(x: f32, white: f32) -> f32 {
    let x = x.max(0.0);
    let k = SHOULDER_START;
    if x <= k {
        return x;
    }
    if white <= 1.0 {
        return x.min(1.0);
    }
    let t = ((x - k) / (white - k)).min(1.0);
    let p = (white - k) / (1.0 - k); // slope 1 at the knee
    k + (1.0 - k) * (1.0 - (1.0 - t).powf(p))
}

/// Display-space contrast curve: an S around mid-tones that keeps 0 and 1 fixed and is
/// monotonic for `strength` in `[0, 1]`.
#[inline]
fn s_curve(y: f32, strength: f32) -> f32 {
    let y = y.clamp(0.0, 1.0);
    (y + strength * y * (1.0 - y) * (2.0 * y - 1.0)).clamp(0.0, 1.0)
}

/// Lookup table from shouldered linear (0..1) to encoded output (0..1).
fn build_lut(contrast: f32) -> Vec<f32> {
    (0..LUT_SIZE)
        .map(|i| {
            s_curve(
                color::srgb_encode(i as f32 / (LUT_SIZE - 1) as f32),
                contrast.clamp(0.0, 1.0),
            )
        })
        .collect()
}

#[inline]
fn lut_lookup(lut: &[f32], x: f32) -> f32 {
    let pos = x.clamp(0.0, 1.0) * (LUT_SIZE - 1) as f32;
    let i = pos as usize;
    let j = (i + 1).min(LUT_SIZE - 1);
    let t = pos - i as f32;
    lut[i] + (lut[j] - lut[i]) * t
}

/// Per-image constants derived from settings + camera color.
struct Prepared {
    wb: [f32; 3],
    highlights: Highlights,
    /// Everything linear after the clip, folded into one matrix:
    /// working→sRGB · saturation · gain · camera→working.
    cam_to_out: Mat3,
    /// Linear value of sensor white after gain: where the shoulder reaches 1.
    white: f32,
    lut: Vec<f32>,
}

/// Saturation around luminance is linear: `c' = Y + s·(c − Y)` = `s·I + (1−s)·[Y;Y;Y]`.
fn saturation_matrix(s: f32) -> Mat3 {
    let y = color::REC2020_TO_XYZ[1];
    let mut m = [[0.0; 3]; 3];
    for (i, row) in m.iter_mut().enumerate() {
        for (j, cell) in row.iter_mut().enumerate() {
            *cell = (1.0 - s) * y[j] + if i == j { s } else { 0.0 };
        }
    }
    m
}

fn prepare(color: &CameraColor, s: &DevelopSettings) -> Prepared {
    let wb = match s.white_balance {
        WhiteBalance::AsShot => color.as_shot,
        WhiteBalance::Multipliers(m) => m,
    };
    // Normalize so the smallest multiplier is 1: saturated pixels then reach exactly 1
    // in every channel after clipping, and blown highlights stay neutral.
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
    let cam_to_working = color::camera_to_space(&color.xyz_to_cam, &color::REC2020_TO_XYZ)
        .unwrap_or(color::IDENTITY);
    let working_to_out = color::mul(
        &color::invert(&color::SRGB_TO_XYZ).expect("sRGB matrix is invertible"),
        &color::REC2020_TO_XYZ,
    );
    let gain = 2f32.powf(s.exposure + color.baseline_exposure);
    let in_working = color::mul(&saturation_matrix(s.saturation.max(0.0)), &cam_to_working)
        .map(|r| r.map(|v| v * gain));
    // With blend, a fully blown pixel becomes neutral at the mean of the multipliers
    // (not 1), so that's where the shoulder should reach white.
    let white = match s.highlights {
        Highlights::Clip => gain,
        Highlights::Blend => gain * (wb[0] + wb[1] + wb[2]) / 3.0,
    };
    Prepared {
        wb,
        highlights: s.highlights,
        cam_to_out: color::mul(&working_to_out, &in_working),
        white,
        lut: build_lut(s.contrast),
    }
}

impl Prepared {
    /// One pixel, camera RGB → encoded output RGB in 0..1.
    #[inline]
    fn pixel(&self, cam: [f32; 3]) -> [f32; 3] {
        let unclipped = [
            cam[0] * self.wb[0],
            cam[1] * self.wb[1],
            cam[2] * self.wb[2],
        ];
        let clipped = unclipped.map(|v| v.min(1.0));
        let balanced = if self.highlights == Highlights::Blend && unclipped.iter().any(|v| *v > 1.0)
        {
            blend_highlight(unclipped, clipped)
        } else {
            clipped
        };
        color::apply(&self.cam_to_out, balanced)
            .map(|c| lut_lookup(&self.lut, shoulder(c, self.white)))
    }
}

const SQRT3: f32 = 1.732_050_8;

/// dcraw `-H 2`: in an opponent space (L = R+G+B, two chroma axes), take lightness from
/// the unclipped pixel and scale its chroma down to the clipped pixel's chroma.
/// Continuous at the clip threshold; a fully blown pixel becomes neutral.
#[inline]
fn blend_highlight(unclipped: [f32; 3], clipped: [f32; 3]) -> [f32; 3] {
    let opp = |c: [f32; 3]| {
        [
            c[0] + c[1] + c[2],
            SQRT3 * (c[0] - c[1]),
            2.0 * c[2] - c[0] - c[1],
        ]
    };
    let (u, c) = (opp(unclipped), opp(clipped));
    let chroma_u = u[1] * u[1] + u[2] * u[2];
    let ratio = if chroma_u > 1e-12 {
        ((c[1] * c[1] + c[2] * c[2]) / chroma_u).sqrt()
    } else {
        0.0
    };
    let (l, a, b) = (u[0], u[1] * ratio, u[2] * ratio);
    let blue = (l + b) / 3.0;
    let red_plus_green = l - blue;
    let red_minus_green = a / SQRT3;
    [
        (red_plus_green + red_minus_green) / 2.0,
        (red_plus_green - red_minus_green) / 2.0,
        blue,
    ]
}

fn render<P, F>(img: &SceneImage, settings: &DevelopSettings, to_subpixel: F) -> Vec<P>
where
    P: Copy + Default + Send + Sync,
    F: Fn(f32) -> P + Sync,
{
    let prep = prepare(&img.color, settings);
    let mut out = vec![P::default(); img.pixels.len() * 3];
    let work = |(dst, src): (&mut [P], &[f32; 3])| {
        let rgb = prep.pixel(*src);
        dst[0] = to_subpixel(rgb[0]);
        dst[1] = to_subpixel(rgb[1]);
        dst[2] = to_subpixel(rgb[2]);
    };
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        out.par_chunks_exact_mut(3)
            .zip(img.pixels.par_iter())
            .for_each(work);
    }
    #[cfg(not(feature = "parallel"))]
    out.chunks_exact_mut(3)
        .zip(img.pixels.iter())
        .for_each(work);
    out
}

/// Render to 8-bit sRGB (not yet rotated; see [`SceneImage::orientation`]).
pub fn render_srgb8(img: &SceneImage, settings: &DevelopSettings) -> RgbImage {
    let buf = render(img, settings, |v| (v * 255.0 + 0.5) as u8);
    ImageBuffer::from_raw(img.width as u32, img.height as u32, buf)
        .expect("buffer matches dimensions")
}

/// Render to 16-bit sRGB, for TIFF export.
pub fn render_srgb16(
    img: &SceneImage,
    settings: &DevelopSettings,
) -> ImageBuffer<Rgb<u16>, Vec<u16>> {
    let buf = render(img, settings, |v| (v * 65535.0 + 0.5) as u16);
    ImageBuffer::from_raw(img.width as u32, img.height as u32, buf)
        .expect("buffer matches dimensions")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(cam: [f32; 3], as_shot: [f32; 3]) -> SceneImage {
        SceneImage {
            width: 2,
            height: 1,
            pixels: vec![cam; 2],
            color: CameraColor {
                xyz_to_cam: color::invert(&color::SRGB_TO_XYZ).unwrap(),
                as_shot,
                baseline_exposure: 0.0,
            },
            orientation: 1,
        }
    }

    #[test]
    fn curves_are_monotonic_and_pin_the_ends() {
        let lut = build_lut(0.45);
        assert!(lut.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(lut[0], 0.0);
        assert!((lut[LUT_SIZE - 1] - 1.0).abs() < 1e-6);
        for white in [1.0, 1.5, 4.0] {
            let mut prev = 0.0;
            for i in 0..2000 {
                let v = shoulder(i as f32 / 100.0, white);
                assert!(
                    v >= prev && v <= 1.0,
                    "white {white}: not monotonic in [0, 1]"
                );
                prev = v;
            }
            assert!(
                (shoulder(white, white) - 1.0).abs() < 1e-6,
                "white must reach 1"
            );
            assert_eq!(shoulder(0.5, white), 0.5, "identity below the knee");
        }
    }

    #[test]
    fn neutral_stays_neutral_and_white_balance_neutralizes_a_cast() {
        // Camera = sRGB primaries for this test, so a neutral input must stay neutral.
        let plain = DevelopSettings {
            saturation: 1.0,
            ..Default::default()
        };
        let gray = render_srgb8(&flat([0.18, 0.18, 0.18], [1.0, 1.0, 1.0]), &plain);
        let p = gray.get_pixel(0, 0).0;
        assert!(
            p[0].abs_diff(p[1]) <= 1 && p[1].abs_diff(p[2]) <= 1,
            "{p:?}"
        );
        assert!(
            (90..150).contains(&p[1]),
            "18% gray should land mid-scale, got {p:?}"
        );

        // A warm cast with matching as-shot multipliers comes out neutral.
        let warm = render_srgb8(&flat([0.18, 0.12, 0.09], [1.0, 1.5, 2.0]), &plain);
        let w = warm.get_pixel(0, 0).0;
        assert!(
            w[0].abs_diff(w[1]) <= 2 && w[1].abs_diff(w[2]) <= 2,
            "{w:?}"
        );
    }

    #[test]
    fn blown_highlights_are_white_not_magenta() {
        // Green clipped at 1.0 while red/blue multipliers are > 1: must render white.
        let img = render_srgb8(
            &flat([1.0, 1.0, 1.0], [2.0, 1.0, 1.6]),
            &DevelopSettings::default(),
        );
        let p = img.get_pixel(0, 0).0;
        assert!(p.iter().all(|c| *c >= 250), "{p:?}");
    }

    #[test]
    fn downscale_averages_areas_exactly() {
        // 4×2 → 2×1: each output pixel is the mean of a 2×2 block.
        let px = |v: f32| [v, v * 2.0, v * 3.0];
        let img = SceneImage {
            width: 4,
            height: 2,
            pixels: vec![
                px(1.0),
                px(3.0),
                px(10.0),
                px(10.0),
                px(1.0),
                px(3.0),
                px(20.0),
                px(20.0),
            ],
            ..flat([0.0; 3], [1.0; 3])
        };
        let small = img.downscale(2);
        assert_eq!((small.width, small.height), (2, 1));
        assert!(
            (small.pixels[0][0] - 2.0).abs() < 1e-5 && (small.pixels[1][0] - 15.0).abs() < 1e-5
        );
        assert!((small.pixels[1][2] - 45.0).abs() < 1e-4);

        // Non-integer ratio preserves the mean (energy) of a gradient.
        let w = 7;
        let img = SceneImage {
            width: w,
            height: 3,
            pixels: (0..w * 3).map(|i| px((i % w) as f32)).collect(),
            ..flat([0.0; 3], [1.0; 3])
        };
        let mean_in: f32 = img.pixels.iter().map(|p| p[0]).sum::<f32>() / img.pixels.len() as f32;
        let small = img.downscale(3);
        let mean_out: f32 =
            small.pixels.iter().map(|p| p[0]).sum::<f32>() / small.pixels.len() as f32;
        assert_eq!(small.width, 3);
        assert!((mean_in - mean_out).abs() < 1e-4, "{mean_in} vs {mean_out}");
    }

    #[test]
    fn fused_matrix_matches_step_by_step() {
        let xyz_to_cam: Mat3 = [
            [0.6602, -0.0841, -0.0939],
            [-0.4472, 1.2458, 0.2247],
            [-0.0975, 0.2039, 0.6148],
        ];
        let color = CameraColor {
            xyz_to_cam,
            as_shot: [2.0, 1.0, 1.6],
            baseline_exposure: 0.3,
        };
        let s = DevelopSettings {
            exposure: 0.5,
            saturation: 1.3,
            ..Default::default()
        };
        let prep = prepare(&color, &s);
        let cam: [f32; 3] = [0.2, 0.3, 0.15];
        // Reference: the documented steps, one at a time.
        let wb = [cam[0] * 2.0, cam[1], cam[2] * 1.6].map(|v| v.min(1.0));
        let gain = 2f32.powf(0.8);
        let w = color::apply(
            &color::camera_to_space(&xyz_to_cam, &color::REC2020_TO_XYZ).unwrap(),
            wb,
        )
        .map(|v| v * gain);
        let y = color::rec2020_luminance(w);
        let w = w.map(|c| y + 1.3 * (c - y));
        let out = color::apply(
            &color::mul(
                &color::invert(&color::SRGB_TO_XYZ).unwrap(),
                &color::REC2020_TO_XYZ,
            ),
            w,
        );
        let fused = color::apply(&prep.cam_to_out, wb);
        for i in 0..3 {
            assert!((out[i] - fused[i]).abs() < 1e-5, "{out:?} vs {fused:?}");
        }
    }

    #[test]
    fn blend_keeps_gradation_where_clip_flattens() {
        // Red pushed past clipping by its white-balance multiplier while green/blue are
        // fine (e.g. a bright warm highlight). Clip flattens it; blend keeps a gradient.
        let wb = [2.0, 1.0, 1.6];
        let luma = |mode: Highlights, r: f32| {
            let s = DevelopSettings {
                highlights: mode,
                saturation: 1.0,
                ..Default::default()
            };
            let p = render_srgb16(&flat([r, 0.4, 0.3], wb), &s)
                .get_pixel(0, 0)
                .0;
            p.iter().map(|v| *v as f32).sum::<f32>()
        };
        let reds = [0.55, 0.65, 0.75, 0.85, 0.95];
        let clip: Vec<f32> = reds.iter().map(|r| luma(Highlights::Clip, *r)).collect();
        let blend: Vec<f32> = reds.iter().map(|r| luma(Highlights::Blend, *r)).collect();
        assert!(
            clip.windows(2).all(|w| (w[1] - w[0]).abs() < 1.0),
            "clip should be flat: {clip:?}"
        );
        assert!(
            blend.windows(2).all(|w| w[1] > w[0] + 50.0),
            "blend should keep gradation: {blend:?}"
        );
    }

    #[test]
    fn blend_is_identity_below_clipping_and_continuous_at_it() {
        for c in [[0.2, 0.5, 0.9], [0.999, 0.3, 0.1]] {
            let b = blend_highlight(c, c);
            assert!(
                b.iter().zip(c).all(|(x, y)| (x - y).abs() < 1e-5),
                "{b:?} vs {c:?}"
            );
        }
        let just_over = [1.0005, 0.4, 0.3];
        let b = blend_highlight(just_over, just_over.map(|v: f32| v.min(1.0)));
        for (x, y) in b.iter().zip(just_over) {
            assert!((x - y).abs() < 2e-3, "{b:?}");
        }
        let blown = blend_highlight([2.0, 1.0, 1.6], [1.0, 1.0, 1.0]);
        assert!(
            blown.iter().all(|v| (v - 4.6 / 3.0).abs() < 1e-5),
            "fully blown → neutral at mean: {blown:?}"
        );
    }

    #[test]
    fn exposure_brightens_by_stops() {
        let s0 = DevelopSettings {
            contrast: 0.0,
            saturation: 1.0,
            ..Default::default()
        };
        let s1 = DevelopSettings {
            exposure: 1.0,
            ..s0.clone()
        };
        let a = render_srgb16(&flat([0.05, 0.05, 0.05], [1.0; 3]), &s0)
            .get_pixel(0, 0)
            .0[1] as f32
            / 65535.0;
        let b = render_srgb16(&flat([0.05, 0.05, 0.05], [1.0; 3]), &s1)
            .get_pixel(0, 0)
            .0[1] as f32
            / 65535.0;
        let ratio = color::srgb_decode(b) / color::srgb_decode(a);
        assert!(
            (ratio - 2.0).abs() < 0.02,
            "one stop should double linear light, got {ratio}"
        );
    }
}
