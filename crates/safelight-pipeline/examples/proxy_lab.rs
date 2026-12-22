//! Compare storage formats for Stage 4's editing proxies (2560 px scene-linear camera
//! RGB): size, encode/decode time, and error after a harsh edit.
//! `cargo run --release -p safelight-pipeline --example proxy_lab -- RAW...`

use std::sync::Arc;
use std::time::Instant;

use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, RgbImage};
use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, SceneImage, render_srgb8};

const EDGE: usize = 2560;
/// Log encodings cover 2^-STOPS .. 1 (camera data is normalized to 1 = sensor white).
const STOPS: f32 = 16.0;

fn log_encode(v: f32, levels: u32) -> u32 {
    let l = (v.max(2f32.powf(-STOPS)).log2() + STOPS) / STOPS;
    (l.clamp(0.0, 1.0) * levels as f32).round() as u32
}

fn log_decode(code: u32, levels: u32) -> f32 {
    let v = 2f32.powf(code as f32 / levels as f32 * STOPS - STOPS);
    if code == 0 { 0.0 } else { v }
}

struct Candidate {
    name: &'static str,
    bytes: usize,
    encode_ms: f64,
    decode_ms: f64,
    decoded: Vec<[f32; 3]>,
}

fn f16_zstd(px: &[[f32; 3]]) -> Candidate {
    let t = Instant::now();
    let raw: Vec<u8> = px
        .iter()
        .flatten()
        .flat_map(|v| half::f16::from_f32(*v).to_le_bytes())
        .collect();
    let packed = zstd::encode_all(&raw[..], 3).unwrap();
    let encode_ms = t.elapsed().as_secs_f64() * 1e3;
    let t = Instant::now();
    let back = zstd::decode_all(&packed[..]).unwrap();
    let decoded = back
        .chunks_exact(6)
        .map(|c| [0, 2, 4].map(|i| half::f16::from_le_bytes([c[i], c[i + 1]]).to_f32()))
        .collect();
    Candidate {
        name: "f16 + zstd",
        bytes: packed.len(),
        encode_ms,
        decode_ms: t.elapsed().as_secs_f64() * 1e3,
        decoded,
    }
}

fn log12_zstd(px: &[[f32; 3]]) -> Candidate {
    let t = Instant::now();
    let raw: Vec<u8> = px
        .iter()
        .flatten()
        .flat_map(|v| (log_encode(*v, 4095) as u16).to_le_bytes())
        .collect();
    let packed = zstd::encode_all(&raw[..], 3).unwrap();
    let encode_ms = t.elapsed().as_secs_f64() * 1e3;
    let t = Instant::now();
    let back = zstd::decode_all(&packed[..]).unwrap();
    let decoded = back
        .chunks_exact(6)
        .map(|c| [0, 2, 4].map(|i| log_decode(u16::from_le_bytes([c[i], c[i + 1]]) as u32, 4095)))
        .collect();
    Candidate {
        name: "log12 + zstd",
        bytes: packed.len(),
        encode_ms,
        decode_ms: t.elapsed().as_secs_f64() * 1e3,
        decoded,
    }
}

fn jpeg(img: &RgbImage, quality: u8) -> Vec<u8> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality)
        .encode_image(img)
        .unwrap();
    out
}

/// Lightroom smart-preview style: 8-bit log codes in a JPEG.
fn log8_jpeg(px: &[[f32; 3]], w: usize, h: usize) -> Candidate {
    let t = Instant::now();
    let img = RgbImage::from_raw(
        w as u32,
        h as u32,
        px.iter()
            .flatten()
            .map(|v| log_encode(*v, 255) as u8)
            .collect(),
    )
    .unwrap();
    let bytes = jpeg(&img, 95);
    let encode_ms = t.elapsed().as_secs_f64() * 1e3;
    let t = Instant::now();
    let back = image::load_from_memory(&bytes).unwrap().to_rgb8();
    let decoded = back
        .pixels()
        .map(|p| p.0.map(|c| log_decode(c as u32, 255)))
        .collect();
    Candidate {
        name: "log8 JPEG q95",
        bytes: bytes.len(),
        encode_ms,
        decode_ms: t.elapsed().as_secs_f64() * 1e3,
        decoded,
    }
}

/// 10-bit log split across a JPEG (top 8 bits) and a zstd'd 2-bit residual plane, so a
/// browser can decode the bulk natively and refine on the GPU.
fn log10_split(px: &[[f32; 3]], w: usize, h: usize) -> Candidate {
    let t = Instant::now();
    let codes: Vec<u32> = px.iter().flatten().map(|v| log_encode(*v, 1023)).collect();
    let hi = RgbImage::from_raw(
        w as u32,
        h as u32,
        codes.iter().map(|c| (c >> 2) as u8).collect(),
    )
    .unwrap();
    let hi_bytes = jpeg(&hi, 95);
    // Residual against what the JPEG actually decodes to (JPEG error is folded in).
    let hi_back = image::load_from_memory(&hi_bytes).unwrap().to_rgb8();
    let residual: Vec<u8> = codes
        .iter()
        .zip(hi_back.as_raw())
        .map(|(c, h)| (*c as i32 - ((*h as i32) << 2)).clamp(-128, 127) as i8 as u8)
        .collect();
    let lo_bytes = zstd::encode_all(&residual[..], 3).unwrap();
    let encode_ms = t.elapsed().as_secs_f64() * 1e3;
    let t = Instant::now();
    let hi = image::load_from_memory(&hi_bytes).unwrap().to_rgb8();
    let lo = zstd::decode_all(&lo_bytes[..]).unwrap();
    let decoded = hi
        .as_raw()
        .chunks_exact(3)
        .zip(lo.chunks_exact(3))
        .map(|(h, l)| {
            [0, 1, 2].map(|i| {
                log_decode(
                    (((h[i] as i32) << 2) + l[i] as i8 as i32).clamp(0, 1023) as u32,
                    1023,
                )
            })
        })
        .collect();
    Candidate {
        name: "log10 JPEG+residual",
        bytes: hi_bytes.len() + lo_bytes.len(),
        encode_ms,
        decode_ms: t.elapsed().as_secs_f64() * 1e3,
        decoded,
    }
}

fn main() {
    // A harsh edit: +2.5 EV and strong contrast exposes banding and shadow noise.
    let stress = DevelopSettings {
        exposure: 2.5,
        contrast: 100.0,
        saturation: 16.0,
        ..Default::default()
    };
    for file in std::env::args().skip(1) {
        let data = Arc::new(std::fs::read(&file).unwrap());
        let scene = raw::decode(data, Demosaicing::HalfSize)
            .unwrap()
            .downscale(EDGE);
        let (w, h) = (scene.width, scene.height);
        let reference = render_srgb8(&scene, &stress);
        println!(
            "\n{file}  ({w}×{h}, uncompressed f32 {:.1} MB)",
            (w * h * 12) as f64 / 1e6
        );
        println!(
            "{:<22} {:>8} {:>9} {:>9}   mean err  >2 levels  >8 levels  max",
            "format", "size", "encode", "decode"
        );
        for c in [
            f16_zstd(&scene.pixels),
            log12_zstd(&scene.pixels),
            log10_split(&scene.pixels, w, h),
            log8_jpeg(&scene.pixels, w, h),
        ] {
            let candidate = SceneImage {
                pixels: c.decoded.clone(),
                ..scene.clone()
            };
            let out = render_srgb8(&candidate, &stress);
            let diffs: Vec<u8> = reference
                .as_raw()
                .iter()
                .zip(out.as_raw())
                .map(|(a, b)| a.abs_diff(*b))
                .collect();
            let n = diffs.len() as f64;
            let mean = diffs.iter().map(|d| *d as f64).sum::<f64>() / n;
            let over = |t: u8| diffs.iter().filter(|d| **d > t).count() as f64 / n * 100.0;
            println!(
                "{:<22} {:>6.2}MB {:>7.0}ms {:>7.0}ms   {:>7.3}  {:>8.3}%  {:>8.3}%  {:>3}",
                c.name,
                c.bytes as f64 / 1e6,
                c.encode_ms,
                c.decode_ms,
                mean,
                over(2),
                over(8),
                diffs.iter().max().unwrap()
            );
            if c.name.starts_with("log8") {
                DynamicImage::ImageRgb8(out)
                    .save("/tmp/sl-proxy-log8.png")
                    .unwrap();
                DynamicImage::ImageRgb8(reference.clone())
                    .save("/tmp/sl-proxy-ref.png")
                    .unwrap();
            }
        }
    }
}
