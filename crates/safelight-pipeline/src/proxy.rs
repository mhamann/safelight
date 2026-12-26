//! Editing proxies: a photo's scene-linear camera data, small enough to send to a
//! browser and edit there on the GPU.
//!
//! Format (Stage 3's proxy study, `examples/proxy_lab.rs`): each channel is a 10-bit log
//! code covering 16 stops below sensor white. The top 8 bits travel as a JPEG (q95,
//! ~6 MB at 2560 px) and the rest as a zstd-compressed signed residual against the
//! *decoded* JPEG (~2 MB), so JPEG's own error is corrected too. After a harsh edit
//! (+2.5 EV, contrast +100) the result is within ~0.3 levels of full precision on
//! average, where an 8-bit log JPEG (Lightroom smart-preview style) bands visibly.
//!
//! The residual is only exact if both sides decode the JPEG to identical bytes, so both
//! use the same decoder (zune-jpeg) with platform SIMD disabled, and the header carries
//! a hash of the decoded plane that [`decode`] checks.
//!
//! ```text
//! "SLPX" version:u8 orientation-applied:u8 reserved:u16
//! width:u32 height:u32
//! xyz_to_cam:9×f32 as_shot:3×f32 baseline_exposure:f32 display_referred:u8 pad:3
//! model_exposure:f32
//! hi_hash:u64 jpeg_len:u32 | jpeg bytes | zstd(residual: i8 per sample)
//! ```
//! All integers little-endian. Pixels are already rotated to display orientation.

use crate::develop::{CameraColor, SceneImage};

pub const MAGIC: &[u8; 4] = b"SLPX";
pub const VERSION: u8 = 2;
/// Stops of range below sensor white (camera data is normalized to 1 = white).
pub const STOPS: f32 = 16.0;
/// Largest 10-bit code.
pub const MAX_CODE: u32 = 1023;
/// Long edge of an editing proxy.
pub const EDGE: usize = 2560;
const HEADER_LEN: usize = 4 + 4 + 8 + 9 * 4 + 3 * 4 + 4 + 4 + 4 + 8 + 4;

#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error("not a Safelight proxy")]
    NotAProxy,
    #[error("unsupported proxy version {0}")]
    Version(u8),
    #[error("truncated proxy")]
    Truncated,
    #[error("proxy JPEG: {0}")]
    Jpeg(String),
    #[error("proxy residual: {0}")]
    Residual(String),
    #[error("proxy planes don't match its {0}×{1} size")]
    Size(u32, u32),
    #[error("the JPEG decoded differently than on the server (hash mismatch)")]
    DecoderMismatch,
}

#[inline]
pub fn encode_code(v: f32) -> u32 {
    let floor = (-STOPS).exp2();
    let l = (v.max(floor).log2() + STOPS) / STOPS;
    (l.clamp(0.0, 1.0) * MAX_CODE as f32).round() as u32
}

#[inline]
pub fn decode_code(code: u32) -> f32 {
    if code == 0 {
        0.0
    } else {
        (code.min(MAX_CODE) as f32 / MAX_CODE as f32 * STOPS - STOPS).exp2()
    }
}

/// Header fields plus the two compressed planes' locations.
#[derive(Debug, Clone, PartialEq)]
pub struct ProxyInfo {
    pub width: u32,
    pub height: u32,
    pub color: CameraColor,
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Decode a proxy's JPEG plane exactly as both server and browser must: scalar code
/// paths only, RGB out.
fn decode_hi(jpeg: &[u8]) -> Result<(usize, usize, Vec<u8>), ProxyError> {
    use zune_core::bytestream::ZCursor;
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;
    use zune_jpeg::JpegDecoder;
    let options = DecoderOptions::default()
        .set_use_unsafe(false)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
    let pixels = decoder
        .decode()
        .map_err(|e| ProxyError::Jpeg(format!("{e:?}")))?;
    let info = decoder
        .info()
        .ok_or_else(|| ProxyError::Jpeg("no image info".into()))?;
    Ok((info.width as usize, info.height as usize, pixels))
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], ProxyError> {
        let (head, rest) = self.0.split_at_checked(N).ok_or(ProxyError::Truncated)?;
        self.0 = rest;
        Ok(head.try_into().expect("split at N"))
    }
    fn u32(&mut self) -> Result<u32, ProxyError> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    fn f32(&mut self) -> Result<f32, ProxyError> {
        Ok(f32::from_le_bytes(self.take()?))
    }
}

/// Parse a proxy and call `each(sample_index, code)` for every reconstructed 10-bit code
/// (RGB interleaved, row-major, display orientation).
fn decode_with(bytes: &[u8], mut each: impl FnMut(usize, u32)) -> Result<ProxyInfo, ProxyError> {
    if bytes.len() >= 4 && &bytes[..4] != MAGIC {
        return Err(ProxyError::NotAProxy);
    }
    if bytes.len() < HEADER_LEN {
        return Err(ProxyError::Truncated);
    }
    let mut r = Reader(bytes);
    if &r.take::<4>()? != MAGIC {
        return Err(ProxyError::NotAProxy);
    }
    let [version, _, _, _] = r.take::<4>()?;
    if version != VERSION {
        return Err(ProxyError::Version(version));
    }
    let (width, height) = (r.u32()?, r.u32()?);
    let mut xyz_to_cam = [[0.0f32; 3]; 3];
    for v in xyz_to_cam.iter_mut().flatten() {
        *v = r.f32()?;
    }
    let as_shot = [r.f32()?, r.f32()?, r.f32()?];
    let baseline_exposure = r.f32()?;
    let [display_referred, _, _, _] = r.take::<4>()?;
    let model_exposure = r.f32()?;
    let hi_hash = u64::from_le_bytes(r.take()?);
    let jpeg_len = r.u32()? as usize;
    let (jpeg, residual) =
        r.0.split_at_checked(jpeg_len)
            .ok_or(ProxyError::Truncated)?;

    let (w, h, hi) = decode_hi(jpeg)?;
    let samples = width as usize * height as usize * 3;
    if (w, h) != (width as usize, height as usize) || hi.len() != samples {
        return Err(ProxyError::Size(width, height));
    }
    if fnv1a(&hi) != hi_hash {
        return Err(ProxyError::DecoderMismatch);
    }
    let lo = {
        use std::io::Read;
        let mut out = Vec::with_capacity(samples);
        ruzstd::decoding::StreamingDecoder::new(residual)
            .map_err(|e| ProxyError::Residual(e.to_string()))?
            .read_to_end(&mut out)
            .map_err(|e| ProxyError::Residual(e.to_string()))?;
        out
    };
    if lo.len() != samples {
        return Err(ProxyError::Size(width, height));
    }
    for (i, (h, l)) in hi.iter().zip(&lo).enumerate() {
        let code = (((*h as i32) << 2) + *l as i8 as i32).clamp(0, MAX_CODE as i32) as u32;
        each(i, code);
    }
    Ok(ProxyInfo {
        width,
        height,
        color: CameraColor {
            xyz_to_cam,
            as_shot,
            baseline_exposure,
            model_exposure,
            display_referred: display_referred != 0,
            profile: None,
        },
    })
}

/// Decode to a scene (already in display orientation, so `orientation` is 1).
pub fn decode(bytes: &[u8]) -> Result<SceneImage, ProxyError> {
    let lut: Vec<f32> = (0..=MAX_CODE).map(decode_code).collect();
    let mut samples = Vec::new();
    let info = decode_with(bytes, |_, code| samples.push(lut[code as usize]))?;
    Ok(SceneImage {
        width: info.width as usize,
        height: info.height as usize,
        pixels: samples
            .chunks_exact(3)
            .map(|c| [c[0], c[1], c[2]])
            .collect(),
        color: info.color,
        orientation: 1,
    })
}

/// Decode straight to RGBA half floats (IEEE binary16, little-endian bytes), ready to
/// upload as an `rgba16float` texture: the browser path, with no intermediate image.
pub fn decode_rgba_f16(bytes: &[u8]) -> Result<(ProxyInfo, Vec<u8>), ProxyError> {
    let lut: Vec<[u8; 2]> = (0..=MAX_CODE)
        .map(|c| half::f16::from_f32(decode_code(c)).to_le_bytes())
        .collect();
    let one = half::f16::ONE.to_le_bytes();
    let mut out = Vec::new();
    let info = decode_with(bytes, |i, code| {
        if i == 0 {
            out.reserve(bytes.len().max(1 << 20)); // grows to 8 bytes per pixel
        } else if i % 3 == 0 {
            out.extend_from_slice(&one);
        }
        out.extend_from_slice(&lut[code as usize]);
    })?;
    if !out.is_empty() {
        out.extend_from_slice(&one);
    }
    Ok((info, out))
}

/// The scene a proxy round-trips to through half floats, i.e. exactly what the GPU sees.
pub fn scene_from_rgba_f16(info: &ProxyInfo, rgba: &[u8]) -> SceneImage {
    let f = |b: &[u8]| half::f16::from_le_bytes([b[0], b[1]]).to_f32();
    SceneImage {
        width: info.width as usize,
        height: info.height as usize,
        pixels: rgba
            .chunks_exact(8)
            .map(|p| [f(&p[0..2]), f(&p[2..4]), f(&p[4..6])])
            .collect(),
        color: info.color.clone(),
        orientation: 1,
    }
}

/// The tone guide of [`scene_from_rgba_f16`]'s scene, without building it.
pub fn guide_from_rgba_f16(info: &ProxyInfo, rgba: &[u8]) -> crate::local::ToneGuide {
    let f = |b: &[u8]| half::f16::from_le_bytes([b[0], b[1]]).to_f32();
    crate::local::ToneGuide::from_pixels(
        info.width as usize,
        info.height as usize,
        &info.color,
        rgba.chunks_exact(8)
            .map(|p| [f(&p[0..2]), f(&p[2..4]), f(&p[4..6])]),
    )
}

/// Rotate/flip row-major pixels from EXIF `orientation` (1–8) to display orientation.
pub fn orient<T: Copy>(
    pixels: &[T],
    w: usize,
    h: usize,
    orientation: u16,
) -> (Vec<T>, usize, usize) {
    let transposed = (5..=8).contains(&orientation);
    let (ow, oh) = if transposed { (h, w) } else { (w, h) };
    let mut out = Vec::with_capacity(pixels.len());
    for y in 0..oh {
        for x in 0..ow {
            // Source coordinates for display pixel (x, y).
            let (sx, sy) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (y, h - 1 - x),
                7 => (w - 1 - y, h - 1 - x),
                8 => (w - 1 - y, x),
                _ => (x, y),
            };
            out.push(pixels[sy * w + sx]);
        }
    }
    (out, ow, oh)
}

/// Map a pixel rectangle `(x, y, w, h)` in display orientation (after applying EXIF
/// `orientation` to a `w0`×`h0` source) back to the source rectangle it came from.
/// Cropping the source there and orienting the crop equals cropping the oriented image.
pub fn display_rect_to_source(
    rect: (usize, usize, usize, usize),
    w0: usize,
    h0: usize,
    orientation: u16,
) -> (usize, usize, usize, usize) {
    let (x, y, w, h) = rect;
    if w == 0 || h == 0 {
        return (0, 0, 0, 0);
    }
    // Same mapping as `orient`, applied to the rectangle's two corner pixels.
    let map = |x: usize, y: usize| match orientation {
        2 => (w0 - 1 - x, y),
        3 => (w0 - 1 - x, h0 - 1 - y),
        4 => (x, h0 - 1 - y),
        5 => (y, x),
        6 => (y, h0 - 1 - x),
        7 => (w0 - 1 - y, h0 - 1 - x),
        8 => (w0 - 1 - y, x),
        _ => (x, y),
    };
    let (ax, ay) = map(x, y);
    let (bx, by) = map(x + w - 1, y + h - 1);
    let (sx, sy) = (ax.min(bx), ay.min(by));
    (sx, sy, ax.max(bx) - sx + 1, ay.max(by) - sy + 1)
}

/// Encode a scene (any size; downscale first) as a proxy, rotated by the EXIF
/// `orientation` (the scene's own field is ignored: it's usually set by the caller).
#[cfg(feature = "proxy-encode")]
pub fn encode(scene: &SceneImage, orientation: u16) -> Result<Vec<u8>, ProxyError> {
    use image::codecs::jpeg::JpegEncoder;
    use image::{ExtendedColorType, ImageEncoder};

    let (pixels, w, h) = orient(&scene.pixels, scene.width, scene.height, orientation);
    let codes: Vec<u32> = pixels.iter().flatten().map(|v| encode_code(*v)).collect();
    let hi: Vec<u8> = codes.iter().map(|c| (c >> 2) as u8).collect();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 95)
        .write_image(&hi, w as u32, h as u32, ExtendedColorType::Rgb8)
        .map_err(|e| ProxyError::Jpeg(e.to_string()))?;
    // Residual against what the decoder will actually produce.
    let (_, _, hi_back) = decode_hi(&jpeg)?;
    let residual: Vec<u8> = codes
        .iter()
        .zip(&hi_back)
        .map(|(c, h)| (*c as i32 - ((*h as i32) << 2)).clamp(-128, 127) as i8 as u8)
        .collect();
    let lo = zstd::bulk::compress(&residual, 3).map_err(|e| ProxyError::Residual(e.to_string()))?;

    let color = &scene.color;
    let mut out = Vec::with_capacity(HEADER_LEN + jpeg.len() + lo.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&[VERSION, 1, 0, 0]);
    out.extend_from_slice(&(w as u32).to_le_bytes());
    out.extend_from_slice(&(h as u32).to_le_bytes());
    for v in color.xyz_to_cam.iter().flatten() {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for v in color.as_shot {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&color.baseline_exposure.to_le_bytes());
    out.extend_from_slice(&[color.display_referred as u8, 0, 0, 0]);
    out.extend_from_slice(&color.model_exposure.to_le_bytes());
    out.extend_from_slice(&fnv1a(&hi_back).to_le_bytes());
    out.extend_from_slice(&(jpeg.len() as u32).to_le_bytes());
    debug_assert_eq!(out.len(), HEADER_LEN);
    out.extend_from_slice(&jpeg);
    out.extend_from_slice(&lo);
    Ok(out)
}

#[cfg(all(test, feature = "proxy-encode"))]
mod tests {
    use super::*;
    use crate::{DevelopSettings, render_srgb8};

    /// A synthetic scene with smooth gradients, colors, deep shadows and clipped areas.
    fn test_scene(w: usize, h: usize) -> SceneImage {
        let pixels = (0..w * h)
            .map(|i| {
                let (x, y) = ((i % w) as f32 / w as f32, (i / w) as f32 / h as f32);
                let base = (x * 14.0 - 13.0).exp2(); // 13 stops left to right
                [
                    (base * (1.0 + y)).min(1.0),
                    base * (0.6 + 0.4 * (y * 6.0).sin().abs()),
                    (base * (1.6 - y)).min(1.0),
                ]
            })
            .collect();
        SceneImage {
            width: w,
            height: h,
            pixels,
            color: CameraColor {
                xyz_to_cam: [
                    [0.6602, -0.0841, -0.0939],
                    [-0.4472, 1.2458, 0.2247],
                    [-0.0975, 0.2039, 0.6148],
                ],
                as_shot: [2.1, 1.0, 1.5],
                baseline_exposure: 0.25,
                model_exposure: 0.4,
                display_referred: false,
                profile: None,
            },
            orientation: 1,
        }
    }

    #[test]
    fn codes_round_trip_within_half_a_step() {
        for code in 1..=MAX_CODE {
            assert_eq!(encode_code(decode_code(code)), code);
        }
        assert_eq!(encode_code(0.0), 0);
        assert_eq!(encode_code(1.0), MAX_CODE);
        assert_eq!(encode_code(7.0), MAX_CODE, "above white saturates");
    }

    #[test]
    fn proxy_round_trips_closely_and_keeps_the_color_description() {
        let scene = test_scene(320, 200);
        let bytes = encode(&scene, 1).unwrap();
        let back = decode(&bytes).unwrap();
        assert_eq!((back.width, back.height), (320, 200));
        assert_eq!(back.color, scene.color);
        // Every sample reconstructs to its exact 10-bit code (residual covers JPEG error).
        let exact = scene
            .pixels
            .iter()
            .flatten()
            .zip(back.pixels.iter().flatten())
            .filter(|(a, b)| encode_code(**a) == encode_code(**b))
            .count();
        assert_eq!(exact, scene.pixels.len() * 3);
        // And renders close to full precision even pushed hard (+2.5 EV, max contrast).
        let harsh = DevelopSettings {
            exposure: 2.5,
            contrast: 100.0,
            ..Default::default()
        };
        let (a, b) = (render_srgb8(&scene, &harsh), render_srgb8(&back, &harsh));
        // Statistically (as in the proxy study): channels near zero in extreme
        // out-of-gamut colors swing further, as with any quantization. (Real raws: 0.2–1.3%.)
        let diffs: Vec<u8> = a
            .as_raw()
            .iter()
            .zip(b.as_raw())
            .map(|(x, y)| x.abs_diff(*y))
            .collect();
        let mean = diffs.iter().map(|d| *d as f64).sum::<f64>() / diffs.len() as f64;
        let over2 = diffs.iter().filter(|d| **d > 2).count() as f64 / diffs.len() as f64;
        assert!(mean < 0.5 && over2 < 0.03, "mean {mean}, >2 levels {over2}");
    }

    #[test]
    fn f16_planes_match_the_f32_decode() {
        let bytes = encode(&test_scene(64, 48), 1).unwrap();
        let reference = decode(&bytes).unwrap();
        let (info, rgba) = decode_rgba_f16(&bytes).unwrap();
        assert_eq!(rgba.len(), 64 * 48 * 8);
        let scene = scene_from_rgba_f16(&info, &rgba);
        for (a, b) in reference
            .pixels
            .iter()
            .flatten()
            .zip(scene.pixels.iter().flatten())
        {
            assert!((a - b).abs() <= a.abs() * 1e-3 + 1e-7, "{a} vs {b}");
        }
        let one = half::f16::ONE.to_le_bytes();
        assert!(rgba.chunks_exact(8).all(|p| p[6..8] == one));
    }

    #[test]
    fn orientation_matches_exif_semantics() {
        use image::{DynamicImage, RgbImage, metadata::Orientation};
        let (w, h) = (5usize, 3usize);
        let px: Vec<[u8; 3]> = (0..w * h).map(|i| [i as u8, (i * 7) as u8, 9]).collect();
        let img =
            RgbImage::from_raw(w as u32, h as u32, px.iter().flatten().copied().collect()).unwrap();
        for o in 1..=8u16 {
            let mut expected = DynamicImage::ImageRgb8(img.clone());
            expected.apply_orientation(Orientation::from_exif(o as u8).unwrap());
            let expected = expected.to_rgb8();
            let (ours, ow, oh) = orient(&px, w, h, o);
            assert_eq!(
                (ow as u32, oh as u32),
                expected.dimensions(),
                "orientation {o}"
            );
            let ours: Vec<u8> = ours.iter().flatten().copied().collect();
            assert_eq!(&ours, expected.as_raw(), "orientation {o}");
        }
        let rotated = decode(&encode(&test_scene(40, 30), 6).unwrap()).unwrap();
        assert_eq!((rotated.width, rotated.height), (30, 40));
    }

    #[test]
    fn display_rects_map_back_to_the_source() {
        let (w, h) = (7usize, 4usize);
        let px: Vec<u32> = (0..(w * h) as u32).collect();
        for o in 1..=8u16 {
            let (shown, sw, _) = orient(&px, w, h, o);
            let rect = (1, 2, 2, 1.max(if (5..=8).contains(&o) { 4 } else { 2 }));
            let (rx, ry, rw, rh) = rect;
            let expected: Vec<u32> = (ry..ry + rh)
                .flat_map(|y| (rx..rx + rw).map(move |x| (x, y)))
                .map(|(x, y)| shown[y * sw + x])
                .collect();
            let (sx, sy, cw, ch) = display_rect_to_source(rect, w, h, o);
            let crop: Vec<u32> = (sy..sy + ch)
                .flat_map(|y| (sx..sx + cw).map(move |x| (x, y)))
                .map(|(x, y)| px[y * w + x])
                .collect();
            let (got, _, _) = orient(&crop, cw, ch, o);
            assert_eq!(got, expected, "orientation {o}");
        }
    }

    #[test]
    fn rejects_damaged_proxies() {
        let bytes = encode(&test_scene(32, 32), 1).unwrap();
        assert!(matches!(decode(b"nope"), Err(ProxyError::NotAProxy)));
        assert!(matches!(decode(&bytes[..40]), Err(ProxyError::Truncated)));
        let mut wrong_hash = bytes.clone();
        wrong_hash[HEADER_LEN - 12] ^= 1;
        assert!(matches!(
            decode(&wrong_hash),
            Err(ProxyError::DecoderMismatch)
        ));
    }
}
