//! Profile looks: Adobe's "Adobe Raw" profiles (Adobe Color, Portrait, Landscape,
//! Neutral, Vivid, Monochrome) are Adobe Standard plus a look: a hue/sat/value table
//! applied after the camera profile's own, a tone curve, and a few hidden slider
//! offsets. Creative profiles (Artistic, Vintage, Modern, B&W...) add a 3D RGB table
//! ([`RgbTable`]) applied after the tone curve. They live in Camera Raw's profile XMP
//! files; Safelight can't ship them, but uses the installed ones (read by the catalog,
//! attached to settings before rendering like detections).
//!
//! A look's Amount (0–200%, like Lightroom's) scales all of it: the table's shifts,
//! the curve's bend, the offsets and the RGB table's blend.
//!
//! Adaptive looks ([`Look::adaptive`]) also carry tone settings made for each photo
//! ([`AdaptiveTone`], from auto tone), attached per photo and added underneath the
//! edit's own sliders. Adobe's Adaptive profiles are made by an AI model Safelight
//! doesn't have; these are Safelight's own.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::color::{self, Mat3};
use crate::dcp::HsvTable;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Look {
    pub name: String,
    /// Applied in linear ProPhoto after the camera profile's tables.
    pub table: Option<HsvTable>,
    /// The look's own settings (Lightroom's, mapped): its sliders are added to the
    /// edit's, its curves (point and parametric) go before the edit's.
    pub settings: Box<crate::DevelopSettings>,
    /// Black and white (Adobe Monochrome, the B&W looks).
    pub grayscale: bool,
    /// A creative profile's 3D table, and how much of it applies at Amount 100%.
    #[serde(default)]
    pub rgb_table: Option<Arc<RgbTable>>,
    #[serde(default)]
    pub rgb_amount: f32,
    /// Tone made for each photo ([`AdaptiveTone`]) goes under the edit's.
    #[serde(default)]
    pub adaptive: bool,
}

/// The tone an adaptive look sets for one photo (slider units, added to the edit's).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct AdaptiveTone {
    pub exposure: f32,
    pub highlights: f32,
    pub shadows: f32,
    pub whites: f32,
    pub blacks: f32,
}

/// A photo's adaptive tone attached for rendering; like [`AttachedLook`], never part
/// of the edit.
#[derive(Debug, Clone, Default)]
pub struct AttachedTone(pub Option<AdaptiveTone>);

impl PartialEq for AttachedTone {
    fn eq(&self, _: &AttachedTone) -> bool {
        true
    }
}

/// A 3D RGB → RGB table (the DNG SDK's `dng_rgb_table`), applied to the rendered
/// image in its own primaries and encoding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RgbTable {
    pub divisions: usize,
    /// Entries `[r][g][b]` (blue fastest), 0–1 in the table's encoding.
    pub samples: Vec<[f32; 3]>,
    /// The DNG SDK's order: 0 sRGB, 1 Adobe RGB, 2 ProPhoto, 3 Display P3, 4 Rec. 2020.
    pub primaries: u8,
    /// 0 linear, 1 sRGB, 2 gamma 1.8, 3 gamma 2.2, 4 Rec. 2020.
    pub gamma: u8,
    /// Out-of-gamut colors keep what the table's clipping took off ("gamut extend").
    pub extend: bool,
    /// The largest blend the table allows (≥ 1).
    pub max_amount: f32,
}

impl RgbTable {
    /// Trilinear lookup of an encoded color (clamped to 0–1).
    pub fn sample(&self, c: [f32; 3]) -> [f32; 3] {
        let n = self.divisions;
        let last = (n - 1) as f32;
        let pos = c.map(|v| v.clamp(0.0, 1.0) * last);
        let i = pos.map(|p| (p as usize).min(n - 2));
        let t = [0, 1, 2].map(|k| pos[k] - i[k] as f32);
        let at = |r: usize, g: usize, b: usize| self.samples[(r * n + g) * n + b];
        let mut out = [0.0f32; 3];
        for (dr, wr) in [(0, 1.0 - t[0]), (1, t[0])] {
            for (dg, wg) in [(0, 1.0 - t[1]), (1, t[1])] {
                for (db, wb) in [(0, 1.0 - t[2]), (1, t[2])] {
                    let w = wr * wg * wb;
                    if w == 0.0 {
                        continue;
                    }
                    let e = at(i[0] + dr, i[1] + dg, i[2] + db);
                    for k in 0..3 {
                        out[k] += e[k] * w;
                    }
                }
            }
        }
        out
    }

    /// Linear sRGB → the table's linear primaries.
    pub fn from_srgb(&self) -> Mat3 {
        let to_xyz: Mat3 = match self.primaries {
            1 => ADOBE_RGB_TO_XYZ,
            2 => color::mul(
                &crate::dcp::BRADFORD_D50_TO_D65,
                &crate::dcp::PROPHOTO_TO_XYZ_D50,
            ),
            3 => P3_TO_XYZ,
            4 => color::REC2020_TO_XYZ,
            _ => color::SRGB_TO_XYZ,
        };
        color::mul(
            &color::invert(&to_xyz).expect("primaries are invertible"),
            &color::SRGB_TO_XYZ,
        )
    }
}

/// Adobe RGB (1998), D65.
const ADOBE_RGB_TO_XYZ: Mat3 = [
    [0.576_669, 0.185_558, 0.188_229],
    [0.297_345, 0.627_364, 0.075_291],
    [0.027_031, 0.070_689, 0.991_338],
];
/// Display P3, D65.
const P3_TO_XYZ: Mat3 = [
    [0.486_571, 0.265_668, 0.198_217],
    [0.228_975, 0.691_739, 0.079_287],
    [0.0, 0.045_113, 1.043_944],
];

/// A table's encoding curve (linear → encoded).
#[inline]
pub fn table_encode(gamma: u8, x: f32) -> f32 {
    let x = x.max(0.0);
    match gamma {
        1 => color::srgb_encode(x),
        2 => x.powf(1.0 / 1.8),
        3 => x.powf(1.0 / 2.2),
        4 => {
            if x < 0.018_053_97 {
                4.5 * x
            } else {
                1.099_296_8 * x.powf(0.45) - 0.099_296_8
            }
        }
        _ => x,
    }
}

/// The inverse of [`table_encode`].
#[inline]
pub fn table_decode(gamma: u8, x: f32) -> f32 {
    let x = x.max(0.0);
    match gamma {
        1 => color::srgb_decode(x),
        2 => x.powf(1.8),
        3 => x.powf(2.2),
        4 => {
            if x < 0.081_242_87 {
                x / 4.5
            } else {
                ((x + 0.099_296_8) / 1.099_296_8).powf(1.0 / 0.45)
            }
        }
        _ => x,
    }
}

/// A look's RGB table resolved for one render: applied to the display-encoded sRGB
/// output (after the tone curve, as the DNG spec places it).
#[derive(Debug, Clone, PartialEq)]
pub struct RgbTablePlan {
    pub table: Arc<RgbTable>,
    /// Linear sRGB ↔ the table's primaries.
    pub to_table: Mat3,
    pub from_table: Mat3,
    /// Blend: 0 none, 1 the table's result (more extrapolates).
    pub amount: f32,
}

impl RgbTablePlan {
    pub fn new(table: Arc<RgbTable>, amount: f32) -> RgbTablePlan {
        let to_table = table.from_srgb();
        RgbTablePlan {
            from_table: color::invert(&to_table).expect("invertible"),
            to_table,
            amount: amount.clamp(0.0, table.max_amount.max(1.0)),
            table,
        }
    }

    /// One display-encoded sRGB pixel through the table (the DNG spec's steps: to
    /// the table's space, clip keeping the excess when extending, encode, look up,
    /// decode, add the excess back, return).
    pub fn apply(&self, encoded: [f32; 3]) -> [f32; 3] {
        let t = &self.table;
        let linear = encoded.map(color::srgb_decode);
        let ours = color::apply(&self.to_table, linear);
        let clipped = ours.map(|v| v.clamp(0.0, 1.0));
        let looked = t.sample(clipped.map(|v| table_encode(t.gamma, v)));
        let mut out = looked.map(|v| table_decode(t.gamma, v));
        if t.extend {
            for k in 0..3 {
                out[k] += ours[k] - clipped[k];
            }
        }
        let back =
            color::apply(&self.from_table, out).map(|v| color::srgb_encode(v.clamp(0.0, 1.0)));
        [0, 1, 2].map(|k| (encoded[k] + (back[k] - encoded[k]) * self.amount).clamp(0.0, 1.0))
    }
}

/// The look an edit uses, by name. The look itself isn't stored: callers attach it
/// (see [`crate::DevelopSettings::attach_look`]); unattached it changes nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LookRef {
    pub name: String,
    /// 0–2 (Lightroom's 0–200%); 1 is the look as made.
    #[serde(default = "full")]
    pub amount: f32,
    #[serde(skip)]
    pub data: AttachedLook,
    #[serde(skip)]
    pub tone: AttachedTone,
}

fn full() -> f32 {
    1.0
}

impl LookRef {
    pub fn named(name: impl Into<String>) -> LookRef {
        LookRef {
            name: name.into(),
            amount: 1.0,
            data: AttachedLook::default(),
            tone: AttachedTone::default(),
        }
    }
}

/// A look attached for rendering. Not part of the edit: it compares equal to any
/// other, so attaching one never makes settings look changed.
#[derive(Debug, Clone, Default)]
pub struct AttachedLook(pub Option<Arc<Look>>);

impl PartialEq for AttachedLook {
    fn eq(&self, _: &AttachedLook) -> bool {
        true
    }
}

impl Look {
    /// `settings` as the look renders them at `amount`: its sliders added (scaled),
    /// black and white if it is. Its curves are separate ([`Look::curve_tone`]).
    pub fn adjust(&self, settings: &crate::DevelopSettings, amount: f32) -> crate::DevelopSettings {
        let mut s = settings.clone();
        let l = &self.settings;
        let add = |a: f32, b: f32| (a + b * amount).clamp(-100.0, 100.0);
        s.exposure = (s.exposure + l.exposure * amount).clamp(-5.0, 5.0);
        s.contrast = add(s.contrast, l.contrast);
        s.highlights = add(s.highlights, l.highlights);
        s.shadows = add(s.shadows, l.shadows);
        s.whites = add(s.whites, l.whites);
        s.blacks = add(s.blacks, l.blacks);
        s.clarity = add(s.clarity, l.clarity);
        s.dehaze = add(s.dehaze, l.dehaze);
        s.vibrance = add(s.vibrance, l.vibrance);
        s.saturation = add(s.saturation, l.saturation);
        for i in 0..8 {
            s.hsl.hue[i] = add(s.hsl.hue[i], l.hsl.hue[i]);
            s.hsl.saturation[i] = add(s.hsl.saturation[i], l.hsl.saturation[i]);
            s.hsl.luminance[i] = add(s.hsl.luminance[i], l.hsl.luminance[i]);
        }
        // The look's color grading, unless the edit has its own.
        let none = crate::adjust::ColorGrading::default();
        if s.color_grading == none && l.color_grading != none {
            let mut g = l.color_grading;
            for w in [
                &mut g.shadows,
                &mut g.midtones,
                &mut g.highlights,
                &mut g.global,
            ] {
                w.saturation *= amount;
                w.luminance *= amount;
            }
            s.color_grading = g;
        }
        if self.grayscale && amount > 0.0 {
            s.saturation = -100.0;
            s.vibrance = 0.0;
        }
        s
    }

    /// [`Look::adjust`] plus an adaptive look's tone for this photo (if attached).
    pub fn adjust_for(
        &self,
        settings: &crate::DevelopSettings,
        amount: f32,
        tone: Option<AdaptiveTone>,
    ) -> crate::DevelopSettings {
        let mut s = self.adjust(settings, amount);
        if let Some(t) = tone.filter(|_| self.adaptive) {
            let add = |a: f32, b: f32| (a + b * amount).clamp(-100.0, 100.0);
            s.exposure = (s.exposure + t.exposure * amount).clamp(-5.0, 5.0);
            s.highlights = add(s.highlights, t.highlights);
            s.shadows = add(s.shadows, t.shadows);
            s.whites = add(s.whites, t.whites);
            s.blacks = add(s.blacks, t.blacks);
            // Adaptive tone is local (process version 2).
            s.process = s.process.max(2);
        }
        s
    }

    /// The tone LUT through the look's curves (parametric, master, per channel),
    /// blended toward none by `amount`; the edit's curves follow.
    pub fn curve_tone(&self, tone: &[f32], amount: f32) -> Vec<[f32; 3]> {
        let curves = &self.settings.curves;
        if curves.is_identity() || amount == 0.0 {
            return tone.iter().map(|&t| [t; 3]).collect();
        }
        crate::adjust::apply_curves(tone, curves)
            .into_iter()
            .zip(tone)
            .map(|(c, &t)| c.map(|v| (t + (v - t) * amount).clamp(0.0, 1.0)))
            .collect()
    }

    /// The look table at `amount`: its hue shifts and saturation/value scales
    /// scaled toward none.
    pub fn table_at(&self, amount: f32) -> Option<HsvTable> {
        let t = self.table.as_ref()?;
        if amount == 1.0 {
            return Some(t.clone());
        }
        Some(HsvTable {
            data: t
                .data
                .iter()
                .map(|e| {
                    [
                        e[0] * amount,
                        (1.0 + (e[1] - 1.0) * amount).max(0.0),
                        (1.0 + (e[2] - 1.0) * amount).max(0.0),
                    ]
                })
                .collect(),
            ..t.clone()
        })
    }

    /// The RGB table's plan at `amount`, if the look has one.
    pub fn rgb_plan(&self, amount: f32) -> Option<RgbTablePlan> {
        let t = self.rgb_table.clone()?;
        (amount > 0.0).then(|| RgbTablePlan::new(t, self.rgb_amount * amount))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adjust::Curves;

    #[test]
    fn looks_add_their_offsets_and_curve() {
        let look = Look {
            name: "Test".into(),
            table: None,
            settings: Box::new(crate::DevelopSettings {
                curves: Curves {
                    master: vec![[0.0, 0.0], [0.5, 0.6], [1.0, 1.0]],
                    ..Default::default()
                },
                clarity: 10.0,
                highlights: -12.0,
                shadows: 12.0,
                ..Default::default()
            }),
            grayscale: true,
            rgb_table: None,
            rgb_amount: 0.0,
            adaptive: false,
        };
        let s = crate::DevelopSettings {
            clarity: 95.0,
            shadows: 20.0,
            saturation: 30.0,
            ..Default::default()
        };
        let a = look.adjust(&s, 1.0);
        assert_eq!((a.clarity, a.highlights, a.shadows), (100.0, -12.0, 32.0));
        assert_eq!(a.saturation, -100.0);
        let tone: Vec<f32> = (0..=10).map(|i| i as f32 / 10.0).collect();
        let t = look.curve_tone(&tone, 1.0);
        assert!((t[5][0] - 0.6).abs() < 1e-4, "{:?}", t[5]);
        // At half amount, half the bend and half the offsets.
        let half = look.curve_tone(&tone, 0.5);
        assert!((half[5][1] - 0.55).abs() < 1e-4, "{:?}", half[5]);
        assert_eq!(look.adjust(&s, 0.5).highlights, -6.0);
        assert_eq!((t[0][2], t[10][2]), (0.0, 1.0));
        // Attaching changes nothing about the edit.
        let mut with = LookRef::named("Test");
        with.data.0 = Some(Arc::new(look));
        assert_eq!(with, LookRef::named("Test"));
    }

    /// An identity table in each encoding and primaries changes nothing (in gamut);
    /// a table that inverts colors does, by its amount.
    #[test]
    fn rgb_tables_apply_in_their_own_space() {
        let identity = |n: usize, primaries: u8, gamma: u8| RgbTable {
            divisions: n,
            samples: (0..n * n * n)
                .map(|i| {
                    let (r, g, b) = (i / (n * n), (i / n) % n, i % n);
                    [r, g, b].map(|v| v as f32 / (n - 1) as f32)
                })
                .collect(),
            primaries,
            gamma,
            extend: true,
            max_amount: 1.0,
        };
        let colors = [
            [0.2, 0.5, 0.8],
            [0.9, 0.1, 0.3],
            [0.5, 0.5, 0.5],
            [0.05, 0.02, 0.0],
        ];
        for primaries in 0..5 {
            for gamma in 0..5 {
                let plan = RgbTablePlan::new(Arc::new(identity(17, primaries, gamma)), 1.0);
                for c in colors {
                    let out = plan.apply(c);
                    for k in 0..3 {
                        // Trilinear interpolation of a curve's encoding bends a little
                        // between grid points (most in linear encoding).
                        let tol = if gamma == 0 { 0.03 } else { 0.006 };
                        assert!(
                            (out[k] - c[k]).abs() < tol,
                            "primaries {primaries} gamma {gamma}: {c:?} → {out:?}"
                        );
                    }
                }
            }
        }
        let mut invert = identity(9, 0, 1);
        invert
            .samples
            .iter_mut()
            .for_each(|e| *e = e.map(|v| 1.0 - v));
        let invert = Arc::new(invert);
        let out = RgbTablePlan::new(invert.clone(), 1.0).apply([0.2, 0.5, 0.8]);
        assert!(
            (out[0] - 0.8).abs() < 0.01 && (out[2] - 0.2).abs() < 0.01,
            "{out:?}"
        );
        let half = RgbTablePlan::new(invert, 0.5).apply([0.2, 0.5, 0.8]);
        assert!((half[0] - 0.5).abs() < 0.01, "{half:?}");
    }

    /// An adaptive look adds its photo's tone (scaled by the amount) under the edit;
    /// other looks ignore it, and an unattached tone changes nothing.
    #[test]
    fn adaptive_looks_add_the_photos_tone() {
        let look = Look {
            name: "Adaptive Color".into(),
            table: None,
            settings: Box::default(),
            grayscale: false,
            rgb_table: None,
            rgb_amount: 0.0,
            adaptive: true,
        };
        let tone = AdaptiveTone {
            exposure: 0.8,
            highlights: -40.0,
            shadows: 30.0,
            whites: 10.0,
            blacks: -6.0,
        };
        let edit = crate::DevelopSettings {
            exposure: 0.5,
            shadows: 80.0,
            process: 1,
            ..Default::default()
        };
        let s = look.adjust_for(&edit, 0.5, Some(tone));
        assert_eq!((s.exposure, s.highlights, s.shadows), (0.9, -20.0, 95.0));
        assert_eq!(s.process, 2, "adaptive tone is local");
        assert_eq!(look.adjust_for(&edit, 1.0, None), look.adjust(&edit, 1.0));
        let plain = Look {
            adaptive: false,
            ..look.clone()
        };
        assert_eq!(plain.adjust_for(&edit, 1.0, Some(tone)).exposure, 0.5);
    }

    /// A dark, flat scene: the adaptive tone brightens it.
    #[test]
    fn adaptive_tone_brightens_dark_photos() {
        let (w, h) = (96usize, 64usize);
        let scene = crate::develop::SceneImage {
            width: w,
            height: h,
            pixels: (0..w * h)
                .map(|i| {
                    let v = 0.004 + 0.01 * ((i % w) as f32 / w as f32);
                    [v, v, v]
                })
                .collect(),
            color: crate::develop::CameraColor::srgb(),
            orientation: 1,
        };
        let t = crate::auto::adaptive_tone(&scene, crate::WhiteBalance::AsShot);
        assert!(t.exposure > 1.0, "{t:?}");
    }
}
