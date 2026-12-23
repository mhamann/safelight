//! Point curves and the color mixer (HSL).
//!
//! - **Curves**: a master curve and one per channel, each a set of `[input, output]`
//!   points in 0–1 display (encoded) units, joined by a monotone cubic (Fritsch–Carlson)
//!   so it never overshoots between points. They act after Safelight's tone curve and
//!   are folded into the same lookup table, so they cost nothing per pixel.
//! - **Color mixer**: eight hue bands (red, orange, yellow, green, aqua, blue, purple,
//!   magenta), each with a hue shift, saturation and luminance control. A pixel's hue
//!   blends the two nearest bands' adjustments. Luminance scales with saturation, so
//!   grays never move.

use serde::{Deserialize, Serialize};

/// `[input, output]` points, 0–1.
pub type Curve = Vec<[f32; 2]>;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Curves {
    pub master: Curve,
    pub red: Curve,
    pub green: Curve,
    pub blue: Curve,
    /// Region sliders, applied before the point curves.
    pub parametric: Parametric,
}

impl Curves {
    pub fn is_identity(&self) -> bool {
        [&self.master, &self.red, &self.green, &self.blue]
            .iter()
            .all(|c| curve_is_identity(c))
            && self.parametric.is_identity()
    }
}

/// Every point on the diagonal (including no points).
pub fn curve_is_identity(c: &Curve) -> bool {
    c.iter().all(|p| (p[0] - p[1]).abs() < 1e-6)
}

/// A monotone cubic through `points` (sorted by input; ends extended flat). Linear
/// (identity) with fewer than two points.
#[derive(Debug, Clone)]
pub struct Spline {
    xs: Vec<f32>,
    ys: Vec<f32>,
    slopes: Vec<f32>,
}

impl Spline {
    pub fn new(points: &[[f32; 2]]) -> Option<Spline> {
        let mut pts: Vec<[f32; 2]> = points
            .iter()
            .map(|p| [p[0].clamp(0.0, 1.0), p[1].clamp(0.0, 1.0)])
            .collect();
        pts.sort_by(|a, b| a[0].total_cmp(&b[0]));
        pts.dedup_by(|a, b| (a[0] - b[0]).abs() < 1e-6);
        if pts.len() < 2 {
            return None;
        }
        let n = pts.len();
        let xs: Vec<f32> = pts.iter().map(|p| p[0]).collect();
        let ys: Vec<f32> = pts.iter().map(|p| p[1]).collect();
        let d: Vec<f32> = (0..n - 1)
            .map(|i| (ys[i + 1] - ys[i]) / (xs[i + 1] - xs[i]))
            .collect();
        let mut m = vec![0.0f32; n];
        m[0] = d[0];
        m[n - 1] = d[n - 2];
        for i in 1..n - 1 {
            m[i] = if d[i - 1] * d[i] <= 0.0 {
                0.0
            } else {
                (d[i - 1] + d[i]) / 2.0
            };
        }
        // Fritsch–Carlson: limit slopes so each segment stays monotone.
        for i in 0..n - 1 {
            if d[i] == 0.0 {
                m[i] = 0.0;
                m[i + 1] = 0.0;
                continue;
            }
            let (a, b) = (m[i] / d[i], m[i + 1] / d[i]);
            let s = a * a + b * b;
            if s > 9.0 {
                let t = 3.0 / s.sqrt();
                m[i] = t * a * d[i];
                m[i + 1] = t * b * d[i];
            }
        }
        Some(Spline { xs, ys, slopes: m })
    }

    pub fn eval(&self, x: f32) -> f32 {
        let n = self.xs.len();
        if x <= self.xs[0] {
            return self.ys[0];
        }
        if x >= self.xs[n - 1] {
            return self.ys[n - 1];
        }
        let i = self.xs.partition_point(|&v| v <= x) - 1;
        let h = self.xs[i + 1] - self.xs[i];
        let t = (x - self.xs[i]) / h;
        let (t2, t3) = (t * t, t * t * t);
        let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
        let h10 = t3 - 2.0 * t2 + t;
        let h01 = -2.0 * t3 + 3.0 * t2;
        let h11 = t3 - t2;
        (h00 * self.ys[i]
            + h10 * h * self.slopes[i]
            + h01 * self.ys[i + 1]
            + h11 * h * self.slopes[i + 1])
            .clamp(0.0, 1.0)
    }
}

/// Fold the curves into a tone LUT: per channel, `channel(master(tone(x)))`.
pub fn apply_curves(tone: &[f32], curves: &Curves) -> Vec<[f32; 3]> {
    apply_curves3(&tone.iter().map(|&t| [t; 3]).collect::<Vec<_>>(), curves)
}

/// [`apply_curves`] on a LUT that already differs per channel.
pub fn apply_curves3(tone: &[[f32; 3]], curves: &Curves) -> Vec<[f32; 3]> {
    let spline = |c: &Curve| {
        if curve_is_identity(c) {
            None
        } else {
            Spline::new(c)
        }
    };
    let (master, channels) = (
        spline(&curves.master),
        [
            spline(&curves.red),
            spline(&curves.green),
            spline(&curves.blue),
        ],
    );
    let parametric = (!curves.parametric.is_identity()).then_some(&curves.parametric);
    // The tone LUT rises with its index; keep the parametric curve's output rising too.
    let mut floor = [f32::NEG_INFINITY; 3];
    tone.iter()
        .map(|t3| {
            [0, 1, 2].map(|c| {
                let t = match parametric {
                    Some(p) => {
                        floor[c] = floor[c].max(p.eval(t3[c]).clamp(0.0, 1.0));
                        floor[c]
                    }
                    None => t3[c],
                };
                let m = master.as_ref().map_or(t, |s| s.eval(t));
                channels[c].as_ref().map_or(m, |s| s.eval(m))
            })
        })
        .collect()
}

/// Lightroom's parametric (region) curve: shadows, darks, lights and highlights
/// (−100…100) raise or lower their part of the tone range, which the three splits
/// (0–100, in display units) divide.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Parametric {
    pub shadows: f32,
    pub darks: f32,
    pub lights: f32,
    pub highlights: f32,
    pub shadow_split: f32,
    pub midtone_split: f32,
    pub highlight_split: f32,
}

impl Default for Parametric {
    fn default() -> Self {
        Self {
            shadows: 0.0,
            darks: 0.0,
            lights: 0.0,
            highlights: 0.0,
            shadow_split: 25.0,
            midtone_split: 50.0,
            highlight_split: 75.0,
        }
    }
}

/// A region slider at ±100 moves its region's middle by this much (display units).
const PARAMETRIC_RANGE: f32 = 0.15;

impl Parametric {
    pub fn is_identity(&self) -> bool {
        [self.shadows, self.darks, self.lights, self.highlights]
            .iter()
            .all(|v| *v == 0.0)
    }

    /// The curve at `x` (display units, 0–1). Each region adds a smooth bump centered
    /// in it and reaching into its neighbors; the ends stay put. Not necessarily
    /// monotone at extreme settings: [`apply_curves`] makes the result so.
    pub fn eval(&self, x: f32) -> f32 {
        let s = [
            0.0,
            (self.shadow_split / 100.0).clamp(0.05, 0.95),
            (self.midtone_split / 100.0).clamp(0.05, 0.95),
            (self.highlight_split / 100.0).clamp(0.05, 0.95),
            1.0,
        ];
        let amounts = [self.shadows, self.darks, self.lights, self.highlights];
        let mut y = x;
        for (r, a) in amounts.iter().enumerate() {
            if *a == 0.0 {
                continue;
            }
            let (lo, hi) = (s[r], s[r + 1].max(s[r] + 1e-3));
            let center = (lo + hi) / 2.0;
            let half = hi - lo;
            let d = (x - center) / half;
            if d.abs() < 1.0 {
                let bump = (std::f32::consts::FRAC_PI_2 * d).cos().powi(2);
                y += a / 100.0 * PARAMETRIC_RANGE * bump;
            }
        }
        // Keep black and white where they are.
        let ends = (x / 0.04).min((1.0 - x) / 0.04).clamp(0.0, 1.0);
        x + (y - x) * ends
    }
}

/// The color mixer: −100…100 per band (red, orange, yellow, green, aqua, blue,
/// purple, magenta).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Hsl {
    pub hue: [f32; 8],
    pub saturation: [f32; 8],
    pub luminance: [f32; 8],
}

/// Band centers, degrees.
pub const BAND_HUES: [f32; 8] = [0.0, 30.0, 60.0, 120.0, 180.0, 240.0, 270.0, 300.0];
pub const BAND_NAMES: [&str; 8] = [
    "Red", "Orange", "Yellow", "Green", "Aqua", "Blue", "Purple", "Magenta",
];
/// Hue ±100 shifts by this many degrees; luminance ±100 by this many EV.
const MAX_HUE_SHIFT: f32 = 30.0;
const MAX_LUM_EV: f32 = 1.0;

impl Hsl {
    pub fn is_identity(&self) -> bool {
        self.hue
            .iter()
            .chain(&self.saturation)
            .chain(&self.luminance)
            .all(|v| *v == 0.0)
    }

    /// Per band: (hue shift in degrees, saturation factor − 1, luminance EV).
    pub fn plan(&self) -> Option<[[f32; 3]; 8]> {
        (!self.is_identity()).then(|| {
            std::array::from_fn(|i| {
                [
                    self.hue[i] / 100.0 * MAX_HUE_SHIFT,
                    self.saturation[i] / 100.0,
                    self.luminance[i] / 100.0 * MAX_LUM_EV,
                ]
            })
        })
    }
}

/// Blend weights for a hue (degrees): the two bands around it, linearly.
#[inline]
pub fn band_weights(hue_deg: f32) -> (usize, usize, f32) {
    let h = hue_deg.rem_euclid(360.0);
    for i in 0..8 {
        let a = BAND_HUES[i];
        let b = if i == 7 { 360.0 } else { BAND_HUES[i + 1] };
        if h >= a && h < b {
            return (i, (i + 1) % 8, (h - a) / (b - a));
        }
    }
    (0, 1, 0.0)
}

/// Apply the color mixer to a linear RGB color.
#[inline]
pub fn apply_hsl(plan: &[[f32; 3]; 8], rgb: [f32; 3]) -> [f32; 3] {
    let [h, s, v] = crate::dcp::rgb_to_hsv(rgb.map(|c| c.max(0.0)));
    if s <= 0.0 || v <= 0.0 {
        return rgb;
    }
    let (a, b, t) = band_weights(h * 60.0);
    let mix = |k: usize| plan[a][k] * (1.0 - t) + plan[b][k] * t;
    let h = h + mix(0) / 60.0;
    let s2 = (s * (1.0 + mix(1))).clamp(0.0, 1.0);
    let v = v * (mix(2) * s).exp2();
    crate::dcp::hsv_to_rgb([h, s2, v])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splines_hit_their_points_and_stay_monotone() {
        let s = Spline::new(&[[0.0, 0.0], [0.25, 0.15], [0.75, 0.85], [1.0, 1.0]]).unwrap();
        assert!((s.eval(0.25) - 0.15).abs() < 1e-6 && (s.eval(0.75) - 0.85).abs() < 1e-6);
        let mut prev = -1.0;
        for i in 0..=1000 {
            let y = s.eval(i as f32 / 1000.0);
            assert!(y >= prev - 1e-6);
            prev = y;
        }
        assert!(Spline::new(&[[0.5, 0.5]]).is_none());
        assert!(curve_is_identity(&vec![[0.0, 0.0], [1.0, 1.0]]));
    }

    #[test]
    fn curves_fold_into_the_lut() {
        let tone: Vec<f32> = (0..5).map(|i| i as f32 / 4.0).collect();
        let curves = Curves {
            master: vec![[0.0, 0.1], [1.0, 1.0]],
            blue: vec![[0.0, 0.0], [1.0, 0.5]],
            ..Default::default()
        };
        let lut = apply_curves(&tone, &curves);
        assert!((lut[0][0] - 0.1).abs() < 1e-6, "master lifts blacks");
        assert!((lut[4][2] - 0.5).abs() < 1e-6, "blue channel pulled down");
        assert!((lut[4][1] - 1.0).abs() < 1e-6);
        let none = apply_curves(&tone, &Curves::default());
        assert!(
            none.iter()
                .zip(&tone)
                .all(|(l, t)| l.iter().all(|c| c == t))
        );
    }

    #[test]
    fn mixer_moves_only_its_colors() {
        let mut hsl = Hsl::default();
        hsl.saturation[5] = -100.0; // blue
        hsl.luminance[0] = 50.0; // red
        let plan = hsl.plan().unwrap();
        let blue = apply_hsl(&plan, [0.1, 0.1, 0.8]);
        let [_, s, _] = crate::dcp::rgb_to_hsv(blue);
        assert!(s < 0.05, "blue desaturated: {blue:?}");
        let gray = apply_hsl(&plan, [0.4, 0.4, 0.4]);
        assert_eq!(gray, [0.4, 0.4, 0.4]);
        let red = apply_hsl(&plan, [0.8, 0.1, 0.1]);
        assert!(red[0] > 0.8, "red brightened: {red:?}");
        let green = apply_hsl(&plan, [0.1, 0.8, 0.1]);
        assert!((green[1] - 0.8).abs() < 1e-5, "green untouched: {green:?}");
        // Bands blend: orange-red (15°) gets half the red adjustment.
        assert_eq!(band_weights(15.0), (0, 1, 0.5));
        assert_eq!(band_weights(330.0).0, 7);
    }
}

/// One color grading wheel: a tint (hue in degrees, saturation 0–100) and a
/// luminance shift (−100…100).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Wheel {
    pub hue: f32,
    pub saturation: f32,
    pub luminance: f32,
}

/// Color grading (Lightroom's three-way wheels plus global): shadows, midtones and
/// highlights each tinted and brightened in their tonal range; `blending` (0–100)
/// widens the ranges' overlap, `balance` (−100…100) moves them toward the shadows
/// (negative) or the highlights (positive).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorGrading {
    pub shadows: Wheel,
    pub midtones: Wheel,
    pub highlights: Wheel,
    pub global: Wheel,
    pub blending: f32,
    pub balance: f32,
}

impl Default for ColorGrading {
    fn default() -> Self {
        Self {
            shadows: Wheel::default(),
            midtones: Wheel::default(),
            highlights: Wheel::default(),
            global: Wheel::default(),
            blending: 50.0,
            balance: 0.0,
        }
    }
}

/// Wheel luminance ±100 moves its range by this many EV.
const GRADE_LUM_EV: f32 = 1.0;

/// Color grading resolved for rendering: per wheel (shadows, midtones, highlights,
/// global) the tint as a chroma vector (strength · cos/sin hue) and the luminance
/// (EV), and the tonal ranges: where shadows end and highlights begin (encoded
/// luminance) and the transitions' half-width.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradePlan {
    pub wheels: [[f32; 3]; 4],
    pub ranges: [f32; 3],
}

impl ColorGrading {
    pub fn is_identity(&self) -> bool {
        [self.shadows, self.midtones, self.highlights, self.global]
            .iter()
            .all(|w| w.saturation == 0.0 && w.luminance == 0.0)
    }

    pub fn plan(&self) -> Option<GradePlan> {
        if self.is_identity() {
            return None;
        }
        let wheel = |w: Wheel| {
            let strength = (w.saturation / 100.0).clamp(0.0, 1.0);
            let (sin, cos) = w.hue.to_radians().sin_cos();
            [
                strength * cos,
                strength * sin,
                w.luminance.clamp(-100.0, 100.0) / 100.0 * GRADE_LUM_EV,
            ]
        };
        let shift = -0.2 * (self.balance / 100.0).clamp(-1.0, 1.0);
        let width = 0.05 + 0.3 * (self.blending / 100.0).clamp(0.0, 1.0);
        Some(GradePlan {
            wheels: [
                wheel(self.shadows),
                wheel(self.midtones),
                wheel(self.highlights),
                wheel(self.global),
            ],
            ranges: [0.33 + shift, 0.67 + shift, width],
        })
    }
}

/// Shadows, midtones and highlights weights (summing to 1) for a pixel whose
/// display-encoded luminance is `t`.
#[inline]
pub fn grade_weights(t: f32, ranges: [f32; 3]) -> [f32; 3] {
    let [c1, c2, w] = ranges;
    let smooth = |e0: f32, e1: f32, x: f32| {
        let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    let shadows = 1.0 - smooth(c1 - w, c1 + w, t);
    let highlights = smooth(c2 - w, c2 + w, t);
    [shadows, (1.0 - shadows - highlights).max(0.0), highlights]
}

/// Apply color grading to a linear working color (Rec.2020).
#[inline]
pub fn apply_grading(g: &GradePlan, c: [f32; 3], luma: [f32; 3]) -> [f32; 3] {
    let y = (luma[0] * c[0] + luma[1] * c[1] + luma[2] * c[2]).max(0.0);
    let t = crate::color::srgb_encode(y.min(1.0));
    let [ws, wm, wh] = grade_weights(t, g.ranges);
    let mut acc = [0.0f32; 3];
    for (k, wt) in [ws, wm, wh, 1.0].into_iter().enumerate() {
        (0..3).for_each(|i| acc[i] += wt * g.wheels[k][i]);
    }
    let [a, b, ev] = acc;
    let gain = ev.exp2();
    let mut out = c.map(|v| v * gain);
    let strength = (a * a + b * b).sqrt().min(1.0);
    if strength > 0.0 {
        let tint = crate::masks::cast_color(b.atan2(a).to_degrees(), luma);
        out = [0, 1, 2].map(|k| out[k] * (1.0 + strength * (tint[k] - 1.0)));
    }
    out
}

#[cfg(test)]
mod parametric_tests {
    use super::*;

    #[test]
    fn regions_move_their_tones_and_keep_the_ends() {
        let p = Parametric {
            shadows: 100.0,
            highlights: -100.0,
            ..Default::default()
        };
        assert!(p.eval(0.125) > 0.125 + 0.1, "shadows up");
        assert!(p.eval(0.875) < 0.875 - 0.1, "highlights down");
        assert!((p.eval(0.5) - 0.5).abs() < 1e-6, "middle untouched");
        assert_eq!((p.eval(0.0), p.eval(1.0)), (0.0, 1.0));
        // Folded into the LUT, monotone even when pushed hard.
        let tone: Vec<f32> = (0..=255).map(|i| i as f32 / 255.0).collect();
        let hard = Curves {
            parametric: Parametric {
                darks: -100.0,
                lights: 100.0,
                shadow_split: 10.0,
                midtone_split: 20.0,
                highlight_split: 30.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let lut = apply_curves(&tone, &hard);
        assert!(lut.windows(2).all(|w| w[1][0] >= w[0][0]));
        assert!(!hard.is_identity() && Curves::default().is_identity());
    }
}

#[cfg(test)]
mod grading_tests {
    use super::*;

    #[test]
    fn grading_tints_its_range_and_keeps_luminance() {
        let luma = crate::color::REC2020_TO_XYZ[1];
        let g = ColorGrading {
            shadows: Wheel {
                hue: 220.0,
                saturation: 60.0,
                luminance: 0.0,
            },
            highlights: Wheel {
                hue: 40.0,
                saturation: 60.0,
                luminance: 0.0,
            },
            ..Default::default()
        }
        .plan()
        .unwrap();
        let y = |c: [f32; 3]| luma[0] * c[0] + luma[1] * c[1] + luma[2] * c[2];
        let dark = apply_grading(&g, [0.01; 3], luma);
        assert!(dark[2] > dark[0], "shadows blue: {dark:?}");
        assert!((y(dark) - 0.01).abs() < 1e-5);
        let bright = apply_grading(&g, [0.8; 3], luma);
        assert!(bright[0] > bright[2], "highlights warm: {bright:?}");
        // Weights cover everything.
        for t in [0.0, 0.2, 0.5, 0.8, 1.0] {
            let w = grade_weights(t, g.ranges);
            assert!((w.iter().sum::<f32>() - 1.0).abs() < 1e-5);
        }
        assert!(ColorGrading::default().plan().is_none());
    }
}
