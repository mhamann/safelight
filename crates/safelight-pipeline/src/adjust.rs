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
}

impl Curves {
    pub fn is_identity(&self) -> bool {
        [&self.master, &self.red, &self.green, &self.blue]
            .iter()
            .all(|c| curve_is_identity(c))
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
    tone.iter()
        .map(|&t| {
            let m = master.as_ref().map_or(t, |s| s.eval(t));
            [0, 1, 2].map(|c| channels[c].as_ref().map_or(m, |s| s.eval(m)))
        })
        .collect()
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
