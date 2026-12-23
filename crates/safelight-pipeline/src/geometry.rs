//! Crop and straighten.
//!
//! Geometry applies to the *displayed* photo (after EXIF orientation) and after
//! develop, like Lightroom's crop: the edit's look doesn't depend on the framing.
//! Straightening rotates the photo about its center by `angle` degrees (positive =
//! clockwise); the crop is an axis-aligned rectangle in that rotated frame, as
//! fractions of the photo's width and height. Pixels are resampled bilinearly.

use image::{ImageBuffer, Pixel, Primitive, Rgb};
use serde::{Deserialize, Serialize};

/// Largest straighten angle, degrees.
pub const MAX_ANGLE: f32 = 45.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Crop {
    /// Edges of the kept rectangle, fractions of the displayed width/height, in the
    /// rotated frame (whose origin and scale match the unrotated photo's).
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    /// Straighten, degrees clockwise (−45…45).
    pub angle: f32,
}

impl Default for Crop {
    fn default() -> Self {
        Self::FULL
    }
}

impl Crop {
    pub const FULL: Crop = Crop {
        left: 0.0,
        top: 0.0,
        right: 1.0,
        bottom: 1.0,
        angle: 0.0,
    };

    pub fn is_identity(&self) -> bool {
        *self == Self::FULL
    }

    /// Size of the output for a `w × h` displayed photo.
    pub fn output_size(&self, w: u32, h: u32) -> (u32, u32) {
        (
            (((self.right - self.left) * w as f32).round() as u32).max(1),
            (((self.bottom - self.top) * h as f32).round() as u32).max(1),
        )
    }

    /// The largest part of the photo's long edge the crop keeps (for rendering
    /// previews at enough resolution that the crop still fills them).
    pub fn coverage(&self) -> f32 {
        (self.right - self.left)
            .max(self.bottom - self.top)
            .clamp(0.01, 1.0)
    }

    /// Where a point of the rotated frame (pixels of a `w × h` photo) comes from in
    /// the photo.
    #[inline]
    pub fn photo_at(&self, x: f32, y: f32, w: f32, h: f32) -> (f32, f32) {
        let (s, c) = self.angle.to_radians().sin_cos();
        let (cx, cy) = (w / 2.0, h / 2.0);
        let (dx, dy) = (x - cx, y - cy);
        // Inverse of a clockwise rotation (y points down).
        (cx + c * dx + s * dy, cy - s * dx + c * dy)
    }

    /// Whether the crop keeps the photo point `(x, y)` (pixels of a `w × h` render of
    /// the whole displayed photo): the point rotated into the crop's frame lies inside
    /// its edges.
    pub fn keeps(&self, x: f32, y: f32, w: f32, h: f32) -> bool {
        if self.is_identity() {
            return true;
        }
        let (s, c) = self.angle.to_radians().sin_cos();
        let (cx, cy) = (w / 2.0, h / 2.0);
        let (dx, dy) = (x - cx, y - cy);
        let (fx, fy) = ((cx + c * dx - s * dy) / w, (cy + s * dx + c * dy) / h);
        (self.left..=self.right).contains(&fx) && (self.top..=self.bottom).contains(&fy)
    }

    /// Whether every corner of the crop lies on the photo (no blank corners).
    pub fn inside(&self, w: f32, h: f32) -> bool {
        let eps = 1e-3;
        [
            (self.left, self.top),
            (self.right, self.top),
            (self.left, self.bottom),
            (self.right, self.bottom),
        ]
        .iter()
        .all(|&(fx, fy)| {
            let (x, y) = self.photo_at(fx * w, fy * h, w, h);
            x >= -eps * w && x <= w * (1.0 + eps) && y >= -eps * h && y <= h * (1.0 + eps)
        })
    }

    /// This crop shrunk about its center (keeping its aspect) just enough that it fits
    /// on the photo at its angle, and moved back inside if it hangs off an edge.
    pub fn constrained(&self, w: f32, h: f32) -> Crop {
        let mut c = *self;
        c.angle = c.angle.clamp(-MAX_ANGLE, MAX_ANGLE);
        // Keep the rectangle's own size sane first.
        let (cw, ch) = (
            (c.right - c.left).clamp(0.01, 1.0),
            (c.bottom - c.top).clamp(0.01, 1.0),
        );
        let (mut mx, mut my) = ((c.left + c.right) / 2.0, (c.top + c.bottom) / 2.0);
        mx = mx.clamp(cw / 2.0, 1.0 - cw / 2.0);
        my = my.clamp(ch / 2.0, 1.0 - ch / 2.0);
        let at = |scale: f32, mx: f32, my: f32| Crop {
            left: mx - cw * scale / 2.0,
            right: mx + cw * scale / 2.0,
            top: my - ch * scale / 2.0,
            bottom: my + ch * scale / 2.0,
            angle: c.angle,
        };
        if at(1.0, mx, my).inside(w, h) {
            return at(1.0, mx, my);
        }
        // Pull the center toward the photo's center until it fits, then shrink if even
        // centered it doesn't.
        let (mut lo, mut hi) = (0.0f32, 1.0f32);
        for _ in 0..30 {
            let t = (lo + hi) / 2.0;
            let (x, y) = (mx + (0.5 - mx) * t, my + (0.5 - my) * t);
            if at(1.0, x, y).inside(w, h) {
                hi = t;
            } else {
                lo = t;
            }
        }
        let (x, y) = (mx + (0.5 - mx) * hi, my + (0.5 - my) * hi);
        if at(1.0, x, y).inside(w, h) {
            return at(1.0, x, y);
        }
        let (mut lo, mut hi) = (0.0f32, 1.0f32);
        for _ in 0..30 {
            let s = (lo + hi) / 2.0;
            if at(s, 0.5, 0.5).inside(w, h) {
                lo = s;
            } else {
                hi = s;
            }
        }
        at(lo, 0.5, 0.5)
    }
}

/// Crop and straighten a displayed (already oriented) image.
pub fn apply_crop<P>(img: &ImageBuffer<Rgb<P>, Vec<P>>, crop: &Crop) -> ImageBuffer<Rgb<P>, Vec<P>>
where
    P: Primitive + Into<f32>,
    Rgb<P>: Pixel<Subpixel = P>,
{
    if crop.is_identity() {
        return img.clone();
    }
    let (w, h) = img.dimensions();
    let (ow, oh) = crop.output_size(w, h);
    let (wf, hf) = (w as f32, h as f32);
    let (x0, y0) = (crop.left * wf, crop.top * hf);
    let max = P::DEFAULT_MAX_VALUE.into();
    let mut out = ImageBuffer::new(ow, oh);
    for (ox, oy, px) in out.enumerate_pixels_mut() {
        // Pixel centers: output (ox + ½) in the rotated frame → photo coordinates.
        let (sx, sy) = crop.photo_at(x0 + ox as f32 + 0.5, y0 + oy as f32 + 0.5, wf, hf);
        let (fx, fy) = (
            (sx - 0.5).clamp(0.0, wf - 1.0),
            (sy - 0.5).clamp(0.0, hf - 1.0),
        );
        let (ix, iy) = (fx as u32, fy as u32);
        let (jx, jy) = ((ix + 1).min(w - 1), (iy + 1).min(h - 1));
        let (tx, ty) = (fx - ix as f32, fy - iy as f32);
        let sample = |x: u32, y: u32, c: usize| -> f32 { img.get_pixel(x, y).0[c].into() };
        let mut rgb = [P::zero(); 3];
        for (c, v) in rgb.iter_mut().enumerate() {
            let top = sample(ix, iy, c) * (1.0 - tx) + sample(jx, iy, c) * tx;
            let bottom = sample(ix, jy, c) * (1.0 - tx) + sample(jx, jy, c) * tx;
            let value = (top * (1.0 - ty) + bottom * ty + 0.5).clamp(0.0, max);
            *v = P::from(value).unwrap_or(P::zero());
        }
        *px = Rgb(rgb);
    }
    out
}

/// [`apply_crop`] for whichever color type a [`image::DynamicImage`] holds (converting
/// to RGB8 if it's something else).
pub fn apply_crop_dynamic(img: image::DynamicImage, crop: &Crop) -> image::DynamicImage {
    use image::DynamicImage;
    if crop.is_identity() {
        return img;
    }
    match img {
        DynamicImage::ImageRgb16(rgb) => DynamicImage::ImageRgb16(apply_crop(&rgb, crop)),
        other => DynamicImage::ImageRgb8(apply_crop(&other.to_rgb8(), crop)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::RgbImage;

    fn gradient(w: u32, h: u32) -> RgbImage {
        RgbImage::from_fn(w, h, |x, y| {
            Rgb([(x * 255 / (w - 1)) as u8, (y * 255 / (h - 1)) as u8, 0])
        })
    }

    #[test]
    fn plain_crop_keeps_exact_pixels() {
        let img = gradient(200, 100);
        let crop = Crop {
            left: 0.25,
            top: 0.5,
            right: 0.75,
            bottom: 1.0,
            angle: 0.0,
        };
        let out = apply_crop(&img, &crop);
        assert_eq!(out.dimensions(), (100, 50));
        assert_eq!(out.get_pixel(0, 0), img.get_pixel(50, 50));
        assert_eq!(out.get_pixel(99, 49), img.get_pixel(149, 99));
        // 16-bit too.
        let img16 = image::ImageBuffer::<Rgb<u16>, _>::from_fn(20, 10, |x, y| {
            Rgb([x as u16 * 3000, y as u16 * 6000, 7])
        });
        let out16 = apply_crop(
            &img16,
            &Crop {
                left: 0.5,
                ..Crop::FULL
            },
        );
        assert_eq!(out16.get_pixel(0, 3), img16.get_pixel(10, 3));
    }

    #[test]
    fn straightening_rotates_about_the_center() {
        let crop = Crop {
            angle: 90.0,
            ..Crop::FULL
        };
        // 90° clockwise: the output's top-right comes from the photo's top-left.
        let (x, y) = crop.photo_at(100.0, 0.0, 100.0, 100.0);
        assert!(x.abs() < 1e-3 && y.abs() < 1e-3, "({x}, {y})");
        let none = Crop::FULL.photo_at(12.0, 34.0, 100.0, 100.0);
        assert_eq!(none, (12.0, 34.0));
    }

    #[test]
    fn constraining_removes_blank_corners() {
        let (w, h) = (300.0, 200.0);
        let tilted = Crop {
            angle: 5.0,
            ..Crop::FULL
        };
        assert!(!tilted.inside(w, h));
        let fixed = tilted.constrained(w, h);
        assert!(fixed.inside(w, h));
        let (fw, fh) = (fixed.right - fixed.left, fixed.bottom - fixed.top);
        assert!((fw / fh - 1.0).abs() < 1e-3, "keeps the aspect");
        assert!(fw > 0.75, "shrinks only as needed: {fw}");
        // An off-center crop slides back rather than shrinking.
        let off = Crop {
            left: 0.6,
            right: 1.2,
            top: 0.1,
            bottom: 0.5,
            angle: 0.0,
        }
        .constrained(w, h);
        assert!(off.inside(w, h) && ((off.right - off.left) - 0.6).abs() < 1e-4);
        assert!(Crop::FULL.constrained(w, h).is_identity());
        // A straightened render has no black corners.
        let img = RgbImage::from_pixel(300, 200, Rgb([200, 200, 200]));
        let out = apply_crop(&img, &fixed);
        assert!(out.pixels().all(|p| p.0[0] >= 199), "no blank corners");
    }
}
