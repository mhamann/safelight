//! Panorama: overlapping photos taken by turning the camera → one wide image.
//!
//! 1. **Features**: Harris corners on a ~1200 px copy of each frame (√ brightness),
//!    spread over a grid, each described by a normalized 8 × 8 patch sampled from a
//!    32 px window (MOPS-like; no rotation invariance needed for a turning camera).
//! 2. **Pairs**: descriptors matched both ways with a ratio test; a homography per
//!    overlapping pair by RANSAC, refit on its inliers.
//! 3. **Layout**: the frame with the strongest links is the reference; every frame
//!    reaches it through the strongest-link tree. The focal length (pixels) comes from
//!    the homographies (Szeliski & Shum), since they come from rotations.
//! 4. **Projection**: cylindrical around the reference camera (or planar when the
//!    focal length can't be found): each output pixel is a ray, which lands in the
//!    reference image plane and, through that frame's homography, in each frame.
//! 5. **Blend**: per-frame exposure gains from the overlaps (least squares, reference
//!    fixed), then a feathered average (weights fall to 0 at frame edges). The largest
//!    fully covered rectangle is suggested as the crop.

use crate::SceneImage;

#[derive(Debug, thiserror::Error)]
pub enum PanoError {
    #[error("a panorama needs 2 to 30 photos, got {0}")]
    Count(usize),
    #[error("photo {0} doesn't overlap the others enough to place it")]
    Unplaced(usize),
}

/// The stitch result.
pub struct Stitched {
    /// Camera RGB of the reference frame's camera, 0–1 (baseline exposure adjusted
    /// if the blend went above 1); upright (orientation 1).
    pub scene: SceneImage,
    /// The largest fully covered rectangle `(x, y, w, h)`.
    pub crop: (usize, usize, usize, usize),
    pub reference: usize,
    /// Focal length in reference pixels (`None`: planar projection).
    pub focal: Option<f32>,
    /// Matched pairs used to place the frames, with their inlier counts.
    pub links: Vec<(usize, usize, usize)>,
    /// Per frame: exposure gain applied (1 = as shot).
    pub gains: Vec<f32>,
}

pub(crate) type Mat3 = [[f64; 3]; 3];

pub(crate) fn mul(a: &Mat3, b: &Mat3) -> Mat3 {
    let mut out = [[0.0; 3]; 3];
    for (r, row) in out.iter_mut().enumerate() {
        for (c, v) in row.iter_mut().enumerate() {
            *v = (0..3).map(|k| a[r][k] * b[k][c]).sum();
        }
    }
    out
}

pub(crate) fn invert(m: &Mat3) -> Option<Mat3> {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    if det.abs() < 1e-12 {
        return None;
    }
    let c =
        |r0: usize, c0: usize, r1: usize, c1: usize| m[r0][c0] * m[r1][c1] - m[r0][c1] * m[r1][c0];
    Some([
        [
            c(1, 1, 2, 2) / det,
            -c(0, 1, 2, 2) / det,
            c(0, 1, 1, 2) / det,
        ],
        [
            -c(1, 0, 2, 2) / det,
            c(0, 0, 2, 2) / det,
            -c(0, 0, 1, 2) / det,
        ],
        [
            c(1, 0, 2, 1) / det,
            -c(0, 0, 2, 1) / det,
            c(0, 0, 1, 1) / det,
        ],
    ])
}

pub(crate) fn apply(h: &Mat3, p: [f64; 2]) -> Option<[f64; 2]> {
    let w = h[2][0] * p[0] + h[2][1] * p[1] + h[2][2];
    (w > 1e-9).then(|| {
        [
            (h[0][0] * p[0] + h[0][1] * p[1] + h[0][2]) / w,
            (h[1][0] * p[0] + h[1][1] * p[1] + h[1][2]) / w,
        ]
    })
}

/// Solve `a · x = b` (n × n, Gaussian elimination with partial pivoting).
#[allow(clippy::needless_range_loop)] // row operations read clearer indexed
fn solve(mut a: Vec<Vec<f64>>, mut b: Vec<f64>) -> Option<Vec<f64>> {
    let n = b.len();
    for col in 0..n {
        let pivot = (col..n).max_by(|i, j| a[*i][col].abs().total_cmp(&a[*j][col].abs()))?;
        if a[pivot][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, pivot);
        b.swap(col, pivot);
        for row in col + 1..n {
            let f = a[row][col] / a[col][col];
            for k in col..n {
                a[row][k] -= f * a[col][k];
            }
            b[row] -= f * b[col];
        }
    }
    let mut x = vec![0.0; n];
    for row in (0..n).rev() {
        let s: f64 = (row + 1..n).map(|k| a[row][k] * x[k]).sum();
        x[row] = (b[row] - s) / a[row][row];
    }
    Some(x)
}

/// Homography mapping `from` points onto `to` points (least squares over all pairs,
/// with Hartley normalization; 4 pairs = exact).
fn homography(pairs: &[([f64; 2], [f64; 2])]) -> Option<Mat3> {
    let norm = |pts: &mut dyn Iterator<Item = [f64; 2]>| -> Mat3 {
        let v: Vec<[f64; 2]> = pts.collect();
        let n = v.len() as f64;
        let (mx, my) = (
            v.iter().map(|p| p[0]).sum::<f64>() / n,
            v.iter().map(|p| p[1]).sum::<f64>() / n,
        );
        let d = v
            .iter()
            .map(|p| ((p[0] - mx).powi(2) + (p[1] - my).powi(2)).sqrt())
            .sum::<f64>()
            / n;
        let s = std::f64::consts::SQRT_2 / d.max(1e-9);
        [[s, 0.0, -s * mx], [0.0, s, -s * my], [0.0, 0.0, 1.0]]
    };
    let ta = norm(&mut pairs.iter().map(|p| p.0));
    let tb = norm(&mut pairs.iter().map(|p| p.1));
    // h22 = 1: 8 unknowns, two equations per pair; normal equations.
    let mut ata = vec![vec![0.0; 8]; 8];
    let mut atb = vec![0.0; 8];
    for (a, b) in pairs {
        let (Some(a), Some(b)) = (apply(&ta, *a), apply(&tb, *b)) else {
            return None;
        };
        let rows = [
            (
                [a[0], a[1], 1.0, 0.0, 0.0, 0.0, -a[0] * b[0], -a[1] * b[0]],
                b[0],
            ),
            (
                [0.0, 0.0, 0.0, a[0], a[1], 1.0, -a[0] * b[1], -a[1] * b[1]],
                b[1],
            ),
        ];
        for (r, y) in rows {
            for i in 0..8 {
                atb[i] += r[i] * y;
                for j in 0..8 {
                    ata[i][j] += r[i] * r[j];
                }
            }
        }
    }
    let h = solve(ata, atb)?;
    let hn = [[h[0], h[1], h[2]], [h[3], h[4], h[5]], [h[6], h[7], 1.0]];
    let full = mul(&invert(&tb)?, &mul(&hn, &ta));
    let s = full[2][2];
    (s.abs() > 1e-12).then(|| full.map(|r| r.map(|v| v / s)))
}

/// A frame's features at the working scale.
struct Features {
    points: Vec<[f64; 2]>,
    descriptors: Vec<[f32; 64]>,
}

/// √ brightness at a long edge of at most `edge` px, scaled so its median is 0.5 (so
/// darker and brighter exposures look alike to the detector), and the scale (full /
/// small).
fn small_luma(frame: &SceneImage, edge: usize) -> (Vec<f32>, usize, usize, f64) {
    let small = frame.clone().downscale(edge);
    let scale = frame.width as f64 / small.width as f64;
    let mut luma: Vec<f32> = small
        .pixels
        .iter()
        .map(|p| (0.25 * p[0] + 0.5 * p[1] + 0.25 * p[2]).max(0.0).sqrt())
        .collect();
    let mut sorted: Vec<f32> = luma.iter().step_by(31).copied().collect();
    sorted.sort_unstable_by(f32::total_cmp);
    let median = sorted
        .get(sorted.len() / 2)
        .copied()
        .unwrap_or(0.5)
        .max(1e-4);
    luma.iter_mut().for_each(|v| *v *= 0.5 / median);
    (luma, small.width, small.height, scale)
}

/// The homography taking `frame`'s pixels onto `reference`'s (both full resolution,
/// any exposures), from matched features, with its inlier count.
/// `edge`: working size (long edge, pixels); larger is more precise and slower.
pub(crate) fn register(
    reference: &SceneImage,
    frame: &SceneImage,
    edge: usize,
) -> Option<(Mat3, usize)> {
    let (lr, wr, hr, sr) = small_luma(reference, edge);
    let (lf, wf, hf, sf) = small_luma(frame, edge);
    let (fr, ff) = (features(&lr, wr, hr), features(&lf, wf, hf));
    let (h, n) = ransac(&fr, &ff, &matches(&fr, &ff))?;
    let s = [[sr, 0.0, 0.0], [0.0, sr, 0.0], [0.0, 0.0, 1.0]];
    let sinv = [[1.0 / sf, 0.0, 0.0], [0.0, 1.0 / sf, 0.0], [0.0, 0.0, 1.0]];
    Some((mul(&s, &mul(&h, &sinv)), n))
}

fn features(luma: &[f32], w: usize, h: usize) -> Features {
    use crate::local::box_filter;
    let at = |x: usize, y: usize| luma[y * w + x];
    let (mut xx, mut yy, mut xy) = (vec![0.0; w * h], vec![0.0; w * h], vec![0.0; w * h]);
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let gx = (at(x + 1, y) - at(x - 1, y)) / 2.0;
            let gy = (at(x, y + 1) - at(x, y - 1)) / 2.0;
            let i = y * w + x;
            xx[i] = gx * gx;
            yy[i] = gy * gy;
            xy[i] = gx * gy;
        }
    }
    let (sxx, syy, sxy) = (
        box_filter(&xx, w, h, 2),
        box_filter(&yy, w, h, 2),
        box_filter(&xy, w, h, 2),
    );
    let response: Vec<f32> = (0..w * h)
        .map(|i| sxx[i] * syy[i] - sxy[i] * sxy[i] - 0.04 * (sxx[i] + syy[i]).powi(2))
        .collect();
    // Local maxima away from the border, the strongest few per grid cell.
    const MARGIN: usize = 20;
    const CELLS: usize = 10;
    const PER_CELL: usize = 20;
    let mut cells: Vec<Vec<(f32, usize, usize)>> = vec![Vec::new(); CELLS * CELLS];
    for y in MARGIN..h.saturating_sub(MARGIN) {
        for x in MARGIN..w.saturating_sub(MARGIN) {
            let r = response[y * w + x];
            if r <= 1e-7 {
                continue;
            }
            let peak =
                (y - 3..=y + 3).all(|yy| (x - 3..=x + 3).all(|xx| response[yy * w + xx] <= r));
            if peak {
                cells[(y * CELLS / h) * CELLS + x * CELLS / w].push((r, x, y));
            }
        }
    }
    let blurred = box_filter(luma, w, h, 2);
    let mut points = Vec::new();
    let mut descriptors = Vec::new();
    for mut cell in cells {
        cell.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        for (_, x, y) in cell.into_iter().take(PER_CELL) {
            let mut d = [0.0f32; 64];
            for j in 0..8 {
                for i in 0..8 {
                    let sx = x + i * 4 - 14;
                    let sy = y + j * 4 - 14;
                    d[j * 8 + i] = blurred[sy * w + sx];
                }
            }
            let mean = d.iter().sum::<f32>() / 64.0;
            let var = d.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / 64.0;
            if var < 1e-6 {
                continue;
            }
            let sd = var.sqrt();
            d.iter_mut().for_each(|v| *v = (*v - mean) / sd);
            // Sub-pixel: the peak of a parabola through the response either side.
            let peak = |a: f32, b: f32, c: f32| {
                let d = 2.0 * b - a - c;
                if d > 1e-12 {
                    ((c - a) / (2.0 * d)).clamp(-0.5, 0.5)
                } else {
                    0.0
                }
            };
            let r = |x: usize, y: usize| response[y * w + x];
            let dx = peak(r(x - 1, y), r(x, y), r(x + 1, y));
            let dy = peak(r(x, y - 1), r(x, y), r(x, y + 1));
            points.push([x as f64 + 0.5 + dx as f64, y as f64 + 0.5 + dy as f64]);
            descriptors.push(d);
        }
    }
    Features {
        points,
        descriptors,
    }
}

/// Mutual nearest neighbours passing the ratio test: `(index in a, index in b)`.
fn matches(a: &Features, b: &Features) -> Vec<(usize, usize)> {
    let dist =
        |x: &[f32; 64], y: &[f32; 64]| x.iter().zip(y).map(|(p, q)| (p - q).powi(2)).sum::<f32>();
    let best = |from: &Features, to: &Features| -> Vec<Option<usize>> {
        from.descriptors
            .iter()
            .map(|d| {
                let (mut b1, mut b2, mut bi) = (f32::INFINITY, f32::INFINITY, 0);
                for (j, e) in to.descriptors.iter().enumerate() {
                    let v = dist(d, e);
                    if v < b1 {
                        b2 = b1;
                        b1 = v;
                        bi = j;
                    } else if v < b2 {
                        b2 = v;
                    }
                }
                (b1 < 0.6 * 0.6 * b2).then_some(bi)
            })
            .collect()
    };
    let (ab, ba) = (best(a, b), best(b, a));
    ab.iter()
        .enumerate()
        .filter_map(|(i, j)| j.filter(|j| ba[*j] == Some(i)).map(|j| (i, j)))
        .collect()
}

/// RANSAC homography from `b`'s points to `a`'s and its inlier count.
fn ransac(a: &Features, b: &Features, m: &[(usize, usize)]) -> Option<(Mat3, usize)> {
    if m.len() < 8 {
        return None;
    }
    let pairs: Vec<([f64; 2], [f64; 2])> = m
        .iter()
        .map(|(i, j)| (b.points[*j], a.points[*i]))
        .collect();
    let inliers = |h: &Mat3| -> Vec<usize> {
        (0..pairs.len())
            .filter(|&k| {
                apply(h, pairs[k].0).is_some_and(|p| {
                    (p[0] - pairs[k].1[0]).powi(2) + (p[1] - pairs[k].1[1]).powi(2) < 2.5 * 2.5
                })
            })
            .collect()
    };
    let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ m.len() as u64;
    let mut rand = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let mut best: (Vec<usize>, Option<Mat3>) = (Vec::new(), None);
    for _ in 0..1500 {
        let mut pick = [0usize; 4];
        for k in 0..4 {
            pick[k] = loop {
                let r = rand(pairs.len());
                if !pick[..k].contains(&r) {
                    break r;
                }
            };
        }
        let sample: Vec<_> = pick.iter().map(|&k| pairs[k]).collect();
        let Some(h) = homography(&sample) else {
            continue;
        };
        let ins = inliers(&h);
        if ins.len() > best.0.len() {
            best = (ins, Some(h));
        }
    }
    let (ins, _) = best;
    if ins.len() < 12 {
        return None;
    }
    // Refit on the inliers, then count again.
    let h = homography(&ins.iter().map(|&k| pairs[k]).collect::<Vec<_>>())?;
    let n = inliers(&h).len();
    // Inliers should be a real share of the matches, not a coincidence.
    (n >= 12 && n * 10 >= m.len() * 2).then_some((h, n))
}

/// Focal length (pixels) implied by a rotation homography between centered images
/// (Szeliski & Shum 1997; as OpenCV's `focalsFromHomography`).
fn focal_from(h: &Mat3) -> Option<f64> {
    let h = [
        h[0][0], h[0][1], h[0][2], h[1][0], h[1][1], h[1][2], h[2][0], h[2][1], h[2][2],
    ];
    let pick = |d1: f64, d2: f64, v1: f64, v2: f64| {
        let (v1, v2) = if v1 < v2 { (v2, v1) } else { (v1, v2) };
        if v1 > 0.0 && v2 > 0.0 {
            Some(if d1.abs() > d2.abs() { v1 } else { v2 }.sqrt())
        } else if v1 > 0.0 {
            Some(v1.sqrt())
        } else {
            None
        }
    };
    let d1 = h[6] * h[7];
    let d2 = (h[7] - h[6]) * (h[7] + h[6]);
    let f1 = pick(
        d1,
        d2,
        -(h[0] * h[1] + h[3] * h[4]) / d1,
        (h[0] * h[0] + h[3] * h[3] - h[1] * h[1] - h[4] * h[4]) / d2,
    );
    let d1 = h[0] * h[3] + h[1] * h[4];
    let d2 = h[0] * h[0] + h[1] * h[1] - h[3] * h[3] - h[4] * h[4];
    let f0 = pick(d1, d2, -h[2] * h[5] / d1, (h[5] * h[5] - h[2] * h[2]) / d2);
    match (f0, f1) {
        (Some(a), Some(b)) if a.is_finite() && b.is_finite() => Some((a * b).sqrt()),
        _ => None,
    }
}

/// Largest axis-aligned rectangle with every pixel covered (greedy: drop the border
/// row or column with the most holes until none has any).
fn covered_rect(cover: &[bool], w: usize, h: usize) -> (usize, usize, usize, usize) {
    let (mut l, mut t, mut r, mut b) = (0usize, 0usize, w, h);
    while l < r && t < b {
        let holes_row = |y: usize| (l..r).filter(|&x| !cover[y * w + x]).count();
        let holes_col = |x: usize| (t..b).filter(|&y| !cover[y * w + x]).count();
        let sides = [
            (holes_row(t) as f64 / (r - l) as f64, 0),
            (holes_row(b - 1) as f64 / (r - l) as f64, 1),
            (holes_col(l) as f64 / (b - t) as f64, 2),
            (holes_col(r - 1) as f64 / (b - t) as f64, 3),
        ];
        let (worst, side) = sides
            .iter()
            .copied()
            .fold((0.0, 4), |acc, s| if s.0 > acc.0 { s } else { acc });
        if worst == 0.0 || side == 4 {
            break;
        }
        match side {
            0 => t += 1,
            1 => b -= 1,
            2 => l += 1,
            _ => r -= 1,
        }
    }
    (l, t, r.saturating_sub(l), b.saturating_sub(t))
}

/// Most output pixels (memory: 16 bytes each while blending).
const MAX_PIXELS: f64 = 60e6;

/// Stitch frames (any order; each in its stored orientation, applied here).
#[allow(clippy::needless_range_loop)] // pairwise sums indexed by frame pairs
pub fn stitch(frames: Vec<SceneImage>) -> Result<Stitched, PanoError> {
    let n = frames.len();
    if !(2..=30).contains(&n) {
        return Err(PanoError::Count(n));
    }
    // Upright pixels: stitching happens on the displayed photos.
    let frames: Vec<SceneImage> = frames
        .into_iter()
        .map(|f| {
            if f.orientation <= 1 {
                return f;
            }
            let (pixels, width, height) =
                crate::proxy::orient(&f.pixels, f.width, f.height, f.orientation);
            SceneImage {
                width,
                height,
                pixels,
                orientation: 1,
                ..f
            }
        })
        .collect();

    // Features and pairwise homographies (j → i), at the working scale.
    let small: Vec<_> = frames.iter().map(|f| small_luma(f, 1200)).collect();
    let feats: Vec<Features> = small
        .iter()
        .map(|(l, w, h, _)| features(l, *w, *h))
        .collect();
    let pairs: Vec<(usize, usize)> = (0..n)
        .flat_map(|i| (i + 1..n).map(move |j| (i, j)))
        .collect();
    let found = |&(i, j): &(usize, usize)| {
        let m = matches(&feats[i], &feats[j]);
        ransac(&feats[i], &feats[j], &m).map(|(h, k)| (i, j, h, k))
    };
    #[cfg(feature = "parallel")]
    let links: Vec<(usize, usize, Mat3, usize)> = {
        use rayon::prelude::*;
        pairs.par_iter().filter_map(found).collect()
    };
    #[cfg(not(feature = "parallel"))]
    let links: Vec<(usize, usize, Mat3, usize)> = pairs.iter().filter_map(found).collect();
    // Homographies between full-resolution frames: H_full = S · H · S⁻¹.
    let to_full = |h: &Mat3, si: f64, sj: f64| {
        let s = [[si, 0.0, 0.0], [0.0, si, 0.0], [0.0, 0.0, 1.0]];
        let sinv = [[1.0 / sj, 0.0, 0.0], [0.0, 1.0 / sj, 0.0], [0.0, 0.0, 1.0]];
        mul(&s, &mul(h, &sinv))
    };
    let mut strength = vec![0usize; n];
    for (i, j, _, k) in &links {
        strength[*i] += k;
        strength[*j] += k;
    }
    let reference = (0..n).max_by_key(|i| strength[*i]).unwrap_or(0);

    // Strongest-link tree from the reference (Prim): to_ref[i] maps frame i → reference.
    let mut to_ref: Vec<Option<Mat3>> = vec![None; n];
    to_ref[reference] = Some([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);
    let mut used = Vec::new();
    loop {
        let next = links
            .iter()
            .filter(|(i, j, _, _)| to_ref[*i].is_some() != to_ref[*j].is_some())
            .max_by_key(|l| l.3);
        let Some(&(i, j, h, k)) = next else { break };
        let (si, sj) = (small[i].3, small[j].3);
        let h_ji = to_full(&h, si, sj); // frame j → frame i
        if let Some(ri) = to_ref[i] {
            to_ref[j] = Some(mul(&ri, &h_ji));
        } else if let (Some(rj), Some(inv)) = (to_ref[j], invert(&h_ji)) {
            to_ref[i] = Some(mul(&rj, &inv));
        }
        used.push((i, j, k));
    }
    if let Some(i) = to_ref.iter().position(Option::is_none) {
        return Err(PanoError::Unplaced(i + 1));
    }
    let to_ref: Vec<Mat3> = to_ref.into_iter().map(|h| h.expect("placed")).collect();
    let from_ref: Vec<Mat3> = to_ref
        .iter()
        .map(|h| invert(h).unwrap_or([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]))
        .collect();

    // Focal length from the pairwise homographies (centered coordinates).
    let r = &frames[reference];
    let (cx, cy) = (r.width as f64 / 2.0, r.height as f64 / 2.0);
    let mut focals: Vec<f64> = links
        .iter()
        .filter_map(|(i, j, h, _)| {
            let (fi, fj) = (&frames[*i], &frames[*j]);
            let hf = to_full(h, small[*i].3, small[*j].3);
            let ci = [
                [1.0, 0.0, -(fi.width as f64) / 2.0],
                [0.0, 1.0, -(fi.height as f64) / 2.0],
                [0.0, 0.0, 1.0],
            ];
            let cj = [
                [1.0, 0.0, fj.width as f64 / 2.0],
                [0.0, 1.0, fj.height as f64 / 2.0],
                [0.0, 0.0, 1.0],
            ];
            focal_from(&mul(&ci, &mul(&hf, &cj)))
        })
        .filter(|f| *f > 0.2 * r.width as f64 && *f < 20.0 * r.width as f64)
        .collect();
    focals.sort_by(f64::total_cmp);
    let focal = focals.get(focals.len() / 2).copied();

    // Projection: reference-plane point ↔ output coordinates (cylindrical: angle and
    // height in focal units; planar: reference pixels).
    let project = |p: [f64; 2]| -> [f64; 2] {
        match focal {
            Some(f) => {
                let (x, y) = (p[0] - cx, p[1] - cy);
                [x.atan2(f), y / (x * x + f * f).sqrt()]
            }
            None => p,
        }
    };
    let unit = focal.unwrap_or(1.0);
    // Bounds: every frame's border, projected.
    let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
    for (i, f) in frames.iter().enumerate() {
        let (w, h) = (f.width as f64, f.height as f64);
        for k in 0..=64 {
            let t = k as f64 / 64.0;
            for p in [[t * w, 0.0], [t * w, h], [0.0, t * h], [w, t * h]] {
                if let Some(q) = apply(&to_ref[i], p) {
                    let o = project(q);
                    (0..2).for_each(|a| {
                        lo[a] = lo[a].min(o[a]);
                        hi[a] = hi[a].max(o[a]);
                    });
                }
            }
        }
    }
    // Output pixels per output unit: the reference's own resolution at its center,
    // capped.
    let mut scale = unit;
    let area = (hi[0] - lo[0]) * (hi[1] - lo[1]) * scale * scale;
    if area > MAX_PIXELS {
        scale *= (MAX_PIXELS / area).sqrt();
    }
    let longest = ((hi[0] - lo[0]).max(hi[1] - lo[1])) * scale;
    if longest > 30000.0 {
        scale *= 30000.0 / longest;
    }
    let (ow, oh) = (
        (((hi[0] - lo[0]) * scale).ceil() as usize).max(1),
        (((hi[1] - lo[1]) * scale).ceil() as usize).max(1),
    );
    // Output pixel (u, v) → reference-plane point.
    let to_plane = |u: f64, v: f64| -> Option<[f64; 2]> {
        let (a, b) = (lo[0] + u / scale, lo[1] + v / scale);
        match focal {
            Some(f) => {
                if a.abs() >= std::f64::consts::FRAC_PI_2 * 0.98 {
                    return None;
                }
                Some([cx + f * a.tan(), cy + f * b / a.cos()])
            }
            None => Some([a, b]),
        }
    };
    let sample = |f: &SceneImage, x: f64, y: f64| -> Option<([f32; 3], f32)> {
        let (w, h) = (f.width as f64, f.height as f64);
        if x < 0.0 || y < 0.0 || x >= w || y >= h {
            return None;
        }
        let (fx, fy) = ((x - 0.5).clamp(0.0, w - 1.0), (y - 0.5).clamp(0.0, h - 1.0));
        let (x0, y0) = (fx as usize, fy as usize);
        let (x1, y1) = ((x0 + 1).min(f.width - 1), (y0 + 1).min(f.height - 1));
        let (tx, ty) = ((fx - x0 as f64) as f32, (fy - y0 as f64) as f32);
        let px = |x: usize, y: usize| f.pixels[y * f.width + x];
        let (a, b, c, d) = (px(x0, y0), px(x1, y0), px(x0, y1), px(x1, y1));
        let v = [0, 1, 2].map(|k| {
            let top = a[k] + (b[k] - a[k]) * tx;
            let bottom = c[k] + (d[k] - c[k]) * tx;
            top + (bottom - top) * ty
        });
        // Feather: 1 in the middle, 0 at the edges.
        let wx = (x.min(w - x) / (w / 2.0)).clamp(0.0, 1.0);
        let wy = (y.min(h - y) / (h / 2.0)).clamp(0.0, 1.0);
        Some((v, (wx * wy) as f32))
    };

    // Exposure gains from the overlaps (on a coarse grid of output pixels).
    let step = (ow.max(oh) / 400).max(1);
    let mut sums = vec![vec![(0.0f64, 0.0f64, 0usize); n]; n];
    for v in (0..oh).step_by(step) {
        for u in (0..ow).step_by(step) {
            let Some(p) = to_plane(u as f64 + 0.5, v as f64 + 0.5) else {
                continue;
            };
            let seen: Vec<(usize, f32)> = (0..n)
                .filter_map(|i| {
                    let q = apply(&from_ref[i], p)?;
                    let (c, wgt) = sample(&frames[i], q[0], q[1])?;
                    let l = 0.25 * c[0] + 0.5 * c[1] + 0.25 * c[2];
                    (wgt > 0.05 && l > 0.01 && c.iter().all(|x| *x < 0.9)).then_some((i, l))
                })
                .collect();
            for (a, la) in &seen {
                for (b, lb) in &seen {
                    if a < b {
                        let s = &mut sums[*a][*b];
                        s.0 += *la as f64;
                        s.1 += *lb as f64;
                        s.2 += 1;
                    }
                }
            }
        }
    }
    // log gain_a − log gain_b = log(mean_b / mean_a) where they overlap; reference 0.
    let mut log_gain = vec![0.0f64; n];
    for _ in 0..100 {
        for i in 0..n {
            if i == reference {
                continue;
            }
            let (mut acc, mut cnt) = (0.0, 0.0);
            for j in 0..n {
                let (a, b) = (i.min(j), i.max(j));
                let s = sums[a][b];
                if i == j || s.2 < 20 {
                    continue;
                }
                let (mi, mj) = if i < j { (s.0, s.1) } else { (s.1, s.0) };
                acc += (mj / mi).ln() + log_gain[j];
                cnt += 1.0;
            }
            if cnt > 0.0 {
                log_gain[i] = acc / cnt;
            }
        }
    }
    let gains: Vec<f32> = log_gain.iter().map(|g| g.exp() as f32).collect();

    // Blend.
    let blend_row = |v: usize, row: &mut [[f32; 3]], cover: &mut [bool]| {
        for u in 0..ow {
            let Some(p) = to_plane(u as f64 + 0.5, v as f64 + 0.5) else {
                continue;
            };
            let (mut acc, mut total) = ([0.0f32; 3], 0.0f32);
            for i in 0..n {
                let Some(q) = apply(&from_ref[i], p) else {
                    continue;
                };
                if let Some((c, wgt)) = sample(&frames[i], q[0], q[1])
                    && wgt > 0.0
                {
                    (0..3).for_each(|k| acc[k] += wgt * c[k] * gains[i]);
                    total += wgt;
                }
            }
            if total > 0.0 {
                row[u] = acc.map(|x| x / total);
                cover[u] = true;
            }
        }
    };
    let mut pixels = vec![[0.0f32; 3]; ow * oh];
    let mut cover = vec![false; ow * oh];
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        pixels
            .par_chunks_mut(ow)
            .zip(cover.par_chunks_mut(ow))
            .enumerate()
            .for_each(|(v, (row, c))| blend_row(v, row, c));
    }
    #[cfg(not(feature = "parallel"))]
    for (v, (row, c)) in pixels.chunks_mut(ow).zip(cover.chunks_mut(ow)).enumerate() {
        blend_row(v, row, c);
    }
    // Gains may push past the sensor's 1: scale back and say so in the baseline.
    let peak = pixels.iter().flatten().fold(0.0f32, |m, v| m.max(*v));
    let mut color = r.color.clone();
    if peak > 1.0 {
        pixels.iter_mut().for_each(|p| *p = p.map(|v| v / peak));
        color.baseline_exposure += peak.log2();
    }
    let crop = covered_rect(&cover, ow, oh);
    Ok(Stitched {
        scene: SceneImage {
            width: ow,
            height: oh,
            pixels,
            color,
            orientation: 1,
        },
        crop,
        reference,
        focal: focal.map(|f| f as f32),
        links: used,
        gains,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn homography_fits_exactly_and_inverts() {
        let h: Mat3 = [[1.1, 0.05, 30.0], [-0.02, 0.95, -12.0], [1e-4, -5e-5, 1.0]];
        let pts = [
            [0.0, 0.0],
            [400.0, 10.0],
            [380.0, 300.0],
            [20.0, 280.0],
            [200.0, 150.0],
        ];
        let pairs: Vec<_> = pts.iter().map(|p| (*p, apply(&h, *p).unwrap())).collect();
        let fit = homography(&pairs).unwrap();
        for p in pts {
            let (a, b) = (apply(&h, p).unwrap(), apply(&fit, p).unwrap());
            assert!((a[0] - b[0]).abs() < 1e-6 && (a[1] - b[1]).abs() < 1e-6);
        }
        let back = apply(&invert(&h).unwrap(), apply(&h, [50.0, 60.0]).unwrap()).unwrap();
        assert!((back[0] - 50.0).abs() < 1e-6 && (back[1] - 60.0).abs() < 1e-6);
    }

    #[test]
    fn focal_comes_back_from_a_rotation() {
        // H = K R K⁻¹ for a 20° pan, f = 800, centered coordinates.
        let f = 800.0;
        let (s, c) = 20f64.to_radians().sin_cos();
        let k = [[f, 0.0, 0.0], [0.0, f, 0.0], [0.0, 0.0, 1.0]];
        let kinv = [[1.0 / f, 0.0, 0.0], [0.0, 1.0 / f, 0.0], [0.0, 0.0, 1.0]];
        let r = [[c, 0.0, s], [0.0, 1.0, 0.0], [-s, 0.0, c]];
        // A little tilt too, so both formulas have something to work with.
        let (ts, tc) = 3f64.to_radians().sin_cos();
        let tilt = [[1.0, 0.0, 0.0], [0.0, tc, -ts], [0.0, ts, tc]];
        let h = mul(&k, &mul(&mul(&tilt, &r), &kinv));
        let got = focal_from(&h).unwrap();
        assert!((got - f).abs() / f < 0.02, "{got}");
    }

    #[test]
    fn covered_rect_finds_the_full_part() {
        let (w, h) = (20, 10);
        let cover: Vec<bool> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                x >= 3 && (2..9).contains(&y) && !(x >= 17 && y < 5)
            })
            .collect();
        let (x, y, cw, ch) = covered_rect(&cover, w, h);
        assert!((x..x + cw).all(|xx| (y..y + ch).all(|yy| cover[yy * w + xx])));
        assert!(cw * ch >= 14 * 7 - 10, "{x},{y} {cw}×{ch}");
    }
}
