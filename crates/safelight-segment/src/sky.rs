//! Sky without a network: grown from the top edge through smooth, sky-colored pixels.

use std::collections::VecDeque;

use safelight_pipeline::local::{box_filter, smoothstep};
use safelight_pipeline::masks::Alpha;

use crate::{local_std, refine, to_float};

/// Neighbors this close in color (sRGB, 0–1, Euclidean) continue the sky: gradients
/// pass, edges stop.
const STEP: f32 = 0.035;
/// Sky texture (local luminance deviation at ~512 px) stays below this.
const MAX_TEXTURE: f32 = 0.05;
/// The top band seeds are taken from (fraction of the height).
const SEED_BAND: f32 = 0.08;
/// Sky needs this much of the top band.
const MIN_SEEDS: f32 = 0.03;
/// Connected sky continues through any smooth color at least this bright.
const GLOW_LUMA: f32 = 0.45;
/// ...and once grown, at least this much of the photo and of its top row's width.
const MIN_AREA: f32 = 0.04;
const MIN_TOP_SPAN: f32 = 0.2;
/// Sky is bright for its photo: its mean luminance reaches this percentile of the
/// photo's (rules out most walls and murals indoors, where the lights are brighter).
const BRIGHT_PERCENTILE: f32 = 0.6;

/// How sky-like a color is, 0–1: blue (blue over red, not dark) or bright and pale
/// (overcast, haze).
fn sky_color(p: [f32; 3]) -> f32 {
    let [r, g, b] = p;
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let max = r.max(g).max(b).max(1e-6);
    let sat = (max - r.min(g).min(b)) / max;
    let blue = smoothstep(0.0, 0.08, b - r)
        * smoothstep(0.85, 1.0, b / g.max(1e-6))
        * smoothstep(0.15, 0.35, luma);
    let pale = smoothstep(0.45, 0.7, luma) * (1.0 - smoothstep(0.12, 0.3, sat));
    blue.max(pale)
}

/// The sky of a `w × h` sRGB image (display orientation). All zero if there's none.
pub fn sky(rgb: &[u8], w: usize, h: usize) -> Alpha {
    let img = to_float(rgb);
    let px = |i: usize| [img[i * 3], img[i * 3 + 1], img[i * 3 + 2]];
    let luma: Vec<f32> = (0..w * h)
        .map(|i| {
            let p = px(i);
            0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]
        })
        .collect();
    let texture = local_std(&luma, w, h, 2);
    let score: Vec<f32> = (0..w * h)
        .map(|i| sky_color(px(i)) * (1.0 - smoothstep(0.012, MAX_TEXTURE, texture[i])))
        .collect();
    let empty = || Alpha {
        width: w,
        height: h,
        data: vec![0.0; w * h],
    };

    // Seeds: sky-like pixels along the top.
    let band = ((h as f32 * SEED_BAND) as usize).max(1);
    let mut sky = vec![false; w * h];
    let mut queue = VecDeque::new();
    for i in 0..band * w {
        if score[i] > 0.5 {
            sky[i] = true;
            queue.push_back(i);
        }
    }
    if (queue.len() as f32) < MIN_SEEDS * (band * w) as f32 {
        return empty();
    }
    // Grow through gradual color changes.
    let close = |a: usize, b: usize| {
        let (p, q) = (px(a), px(b));
        let d = (p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + (p[2] - q[2]).powi(2);
        d.sqrt() < STEP
    };
    while let Some(i) = queue.pop_front() {
        let (x, y) = (i % w, i / w);
        let neighbors = [
            (x > 0).then(|| i - 1),
            (x + 1 < w).then(|| i + 1),
            (y > 0).then(|| i - w),
            (y + 1 < h).then(|| i + w),
        ];
        for j in neighbors.into_iter().flatten() {
            // Once in the sky, bright smooth colors continue it whatever their hue
            // (sunset glow toward the horizon).
            let sky_like = score[j] > 0.25 || luma[j] > GLOW_LUMA;
            if !sky[j] && sky_like && texture[j] < MAX_TEXTURE && close(i, j) {
                sky[j] = true;
                queue.push_back(j);
            }
        }
    }

    let grown: Vec<usize> = (0..w * h).filter(|i| sky[*i]).collect();
    let n = grown.len() as f32;
    // Too small, too narrow at the top, or too dim to be the sky.
    let top_span = (0..w).filter(|x| (0..band).any(|y| sky[y * w + x])).count();
    let mean_luma = grown.iter().map(|i| luma[*i]).sum::<f32>() / n;
    let mut sorted = luma.clone();
    sorted.sort_unstable_by(f32::total_cmp);
    let bright = sorted[((sorted.len() - 1) as f32 * BRIGHT_PERCENTILE) as usize];
    if n < MIN_AREA * (w * h) as f32
        || (top_span as f32) < MIN_TOP_SPAN * w as f32
        || mean_luma < bright
    {
        return empty();
    }
    // The same sky seen through gaps (branches, wires): near the grown sky, above its
    // lowest reach, and within its range of colors.
    let mut mean = [0.0f32; 3];
    for &i in &grown {
        let p = px(i);
        (0..3).for_each(|c| mean[c] += p[c] / n);
    }
    let mut var = 0.0f32;
    for &i in &grown {
        let p = px(i);
        var += (0..3).map(|c| (p[c] - mean[c]).powi(2)).sum::<f32>() / n;
    }
    let spread = var.sqrt() * 2.5 + 0.04;
    let mut rows: Vec<usize> = grown.iter().map(|i| i / w).collect();
    rows.sort_unstable();
    let lowest = rows[((rows.len() - 1) as f32 * 0.98) as usize];
    let density = box_filter(
        &sky.iter().map(|s| *s as u8 as f32).collect::<Vec<_>>(),
        w,
        h,
        (w.max(h) / 25).max(2),
    );
    let mut mask: Vec<f32> = (0..w * h)
        .map(|i| {
            if sky[i] {
                return 1.0;
            }
            let p = px(i);
            let d = (0..3).map(|c| (p[c] - mean[c]).powi(2)).sum::<f32>().sqrt();
            let gap = i / w <= lowest && density[i] > 0.1 && score[i] > 0.4 && d < spread;
            if gap { 1.0 } else { 0.0 }
        })
        .collect();
    // Soft edges that follow the photo's.
    mask = refine(&img, w, h, &mask, 0.002).data;
    Alpha {
        width: w,
        height: h,
        data: mask,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A blue gradient sky over a textured, green "ground" below `horizon`.
    fn landscape(w: usize, h: usize, horizon: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                if y < horizon {
                    let t = y as f32 / horizon as f32;
                    out.extend_from_slice(&[
                        (70.0 + 80.0 * t) as u8,
                        (120.0 + 70.0 * t) as u8,
                        (220.0 + 20.0 * t) as u8,
                    ]);
                } else {
                    let n = ((x * 7 + y * 13) % 11) as u8 * 6;
                    out.extend_from_slice(&[40 + n, 90 + n, 30 + n]);
                }
            }
        }
        out
    }

    #[test]
    fn finds_the_sky_above_the_horizon() {
        let (w, h) = (200, 120);
        let a = sky(&landscape(w, h, 60), w, h);
        let at = |x: usize, y: usize| a.data[y * w + x];
        assert!(at(100, 5) > 0.95, "top: {}", at(100, 5));
        assert!(at(100, 50) > 0.9, "near the horizon: {}", at(100, 50));
        assert!(at(100, 90) < 0.05, "ground: {}", at(100, 90));
    }

    #[test]
    fn no_sky_no_mask() {
        let (w, h) = (120, 80);
        let ground: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let n = (i % 13) as u8 * 5;
                [40 + n, 90 + n, 30 + n]
            })
            .collect();
        let a = sky(&ground, w, h);
        assert!(a.data.iter().all(|v| *v == 0.0));
    }
}
