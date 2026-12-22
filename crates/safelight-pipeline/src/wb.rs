//! White balance as photographers think of it: color temperature (Kelvin) and tint
//! (green ↔ magenta), converted to and from camera-space multipliers.

use crate::color::{self, Mat3};

pub const MIN_KELVIN: f32 = 2000.0;
pub const MAX_KELVIN: f32 = 25000.0;
/// Tint units match Adobe's DNG SDK (and so Lightroom's slider): 3000 units per unit
/// of Duv, the distance from the Planckian locus in CIE 1960 uv.
const DUV_PER_TINT: f64 = 1.0 / 3000.0;

/// Planckian locus chromaticity (CIE 1931 xy) for 1667–25000 K
/// (Kang et al., 2002 cubic approximation).
fn planck_xy(kelvin: f64) -> (f64, f64) {
    let t = kelvin.clamp(1667.0, 25000.0);
    let (t2, t3) = (t * t, t * t * t);
    let x = if t <= 4000.0 {
        -0.266_123_9e9 / t3 - 0.234_358_9e6 / t2 + 0.877_695_6e3 / t + 0.179_910
    } else {
        -3.025_846_9e9 / t3 + 2.107_037_9e6 / t2 + 0.222_634_7e3 / t + 0.240_390
    };
    let (x2, x3) = (x * x, x * x * x);
    let y = if t <= 2222.0 {
        -1.106_381_4 * x3 - 1.348_110_20 * x2 + 2.185_558_32 * x - 0.202_196_83
    } else if t <= 4000.0 {
        -0.954_947_6 * x3 - 1.374_185_93 * x2 + 2.091_370_15 * x - 0.167_488_67
    } else {
        3.081_758_0 * x3 - 5.873_386_70 * x2 + 3.751_129_97 * x - 0.370_014_83
    };
    (x, y)
}

fn xy_to_uv(x: f64, y: f64) -> (f64, f64) {
    let d = -2.0 * x + 12.0 * y + 3.0;
    (4.0 * x / d, 6.0 * y / d)
}

fn uv_to_xy(u: f64, v: f64) -> (f64, f64) {
    let d = 2.0 * u - 8.0 * v + 4.0;
    (3.0 * u / d, 2.0 * v / d)
}

/// White point (XYZ, Y = 1) for a temperature and tint. Positive tint = magenta.
pub fn white_xyz(kelvin: f32, tint: f32) -> [f32; 3] {
    let k = kelvin as f64;
    let (u, v) = {
        let (x, y) = planck_xy(k);
        xy_to_uv(x, y)
    };
    // Unit normal to the locus, pointing toward green (+v).
    let (u2, v2) = {
        let (x, y) = planck_xy(k * 1.01);
        xy_to_uv(x, y)
    };
    let (du, dv) = (u2 - u, v2 - v);
    let len = (du * du + dv * dv).sqrt().max(1e-12);
    let (mut nu, mut nv) = (-dv / len, du / len);
    if nv < 0.0 {
        (nu, nv) = (-nu, -nv);
    }
    let offset = -(tint as f64) * DUV_PER_TINT;
    let (x, y) = uv_to_xy(u + nu * offset, v + nv * offset);
    [(x / y) as f32, 1.0, ((1.0 - x - y) / y) as f32]
}

/// Camera multipliers (green = 1) that make a light of this temperature/tint neutral,
/// or `None` if this camera can't represent that light (a negative channel response).
fn try_multipliers(xyz_to_cam: &Mat3, kelvin: f32, tint: f32) -> Option<[f32; 3]> {
    let cam = color::apply(
        xyz_to_cam,
        white_xyz(kelvin.clamp(MIN_KELVIN, MAX_KELVIN), tint),
    );
    let m = [cam[1] / cam[0], 1.0, cam[1] / cam[2]];
    m.iter().all(|v| v.is_finite() && *v > 0.0).then_some(m)
}

/// Camera multipliers (green = 1) that make a light of this temperature/tint neutral.
pub fn multipliers(xyz_to_cam: &Mat3, kelvin: f32, tint: f32) -> [f32; 3] {
    try_multipliers(xyz_to_cam, kelvin, tint).unwrap_or([1.0; 3])
}

/// The temperature/tint that best explains a set of multipliers (e.g. as-shot), so the
/// UI can show "As Shot: 5300 K, +8".
pub fn estimate(xyz_to_cam: &Mat3, target: [f32; 3]) -> (f32, f32) {
    let goal = [(target[0] / target[1]).ln(), (target[2] / target[1]).ln()];
    let error = |k: f32, t: f32| {
        // Lights the camera can't represent must never look like a perfect match.
        let Some(m) = try_multipliers(xyz_to_cam, k, t) else {
            return f32::INFINITY;
        };
        let (a, b) = ((m[0] / m[1]).ln() - goal[0], (m[2] / m[1]).ln() - goal[1]);
        a * a + b * b
    };
    // Coarse grid (log-spaced temperature), then shrink the search window around the best.
    let (lo, hi) = (MIN_KELVIN.ln(), MAX_KELVIN.ln());
    let mut best = (6500.0, 0.0, f32::INFINITY);
    for i in 0..=80 {
        let k = (lo + (hi - lo) * i as f32 / 80.0).exp();
        for j in -30..=30 {
            let t = j as f32 * 5.0;
            let e = error(k, t);
            if e < best.2 {
                best = (k, t, e);
            }
        }
    }
    let (mut k_step, mut t_step) = (best.0 * 0.05, 5.0);
    for _ in 0..40 {
        let (k0, t0, _) = best;
        for (dk, dt) in [(1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
            let (k, t) = (
                (k0 + dk * k_step).clamp(MIN_KELVIN, MAX_KELVIN),
                (t0 + dt * t_step).clamp(-150.0, 150.0),
            );
            let e = error(k, t);
            if e < best.2 {
                best = (k, t, e);
            }
        }
        if best.0 == k0 && best.1 == t0 {
            k_step *= 0.5;
            t_step *= 0.5;
        }
    }
    (best.0, best.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANON: Mat3 = [
        [0.6602, -0.0841, -0.0939],
        [-0.4472, 1.2458, 0.2247],
        [-0.0975, 0.2039, 0.6148],
    ];

    #[test]
    fn locus_matches_known_points() {
        // D65 is near 6504 K, slightly above (greenward of) the Planckian locus.
        let (x, y) = planck_xy(6504.0);
        assert!(
            (x - 0.3135).abs() < 0.002 && (y - 0.3237).abs() < 0.003,
            "({x}, {y})"
        );
        let (x, y) = planck_xy(2856.0); // Illuminant A
        assert!(
            (x - 0.4476).abs() < 0.002 && (y - 0.4074).abs() < 0.002,
            "({x}, {y})"
        );
    }

    #[test]
    fn warmer_light_needs_more_blue() {
        let tungsten = multipliers(&CANON, 3000.0, 0.0);
        let daylight = multipliers(&CANON, 5500.0, 0.0);
        let shade = multipliers(&CANON, 7500.0, 0.0);
        assert!(
            tungsten[2] > daylight[2] && daylight[2] > shade[2],
            "{tungsten:?} {daylight:?} {shade:?}"
        );
        assert!(tungsten[0] < daylight[0] && daylight[0] < shade[0]);
        // Magenta tint means the light is magenta, so green gets relatively more gain.
        let magenta = multipliers(&CANON, 5500.0, 50.0);
        assert!(
            magenta[0] < daylight[0] && magenta[2] < daylight[2],
            "{magenta:?} vs {daylight:?}"
        );
    }

    #[test]
    fn srgb_white_is_about_d65() {
        // An already-rendered sRGB image has neutral "as shot" multipliers; that's D65,
        // which sits slightly green of the Planckian locus.
        let srgb_cam = color::invert(&color::SRGB_TO_XYZ).unwrap();
        let (k, t) = estimate(&srgb_cam, [1.0, 1.0, 1.0]);
        assert!((6200.0..6800.0).contains(&k), "{k}");
        assert!(t < 0.0, "D65 is greenish relative to the locus: {t}");
    }

    #[test]
    fn estimate_round_trips() {
        for (k, t) in [
            (3200.0, 0.0),
            (5200.0, 10.0),
            (7000.0, -20.0),
            (4300.0, 35.0),
        ] {
            let m = multipliers(&CANON, k, t);
            let (k2, t2) = estimate(&CANON, m);
            assert!((k2 - k).abs() / k < 0.01, "{k} → {k2}");
            assert!((t2 - t).abs() < 1.5, "{t} → {t2}");
        }
    }
}
