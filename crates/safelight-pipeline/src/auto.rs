//! Auto tone and auto white balance.
//!
//! Auto tone doesn't model the pipeline: it *searches* it. Each tone control is set by
//! bisection, rendering a small copy of the photo with the real pipeline (local tone
//! mapping included) and measuring the result, in the order a person would: exposure
//! for the mid-tones, then highlights to stop clipping, shadows to open blocked
//! darks, then whites and blacks to use the full range. So the targets hold for this
//! pipeline by construction, whatever its curves are.

use crate::develop::{
    CameraColor, DevelopSettings, Guided, SceneImage, WhiteBalance, render_srgb8_guided,
};
use crate::local::ToneGuide;

/// Long edge of the copy auto tone renders.
const EDGE: usize = 256;
/// Where the median (Rec.709 luma of the encoded output, 0–1) should land.
const TARGET_MEDIAN: f32 = 0.42;
/// ...unless that would push the bright subjects (97th percentile) past this: low-key
/// photos stay low-key.
const BRIGHT_LIMIT: f32 = 0.92;
/// At most this fraction of pixels may clip (any channel at 255).
const MAX_CLIPPED: f32 = 0.003;
/// The 5th percentile should be at least this bright...
const SHADOW_FLOOR: f32 = 0.08;
/// ...and the extremes should reach toward the ends of the range.
const WHITE_POINT: f32 = 0.94;
const BLACK_POINT: f32 = 0.03;
/// Auto never pushes these further (it's a starting point, not a look).
const MAX_SHADOWS: f32 = 60.0;
const MAX_WHITES: f32 = 50.0;
const MIN_BLACKS: f32 = -30.0;
/// Camera values this close to sensor saturation count as blown.
const SENSOR_CLIP: f32 = 0.98;

/// What a render looks like, in the terms auto tone targets.
#[derive(Debug, Clone, Copy)]
pub struct Stats {
    pub median: f32,
    pub p005: f32,
    pub p05: f32,
    pub p97: f32,
    pub p995: f32,
    /// Fraction of pixels with any channel at 255.
    pub clipped: f32,
}

fn stats(img: &SceneImage, guide: &ToneGuide, s: &DevelopSettings) -> Stats {
    let rgb = render_srgb8_guided(img, s, Some(Guided::whole(guide)));
    let mut hist = [0u32; 256];
    let mut clipped = 0u32;
    // Pixels blown at the sensor are white whatever the settings: leave them out, or
    // a blown sky would drag every decision (and no slider can fix them anyway).
    for (p, cam) in rgb.pixels().zip(&img.pixels) {
        if cam.iter().any(|c| *c >= SENSOR_CLIP) {
            continue;
        }
        let [r, g, b] = p.0;
        let y = (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32).round() as usize;
        hist[y.min(255)] += 1;
        if r == 255 || g == 255 || b == 255 {
            clipped += 1;
        }
    }
    let n = hist.iter().sum::<u32>().max(1) as f32;
    let pct = |q: f32| {
        let target = q * n;
        let mut acc = 0.0;
        for (i, c) in hist.iter().enumerate() {
            acc += *c as f32;
            if acc >= target {
                return i as f32 / 255.0;
            }
        }
        1.0
    };
    Stats {
        median: pct(0.5),
        p005: pct(0.005),
        p05: pct(0.05),
        p97: pct(0.97),
        p995: pct(0.995),
        clipped: clipped as f32 / n,
    }
}

/// Bisect `set(value)` over `[lo, hi]` for the value where `metric` crosses `target`,
/// given that `metric` rises with the value (`rising`) or falls.
fn solve(lo: f32, hi: f32, rising: bool, target: f32, mut metric: impl FnMut(f32) -> f32) -> f32 {
    let (mut a, mut b) = (lo, hi);
    for _ in 0..12 {
        let mid = (a + b) / 2.0;
        let above = metric(mid) > target;
        if above == rising {
            b = mid;
        } else {
            a = mid;
        }
    }
    (a + b) / 2.0
}

/// `base` with exposure, contrast, highlights, shadows, whites and blacks chosen for
/// this photo (white balance, presence, crop and process version are kept).
pub fn auto_tone(scene: &SceneImage, base: &DevelopSettings) -> DevelopSettings {
    let small = if scene.width.max(scene.height) > EDGE {
        scene.clone().downscale(EDGE)
    } else {
        scene.clone()
    };
    let guide = ToneGuide::compute(&small);
    let mut s = DevelopSettings {
        exposure: 0.0,
        contrast: 0.0,
        highlights: 0.0,
        shadows: 0.0,
        whites: 0.0,
        blacks: 0.0,
        ..base.clone()
    };
    let measure = |s: &DevelopSettings| stats(&small, &guide, s);

    // Mid-tones.
    let for_median = solve(-4.0, 4.0, true, TARGET_MEDIAN, |v| {
        measure(&DevelopSettings {
            exposure: v,
            ..s.clone()
        })
        .median
    });
    let for_brights = solve(-4.0, 4.0, true, BRIGHT_LIMIT, |v| {
        measure(&DevelopSettings {
            exposure: v,
            ..s.clone()
        })
        .p97
    });
    // Expose for the mid-tones, but at most a stop past what the bright subjects allow:
    // Highlights pulls them back below (local, so the mid-tones keep their exposure).
    s.exposure = for_median.min(for_brights + 1.0);
    s.exposure = (s.exposure * 20.0).round() / 20.0;
    // Bright subjects come down to the limit, and anything clipping comes back.
    if measure(&s).p97 > BRIGHT_LIMIT {
        s.highlights = solve(-100.0, 0.0, true, BRIGHT_LIMIT, |v| {
            measure(&DevelopSettings {
                highlights: v,
                ..s.clone()
            })
            .p97
        })
        .floor();
    }
    if measure(&s).clipped > MAX_CLIPPED {
        let fixed = solve(-100.0, 0.0, true, MAX_CLIPPED, |v| {
            measure(&DevelopSettings {
                highlights: v,
                ..s.clone()
            })
            .clipped
        });
        s.highlights = s.highlights.min(fixed.floor());
    }
    // Blocked shadows open up (a little: it's easy to overdo).
    if measure(&s).p05 < SHADOW_FLOOR {
        s.shadows = solve(0.0, MAX_SHADOWS, true, SHADOW_FLOOR, |v| {
            measure(&DevelopSettings {
                shadows: v,
                ..s.clone()
            })
            .p05
        })
        .round();
    }
    // Use the whole range: whites up to the white point (without new clipping)...
    let now = measure(&s);
    if now.p995 < WHITE_POINT && now.clipped <= MAX_CLIPPED {
        let whites = solve(0.0, MAX_WHITES, true, WHITE_POINT, |v| {
            measure(&DevelopSettings {
                whites: v,
                ..s.clone()
            })
            .p995
        });
        let clip_limit = solve(0.0, MAX_WHITES, true, MAX_CLIPPED, |v| {
            measure(&DevelopSettings {
                whites: v,
                ..s.clone()
            })
            .clipped
        });
        s.whites = whites.min(clip_limit).round();
    }
    // ...and blacks down to the black point.
    if measure(&s).p005 > BLACK_POINT {
        s.blacks = solve(MIN_BLACKS, 0.0, true, BLACK_POINT, |v| {
            measure(&DevelopSettings {
                blacks: v,
                ..s.clone()
            })
            .p005
        })
        .round();
    }
    s
}

/// What an adaptive look sets for this photo: auto tone on the camera profile at
/// this white balance, from neutral sliders, a little gentler than the Auto button
/// (it sits under the edit, which can push further).
pub fn adaptive_tone(scene: &SceneImage, white_balance: WhiteBalance) -> crate::look::AdaptiveTone {
    let base = DevelopSettings {
        white_balance,
        profile: crate::develop::ProfileChoice::Camera,
        process: crate::develop::CURRENT_PROCESS,
        ..Default::default()
    };
    let t = auto_tone(scene, &base);
    crate::look::AdaptiveTone {
        exposure: t.exposure,
        highlights: t.highlights,
        shadows: t.shadows * 0.8,
        whites: t.whites * 0.8,
        blacks: t.blacks * 0.8,
    }
}

/// The scene's light, as a color temperature and tint: the average of its near-
/// neutral pixels (gray world, refined toward pixels that come out gray), ignoring
/// clipped and very dark ones.
pub fn auto_white_balance(scene: &SceneImage) -> WhiteBalance {
    let color: &CameraColor = &scene.color;
    let step = (scene.pixels.len() / 200_000).max(1);
    let usable: Vec<[f32; 3]> = scene
        .pixels
        .iter()
        .step_by(step)
        .copied()
        .filter(|p| p.iter().all(|c| *c < 0.95) && p[1] > 0.01)
        .collect();
    let mut wb = color.as_shot;
    if usable.is_empty() {
        let (kelvin, tint) = crate::wb::estimate(&color.xyz_to_cam, wb);
        return WhiteBalance::Temperature { kelvin, tint };
    }
    // Start from the camera's white balance and move toward the pixels that look
    // (nearly) gray under the current estimate. If hardly any do (a strong cast the
    // camera missed), start over from the gray-world average instead.
    let neutral_mean = |wb: [f32; 3], threshold: f32| {
        let (mut acc, mut total) = ([0.0f64; 3], 0.0f64);
        for p in &usable {
            let b = [p[0] * wb[0], p[1] * wb[1], p[2] * wb[2]];
            let max = b[0].max(b[1]).max(b[2]);
            let min = b[0].min(b[1]).min(b[2]);
            let chroma = if max > 0.0 { (max - min) / max } else { 1.0 };
            // Unweighted by brightness: the brightest near-gray is often a pale colored
            // thing (a light blue shirt), and trusting it warms the whole photo.
            let w = (1.0 - chroma / threshold).max(0.0) as f64;
            for c in 0..3 {
                acc[c] += p[c] as f64 * w;
            }
            total += w;
        }
        (acc, total / usable.len() as f64)
    };
    let from = |acc: [f64; 3]| [(acc[1] / acc[0]) as f32, 1.0, (acc[1] / acc[2]) as f32];
    if neutral_mean(wb, NEUTRAL_CHROMA).1 < MIN_NEUTRAL {
        let (acc, _) = neutral_mean(wb, f32::INFINITY);
        if acc.iter().all(|v| *v > 0.0) {
            wb = from(acc);
        }
    }
    for _ in 0..4 {
        let (acc, share) = neutral_mean(wb, NEUTRAL_CHROMA);
        if share < 1e-4 || acc.iter().any(|v| *v <= 0.0) {
            break;
        }
        wb = from(acc);
    }
    let (k0, t0) = crate::wb::estimate(&color.xyz_to_cam, color.as_shot);
    let (kelvin, tint) = crate::wb::estimate(&color.xyz_to_cam, wb);
    // A guard, not a model: never further than a strong correction from the camera.
    let mired = (1e6 / kelvin).clamp(1e6 / k0 - MAX_MIRED_SHIFT, 1e6 / k0 + MAX_MIRED_SHIFT);
    let kelvin = 1e6 / mired;
    WhiteBalance::Temperature {
        kelvin: (kelvin / 50.0).round() * 50.0,
        tint: tint.clamp(t0 - MAX_TINT_SHIFT, t0 + MAX_TINT_SHIFT).round(),
    }
}

/// How far from gray (chroma, 0–1) a pixel may be to count as a gray reference.
const NEUTRAL_CHROMA: f32 = 0.12;
/// Below this share of gray-ish pixels, the camera's white balance is too far off to
/// refine from.
const MIN_NEUTRAL: f64 = 0.02;
/// Auto white balance moves tint at most this far from the camera's.
const MAX_TINT_SHIFT: f32 = 20.0;
/// ...and temperature at most this far (mireds; 100 ≈ 5000 K → 3300 K).
const MAX_MIRED_SHIFT: f32 = 110.0;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color;
    use crate::develop::render_srgb8;

    fn scene(pixels: Vec<[f32; 3]>, w: usize, as_shot: [f32; 3]) -> SceneImage {
        SceneImage {
            width: w,
            height: pixels.len() / w,
            pixels,
            color: CameraColor {
                xyz_to_cam: color::invert(&color::SRGB_TO_XYZ).unwrap(),
                as_shot,
                baseline_exposure: 0.0,
                model_exposure: 0.0,
                display_referred: false,
                profile: None,
            },
            orientation: 1,
        }
    }

    /// A textured scene: a gradient of levels around `key`, plus a bright patch.
    fn textured(key: f32, bright: f32) -> SceneImage {
        let (w, h) = (160, 100);
        let pixels = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                if x > 120 && y < 30 {
                    return [bright; 3];
                }
                let t = x as f32 / w as f32;
                let v = key * (t * 4.0 - 2.0).exp2() * (1.0 + 0.2 * ((y % 7) as f32 / 7.0));
                [v.min(1.0); 3]
            })
            .collect();
        scene(pixels, w, [1.0; 3])
    }

    #[test]
    fn auto_tone_brings_a_dark_photo_to_mid_tones() {
        let dark = textured(0.01, 0.05);
        let s = auto_tone(&dark, &DevelopSettings::default());
        assert!(s.exposure > 2.0, "{s:?}");
        let small = dark.clone();
        let guide = ToneGuide::compute(&small);
        let after = stats(&small, &guide, &s);
        assert!((after.median - TARGET_MEDIAN).abs() < 0.05, "{after:?}");
        assert!(after.clipped <= MAX_CLIPPED * 2.0, "{after:?}");
    }

    fn after_p97(s: &DevelopSettings) -> f32 {
        let sc = textured(0.06, 0.6);
        stats(&sc, &ToneGuide::compute(&sc), s).p97
    }

    #[test]
    fn auto_tone_recovers_clipping_highlights() {
        // Mid-tones need a push, but a bright patch would blow out.
        let s = auto_tone(&textured(0.06, 0.6), &DevelopSettings::default());
        assert!(s.highlights < 0.0, "{s:?}");
        assert!(after_p97(&s) <= BRIGHT_LIMIT + 0.03, "{s:?}");
        let guide = ToneGuide::compute(&textured(0.06, 0.6));
        let after = stats(&textured(0.06, 0.6), &guide, &s);
        assert!(after.clipped <= MAX_CLIPPED * 2.0, "{after:?}");
        // Non-tone settings are kept.
        let base = DevelopSettings {
            vibrance: 30.0,
            ..Default::default()
        };
        assert_eq!(auto_tone(&textured(0.06, 0.6), &base).vibrance, 30.0);
    }

    #[test]
    fn auto_white_balance_neutralizes_a_cast() {
        // Gray patches of several levels under a warm light; the camera's own as-shot
        // white balance is wrong (neutral).
        let cast = [1.0, 0.75, 0.5];
        let pixels: Vec<[f32; 3]> = (0..10_000)
            .map(|i| {
                let level = 0.05 + 0.5 * ((i % 97) as f32 / 97.0);
                let tint = if i % 11 == 0 {
                    [1.0, 0.3, 0.3]
                } else {
                    [1.0; 3]
                }; // a few reds
                [
                    level * cast[0] * tint[0],
                    level * cast[1] * tint[1],
                    level * cast[2] * tint[2],
                ]
            })
            .collect();
        let sc = scene(pixels, 100, [1.0; 3]);
        let wb = auto_white_balance(&sc);
        let s = DevelopSettings {
            white_balance: wb,
            ..Default::default()
        };
        let gray = scene(
            vec![[0.2 * cast[0], 0.2 * cast[1], 0.2 * cast[2]]; 4],
            2,
            [1.0; 3],
        );
        let p = render_srgb8(&gray, &s).get_pixel(0, 0).0;
        assert!(
            p[0].abs_diff(p[1]) <= 6 && p[1].abs_diff(p[2]) <= 6,
            "{wb:?} renders gray as {p:?}"
        );
    }
}
