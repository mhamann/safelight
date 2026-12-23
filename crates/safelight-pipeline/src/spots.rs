//! Spot removal: heal or clone circular spots from another part of the photo.
//!
//! A [`Spot`] lives on the displayed, uncropped photo like masks do (fractions, radius
//! in long-edge fractions). Spots apply to the scene-linear camera pixels before
//! develop, in order, each reading the result of the ones before (so a spot can take
//! its source from an earlier one's repair).
//!
//! **Clone** copies the source circle. **Heal** copies its texture but takes its color
//! and brightness from the destination's surroundings: the difference between the two
//! along the circle's edge is interpolated across it (Shepard, inverse distance
//! squared, a cheap stand-in for a membrane/Poisson solve), so the repair blends in.
//!
//! Applying works on any [`Pixels`] and yields [`Patch`]es (the repaired rectangles),
//! so a renderer can upload just those (the browser's GPU path) or write them into an
//! image ([`crate::SceneImage::apply_patches`]).

use serde::{Deserialize, Serialize};

use crate::masks::{MaskFrame, orient_point};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SpotMode {
    #[default]
    Heal,
    Clone,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Spot {
    /// Center of the spot to repair (display fractions).
    pub dest: [f32; 2],
    /// Center of the area to copy from (display fractions).
    pub source: [f32; 2],
    /// Long-edge fraction.
    pub radius: f32,
    /// How much of the radius fades into the photo (0 hard … 1 soft).
    pub feather: f32,
    /// 0–1.
    pub opacity: f32,
    pub mode: SpotMode,
}

/// Most spots per photo.
pub const MAX_SPOTS: usize = 500;

/// Read access to an image's camera-RGB pixels.
pub trait Pixels {
    fn size(&self) -> (usize, usize);
    /// The pixel at `(x, y)`, clamped to the image.
    fn px(&self, x: isize, y: isize) -> [f32; 3];
}

impl Pixels for crate::SceneImage {
    fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    #[inline]
    fn px(&self, x: isize, y: isize) -> [f32; 3] {
        let x = x.clamp(0, self.width as isize - 1) as usize;
        let y = y.clamp(0, self.height as isize - 1) as usize;
        self.pixels[y * self.width + x]
    }
}

/// A proxy's RGBA half-float pixels ([`crate::proxy::decode_rgba_f16`]) as [`Pixels`].
pub struct RgbaF16<'a> {
    pub width: usize,
    pub height: usize,
    pub data: &'a [u8],
}

impl Pixels for RgbaF16<'_> {
    fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    #[inline]
    fn px(&self, x: isize, y: isize) -> [f32; 3] {
        let x = x.clamp(0, self.width as isize - 1) as usize;
        let y = y.clamp(0, self.height as isize - 1) as usize;
        let i = (y * self.width + x) * 8;
        let f =
            |o: usize| half::f16::from_le_bytes([self.data[i + o], self.data[i + o + 1]]).to_f32();
        [f(0), f(2), f(4)]
    }
}

/// A repaired rectangle: `width × height` pixels at `(x, y)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Patch {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<[f32; 3]>,
}

impl Patch {
    fn get(&self, x: isize, y: isize) -> Option<[f32; 3]> {
        let (px, py) = (x - self.x as isize, y - self.y as isize);
        (px >= 0 && py >= 0 && (px as usize) < self.width && (py as usize) < self.height)
            .then(|| self.pixels[py as usize * self.width + px as usize])
    }

    /// The patch as RGBA half floats (alpha 1), like a proxy's pixels.
    pub fn to_rgba_f16(&self) -> Vec<u8> {
        let one = half::f16::ONE.to_le_bytes();
        let mut out = Vec::with_capacity(self.pixels.len() * 8);
        for p in &self.pixels {
            for v in p {
                out.extend_from_slice(&half::f16::from_f32(*v).to_le_bytes());
            }
            out.extend_from_slice(&one);
        }
        out
    }

    /// Whether two rectangles overlap.
    pub fn overlaps(&self, x: usize, y: usize, w: usize, h: usize) -> bool {
        self.x < x + w && x < self.x + self.width && self.y < y + h && y < self.y + self.height
    }
}

/// An image with patches over it (later ones on top).
struct Layered<'a, P: Pixels + ?Sized> {
    base: &'a P,
    patches: &'a [Patch],
}

impl<P: Pixels + ?Sized> Pixels for Layered<'_, P> {
    fn size(&self) -> (usize, usize) {
        self.base.size()
    }

    #[inline]
    fn px(&self, x: isize, y: isize) -> [f32; 3] {
        let (w, h) = self.base.size();
        let (x, y) = (x.clamp(0, w as isize - 1), y.clamp(0, h as isize - 1));
        for p in self.patches.iter().rev() {
            if let Some(v) = p.get(x, y) {
                return v;
            }
        }
        self.base.px(x, y)
    }
}

fn bilinear<P: Pixels + ?Sized>(img: &P, x: f32, y: f32) -> [f32; 3] {
    let (fx, fy) = (x - 0.5, y - 0.5);
    let (x0, y0) = (fx.floor(), fy.floor());
    let (tx, ty) = (fx - x0, fy - y0);
    let (x0, y0) = (x0 as isize, y0 as isize);
    let a = img.px(x0, y0);
    let b = img.px(x0 + 1, y0);
    let c = img.px(x0, y0 + 1);
    let d = img.px(x0 + 1, y0 + 1);
    [0, 1, 2].map(|k| {
        let top = a[k] + (b[k] - a[k]) * tx;
        let bottom = c[k] + (d[k] - c[k]) * tx;
        top + (bottom - top) * ty
    })
}

/// 3 × 3 mean around a point (steadier edge colors for healing).
fn mean3<P: Pixels + ?Sized>(img: &P, x: f32, y: f32) -> [f32; 3] {
    let mut acc = [0.0f32; 3];
    for dy in [-1.0, 0.0, 1.0] {
        for dx in [-1.0, 0.0, 1.0] {
            let v = bilinear(img, x + dx, y + dy);
            (0..3).for_each(|k| acc[k] += v[k] / 9.0);
        }
    }
    acc
}

/// A spot in an image's pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpotPx {
    pub dest: [f32; 2],
    pub source: [f32; 2],
    pub radius: f32,
    pub feather: f32,
    pub opacity: f32,
    pub mode: SpotMode,
}

/// Where spots land in a render: display positions → pixels through the inverse of
/// the render's [`MaskFrame`].
pub fn spots_in(spots: &[Spot], frame: &MaskFrame) -> Vec<SpotPx> {
    let m = frame.m;
    let det = m[0][0] * m[1][1] - m[0][1] * m[1][0];
    if det.abs() < 1e-20 {
        return Vec::new();
    }
    // Display units per pixel; its inverse turns long-edge radii into pixels.
    let scale = det.abs().sqrt();
    let to_px = |p: [f32; 2]| {
        let (u, v) = (
            p[0] * frame.size[0] - m[0][2],
            p[1] * frame.size[1] - m[1][2],
        );
        // Solve m · (x', y') = (u, v), where x' = x + ½ for pixel x's center.
        [
            (m[1][1] * u - m[0][1] * v) / det,
            (-m[1][0] * u + m[0][0] * v) / det,
        ]
    };
    spots
        .iter()
        .take(MAX_SPOTS)
        .filter(|s| s.radius > 0.0 && s.opacity > 0.0)
        .map(|s| SpotPx {
            // Continuous pixel coordinates (pixel x spans x … x + 1).
            dest: to_px(s.dest),
            source: to_px(s.source),
            radius: s.radius / scale,
            feather: s.feather.clamp(0.0, 1.0),
            opacity: s.opacity.clamp(0.0, 1.0),
            mode: s.mode,
        })
        .collect()
}

/// Edge samples for healing.
const RING: usize = 48;

/// Repair `spots` in `img`, in order; each patch covers one spot's rectangle.
pub fn patches<P: Pixels + ?Sized>(img: &P, spots: &[SpotPx]) -> Vec<Patch> {
    let (w, h) = img.size();
    let mut out: Vec<Patch> = Vec::with_capacity(spots.len());
    for s in spots {
        let r = s.radius.max(0.5);
        let x0 = (s.dest[0] - r).floor().max(0.0) as usize;
        let y0 = (s.dest[1] - r).floor().max(0.0) as usize;
        let x1 = ((s.dest[0] + r).ceil().max(0.0) as usize).min(w);
        let y1 = ((s.dest[1] + r).ceil().max(0.0) as usize).min(h);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        let layered = Layered {
            base: img,
            patches: &out,
        };
        let off = [s.source[0] - s.dest[0], s.source[1] - s.dest[1]];
        // Heal: destination minus source along the edge.
        let ring: Vec<([f32; 2], [f32; 3])> = if s.mode == SpotMode::Heal {
            (0..RING)
                .map(|k| {
                    let a = k as f32 / RING as f32 * std::f32::consts::TAU;
                    let q = [s.dest[0] + r * a.cos(), s.dest[1] + r * a.sin()];
                    let d = mean3(&layered, q[0], q[1]);
                    let src = mean3(&layered, q[0] + off[0], q[1] + off[1]);
                    (q, [0, 1, 2].map(|k| d[k] - src[k]))
                })
                .collect()
        } else {
            Vec::new()
        };
        let inner = r * (1.0 - s.feather);
        let (pw, ph) = (x1 - x0, y1 - y0);
        let mut pixels = Vec::with_capacity(pw * ph);
        for y in y0..y1 {
            for x in x0..x1 {
                let here = layered.px(x as isize, y as isize);
                let p = [x as f32 + 0.5, y as f32 + 0.5];
                let dist = ((p[0] - s.dest[0]).powi(2) + (p[1] - s.dest[1]).powi(2)).sqrt();
                if dist >= r {
                    pixels.push(here);
                    continue;
                }
                let mut v = bilinear(&layered, p[0] + off[0], p[1] + off[1]);
                if !ring.is_empty() {
                    let (mut acc, mut total) = ([0.0f32; 3], 0.0f32);
                    for (q, diff) in &ring {
                        let wgt = 1.0 / ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + 0.25);
                        total += wgt;
                        (0..3).for_each(|k| acc[k] += wgt * diff[k]);
                    }
                    (0..3).for_each(|k| v[k] = (v[k] + acc[k] / total).max(0.0));
                }
                let edge = if dist <= inner {
                    1.0
                } else {
                    let t = ((dist - inner) / (r - inner).max(1e-6)).clamp(0.0, 1.0);
                    1.0 - t * t * (3.0 - 2.0 * t)
                };
                let a = s.opacity * edge;
                pixels.push([0, 1, 2].map(|k| here[k] + (v[k] - here[k]) * a));
            }
        }
        out.push(Patch {
            x: x0,
            y: y0,
            width: pw,
            height: ph,
            pixels,
        });
    }
    out
}

impl crate::SceneImage {
    /// Write patches (from [`patches`] on this image) into it.
    pub fn apply_patches(&mut self, patches: &[Patch]) {
        for p in patches {
            for row in 0..p.height {
                let y = p.y + row;
                if y >= self.height {
                    break;
                }
                let n = p.width.min(self.width.saturating_sub(p.x));
                let dst = y * self.width + p.x;
                self.pixels[dst..dst + n]
                    .copy_from_slice(&p.pixels[row * p.width..row * p.width + n]);
            }
        }
    }

    /// Repair `spots` in this whole image (EXIF `orientation` applies on output, as for
    /// [`MaskFrame::new`]).
    pub fn apply_spots(&mut self, spots: &[Spot], orientation: u16) {
        if spots.is_empty() {
            return;
        }
        let frame = MaskFrame::new(
            self.width,
            self.height,
            [0.0, 0.0, 1.0, 1.0],
            orientation,
            (self.width as f32, self.height as f32),
        );
        let patches = patches(self, &spots_in(spots, &frame));
        self.apply_patches(&patches);
    }
}

impl crate::SceneImage {
    /// The `rect` (`x, y, w, h` pixels) of this whole image with `spots` repaired:
    /// spots are worked out on the whole image (their sources may lie outside the
    /// rectangle), then the ones that touch it are written in.
    pub fn crop_spotted(
        &self,
        rect: (usize, usize, usize, usize),
        spots: &[Spot],
        orientation: u16,
    ) -> crate::SceneImage {
        let mut out = self.crop(rect);
        if spots.is_empty() {
            return out;
        }
        let frame = MaskFrame::new(
            self.width,
            self.height,
            [0.0, 0.0, 1.0, 1.0],
            orientation,
            (self.width as f32, self.height as f32),
        );
        let (x, y, w, h) = rect;
        let shifted: Vec<Patch> = patches(self, &spots_in(spots, &frame))
            .into_iter()
            .filter(|p| p.overlaps(x, y, w, h))
            .map(|p| {
                // Clip to the rectangle and move into its coordinates.
                let (x0, y0) = (p.x.max(x), p.y.max(y));
                let (x1, y1) = ((p.x + p.width).min(x + w), (p.y + p.height).min(y + h));
                let mut pixels = Vec::with_capacity((x1 - x0) * (y1 - y0));
                for row in y0..y1 {
                    let start = (row - p.y) * p.width + (x0 - p.x);
                    pixels.extend_from_slice(&p.pixels[start..start + (x1 - x0)]);
                }
                Patch {
                    x: x0 - x,
                    y: y0 - y,
                    width: x1 - x0,
                    height: y1 - y0,
                    pixels,
                }
            })
            .collect();
        out.apply_patches(&shifted);
        out
    }
}

/// A good place to heal a spot at `dest` (display fractions, radius a long-edge
/// fraction) from: nearby, fully on the photo, whose surroundings look like the
/// spot's and whose inside looks like the spot's surroundings (so a blemish on skin
/// is healed from clean skin, not from a feature that happens to be framed alike).
/// `img` is the displayed photo (display orientation).
pub fn find_source<P: Pixels + ?Sized>(img: &P, dest: [f32; 2], radius: f32) -> [f32; 2] {
    let (w, h) = img.size();
    let long = w.max(h) as f32;
    let r = (radius * long).max(1.0);
    let d = [dest[0] * w as f32, dest[1] * h as f32];
    // Compared in a perceptual-ish (square-root) encoding.
    let sample = |x: f32, y: f32| bilinear(img, x, y).map(|v| v.max(0.0).sqrt());
    let circle = |c: [f32; 2], radii: &[f32], n: usize| -> Vec<[f32; 3]> {
        let mut out = Vec::with_capacity(radii.len() * n + 1);
        for (k, scale) in radii.iter().enumerate() {
            for i in 0..n {
                let a = (i as f32 + 0.5 * k as f32) / n as f32 * std::f32::consts::TAU;
                out.push(sample(
                    c[0] + r * scale * a.cos(),
                    c[1] + r * scale * a.sin(),
                ));
            }
        }
        out
    };
    let stats = |v: &[[f32; 3]]| {
        let n = v.len() as f32;
        let mut mean = [0.0f32; 3];
        v.iter()
            .for_each(|p| (0..3).for_each(|k| mean[k] += p[k] / n));
        let var = v
            .iter()
            .map(|p| (0..3).map(|k| (p[k] - mean[k]).powi(2)).sum::<f32>())
            .sum::<f32>()
            / n;
        (mean, var.sqrt())
    };
    let surround = circle(d, &[1.15, 1.5], 32);
    let (s_mean, s_std) = stats(&surround);
    let mut best = (f32::INFINITY, None);
    for dist in [2.2f32, 3.0, 4.0, 5.5] {
        for i in 0..16 {
            let a = i as f32 / 16.0 * std::f32::consts::TAU;
            let c = [d[0] + dist * r * a.cos(), d[1] + dist * r * a.sin()];
            // The source circle and its surroundings must be on the photo.
            let m = r * 1.5;
            if c[0] < m || c[1] < m || c[0] > w as f32 - m || c[1] > h as f32 - m {
                continue;
            }
            let ring = circle(c, &[1.15, 1.5], 32);
            let ring_ssd: f32 = surround
                .iter()
                .zip(&ring)
                .map(|(a, b)| (0..3).map(|k| (a[k] - b[k]).powi(2)).sum::<f32>())
                .sum::<f32>()
                / surround.len() as f32;
            // What would be copied in: like the surroundings it's going into?
            let (i_mean, i_std) = stats(&circle(c, &[0.0, 0.35, 0.7, 0.95], 16));
            let inside = (0..3).map(|k| (i_mean[k] - s_mean[k]).powi(2)).sum::<f32>()
                + (i_std - s_std).max(0.0).powi(2) * 4.0;
            // Prefer nearby sources.
            let score = (ring_ssd + 2.0 * inside) * (1.0 + 0.15 * dist);
            if score < best.0 {
                best = (score, Some(c));
            }
        }
    }
    let c = best.1.unwrap_or_else(|| {
        // Nowhere fits entirely: just beside it, toward the middle.
        let dir = if d[0] < w as f32 / 2.0 { 1.0 } else { -1.0 };
        [d[0] + dir * 2.5 * r, d[1]]
    });
    [c[0] / w as f32, c[1] / h as f32]
}

/// Where a point on the stored image (fractions) shows on the displayed one (for
/// spots that come in stored coordinates, e.g. from Lightroom).
pub fn stored_to_display(orientation: u16, p: [f32; 2]) -> [f32; 2] {
    let (u, v) = orient_point(orientation, p[0], p[1]);
    [u, v]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SceneImage;

    fn scene(w: usize, h: usize, f: impl Fn(usize, usize) -> [f32; 3]) -> SceneImage {
        let mut img = SceneImage::from_srgb8(w, h, &vec![0u8; w * h * 3], 1);
        for y in 0..h {
            for x in 0..w {
                img.pixels[y * w + x] = f(x, y);
            }
        }
        img
    }

    #[test]
    fn clone_copies_and_heal_blends() {
        // A horizontal brightness gradient with a dark blemish at (50, 30).
        let (w, h) = (100, 60);
        let base = |x: usize, _y: usize| [0.1 + x as f32 * 0.004; 3];
        let blemish = |x: usize, y: usize| {
            let d = ((x as f32 - 50.0).powi(2) + (y as f32 - 30.0).powi(2)).sqrt();
            if d < 4.0 { [0.0; 3] } else { base(x, y) }
        };
        let spot = |mode| SpotPx {
            dest: [50.5, 30.5],
            source: [20.5, 30.5],
            radius: 8.0,
            feather: 0.0,
            opacity: 1.0,
            mode,
        };
        let img = scene(w, h, blemish);
        // Clone: the source's (darker) gradient, blemish gone.
        let mut c = img.clone();
        c.apply_patches(&patches(&img, &[spot(SpotMode::Clone)]));
        let v = c.pixels[30 * w + 50][0];
        assert!((v - base(20, 30)[0]).abs() < 1e-3, "cloned {v}");
        // Heal: blemish gone and the gradient continues (matches the untouched value).
        let mut hl = img.clone();
        hl.apply_patches(&patches(&img, &[spot(SpotMode::Heal)]));
        for x in [44, 50, 56] {
            let v = hl.pixels[30 * w + x][0];
            assert!(
                (v - base(x, 30)[0]).abs() < 0.004,
                "healed {x}: {v} vs {}",
                base(x, 30)[0]
            );
        }
        // Outside the spot nothing changed.
        assert_eq!(hl.pixels[30 * w + 70], img.pixels[30 * w + 70]);
    }

    #[test]
    fn spots_apply_in_order_and_map_through_orientation() {
        let (w, h) = (80, 40);
        let img = scene(w, h, |x, _| if x < 40 { [1.0; 3] } else { [0.0; 3] });
        // Display = stored rotated 90° clockwise (EXIF 6): display (u, v) is stored
        // (v, 1 − u). Clone the left (bright) half onto a dark spot.
        let spot = Spot {
            dest: [0.5, 0.75],   // stored (0.75, 0.5) → x 60: dark
            source: [0.5, 0.25], // stored (0.25, 0.5) → x 20: bright
            radius: 0.05,
            feather: 0.0,
            opacity: 1.0,
            mode: SpotMode::Clone,
        };
        let mut s = img.clone();
        s.apply_spots(&[spot], 6);
        assert_eq!(s.pixels[20 * w + 60], [1.0; 3]);
        // A second spot whose source is the first's repair reads the repair.
        let second = Spot {
            dest: [0.5, 0.95],
            source: spot.dest,
            ..spot
        };
        let mut t = img.clone();
        t.apply_spots(&[spot, second], 6);
        assert_eq!(t.pixels[20 * w + 76], [1.0; 3]);
    }

    #[test]
    fn crops_carry_spots_whose_source_is_outside() {
        let (w, h) = (80, 40);
        let img = scene(w, h, |x, _| if x < 40 { [1.0; 3] } else { [0.0; 3] });
        let spot = Spot {
            dest: [0.75, 0.5],
            source: [0.25, 0.5],
            radius: 0.05,
            feather: 0.0,
            opacity: 1.0,
            mode: SpotMode::Clone,
        };
        let mut whole = img.clone();
        whole.apply_spots(&[spot], 1);
        let part = img.crop_spotted((50, 10, 20, 20), &[spot], 1);
        for y in 0..20 {
            for x in 0..20 {
                assert_eq!(part.pixels[y * 20 + x], whole.pixels[(y + 10) * w + x + 50]);
            }
        }
    }

    #[test]
    fn heals_from_clean_surroundings_not_lookalike_features() {
        // Smooth skin-like gray with two dark blobs: the spot on one shouldn't be healed
        // from the other (same surroundings, but copying it brings the blob back).
        let (w, h) = (240, 120);
        let blob = |x: usize, y: usize, cx: f32| {
            ((x as f32 - cx).powi(2) + (y as f32 - 60.0).powi(2)).sqrt() < 6.0
        };
        let img = scene(w, h, |x, y| {
            if blob(x, y, 80.0) || blob(x, y, 110.0) {
                [0.02; 3]
            } else {
                [0.4; 3]
            }
        });
        let src = find_source(&img, [80.0 / 240.0, 0.5], 8.0 / 240.0);
        let (sx, sy) = (src[0] * 240.0, src[1] * 120.0);
        assert!(
            ((sx - 110.0).powi(2) + (sy - 60.0).powi(2)).sqrt() > 14.0,
            "{sx}, {sy}"
        );
    }

    #[test]
    fn finds_a_matching_source() {
        // Left: smooth gray; right: stripes. A spot in the gray picks gray.
        let (w, h) = (200, 100);
        let img = scene(w, h, |x, y| {
            if x < 100 {
                [0.3; 3]
            } else if (y / 3) % 2 == 0 {
                [0.9; 3]
            } else {
                [0.05; 3]
            }
        });
        let src = find_source(&img, [0.4, 0.5], 0.03);
        assert!(src[0] < 0.5, "{src:?}");
        let r = 0.03 * 200.0;
        let (sx, sy) = (src[0] * 200.0, src[1] * 100.0);
        assert!(((sx - 80.0).powi(2) + (sy - 50.0).powi(2)).sqrt() >= 2.0 * r);
    }
}
