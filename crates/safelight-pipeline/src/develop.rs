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

impl SceneImage {
    /// The `(x, y, w, h)` rectangle (clamped to the image).
    pub fn crop(&self, rect: (usize, usize, usize, usize)) -> SceneImage {
        let (x, y) = (rect.0.min(self.width), rect.1.min(self.height));
        let (w, h) = (rect.2.min(self.width - x), rect.3.min(self.height - y));
        let pixels = (y..y + h)
            .flat_map(|row| &self.pixels[row * self.width + x..row * self.width + x + w])
            .copied()
            .collect();
        SceneImage {
            width: w,
            height: h,
            pixels,
            color: self.color.clone(),
            orientation: self.orientation,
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
    /// Already-rendered source (JPEG, TIFF...) decoded to linear sRGB: the default look
    /// must leave it unchanged, so no base contrast/saturation is added.
    pub display_referred: bool,
}

impl CameraColor {
    /// Color description for already-rendered sRGB images (JPEG, PNG...).
    pub fn srgb() -> Self {
        Self {
            xyz_to_cam: color::invert(&color::SRGB_TO_XYZ).expect("sRGB matrix is invertible"),
            as_shot: [1.0; 3],
            baseline_exposure: 0.0,
            display_referred: true,
        }
    }
}

impl SceneImage {
    /// Linear-light scene from an already-rendered 8-bit sRGB image, so JPEGs go
    /// through the same develop pipeline as raws.
    pub fn from_srgb8(width: usize, height: usize, rgb: &[u8], orientation: u16) -> SceneImage {
        let lut: Vec<f32> = (0..256)
            .map(|v| color::srgb_decode(v as f32 / 255.0))
            .collect();
        let pixels = rgb
            .chunks_exact(3)
            .map(|p| [lut[p[0] as usize], lut[p[1] as usize], lut[p[2] as usize]])
            .collect();
        SceneImage {
            width,
            height,
            pixels,
            color: CameraColor::srgb(),
            orientation,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub enum WhiteBalance {
    #[default]
    AsShot,
    /// Explicit camera-space multipliers (green normalized to 1 on use).
    Multipliers([f32; 3]),
    /// Color temperature in Kelvin and tint (−150 green … +150 magenta).
    Temperature { kelvin: f32, tint: f32 },
}

/// A photo's edit. Every slider is 0 by default, meaning "Safelight's default look";
/// sliders use Lightroom-like ranges (−100…+100, exposure in EV).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevelopSettings {
    pub white_balance: WhiteBalance,
    /// EV, on top of the file's baseline exposure.
    pub exposure: f32,
    pub contrast: f32,
    pub highlights: f32,
    pub shadows: f32,
    pub whites: f32,
    pub blacks: f32,
    /// Saturation boost that spares already-saturated colors.
    pub vibrance: f32,
    pub saturation: f32,
    pub highlight_mode: Highlights,
}

impl Default for DevelopSettings {
    fn default() -> Self {
        Self {
            white_balance: WhiteBalance::AsShot,
            exposure: 0.0,
            contrast: 0.0,
            highlights: 0.0,
            shadows: 0.0,
            whites: 0.0,
            blacks: 0.0,
            vibrance: 0.0,
            saturation: 0.0,
            highlight_mode: Highlights::Blend,
        }
    }
}

impl DevelopSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Groups of settings, for applying part of an edit (presets, sync): e.g. a look
/// without the white balance and exposure that belong to the photo it was made on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingGroups {
    pub white_balance: bool,
    pub exposure: bool,
    /// Contrast, highlights, shadows, whites, blacks.
    pub tone: bool,
    /// Vibrance, saturation.
    pub presence: bool,
    pub highlight_mode: bool,
}

impl Default for SettingGroups {
    /// Everything except white balance and exposure: what a "look" usually means.
    fn default() -> Self {
        Self {
            white_balance: false,
            exposure: false,
            tone: true,
            presence: true,
            highlight_mode: true,
        }
    }
}

impl SettingGroups {
    pub const ALL: SettingGroups = SettingGroups {
        white_balance: true,
        exposure: true,
        tone: true,
        presence: true,
        highlight_mode: true,
    };

    pub fn is_empty(&self) -> bool {
        !(self.white_balance || self.exposure || self.tone || self.presence || self.highlight_mode)
    }

    /// `onto` with this selection of groups taken from `from`.
    pub fn apply(&self, from: &DevelopSettings, onto: &DevelopSettings) -> DevelopSettings {
        let mut out = onto.clone();
        if self.white_balance {
            out.white_balance = from.white_balance;
        }
        if self.exposure {
            out.exposure = from.exposure;
        }
        if self.tone {
            out.contrast = from.contrast;
            out.highlights = from.highlights;
            out.shadows = from.shadows;
            out.whites = from.whites;
            out.blacks = from.blacks;
        }
        if self.presence {
            out.vibrance = from.vibrance;
            out.saturation = from.saturation;
        }
        if self.highlight_mode {
            out.highlight_mode = from.highlight_mode;
        }
        out
    }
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

/// Safelight's base look for raw files (what slider value 0 means).
const RAW_BASE_CONTRAST: f32 = 0.45;
const RAW_BASE_SATURATION: f32 = 1.12;
/// Where highlights start rolling off toward white, in linear output units.
pub const SHOULDER_START: f32 = 0.75;
/// Entries in the tone lookup table (shared with the GPU path).
pub const LUT_SIZE: usize = 4096;
/// How far a ±100 tone slider moves its tones, in encoded (display) units.
const TONE_RANGE: f32 = 0.15;

/// Map linear `[0, white]` onto `[0, 1]`: identity below the knee, then an ease-out that
/// reaches exactly 1 at `white` (the brightest value the image can hold, i.e. sensor
/// saturation after exposure gain) with a continuous slope at the knee. So sensor white
/// is display white at any exposure, and pushed highlights roll off instead of clipping.
#[inline]
pub fn shoulder(x: f32, white: f32) -> f32 {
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

/// Display-space contrast curve: an S around mid-tones (inverse S for negative
/// `strength`) that keeps 0 and 1 fixed; monotonic for `strength` in `[-1, 1]`.
#[inline]
fn s_curve(y: f32, strength: f32) -> f32 {
    let y = y.clamp(0.0, 1.0);
    (y + strength * y * (1.0 - y) * (2.0 * y - 1.0)).clamp(0.0, 1.0)
}

/// The tone controls, in encoded (perceptual) units. Each slider moves a smooth band
/// of tones: blacks the very bottom, shadows the lower third, highlights the upper
/// third, whites the very top.
fn tone(x: f32, s: &DevelopSettings, contrast_strength: f32) -> f32 {
    let inv = 1.0 - x;
    let blacks = inv.powi(4);
    let shadows = 6.75 * x * inv * inv; // peak 1 at x = 1/3
    let highlights = 6.75 * x * x * inv; // peak 1 at x = 2/3
    let whites = x.powi(4);
    let x = x + TONE_RANGE
        * (s.blacks / 100.0 * blacks
            + s.shadows / 100.0 * shadows
            + s.highlights / 100.0 * highlights
            + s.whites / 100.0 * whites);
    s_curve(x, contrast_strength)
}

/// Lookup table from shouldered linear output (0..1) to encoded output (0..1): sRGB
/// encoding, the tone sliders and contrast in one table. The GPU path samples the same
/// table, so tone rendering can't drift between preview and export.
pub fn tone_lut(settings: &DevelopSettings, display_referred: bool) -> Vec<f32> {
    let base = if display_referred {
        0.0
    } else {
        RAW_BASE_CONTRAST
    };
    let strength = (base + settings.contrast / 100.0 * RAW_BASE_CONTRAST).clamp(-0.9, 1.0);
    let mut lut: Vec<f32> = (0..LUT_SIZE)
        .map(|i| {
            tone(
                color::srgb_encode(i as f32 / (LUT_SIZE - 1) as f32),
                settings,
                strength,
            )
            .clamp(0.0, 1.0)
        })
        .collect();
    // Extreme slider combinations could fold the curve over; keep it monotonic.
    for i in 1..LUT_SIZE {
        lut[i] = lut[i].max(lut[i - 1]);
    }
    lut
}

#[inline]
pub fn lut_lookup(lut: &[f32], x: f32) -> f32 {
    let pos = x.clamp(0.0, 1.0) * (LUT_SIZE - 1) as f32;
    let i = pos as usize;
    let j = (i + 1).min(LUT_SIZE - 1);
    let t = pos - i as f32;
    lut[i] + (lut[j] - lut[i]) * t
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

/// Everything a renderer (CPU here, GPU in the browser) needs for one image + settings.
/// Per pixel:
/// `wb → clip/blend → cam_to_working → vibrance → working_to_out → shoulder → lut`.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderPlan {
    /// White balance multipliers, normalized so the smallest is 1.
    pub wb: [f32; 3],
    pub highlight_mode: Highlights,
    /// Camera → linear Rec.2020, with exposure gain folded in.
    pub cam_to_working: Mat3,
    /// −1…1.
    pub vibrance: f32,
    /// Linear Rec.2020 → linear sRGB, with saturation folded in.
    pub working_to_out: Mat3,
    /// Linear value where the shoulder reaches white.
    pub white: f32,
    pub lut: Vec<f32>,
}

/// White balance multipliers (green = 1) these settings resolve to for this camera.
pub fn resolve_white_balance(color: &CameraColor, wb: WhiteBalance) -> [f32; 3] {
    match wb {
        WhiteBalance::AsShot => color.as_shot,
        WhiteBalance::Multipliers(m) => m,
        WhiteBalance::Temperature { kelvin, tint } => {
            crate::wb::multipliers(&color.xyz_to_cam, kelvin, tint)
        }
    }
}

pub fn plan(color: &CameraColor, s: &DevelopSettings) -> RenderPlan {
    let wb = resolve_white_balance(color, s.white_balance);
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
    let gain = 2f32.powf(s.exposure + color.baseline_exposure);
    let cam_to_working = color::camera_to_space(&color.xyz_to_cam, &color::REC2020_TO_XYZ)
        .unwrap_or(color::IDENTITY)
        .map(|r| r.map(|v| v * gain));
    let base_saturation = if color.display_referred {
        1.0
    } else {
        RAW_BASE_SATURATION
    };
    let saturation = (base_saturation * (1.0 + s.saturation / 100.0)).max(0.0);
    let working_to_out = color::mul(
        &color::mul(
            &color::invert(&color::SRGB_TO_XYZ).expect("sRGB matrix is invertible"),
            &color::REC2020_TO_XYZ,
        ),
        &saturation_matrix(saturation),
    );
    // With blend, a fully blown pixel becomes neutral at the mean of the multipliers
    // (not 1), so that's where the shoulder should reach white.
    let white = match s.highlight_mode {
        Highlights::Clip => gain,
        Highlights::Blend => gain * (wb[0] + wb[1] + wb[2]) / 3.0,
    };
    RenderPlan {
        wb,
        highlight_mode: s.highlight_mode,
        cam_to_working,
        vibrance: (s.vibrance / 100.0).clamp(-1.0, 1.0),
        working_to_out,
        white,
        lut: tone_lut(s, color.display_referred),
    }
}

/// Boost (or cut) saturation more for muted colors than for already-vivid ones.
#[inline]
pub fn apply_vibrance(w: [f32; 3], vibrance: f32) -> [f32; 3] {
    let max = w[0].max(w[1]).max(w[2]);
    if vibrance == 0.0 || max <= 1e-6 {
        return w;
    }
    let min = w[0].min(w[1]).min(w[2]).max(0.0);
    let chroma = ((max - min) / max).clamp(0.0, 1.0);
    let factor = 1.0 + 0.8 * vibrance * (1.0 - chroma) * (1.0 - chroma);
    let y = color::rec2020_luminance(w);
    w.map(|c| y + factor * (c - y))
}

impl RenderPlan {
    /// One pixel, camera RGB → encoded output RGB in 0..1.
    #[inline]
    pub fn pixel(&self, cam: [f32; 3]) -> [f32; 3] {
        let unclipped = [
            cam[0] * self.wb[0],
            cam[1] * self.wb[1],
            cam[2] * self.wb[2],
        ];
        let clipped = unclipped.map(|v| v.min(1.0));
        let balanced =
            if self.highlight_mode == Highlights::Blend && unclipped.iter().any(|v| *v > 1.0) {
                blend_highlight(unclipped, clipped)
            } else {
                clipped
            };
        let working = apply_vibrance(color::apply(&self.cam_to_working, balanced), self.vibrance);
        color::apply(&self.working_to_out, working)
            .map(|c| lut_lookup(&self.lut, shoulder(c, self.white)))
    }
}

const SQRT3: f32 = 1.732_050_8;

/// dcraw `-H 2`: in an opponent space (L = R+G+B, two chroma axes), take lightness from
/// the unclipped pixel and scale its chroma down to the clipped pixel's chroma.
/// Continuous at the clip threshold; a fully blown pixel becomes neutral.
#[inline]
pub fn blend_highlight(unclipped: [f32; 3], clipped: [f32; 3]) -> [f32; 3] {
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
    let plan = plan(&img.color, settings);
    let mut out = vec![P::default(); img.pixels.len() * 3];
    let work = |(dst, src): (&mut [P], &[f32; 3])| {
        let rgb = plan.pixel(*src);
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

    fn color_with(as_shot: [f32; 3]) -> CameraColor {
        CameraColor {
            xyz_to_cam: color::invert(&color::SRGB_TO_XYZ).unwrap(),
            as_shot,
            baseline_exposure: 0.0,
            display_referred: false,
        }
    }

    fn flat(cam: [f32; 3], as_shot: [f32; 3]) -> SceneImage {
        SceneImage {
            width: 2,
            height: 1,
            pixels: vec![cam; 2],
            color: color_with(as_shot),
            orientation: 1,
        }
    }

    fn render16(cam: [f32; 3], s: &DevelopSettings) -> [f32; 3] {
        render_srgb16(&flat(cam, [1.0; 3]), s)
            .get_pixel(0, 0)
            .0
            .map(|v| v as f32 / 65535.0)
    }

    #[test]
    fn curves_are_monotonic_and_pin_the_ends() {
        let lut = tone_lut(&DevelopSettings::default(), false);
        assert!(lut.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(lut[0], 0.0);
        assert!((lut[LUT_SIZE - 1] - 1.0).abs() < 1e-6);
        // Every slider at its extreme still gives a monotonic curve.
        for v in [-100.0, 100.0] {
            let s = DevelopSettings {
                contrast: v,
                highlights: v,
                shadows: v,
                whites: v,
                blacks: v,
                ..Default::default()
            };
            let lut = tone_lut(&s, false);
            assert!(lut.windows(2).all(|w| w[1] >= w[0]), "slider {v}");
        }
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
        let gray = render_srgb8(
            &flat([0.18, 0.18, 0.18], [1.0, 1.0, 1.0]),
            &DevelopSettings::default(),
        );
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
        let warm = render_srgb8(
            &flat([0.18, 0.12, 0.09], [1.0, 1.5, 2.0]),
            &DevelopSettings::default(),
        );
        let w = warm.get_pixel(0, 0).0;
        assert!(
            w[0].abs_diff(w[1]) <= 2 && w[1].abs_diff(w[2]) <= 2,
            "{w:?}"
        );
    }

    #[test]
    fn blown_highlights_are_white_not_magenta() {
        let img = render_srgb8(
            &flat([1.0, 1.0, 1.0], [2.0, 1.0, 1.6]),
            &DevelopSettings::default(),
        );
        let p = img.get_pixel(0, 0).0;
        assert!(p.iter().all(|c| *c >= 250), "{p:?}");
    }

    #[test]
    fn jpegs_pass_through_unchanged_by_default() {
        let rgb: Vec<u8> = (0..=255u8).flat_map(|v| [v, v / 2, 255 - v]).collect();
        let scene = SceneImage::from_srgb8(256, 1, &rgb, 1);
        let out = render_srgb8(&scene, &DevelopSettings::default());
        let worst = out
            .as_raw()
            .iter()
            .zip(&rgb)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap();
        assert!(
            worst <= 1,
            "default develop must not change a JPEG (worst diff {worst})"
        );
        // But edits apply to them too.
        let brighter = render_srgb8(
            &scene,
            &DevelopSettings {
                exposure: 1.0,
                ..Default::default()
            },
        );
        assert!(brighter.get_pixel(100, 0).0[0] > out.get_pixel(100, 0).0[0]);
    }

    #[test]
    fn tone_sliders_move_their_tones_in_the_right_direction() {
        let base = DevelopSettings::default();
        let at = |s: &DevelopSettings, v: f32| render16([v; 3], s)[1];
        let (deep, shadow, bright, top) = (0.004, 0.03, 0.5, 0.9);
        let check = |name: &str, s: DevelopSettings, tone: f32, other: f32| {
            let up = at(&s, tone) - at(&base, tone);
            let elsewhere = (at(&s, other) - at(&base, other)).abs();
            assert!(up > 0.02, "{name} should lift its tones (moved {up})");
            assert!(
                elsewhere < up / 2.0,
                "{name} moved distant tones too much ({elsewhere} vs {up})"
            );
        };
        check(
            "blacks",
            DevelopSettings {
                blacks: 100.0,
                ..base.clone()
            },
            deep,
            top,
        );
        check(
            "shadows",
            DevelopSettings {
                shadows: 100.0,
                ..base.clone()
            },
            shadow,
            top,
        );
        check(
            "highlights",
            DevelopSettings {
                highlights: 100.0,
                ..base.clone()
            },
            bright,
            deep,
        );
        check(
            "whites",
            DevelopSettings {
                whites: 100.0,
                ..base.clone()
            },
            top,
            shadow,
        );
        let flat_contrast = DevelopSettings {
            contrast: -100.0,
            ..base.clone()
        };
        let punchy = DevelopSettings {
            contrast: 100.0,
            ..base.clone()
        };
        let spread = |s: &DevelopSettings| at(s, bright) - at(s, shadow);
        assert!(spread(&punchy) > spread(&base) && spread(&base) > spread(&flat_contrast));
    }

    #[test]
    fn vibrance_favors_muted_colors_and_saturation_hits_everything() {
        let muted = [0.20, 0.18, 0.16];
        let vivid = [0.40, 0.10, 0.05];
        let chroma = |p: [f32; 3]| {
            p.iter().cloned().fold(0.0, f32::max) - p.iter().cloned().fold(1.0, f32::min)
        };
        let v = DevelopSettings {
            vibrance: 100.0,
            ..Default::default()
        };
        let base = DevelopSettings::default();
        let gain =
            |c: [f32; 3], s: &DevelopSettings| chroma(render16(c, s)) / chroma(render16(c, &base));
        assert!(
            gain(muted, &v) > gain(vivid, &v) + 0.05,
            "{} vs {}",
            gain(muted, &v),
            gain(vivid, &v)
        );
        let gray = DevelopSettings {
            saturation: -100.0,
            ..Default::default()
        };
        assert!(
            chroma(render16(vivid, &gray)) < 0.01,
            "saturation −100 is grayscale"
        );
    }

    #[test]
    fn temperature_white_balance_matches_its_multipliers() {
        let color = CameraColor {
            xyz_to_cam: [
                [0.6602, -0.0841, -0.0939],
                [-0.4472, 1.2458, 0.2247],
                [-0.0975, 0.2039, 0.6148],
            ],
            as_shot: [2.0, 1.0, 1.6],
            baseline_exposure: 0.0,
            display_referred: false,
        };
        let by_temp = plan(
            &color,
            &DevelopSettings {
                white_balance: WhiteBalance::Temperature {
                    kelvin: 5000.0,
                    tint: 10.0,
                },
                ..Default::default()
            },
        );
        let m = crate::wb::multipliers(&color.xyz_to_cam, 5000.0, 10.0);
        let by_mult = plan(
            &color,
            &DevelopSettings {
                white_balance: WhiteBalance::Multipliers(m),
                ..Default::default()
            },
        );
        assert_eq!(by_temp.wb, by_mult.wb);
    }

    #[test]
    fn downscale_averages_areas_exactly() {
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
    fn plan_matches_the_documented_steps() {
        let xyz_to_cam: Mat3 = [
            [0.6602, -0.0841, -0.0939],
            [-0.4472, 1.2458, 0.2247],
            [-0.0975, 0.2039, 0.6148],
        ];
        let color = CameraColor {
            xyz_to_cam,
            as_shot: [2.0, 1.0, 1.6],
            baseline_exposure: 0.3,
            display_referred: false,
        };
        let s = DevelopSettings {
            exposure: 0.5,
            saturation: 16.0,
            ..Default::default()
        };
        let p = plan(&color, &s);
        let cam: [f32; 3] = [0.2, 0.3, 0.15];
        let wb = [cam[0] * 2.0, cam[1], cam[2] * 1.6].map(|v| v.min(1.0));
        let gain = 2f32.powf(0.8);
        let w = color::apply(
            &color::camera_to_space(&xyz_to_cam, &color::REC2020_TO_XYZ).unwrap(),
            wb,
        )
        .map(|v| v * gain);
        let sat = RAW_BASE_SATURATION * 1.16;
        let y = color::rec2020_luminance(w);
        let w = w.map(|c| y + sat * (c - y));
        let out = color::apply(
            &color::mul(
                &color::invert(&color::SRGB_TO_XYZ).unwrap(),
                &color::REC2020_TO_XYZ,
            ),
            w,
        );
        let fused = color::apply(&p.working_to_out, color::apply(&p.cam_to_working, wb));
        for i in 0..3 {
            assert!((out[i] - fused[i]).abs() < 1e-5, "{out:?} vs {fused:?}");
        }
    }

    #[test]
    fn blend_keeps_gradation_where_clip_flattens() {
        let wb = [2.0, 1.0, 1.6];
        let luma = |mode: Highlights, r: f32| {
            let s = DevelopSettings {
                highlight_mode: mode,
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
    fn setting_groups_merge_only_what_they_name() {
        let look = DevelopSettings {
            white_balance: WhiteBalance::Temperature {
                kelvin: 3200.0,
                tint: 5.0,
            },
            exposure: 1.5,
            contrast: 40.0,
            blacks: -20.0,
            vibrance: 30.0,
            highlight_mode: Highlights::Clip,
            ..Default::default()
        };
        let photo = DevelopSettings {
            exposure: -0.3,
            shadows: 25.0,
            ..Default::default()
        };
        let merged = SettingGroups::default().apply(&look, &photo);
        assert_eq!(
            merged.white_balance,
            WhiteBalance::AsShot,
            "kept the photo's WB"
        );
        assert_eq!(merged.exposure, -0.3, "kept the photo's exposure");
        assert_eq!((merged.contrast, merged.blacks), (40.0, -20.0));
        assert_eq!(merged.shadows, 0.0, "tone is applied as a whole group");
        assert_eq!(merged.vibrance, 30.0);
        assert_eq!(merged.highlight_mode, Highlights::Clip);
        assert_eq!(SettingGroups::ALL.apply(&look, &photo), look);
        let none = SettingGroups {
            tone: false,
            presence: false,
            highlight_mode: false,
            ..Default::default()
        };
        assert!(none.is_empty());
        assert_eq!(none.apply(&look, &photo), photo);
    }

    #[test]
    fn exposure_brightens_by_stops() {
        let s0 = DevelopSettings {
            contrast: -100.0,
            ..Default::default()
        };
        let s1 = DevelopSettings {
            exposure: 1.0,
            ..s0.clone()
        };
        let a = render16([0.05; 3], &s0)[1];
        let b = render16([0.05; 3], &s1)[1];
        let ratio = color::srgb_decode(b) / color::srgb_decode(a);
        assert!(
            (ratio - 2.0).abs() < 0.02,
            "one stop should double linear light, got {ratio}"
        );
    }
}
