//! Sharpening and noise reduction (the Detail panel).
//!
//! One neighborhood pass over the developed (display-encoded) image, the same on CPU
//! and GPU (`develop.wgsl`'s `fs_detail`):
//!
//! - **Color noise**: chroma is averaged over a wide window, weighted by how similar
//!   each neighbor's *luma* is (so colors don't bleed across edges).
//! - **Luminance noise**: luma is averaged over a small window, weighted by luma
//!   similarity (a bilateral filter: flat areas smooth out, edges stay).
//! - **Sharpening**: unsharp mask on luma (`Y + amount · (Y − blur(Y))`), optionally
//!   masked to edges so flat areas (skin, sky) aren't sharpened.
//!
//! Sizes are set in pixels of the *full-resolution* photo and scaled to the render
//! (`scale` = render size / full size): sharpening for 100% viewing barely shows in a
//! small preview, as in Lightroom. Kernels that shrink below a fraction of a pixel are
//! skipped outright, on both CPU and GPU.

use image::{ImageBuffer, Pixel, Primitive, Rgb};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Detail {
    /// Sharpening amount, 0–150.
    pub sharpen: f32,
    /// Sharpening radius, full-resolution pixels, 0.5–3.
    pub sharpen_radius: f32,
    /// 0–100: sharpen only where there's an edge this strong.
    pub masking: f32,
    /// Luminance noise reduction, 0–100.
    pub noise: f32,
    /// Color noise reduction, 0–100.
    pub color_noise: f32,
    /// Texture: fine-detail contrast, −100…100 (negative smooths skin and the like).
    pub texture: f32,
}

impl Default for Detail {
    fn default() -> Self {
        Self {
            sharpen: 0.0,
            sharpen_radius: 1.0,
            masking: 0.0,
            noise: 0.0,
            color_noise: 0.0,
            texture: 0.0,
        }
    }
}

/// Kernels whose size falls below this (output pixels) do nothing visible: skipped.
const MIN_SIGMA: f32 = 0.3;
/// Texture works on detail this size (full-resolution pixels)...
const TEXTURE_SIGMA: f32 = 2.5;
/// ...and ±100 adds or removes this much of it.
const TEXTURE_SCALE: f32 = 0.8;
/// Largest neighborhood radius, output pixels (the GPU loop bound).
pub const MAX_RADIUS: i32 = 6;

/// The per-render constants of the detail pass (sigmas in output pixels). A zero
/// sigma means that part is off.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DetailPlan {
    pub sharpen_sigma: f32,
    pub amount: f32,
    /// Detail (|Y − blur(Y)|) below which sharpening fades out.
    pub mask_threshold: f32,
    pub luma_sigma: f32,
    pub luma_range: f32,
    pub chroma_sigma: f32,
    pub chroma_range: f32,
    pub texture_sigma: f32,
    pub texture_amount: f32,
    /// Neighborhood radius (output pixels).
    pub radius: i32,
}

impl Detail {
    pub fn is_identity(&self) -> bool {
        self.sharpen <= 0.0 && self.noise <= 0.0 && self.color_noise <= 0.0 && self.texture == 0.0
    }

    /// The pass for a render at `scale` × full resolution; `None` if it does nothing.
    pub fn plan(&self, scale: f32) -> Option<DetailPlan> {
        let scale = scale.clamp(0.0, 1.0);
        let on = |sigma: f32, amount: f32| amount > 0.0 && sigma * scale >= MIN_SIGMA;
        let mut p = DetailPlan::default();
        let sharpen_sigma = self.sharpen_radius.clamp(0.5, 3.0);
        if on(sharpen_sigma, self.sharpen) {
            p.sharpen_sigma = sharpen_sigma * scale;
            p.amount = self.sharpen.clamp(0.0, 150.0) / 100.0;
            p.mask_threshold = self.masking.clamp(0.0, 100.0) / 100.0 * 0.03;
        }
        let luma_sigma = 1.0 + self.noise.clamp(0.0, 100.0) / 100.0 * 1.5;
        if on(luma_sigma, self.noise) {
            p.luma_sigma = luma_sigma * scale;
            p.luma_range = self.noise.clamp(0.0, 100.0) / 100.0 * 0.06;
        }
        let chroma_sigma = 1.0 + self.color_noise.clamp(0.0, 100.0) / 100.0 * 2.0;
        if on(chroma_sigma, self.color_noise) {
            p.chroma_sigma = chroma_sigma * scale;
            p.chroma_range = 0.15;
        }
        if self.texture != 0.0 && TEXTURE_SIGMA * scale >= MIN_SIGMA {
            p.texture_sigma = TEXTURE_SIGMA * scale;
            p.texture_amount = self.texture.clamp(-100.0, 100.0) / 100.0 * TEXTURE_SCALE;
        }
        let widest = p
            .sharpen_sigma
            .max(p.luma_sigma)
            .max(p.chroma_sigma)
            .max(p.texture_sigma);
        if widest == 0.0 {
            return None;
        }
        p.radius = ((widest * 2.5).ceil() as i32).clamp(1, MAX_RADIUS);
        Some(p)
    }
}

const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// One output pixel; `at(dx, dy)` reads a neighbor (clamped at the borders) as encoded
/// RGB in 0–1. The GPU shader is a line-by-line port.
#[inline]
pub fn detail_pixel(p: &DetailPlan, at: impl Fn(i32, i32) -> [f32; 3]) -> [f32; 3] {
    let c = at(0, 0);
    let y = LUMA[0] * c[0] + LUMA[1] * c[1] + LUMA[2] * c[2];
    let (cb, cr) = (c[2] - y, c[0] - y);
    let inv = |s: f32| if s > 0.0 { 1.0 / (2.0 * s * s) } else { 0.0 };
    let k_tx = inv(p.texture_sigma);
    let (mut tex, mut tex_w) = (0.0f32, 0.0f32);
    let (k_sh, k_l, k_lr, k_c, k_cr) = (
        inv(p.sharpen_sigma),
        inv(p.luma_sigma),
        inv(p.luma_range),
        inv(p.chroma_sigma),
        inv(p.chroma_range),
    );
    let (mut blur, mut blur_w) = (0.0f32, 0.0f32);
    let (mut luma, mut luma_w) = (0.0f32, 0.0f32);
    let (mut chroma, mut chroma_w) = ([0.0f32; 2], 0.0f32);
    let r = p.radius;
    for dy in -r..=r {
        for dx in -r..=r {
            let n = at(dx, dy);
            let yn = LUMA[0] * n[0] + LUMA[1] * n[1] + LUMA[2] * n[2];
            let d2 = (dx * dx + dy * dy) as f32;
            let dy2 = (yn - y) * (yn - y);
            if p.sharpen_sigma > 0.0 {
                let w = (-d2 * k_sh).exp();
                blur += w * yn;
                blur_w += w;
            }
            if p.texture_sigma > 0.0 {
                let w = (-d2 * k_tx).exp();
                tex += w * yn;
                tex_w += w;
            }
            if p.luma_sigma > 0.0 {
                let w = (-d2 * k_l - dy2 * k_lr).exp();
                luma += w * yn;
                luma_w += w;
            }
            if p.chroma_sigma > 0.0 {
                let w = (-d2 * k_c - dy2 * k_cr).exp();
                chroma[0] += w * (n[2] - yn);
                chroma[1] += w * (n[0] - yn);
                chroma_w += w;
            }
        }
    }
    let mut y_out = if p.luma_sigma > 0.0 { luma / luma_w } else { y };
    if p.sharpen_sigma > 0.0 {
        let detail = y - blur / blur_w;
        let mask = if p.mask_threshold > 0.0 {
            ((detail.abs() - p.mask_threshold) / p.mask_threshold).clamp(0.0, 1.0)
        } else {
            1.0
        };
        y_out += p.amount * mask * detail;
    }
    if p.texture_sigma > 0.0 {
        y_out += p.texture_amount * (y - tex / tex_w);
    }
    let (cb, cr) = if p.chroma_sigma > 0.0 {
        (chroma[0] / chroma_w, chroma[1] / chroma_w)
    } else {
        (cb, cr)
    };
    let r_out = y_out + cr;
    let b_out = y_out + cb;
    let g_out = (y_out - LUMA[0] * r_out - LUMA[2] * b_out) / LUMA[1];
    [
        r_out.clamp(0.0, 1.0),
        g_out.clamp(0.0, 1.0),
        b_out.clamp(0.0, 1.0),
    ]
}

/// Apply the detail pass to a developed image rendered at `scale` × full resolution.
pub fn apply_detail<P>(
    img: &ImageBuffer<Rgb<P>, Vec<P>>,
    detail: &Detail,
    scale: f32,
) -> Option<ImageBuffer<Rgb<P>, Vec<P>>>
where
    P: Primitive + Into<f32> + Send + Sync,
    Rgb<P>: Pixel<Subpixel = P>,
{
    let plan = detail.plan(scale)?;
    let (w, h) = img.dimensions();
    let max: f32 = P::DEFAULT_MAX_VALUE.into();
    let src: Vec<[f32; 3]> = img
        .pixels()
        .map(|p| {
            let [r, g, b] = p.0;
            [r.into() / max, g.into() / max, b.into() / max]
        })
        .collect();
    let (wi, hi) = (w as i32, h as i32);
    let mut out = vec![P::zero(); (w * h * 3) as usize];
    let work = |(y, row): (usize, &mut [P])| {
        for x in 0..w as usize {
            let rgb = detail_pixel(&plan, |dx, dy| {
                let sx = (x as i32 + dx).clamp(0, wi - 1);
                let sy = (y as i32 + dy).clamp(0, hi - 1);
                src[(sy * wi + sx) as usize]
            });
            for c in 0..3 {
                row[x * 3 + c] = P::from((rgb[c] * max + 0.5).min(max)).unwrap_or(P::zero());
            }
        }
    };
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        out.par_chunks_exact_mut(w as usize * 3)
            .enumerate()
            .for_each(work);
    }
    #[cfg(not(feature = "parallel"))]
    out.chunks_exact_mut(w as usize * 3)
        .enumerate()
        .for_each(work);
    ImageBuffer::from_raw(w, h, out)
}

/// [`apply_detail`] on whatever an image holds (RGB8 unless it's RGB16); unchanged if
/// the pass does nothing at this scale.
pub fn apply_detail_dynamic(
    img: image::DynamicImage,
    detail: &Detail,
    scale: f32,
) -> image::DynamicImage {
    use image::DynamicImage;
    if detail.plan(scale).is_none() {
        return img;
    }
    match img {
        DynamicImage::ImageRgb16(rgb) => match apply_detail(&rgb, detail, scale) {
            Some(out) => DynamicImage::ImageRgb16(out),
            None => DynamicImage::ImageRgb16(rgb),
        },
        other => {
            let rgb = other.to_rgb8();
            match apply_detail(&rgb, detail, scale) {
                Some(out) => DynamicImage::ImageRgb8(out),
                None => DynamicImage::ImageRgb8(rgb),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::RgbImage;

    fn noisy(w: u32, h: u32, seed: u32) -> RgbImage {
        let mut state = seed;
        let mut rnd = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state % 41) as i32 - 20
        };
        RgbImage::from_fn(w, h, |x, _| {
            let base = if x < w / 2 { 70 } else { 180 };
            Rgb([
                (base + rnd()).clamp(0, 255) as u8,
                (base + rnd()).clamp(0, 255) as u8,
                (base + rnd()).clamp(0, 255) as u8,
            ])
        })
    }

    fn spread(img: &RgbImage, x0: u32, x1: u32, c: usize) -> f32 {
        let vals: Vec<f32> = (10..50)
            .flat_map(|y| (x0..x1).map(move |x| (x, y)))
            .map(|(x, y)| img.get_pixel(x, y).0[c] as f32)
            .collect();
        let mean = vals.iter().sum::<f32>() / vals.len() as f32;
        (vals.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / vals.len() as f32).sqrt()
    }

    #[test]
    fn noise_reduction_smooths_flat_areas_but_keeps_the_edge() {
        let img = noisy(120, 60, 7);
        let d = Detail {
            noise: 80.0,
            color_noise: 80.0,
            ..Default::default()
        };
        let out = apply_detail(&img, &d, 1.0).unwrap();
        // Chroma noise (R − G) drops a lot; luma noise drops too.
        let chroma = |im: &RgbImage| {
            let v: Vec<f32> = (10..50)
                .flat_map(|y| (10..50).map(move |x| (x, y)))
                .map(|(x, y)| {
                    let p = im.get_pixel(x, y).0;
                    p[0] as f32 - p[1] as f32
                })
                .collect();
            let m = v.iter().sum::<f32>() / v.len() as f32;
            (v.iter().map(|a| (a - m).powi(2)).sum::<f32>() / v.len() as f32).sqrt()
        };
        assert!(
            chroma(&out) < chroma(&img) * 0.5,
            "{} vs {}",
            chroma(&out),
            chroma(&img)
        );
        assert!(spread(&out, 10, 50, 1) < spread(&img, 10, 50, 1) * 0.8);
        // The 70 → 180 edge stays an edge.
        let left = out.get_pixel(57, 30).0[1] as i32;
        let right = out.get_pixel(62, 30).0[1] as i32;
        assert!(right - left > 80, "edge kept: {left} → {right}");
    }

    #[test]
    fn sharpening_steepens_edges_and_masking_spares_flat_areas() {
        let edge = RgbImage::from_fn(40, 10, |x, _| {
            let v = (60.0 + 120.0 / (1.0 + (-(x as f32 - 20.0)).exp())) as u8;
            Rgb([v, v, v])
        });
        let d = Detail {
            sharpen: 100.0,
            ..Default::default()
        };
        let out = apply_detail(&edge, &d, 1.0).unwrap();
        let slope =
            |im: &RgbImage| im.get_pixel(21, 5).0[1] as i32 - im.get_pixel(19, 5).0[1] as i32;
        assert!(
            slope(&out) > slope(&edge),
            "{} vs {}",
            slope(&out),
            slope(&edge)
        );
        // Masked: flat noise isn't amplified much.
        let flat = noisy(60, 60, 3);
        let masked = Detail {
            sharpen: 150.0,
            masking: 100.0,
            ..Default::default()
        };
        let unmasked = Detail {
            sharpen: 150.0,
            ..Default::default()
        };
        let m = apply_detail(&flat, &masked, 1.0).unwrap();
        let u = apply_detail(&flat, &unmasked, 1.0).unwrap();
        assert!(spread(&m, 5, 25, 1) < spread(&u, 5, 25, 1));
    }

    #[test]
    fn small_renders_skip_what_would_be_invisible() {
        let d = Detail {
            sharpen: 100.0,
            sharpen_radius: 1.0,
            ..Default::default()
        };
        assert!(d.plan(1.0).is_some());
        assert!(d.plan(0.2).is_none(), "1 px at 1/5 scale is sub-pixel");
        assert!(Detail::default().plan(1.0).is_none());
        let p = Detail {
            color_noise: 100.0,
            ..Default::default()
        }
        .plan(1.0)
        .unwrap();
        assert!(p.radius <= MAX_RADIUS && p.chroma_sigma == 3.0);
    }
}
