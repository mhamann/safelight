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

use crate::adjust::{Curves, Hsl};
use crate::color::{self, Mat3};
use crate::dcp::{Profile, ProfilePlan};
use crate::detail::Detail;
use crate::geometry::Crop;
use crate::local::{self, ToneGuide};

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
        SceneImage {
            width: w,
            height: h,
            pixels: area_resample(&self.pixels, self.width, self.height, w, h),
            ..self
        }
    }
}

/// Shrink a `w × h` image to `dw × dh` (each no larger) by exact area averaging.
pub(crate) fn area_resample<const C: usize>(
    src: &[[f32; C]],
    w: usize,
    h: usize,
    dw: usize,
    dh: usize,
) -> Vec<[f32; C]> {
    let horizontal = area_resample_rows(src, w, h, dw);
    let transposed = transpose(&horizontal, dw, h);
    let vertical = area_resample_rows(&transposed, h, dw, dh);
    transpose(&vertical, dh, dw)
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
fn area_resample_rows<const C: usize>(
    src: &[[f32; C]],
    src_w: usize,
    rows: usize,
    dst_w: usize,
) -> Vec<[f32; C]> {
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
    let mut out = vec![[0.0f32; C]; dst_w * rows];
    let work = |(y, dst_row): (usize, &mut [[f32; C]])| {
        let src_row = &src[y * src_w..(y + 1) * src_w];
        for (dst, (first, weights)) in dst_row.iter_mut().zip(&spans) {
            let mut acc = [0.0f32; C];
            for (k, w) in weights.iter().enumerate() {
                let p = src_row[first + k];
                for c in 0..C {
                    acc[c] += p[c] * w;
                }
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

fn transpose<const C: usize>(src: &[[f32; C]], w: usize, h: usize) -> Vec<[f32; C]> {
    let mut out = vec![[0.0f32; C]; w * h];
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
    /// Exposure Camera Raw adds to this camera's files, in EV, when the file doesn't say
    /// (see [`crate::baseline`]); 0 when it does. Used from process version 3 on.
    pub model_exposure: f32,
    /// Already-rendered source (JPEG, TIFF...) decoded to linear sRGB: the default look
    /// must leave it unchanged, so no base contrast/saturation is added.
    pub display_referred: bool,
    /// The camera's own profile (embedded in a DNG, or Adobe's for the model), used
    /// with [`ProfileChoice::Camera`] (the default).
    pub profile: Option<std::sync::Arc<Profile>>,
}

impl CameraColor {
    /// Color description for already-rendered sRGB images (JPEG, PNG...).
    pub fn srgb() -> Self {
        Self {
            xyz_to_cam: color::invert(&color::SRGB_TO_XYZ).expect("sRGB matrix is invertible"),
            as_shot: [1.0; 3],
            baseline_exposure: 0.0,
            model_exposure: 0.0,
            display_referred: true,
            profile: None,
        }
    }

    /// The exposure this photo gets before the Exposure slider, in EV.
    pub fn base_exposure(&self, s: &DevelopSettings) -> f32 {
        if s.brighter_base() {
            self.baseline_exposure + self.model_exposure
        } else {
            self.baseline_exposure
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
    /// Process version: which math the sliders mean. 1: Highlights and Shadows bend
    /// the global tone curve. 2: they adjust by neighborhood brightness (local tone
    /// mapping, see [`crate::local`]). 3: Safelight's own profile opens the mid-tones as
    /// Camera Raw's default curve does, and raws that don't say how much exposure their
    /// camera needs get it ([`CameraColor::model_exposure`]). New edits get
    /// [`CURRENT_PROCESS`]; edits saved before the field existed read as 1, so they keep
    /// their look.
    #[serde(default = "legacy_process")]
    pub process: u32,
    /// Crop and straighten (applied to the displayed photo after develop).
    pub crop: Crop,
    /// Sharpening and noise reduction (applied after develop, scaled to the render).
    pub detail: Detail,
    /// Whose color rendering: the camera's profile, or Safelight's. (Edits saved before
    /// the field existed were on Safelight's.)
    #[serde(default = "legacy_profile")]
    pub profile: ProfileChoice,
    /// A look on the camera profile (Adobe Color...), by name; only with
    /// [`ProfileChoice::Camera`].
    pub look: Option<crate::look::LookRef>,
    /// Correct the lens's distortion and vignetting (from its installed profile;
    /// applied to the sensor image before develop).
    pub lens_correction: bool,
    /// Mid-tone local contrast, −100…100 (uses the local tone guide).
    pub clarity: f32,
    /// Remove (or add, negative) atmospheric haze, −100…100.
    pub dehaze: f32,
    /// Point curves (after the tone controls).
    pub curves: Curves,
    /// Color mixer: hue, saturation and luminance per color band.
    pub hsl: Hsl,
    /// Color grading: shadows / midtones / highlights / global tints.
    pub color_grading: crate::adjust::ColorGrading,
    /// Local adjustments (linear and radial masks).
    pub masks: Vec<crate::masks::Mask>,
    /// Spot removal (healed or cloned circles), applied to the scene before develop.
    pub spots: Vec<crate::spots::Spot>,
}

/// Color profile: how camera colors become working-space colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ProfileChoice {
    /// Safelight's: the camera's color matrix and a tone curve.
    Safelight,
    /// The camera's profile (Adobe Standard in most DNGs, or Adobe's installed DCP for
    /// the model): Lightroom-like color. Falls back to Safelight's without one.
    #[default]
    Camera,
}

/// The process version new edits use.
pub const CURRENT_PROCESS: u32 = 3;

fn legacy_process() -> u32 {
    1
}

fn legacy_profile() -> ProfileChoice {
    ProfileChoice::Safelight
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
            process: CURRENT_PROCESS,
            crop: Crop::FULL,
            detail: Detail::default(),
            profile: ProfileChoice::default(),
            look: None,
            lens_correction: false,
            clarity: 0.0,
            dehaze: 0.0,
            curves: Curves::default(),
            hsl: Hsl::default(),
            color_grading: Default::default(),
            masks: Vec::new(),
            spots: Vec::new(),
        }
    }
}

impl DevelopSettings {
    /// No adjustments. (The process version doesn't count: an edit that changes nothing
    /// isn't kept, so the photo gets the current one.)
    pub fn is_default(&self) -> bool {
        let defaults = Self::default();
        Self {
            process: defaults.process,
            ..self.clone()
        } == defaults
    }

    /// Highlights and Shadows act locally (process version 2 and later).
    pub fn local_tone(&self) -> bool {
        self.process >= 2
    }

    /// Safelight's own profile and the camera's exposure are as bright as Camera Raw's
    /// (process version 3 and later).
    pub fn brighter_base(&self) -> bool {
        self.process >= 3
    }

    /// Whether updating to the current process version can change how this edit looks on
    /// a photo of this kind (`camera_profile`: it has one).
    pub fn outdated(&self, camera_profile: bool) -> bool {
        self.process < 2
            || (self.process < 3 && !(camera_profile && self.profile == ProfileChoice::Camera))
    }

    /// Choose a profile (and look). Safelight's comes in its current version, unless the
    /// edit was already on it (then it keeps its look) or has version 1's tone sliders.
    pub fn choose_profile(&mut self, profile: ProfileChoice, look: Option<crate::look::LookRef>) {
        if profile == ProfileChoice::Safelight && self.profile != profile && self.process == 2 {
            self.process = CURRENT_PROCESS;
        }
        self.profile = profile;
        self.look = look;
    }

    /// Whether anything must be attached before rendering (detections, a look).
    pub fn needs_attachments(&self) -> bool {
        self.look.is_some() || !self.detections_needed().is_empty()
    }

    /// Give the look its data before rendering (`None`: not installed; then there's
    /// no look).
    pub fn attach_look(
        &mut self,
        find: impl FnOnce(&str) -> Option<std::sync::Arc<crate::look::Look>>,
    ) {
        if let Some(l) = &mut self.look {
            l.data.0 = find(&l.name);
        }
    }

    /// Whether the attached look wants this photo's adaptive tone
    /// ([`Self::attach_adaptive`]).
    pub fn wants_adaptive(&self) -> bool {
        self.active_look().is_some_and(|l| l.adaptive)
    }

    /// Give an adaptive look this photo's tone (after [`Self::attach_look`]).
    pub fn attach_adaptive(&mut self, make: impl FnOnce() -> Option<crate::look::AdaptiveTone>) {
        if self.wants_adaptive()
            && let Some(l) = &mut self.look
        {
            l.tone.0 = make();
        }
    }

    /// The attached look, when it applies (camera profile).
    pub fn active_look(&self) -> Option<std::sync::Arc<crate::look::Look>> {
        self.look
            .as_ref()
            .filter(|_| self.profile == ProfileChoice::Camera)
            .and_then(|l| l.data.0.clone())
    }

    /// Which detections the masks use (each once), for [`Self::attach_detections`].
    pub fn detections_needed(&self) -> Vec<crate::masks::Detect> {
        let mut out = Vec::new();
        for d in self.masks.iter().filter_map(|m| m.shape.detect()) {
            if !out.contains(&d) {
                out.push(d);
            }
        }
        out
    }

    /// Give detected masks their detections before rendering (`None`: nothing found,
    /// or not available; the mask then covers only what's painted on it).
    pub fn attach_detections(
        &mut self,
        mut find: impl FnMut(crate::masks::Detect) -> Option<std::sync::Arc<crate::masks::Alpha>>,
    ) {
        for m in &mut self.masks {
            if let Some(d) = m.shape.detect()
                && let crate::masks::MaskShape::Detected { detection, .. } = &mut m.shape
            {
                detection.0 = find(d);
            }
        }
    }
}

/// Groups of settings, for applying part of an edit (presets, sync): e.g. a look
/// without the white balance and exposure that belong to the photo it was made on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingGroups {
    pub white_balance: bool,
    pub exposure: bool,
    /// Contrast, highlights, shadows, whites, blacks (and what they mean: the process
    /// version).
    pub tone: bool,
    /// Vibrance, saturation, clarity (and the color profile).
    pub presence: bool,
    pub highlight_mode: bool,
    /// Crop and straighten.
    pub crop: bool,
    /// Sharpening and noise reduction.
    pub detail: bool,
    /// Lens corrections.
    pub lens: bool,
    /// Point curves.
    pub curve: bool,
    /// Color mixer.
    pub color_mixer: bool,
    /// Color grading.
    pub color_grading: bool,
    /// Masks (local adjustments).
    pub masks: bool,
    /// Spot removal.
    pub spots: bool,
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
            crop: false,
            detail: true,
            lens: true,
            curve: true,
            color_mixer: true,
            color_grading: true,
            // Masks and spots are drawn for one photo's composition.
            masks: false,
            spots: false,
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
        crop: true,
        detail: true,
        lens: true,
        curve: true,
        color_mixer: true,
        color_grading: true,
        masks: true,
        spots: true,
    };

    pub fn is_empty(&self) -> bool {
        !(self.white_balance
            || self.exposure
            || self.tone
            || self.presence
            || self.highlight_mode
            || self.crop
            || self.detail
            || self.lens
            || self.curve
            || self.color_mixer
            || self.color_grading
            || self.masks
            || self.spots)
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
        // The process version says what the tone sliders mean (1, or 2 and later) and how
        // Safelight's profile looks (2, or 3): it goes with whichever is taken. A version
        // 2 edit on the camera's profile looks the same in the current one, which also
        // gives photos that need it their camera's exposure.
        let version = match from.process {
            2 if from.profile == ProfileChoice::Camera => CURRENT_PROCESS,
            v => v,
        };
        let same_sliders = (version >= 2) == (out.process >= 2);
        let taken = if same_sliders {
            self.presence
        } else {
            self.tone
        };
        if taken {
            out.process = version;
        }
        if self.presence {
            out.vibrance = from.vibrance;
            out.saturation = from.saturation;
            out.clarity = from.clarity;
            out.dehaze = from.dehaze;
            out.profile = from.profile;
            out.look = from.look.clone();
        }
        if self.highlight_mode {
            out.highlight_mode = from.highlight_mode;
        }
        if self.crop {
            out.crop = from.crop;
        }
        if self.detail {
            out.detail = from.detail;
        }
        if self.lens {
            out.lens_correction = from.lens_correction;
        }
        if self.curve {
            out.curves = from.curves.clone();
        }
        if self.color_mixer {
            out.hsl = from.hsl;
        }
        if self.color_grading {
            out.color_grading = from.color_grading;
        }
        if self.masks {
            out.masks = from.masks.clone();
        }
        if self.spots {
            out.spots = from.spots.clone();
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

/// Safelight's base look for raw files before process version 3 (what slider value 0
/// means); the contrast is also how strong the Contrast slider is. From version 3 on,
/// Camera Raw's default curve ([`crate::acr3`]) takes its place: it opens the mid-tones,
/// and adds the contrast and saturation these did.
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
/// In process version 2, highlights and shadows are local (see [`crate::local`]) and
/// not part of the curve.
fn tone(x: f32, s: &DevelopSettings, contrast_strength: f32) -> f32 {
    let (shadows_amount, highlights_amount) = if s.local_tone() {
        (0.0, 0.0)
    } else {
        (s.shadows, s.highlights)
    };
    let inv = 1.0 - x;
    let blacks = inv.powi(4);
    let shadows = 6.75 * x * inv * inv; // peak 1 at x = 1/3
    let highlights = 6.75 * x * x * inv; // peak 1 at x = 2/3
    let whites = x.powi(4);
    let x = x + TONE_RANGE
        * (s.blacks / 100.0 * blacks
            + shadows_amount / 100.0 * shadows
            + highlights_amount / 100.0 * highlights
            + s.whites / 100.0 * whites);
    s_curve(x, contrast_strength)
}

/// Lookup table from shouldered linear output (0..1) to encoded output (0..1): sRGB
/// encoding, the tone sliders and contrast in one table. The GPU path samples the same
/// table, so tone rendering can't drift between preview and export.
pub fn tone_lut(settings: &DevelopSettings, display_referred: bool) -> Vec<f32> {
    tone_lut_on(settings, display_referred, None)
}

/// [`tone_lut`] on a camera profile's default tone curve (linear in, linear out),
/// which then replaces Safelight's base contrast: Lightroom-like tone with Lightroom
/// -like color.
pub fn tone_lut_on(
    settings: &DevelopSettings,
    display_referred: bool,
    profile: Option<&Profile>,
) -> Vec<f32> {
    let profile = profile.filter(|_| !display_referred);
    // Safelight's own profile, in its current version.
    let acr = !display_referred && profile.is_none() && settings.brighter_base();
    let base = if display_referred || profile.is_some() || acr {
        0.0
    } else {
        RAW_BASE_CONTRAST
    };
    let strength = (base + settings.contrast / 100.0 * RAW_BASE_CONTRAST).clamp(-0.9, 1.0);
    let mut lut: Vec<f32> = (0..LUT_SIZE)
        .map(|i| {
            let x = i as f32 / (LUT_SIZE - 1) as f32;
            let x = match profile {
                Some(p) => p.tone(x),
                None if acr => crate::acr3::acr3(x),
                None => x,
            };
            tone(color::srgb_encode(x), settings, strength).clamp(0.0, 1.0)
        })
        .collect();
    // Extreme slider combinations could fold the curve over; keep it monotonic.
    for i in 1..LUT_SIZE {
        lut[i] = lut[i].max(lut[i - 1]);
    }
    lut
}

/// One channel of a per-channel LUT.
#[inline]
pub fn lut_lookup3(lut: &[[f32; 3]], c: usize, x: f32) -> f32 {
    let pos = x.clamp(0.0, 1.0) * (LUT_SIZE - 1) as f32;
    let i = pos as usize;
    let j = (i + 1).min(LUT_SIZE - 1);
    let t = pos - i as f32;
    lut[i][c] + (lut[j][c] - lut[i][c]) * t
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
    /// Tone curve, contrast and point curves, per output channel.
    pub lut: Vec<[f32; 3]>,
    /// Color mixer per band: (hue shift °, saturation − 1, luminance EV).
    pub hsl: Option<[[f32; 3]; 8]>,
    pub grading: Option<crate::adjust::GradePlan>,
    /// Local adjustments (evaluated per pixel through a [`crate::masks::MaskFrame`]).
    pub masks: Option<crate::masks::MaskPlan>,
    /// Working (Rec.2020) luminance weights.
    pub luma: [f32; 3],
    /// Local highlights/shadows (process version 2 with either slider moved). Needs the
    /// image's [`ToneGuide`].
    pub local: Option<LocalTone>,
    /// Camera RGB → guide luminance, and log₂ of the exposure gain: for finding a
    /// pixel's neighborhood brightness ([`RenderPlan::base_tone`]).
    pub guide_luma: [f32; 3],
    pub log_gain: f32,
    /// Dehaze (needs the guide too): camera RGB → guide luminance weights and the
    /// amount (−1…1).
    pub dehaze: Option<([f32; 3], f32)>,
    /// The camera profile in use: balanced camera RGB goes through it to linear
    /// ProPhoto, then `prophoto_to_working` (exposure folded in) replaces
    /// `cam_to_working`.
    pub profile: Option<ProfilePlan>,
    pub prophoto_to_working: Mat3,
    /// The crop, applied after rendering; the histogram counts only what it keeps.
    pub crop: Crop,
    /// A creative profile's 3D table, on the display-encoded output.
    pub rgb_table: Option<crate::look::RgbTablePlan>,
}

/// Shadows at +100 brighten the darkest neighborhoods by this many EV.
pub(crate) const SHADOWS_EV: f32 = 2.0;
/// Highlights at −100 darken the brightest neighborhoods by this many EV.
pub(crate) const HIGHLIGHTS_EV: f32 = 1.5;

/// The per-render constants of local tone mapping.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalTone {
    /// Camera RGB → guide luminance ([`local::guide_luma`]).
    pub luma: [f32; 3],
    /// log₂ of the exposure gain (the guide is computed without it).
    pub log_gain: f32,
    /// EV added at full shadow / highlight weight.
    pub shadows: f32,
    pub highlights: f32,
    /// Clarity: EV added per EV of local detail (pixel vs base), at mid-tones.
    pub clarity: f32,
    /// Per base log luminance `GAIN_LO..=gain_hi`: the shadows/highlights gain and
    /// the clarity weight (both depend on the base only), so the CPU renderer skips
    /// a `pow` and two `exp2`s per pixel. The GPU computes them exactly.
    pub table: Vec<[f32; 2]>,
    pub gain_hi: f32,
}

/// Clarity ±100 adds or removes this much EV per EV of local detail.
pub(crate) const CLARITY_SCALE: f32 = 0.8;
/// Local detail counted by clarity is clamped to ±this many EV (speculars, edges).
const CLARITY_DETAIL_MAX: f32 = 2.0;

/// Darkest base (log₂ luminance) in the gain table: every darker neighborhood gets
/// the full shadow weight anyway.
const GAIN_LO: f32 = -16.0;
const GAIN_TABLE: usize = 2048;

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
    // A look renders as its offsets and curve on the edit, and its table after the
    // camera profile's.
    let look = s.active_look().filter(|_| !color.display_referred);
    let look_amount = s.look.as_ref().map_or(1.0, |l| l.amount.clamp(0.0, 2.0));
    let adjusted;
    let s = match &look {
        Some(l) => {
            let mut tone = s.look.as_ref().and_then(|r| r.tone.0);
            // Made for the current version's exposure.
            if let Some(t) = &mut tone
                && !s.brighter_base()
            {
                t.exposure += color.model_exposure;
            }
            adjusted = l.adjust_for(s, look_amount, tone);
            &adjusted
        }
        None => s,
    };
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
    let log_gain = s.exposure + color.base_exposure(s);
    let gain = 2f32.powf(log_gain);
    let profile = match (s.profile, &color.profile) {
        (ProfileChoice::Camera, Some(p)) => {
            let kelvin = match s.white_balance {
                WhiteBalance::Temperature { kelvin, .. } => kelvin,
                _ => crate::wb::estimate(&color.xyz_to_cam, wb).0,
            };
            let mut plan = p.at(kelvin);
            plan.preset_look = look
                .as_ref()
                .and_then(|l| l.table_at(look_amount))
                .map(std::sync::Arc::new);
            Some(plan)
        }
        _ => None,
    };
    let prophoto_to_working = crate::dcp::prophoto_to_rec2020().map(|r| r.map(|v| v * gain));
    let cam_to_working = color::camera_to_space(&color.xyz_to_cam, &color::REC2020_TO_XYZ)
        .unwrap_or(color::IDENTITY)
        .map(|r| r.map(|v| v * gain));
    // A camera profile carries its own saturation.
    let base_saturation = if color.display_referred || profile.is_some() || s.brighter_base() {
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
        lut: {
            let base = color
                .profile
                .as_deref()
                .filter(|_| s.profile == ProfileChoice::Camera);
            let tone = tone_lut_on(s, color.display_referred, base);
            match &look {
                Some(l) => {
                    crate::adjust::apply_curves3(&l.curve_tone(&tone, look_amount), &s.curves)
                }
                None => crate::adjust::apply_curves(&tone, &s.curves),
            }
        },
        hsl: s.hsl.plan(),
        grading: s.color_grading.plan(),
        masks: crate::masks::MaskPlan::new(&s.masks),
        guide_luma: local::guide_luma(color),
        log_gain,
        luma: color::REC2020_TO_XYZ[1],
        profile,
        prophoto_to_working,
        crop: s.crop,
        rgb_table: look
            .as_ref()
            .filter(|_| s.profile == ProfileChoice::Camera && color.profile.is_some())
            .and_then(|l| l.rgb_plan(look_amount)),
        // Masks can dehaze where the photo as a whole isn't.
        dehaze: (s.dehaze != 0.0 || s.masks.iter().any(|m| m.adjust.dehaze != 0.0)).then(|| {
            (
                local::guide_luma(color),
                s.dehaze.clamp(-100.0, 100.0) / 100.0,
            )
        }),
        local: {
            // Highlights/shadows are local in process version 2; clarity always is.
            let (shadows, highlights) = if s.local_tone() {
                (
                    s.shadows / 100.0 * SHADOWS_EV,
                    s.highlights / 100.0 * HIGHLIGHTS_EV,
                )
            } else {
                (0.0, 0.0)
            };
            let clarity = s.clarity.clamp(-100.0, 100.0) / 100.0 * CLARITY_SCALE;
            (shadows != 0.0 || highlights != 0.0 || clarity != 0.0).then(|| {
                // Above white the shoulder is flat, so the table is too.
                let gain_hi = white.max(1.0).log2() + 0.25;
                let step = (gain_hi - GAIN_LO) / (GAIN_TABLE - 1) as f32;
                let table = (0..GAIN_TABLE)
                    .map(|i| {
                        let base = GAIN_LO + i as f32 * step;
                        [
                            gain_at(base, white, shadows, highlights),
                            midtone_at(base, white),
                        ]
                    })
                    .collect();
                LocalTone {
                    luma: local::guide_luma(color),
                    log_gain,
                    shadows,
                    highlights,
                    clarity,
                    table,
                    gain_hi,
                }
            })
        },
    }
}

/// Dehaze one camera pixel: invert the haze model `I = J·t + A·(1 − t)` with the
/// transmission `t` from the guide (scaled by `amount`), or for negative amounts add
/// haze evenly.
#[inline]
pub fn dehaze(cam: [f32; 3], luma: [f32; 3], amount: f32, haze: [f32; 2], a: [f32; 3]) -> [f32; 3] {
    if amount >= 0.0 {
        let y = luma[0] * cam[0] + luma[1] * cam[1] + luma[2] * cam[2];
        let t = (haze[0] * y + haze[1]).clamp(0.05, 1.0);
        let t = (1.0 - amount * (1.0 - t)).max(0.1);
        [0, 1, 2].map(|c| ((cam[c] - a[c]) / t + a[c]).max(0.0))
    } else {
        let k = -amount * 0.3;
        [0, 1, 2].map(|c| cam[c] * (1.0 - k) + a[c] * k)
    }
}

/// Clarity's weight for a neighborhood: 1 at mid-tones, 0 at black and white.
#[inline]
fn midtone_at(base: f32, white: f32) -> f32 {
    let t = color::srgb_encode(shoulder(base.exp2(), white)).clamp(0.0, 1.0);
    1.0 - (2.0 * t - 1.0) * (2.0 * t - 1.0)
}

/// Local gain for a neighborhood whose base log₂ luminance (after exposure) is `base`.
#[inline]
fn gain_at(base: f32, white: f32, shadows: f32, highlights: f32) -> f32 {
    let t = color::srgb_encode(shoulder(base.exp2(), white)).clamp(0.0, 1.0);
    (shadows * local::shadow_weight(t) + highlights * local::highlight_weight(t)).exp2()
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
    /// One pixel, camera RGB → encoded output RGB in 0..1 (without local tone mapping;
    /// see [`RenderPlan::pixel_local`]).
    #[inline]
    pub fn pixel(&self, cam: [f32; 3]) -> [f32; 3] {
        self.pixel_gain(cam, 1.0, None, Default::default())
    }

    /// One pixel with local highlights/shadows: `coeffs` is the [`ToneGuide`] sampled
    /// at this pixel.
    #[inline]
    pub fn pixel_local(&self, cam: [f32; 3], coeffs: [f32; 4], atmosphere: [f32; 3]) -> [f32; 3] {
        self.pixel_full(cam, Some((coeffs, atmosphere)), None)
    }

    /// One pixel with everything: the guide sample (local tone, dehaze) if any, and
    /// its display position and the display's size (masks) if any.
    #[inline]
    pub fn pixel_full(
        &self,
        cam: [f32; 3],
        guide: Option<([f32; 4], [f32; 3])>,
        at: Option<crate::masks::MaskAt>,
    ) -> [f32; 3] {
        // What the masks here add up to (they also steer dehaze, before white balance).
        let masked = match (&self.masks, at) {
            (Some(m), Some((pos, size, alphas))) => m.sum(pos, size, alphas),
            _ => None,
        };
        // No guide: the pixel is its own neighborhood.
        let coeffs = guide.map_or([1.0, 0.0], |(c, _)| [c[0], c[1]]);
        let hood = match (&self.masks, &masked) {
            (Some(m), Some(_)) if m.tone => self.neighborhood(cam, coeffs),
            _ => crate::masks::Neighborhood::default(),
        };
        let Some((coeffs, atmosphere)) = guide else {
            return self.pixel_gain(cam, 1.0, masked.as_ref(), hood);
        };
        let gain = match &self.local {
            Some(lt) => self.local_gain(lt, cam, [coeffs[0], coeffs[1]]),
            None => 1.0,
        };
        let cam = match self.dehaze {
            Some((luma, amount)) => {
                let amount = (amount + masked.map_or(0.0, |m| m[8])).clamp(-1.0, 1.0);
                if amount == 0.0 {
                    cam
                } else {
                    dehaze(cam, luma, amount, [coeffs[2], coeffs[3]], atmosphere)
                }
            }
            None => cam,
        };
        self.pixel_gain(cam, gain, masked.as_ref(), hood)
    }

    /// Whether rendering needs the image's [`ToneGuide`].
    pub fn needs_guide(&self) -> bool {
        self.local.is_some() || self.dehaze.is_some() || self.masks.as_ref().is_some_and(|m| m.tone)
    }

    /// A pixel's neighborhood, for masks: how bright it is (display-encoded 0–1,
    /// after exposure and the highlight shoulder: what highlights and shadows key on)
    /// and the pixel's detail against it (EV, clamped: what clarity scales). `coeffs`
    /// is the tone guide's at the pixel.
    #[inline]
    pub fn neighborhood(&self, cam: [f32; 3], coeffs: [f32; 2]) -> crate::masks::Neighborhood {
        let own = local::log_luma(self.guide_luma, cam);
        let base0 = coeffs[0] * own + coeffs[1];
        crate::masks::Neighborhood {
            tone: color::srgb_encode(shoulder((base0 + self.log_gain).exp2(), self.white))
                .clamp(0.0, 1.0),
            detail: (own - base0).clamp(-CLARITY_DETAIL_MAX, CLARITY_DETAIL_MAX),
        }
    }

    /// The local gain for one pixel: from its neighborhood's brightness (the base
    /// layer, after exposure and the highlight shoulder, encoded like the output).
    #[inline]
    pub fn local_gain(&self, lt: &LocalTone, cam: [f32; 3], coeffs: [f32; 2]) -> f32 {
        let own = local::log_luma(lt.luma, cam);
        let base0 = coeffs[0] * own + coeffs[1];
        let base = base0 + lt.log_gain;
        let pos =
            ((base - GAIN_LO) / (lt.gain_hi - GAIN_LO)).clamp(0.0, 1.0) * (GAIN_TABLE - 1) as f32;
        let i = pos as usize;
        let j = (i + 1).min(GAIN_TABLE - 1);
        let t = pos - i as f32;
        let gain = lt.table[i][0] + (lt.table[j][0] - lt.table[i][0]) * t;
        if lt.clarity == 0.0 {
            return gain;
        }
        let mid = lt.table[i][1] + (lt.table[j][1] - lt.table[i][1]) * t;
        let detail = (own - base0).clamp(-CLARITY_DETAIL_MAX, CLARITY_DETAIL_MAX);
        gain * (lt.clarity * detail * mid).exp2()
    }

    /// [`RenderPlan::local_gain`] without the table: the definition (and what the GPU
    /// shader computes).
    pub fn local_gain_exact(&self, lt: &LocalTone, cam: [f32; 3], coeffs: [f32; 2]) -> f32 {
        let own = local::log_luma(lt.luma, cam);
        let base0 = coeffs[0] * own + coeffs[1];
        let base = base0 + lt.log_gain;
        let detail = (own - base0).clamp(-CLARITY_DETAIL_MAX, CLARITY_DETAIL_MAX);
        gain_at(base, self.white, lt.shadows, lt.highlights)
            * (lt.clarity * detail * midtone_at(base, self.white)).exp2()
    }

    #[inline]
    fn pixel_gain(
        &self,
        cam: [f32; 3],
        gain: f32,
        masked: Option<&crate::masks::Adjust>,
        hood: crate::masks::Neighborhood,
    ) -> [f32; 3] {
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
        let working = match &self.profile {
            Some(p) => color::apply(&self.prophoto_to_working, p.apply(balanced)),
            None => color::apply(&self.cam_to_working, balanced),
        };
        let mut working = apply_vibrance(working.map(|c| c * gain), self.vibrance);
        if let Some(hsl) = &self.hsl {
            working = crate::adjust::apply_hsl(hsl, working);
        }
        if let Some(g) = &self.grading {
            working = crate::adjust::apply_grading(g, working, self.luma);
        }
        if let (Some(masks), Some(acc)) = (&self.masks, masked) {
            working = masks.apply(working, acc, self.luma, hood);
        }
        let out = color::apply(&self.working_to_out, working);
        let shown = [0, 1, 2].map(|c| lut_lookup3(&self.lut, c, shoulder(out[c], self.white)));
        match &self.rgb_table {
            Some(t) => t.apply(shown),
            None => shown,
        }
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

/// The tone guide a render uses for local highlights/shadows, and which part of the
/// guide's image the render shows (`[x0, y0, x1, y1]` fractions; see
/// [`ToneGuide::map`]). Renders of a crop pass the whole image's guide so the crop
/// looks exactly like that part of the whole.
#[derive(Debug, Clone, Copy)]
pub struct Guided<'a> {
    pub guide: &'a ToneGuide,
    pub rect: [f32; 4],
}

impl<'a> Guided<'a> {
    pub fn whole(guide: &'a ToneGuide) -> Self {
        Self {
            guide,
            rect: [0.0, 0.0, 1.0, 1.0],
        }
    }
}

fn render<P, F>(
    img: &SceneImage,
    settings: &DevelopSettings,
    guided: Option<Guided>,
    to_subpixel: F,
) -> Vec<P>
where
    P: Copy + Default + Send + Sync,
    F: Fn(f32) -> P + Sync,
{
    // Spot removal repairs the scene first. Only for whole images: a part (zoom
    // region) needs spots applied by the caller, who has the pixels around it.
    let spotted;
    let img = if settings.spots.is_empty() || guided.is_some_and(|g| g.rect != [0.0, 0.0, 1.0, 1.0])
    {
        img
    } else {
        let mut s = img.clone();
        s.apply_spots(&settings.spots, img.orientation);
        spotted = s;
        &spotted
    };
    let plan = plan(&img.color, settings);
    // Local tone mapping needs a guide: the caller's (cached, or the whole image's for
    // a crop), else computed here from this image.
    let computed;
    let guided = match (plan.needs_guide(), guided) {
        (false, _) => None,
        (true, Some(g)) => Some(g),
        (true, None) => {
            computed = ToneGuide::compute(img);
            Some(Guided::whole(&computed))
        }
    };
    let map = guided.map(|g| (g.guide, g.guide.map(img.width, img.height, g.rect)));
    // Masks: where each pixel sits on the displayed photo.
    let frame = plan.masks.as_ref().map(|_| {
        let rect = guided.map_or([0.0, 0.0, 1.0, 1.0], |g| g.rect);
        let full = (
            img.width as f32 / (rect[2] - rect[0]).max(1e-6),
            img.height as f32 / (rect[3] - rect[1]).max(1e-6),
        );
        let frame =
            crate::masks::MaskFrame::new(img.width, img.height, rect, img.orientation, full);
        // Brush masks, rasterized once for this render.
        let alphas = plan
            .masks
            .as_ref()
            .map(|m| m.paint(frame.size))
            .unwrap_or_default();
        (frame, alphas)
    });
    let width = img.width.max(1);
    let mut out = vec![P::default(); img.pixels.len() * 3];
    let work = |(row, (dst, src)): (usize, (&mut [P], &[[f32; 3]]))| {
        for (x, (d, s)) in dst.chunks_exact_mut(3).zip(src).enumerate() {
            let at = frame
                .as_ref()
                .map(|(f, alphas)| (f.at(x, row), f.size, &alphas[..]));
            let rgb = match &map {
                Some((guide, m)) => {
                    let (gx, gy) = m.at(x, row);
                    plan.pixel_full(*s, Some((guide.sample(gx, gy), m.atmosphere)), at)
                }
                None => plan.pixel_full(*s, None, at),
            };
            d[0] = to_subpixel(rgb[0]);
            d[1] = to_subpixel(rgb[1]);
            d[2] = to_subpixel(rgb[2]);
        }
    };
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        out.par_chunks_exact_mut(width * 3)
            .zip(img.pixels.par_chunks_exact(width))
            .enumerate()
            .for_each(work);
    }
    #[cfg(not(feature = "parallel"))]
    out.chunks_exact_mut(width * 3)
        .zip(img.pixels.chunks_exact(width))
        .enumerate()
        .for_each(work);
    out
}

/// Render to 8-bit sRGB (not yet rotated; see [`SceneImage::orientation`]).
pub fn render_srgb8(img: &SceneImage, settings: &DevelopSettings) -> RgbImage {
    render_srgb8_guided(img, settings, None)
}

/// [`render_srgb8`] with a precomputed tone guide (see [`Guided`]).
pub fn render_srgb8_guided(
    img: &SceneImage,
    settings: &DevelopSettings,
    guided: Option<Guided>,
) -> RgbImage {
    let buf = render(img, settings, guided, |v| (v * 255.0 + 0.5) as u8);
    ImageBuffer::from_raw(img.width as u32, img.height as u32, buf)
        .expect("buffer matches dimensions")
}

/// Render to 16-bit sRGB, for TIFF export.
pub fn render_srgb16(
    img: &SceneImage,
    settings: &DevelopSettings,
) -> ImageBuffer<Rgb<u16>, Vec<u16>> {
    let buf = render(img, settings, None, |v| (v * 65535.0 + 0.5) as u16);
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
            model_exposure: 0.0,
            display_referred: false,
            profile: None,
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
            (155..180).contains(&p[1]),
            "18% gray should land where Camera Raw puts it, got {p:?}"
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
        let (deep, shadow, bright, top) = (0.004, 0.03, 0.4, 0.6);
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
            model_exposure: 0.0,
            display_referred: false,
            profile: None,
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
            model_exposure: 0.0,
            display_referred: false,
            profile: None,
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
        let sat = 1.16;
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
            detail: false,
            lens: false,
            curve: false,
            color_mixer: false,
            color_grading: false,
            masks: false,
            ..Default::default()
        };
        assert!(none.is_empty());
        assert_eq!(none.apply(&look, &photo), photo);
    }

    #[test]
    fn exposure_brightens_by_stops() {
        // (Version 2's base is a straight line without its contrast.)
        let s0 = DevelopSettings {
            contrast: -100.0,
            process: 2,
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

    #[test]
    fn old_edits_keep_process_1_and_new_ones_get_the_current_version() {
        let old: DevelopSettings =
            serde_json::from_str(r#"{"exposure":0.5,"highlights":-40.0}"#).unwrap();
        assert_eq!(old.process, 1);
        assert_eq!(DevelopSettings::default().process, CURRENT_PROCESS);
        // A v1 edit with nothing moved is still "no edit".
        let blank_v1 = DevelopSettings {
            process: 1,
            ..Default::default()
        };
        assert!(blank_v1.is_default());
        // They were on Safelight's profile.
        assert_eq!(old.profile, ProfileChoice::Safelight);
        assert_eq!(DevelopSettings::default().profile, ProfileChoice::Camera);
        // Without highlights/shadows, versions 1 and 2 render identically.
        let scene = textured_bright_scene();
        let s2 = DevelopSettings {
            exposure: 0.7,
            contrast: 30.0,
            whites: -20.0,
            process: 2,
            ..Default::default()
        };
        let s1 = DevelopSettings {
            process: 1,
            ..s2.clone()
        };
        assert_eq!(render_srgb8(&scene, &s1), render_srgb8(&scene, &s2));
        // Sync/presets carry the process version with the tone group.
        let merged = SettingGroups::default().apply(&blank_v1, &DevelopSettings::default());
        assert_eq!(merged.process, 1);
    }

    #[test]
    fn version_3_brightens_the_base_and_leaves_older_edits_alone() {
        let mut scene = flat([0.1; 3], [1.0; 3]);
        scene.color.model_exposure = 0.25;
        let at = |scene: &SceneImage, process| {
            let s = DevelopSettings {
                process,
                ..Default::default()
            };
            render_srgb16(scene, &s).get_pixel(0, 0).0[1] as f32 / 65535.0
        };
        let (old, new) = (at(&scene, 2), at(&scene, 3));
        let ev = (color::srgb_decode(new) / color::srgb_decode(old)).log2();
        assert!(ev > 1.0, "only {ev} EV brighter");
        // The camera's exposure is part of that, and only of that.
        scene.color.model_exposure = 0.0;
        assert_eq!(at(&scene, 2), old);
        assert!(at(&scene, 3) < new);
        // On a camera profile, only the exposure differs.
        scene.color.profile = Some(std::sync::Arc::new(test_profile()));
        assert_eq!(at(&scene, 2), at(&scene, 3));
        scene.color.model_exposure = 0.25;
        assert!(at(&scene, 3) > at(&scene, 2));
    }

    #[test]
    fn the_process_version_goes_with_what_is_copied() {
        let with = |process, profile| DevelopSettings {
            process,
            profile,
            contrast: 10.0,
            ..Default::default()
        };
        use ProfileChoice::{Camera, Safelight};
        let groups = |tone, presence| SettingGroups {
            tone,
            presence,
            ..SettingGroups::default()
        };
        let version = |g: SettingGroups, from: &DevelopSettings, onto: &DevelopSettings| {
            g.apply(from, onto).process
        };
        let new = DevelopSettings::default();
        // A Lightroom-like look from before version 3 doesn't darken a new photo.
        assert_eq!(version(groups(true, true), &with(2, Camera), &new), 3);
        assert_eq!(version(groups(false, true), &with(2, Camera), &new), 3);
        // An old Safelight look is copied as it looks.
        assert_eq!(version(groups(true, true), &with(2, Safelight), &new), 2);
        assert_eq!(version(groups(false, true), &with(2, Safelight), &new), 2);
        // Only the tone sliders: the base stays the photo's own...
        assert_eq!(version(groups(true, false), &new, &with(2, Safelight)), 2);
        assert_eq!(version(groups(true, false), &with(2, Safelight), &new), 3);
        // ...unless they mean something else.
        assert_eq!(version(groups(true, false), &with(1, Safelight), &new), 1);
        assert_eq!(version(groups(true, false), &new, &with(1, Safelight)), 3);
        // Choosing Safelight's profile gives today's; staying on it changes nothing.
        let mut s = with(2, Camera);
        s.choose_profile(Safelight, None);
        assert_eq!((s.process, s.profile), (3, Safelight));
        let mut s = with(2, Safelight);
        s.choose_profile(Safelight, None);
        assert_eq!(s.process, 2);
        // Updating is offered where it would change something.
        assert!(with(2, Safelight).outdated(true) && with(2, Camera).outdated(false));
        assert!(!with(2, Camera).outdated(true) && !with(3, Safelight).outdated(true));
    }

    fn test_profile() -> Profile {
        Profile {
            name: "Test".into(),
            temperature1: 2856.0,
            temperature2: 6504.0,
            forward1: Some(color::IDENTITY),
            forward2: None,
            hue_sat1: None,
            hue_sat2: None,
            look: None,
            tone_curve: Vec::new(),
        }
    }

    /// Left half dark, right half bright, both with fine texture.
    fn textured_bright_scene() -> SceneImage {
        let (w, h) = (240, 120);
        let pixels = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let level = if x < w / 2 { 0.03 } else { 0.7 };
                let texture = if (x / 3 + y / 3) % 2 == 0 { 1.15 } else { 0.87 };
                [level * texture; 3]
            })
            .collect();
        SceneImage {
            width: w,
            height: h,
            pixels,
            color: color_with([1.0; 3]),
            orientation: 1,
        }
    }

    #[test]
    fn local_highlights_darken_bright_regions_but_keep_their_texture() {
        let scene = textured_bright_scene();
        let luma = |img: &RgbImage, x: u32, y: u32| img.get_pixel(x, y).0[1] as f32;
        let base = render_srgb8(&scene, &DevelopSettings::default());
        let v2 = render_srgb8(
            &scene,
            &DevelopSettings {
                highlights: -100.0,
                ..Default::default()
            },
        );
        let v1 = render_srgb8(
            &scene,
            &DevelopSettings {
                highlights: -100.0,
                process: 1,
                ..Default::default()
            },
        );
        assert!(
            luma(&v2, 200, 60) < luma(&base, 200, 60) - 20.0,
            "bright side darkens"
        );
        assert!(
            (luma(&v2, 40, 60) - luma(&base, 40, 60)).abs() <= 2.0,
            "dark side untouched"
        );
        // v1 bends the curve; v2 scales whole neighborhoods: the gain on the light and
        // dark squares of the bright side's texture is (nearly) the same, so the texture's
        // ratios survive.
        assert_ne!(v1, v2);
        let s = DevelopSettings {
            highlights: -100.0,
            ..Default::default()
        };
        let plan = plan(&scene.color, &s);
        let lt = plan.local.clone().expect("local tone on");
        let guide = ToneGuide::compute(&scene);
        let map = guide.map(scene.width, scene.height, [0.0, 0.0, 1.0, 1.0]);
        let gain = |x: usize, y: usize| {
            let (gx, gy) = map.at(x, y);
            let c = guide.sample(gx, gy);
            plan.local_gain(&lt, scene.pixels[y * scene.width + x], [c[0], c[1]])
        };
        let (light, dark) = (gain(180, 60), gain(180, 63));
        assert!(light < 0.6 && dark < 0.6, "darkened: {light}, {dark}");
        assert!(
            (light / dark - 1.0).abs() < 0.05,
            "texture squares get different gains: {light} vs {dark}"
        );
        // Shadows +100 opens the dark side and leaves the bright side alone.
        let open = render_srgb8(
            &scene,
            &DevelopSettings {
                shadows: 100.0,
                ..Default::default()
            },
        );
        assert!(luma(&open, 40, 60) > luma(&base, 40, 60) + 15.0);
        assert!((luma(&open, 200, 60) - luma(&base, 200, 60)).abs() <= 2.0);
    }

    #[test]
    fn a_crop_rendered_with_the_whole_guide_matches_the_whole_render() {
        let scene = textured_bright_scene();
        let s = DevelopSettings {
            highlights: -80.0,
            shadows: 70.0,
            ..Default::default()
        };
        let guide = ToneGuide::compute(&scene);
        let whole = render_srgb8_guided(&scene, &s, Some(Guided::whole(&guide)));
        let (x, y, w, h) = (100, 30, 60, 40);
        let rect = [
            x as f32 / 240.0,
            y as f32 / 120.0,
            (x + w) as f32 / 240.0,
            (y + h) as f32 / 120.0,
        ];
        let part = render_srgb8_guided(
            &scene.crop((x, y, w, h)),
            &s,
            Some(Guided {
                guide: &guide,
                rect,
            }),
        );
        for py in 0..h as u32 {
            for px in 0..w as u32 {
                let (a, b) = (
                    part.get_pixel(px, py).0,
                    whole.get_pixel(px + x as u32, py + y as u32).0,
                );
                assert!(
                    a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 1),
                    "({px}, {py}): {a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn tabulated_local_gain_matches_the_definition() {
        for (exposure, highlights, shadows) in [
            (0.0, -100.0, 100.0),
            (2.5, 60.0, -100.0),
            (-3.0, -40.0, 30.0),
        ] {
            let s = DevelopSettings {
                exposure,
                highlights,
                shadows,
                ..Default::default()
            };
            let plan = plan(&color_with([2.0, 1.0, 1.5]), &s);
            let lt = plan.local.clone().unwrap();
            for i in 0..4000 {
                let cam = [((i as f32 / 4000.0) * 26.0 - 22.0).exp2(); 3];
                for coeffs in [[1.0, 0.0], [0.3, -2.0], [0.8, 0.5]] {
                    let (a, b) = (
                        plan.local_gain(&lt, cam, coeffs),
                        plan.local_gain_exact(&lt, cam, coeffs),
                    );
                    assert!((a / b - 1.0).abs() < 2e-4, "{cam:?} {coeffs:?}: {a} vs {b}");
                }
            }
        }
    }
}
