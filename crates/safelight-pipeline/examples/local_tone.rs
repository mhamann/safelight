//! Compare process versions 1 and 2 for Highlights −100 / Shadows +100:
//! `cargo run --release -p safelight-pipeline --example local_tone -- OUT_DIR FILE...`
//! Writes one strip per file: default | v1 | v2 (timings on stderr).

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use image::metadata::Orientation;
use image::{DynamicImage, GenericImage, RgbImage};
use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, ToneGuide, render_srgb8};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out_dir = Path::new(&args[0]).to_path_buf();
    std::fs::create_dir_all(&out_dir).unwrap();
    let hl: f32 = std::env::var("HL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(-100.0);
    let sh: f32 = std::env::var("SH")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100.0);
    for file in &args[1..] {
        let path = Path::new(file);
        let data = Arc::new(std::fs::read(path).unwrap());
        let scene = match raw::decode(data, Demosaicing::HalfSize) {
            Ok(s) => {
                // Timing at the server's preview size.
                let big = s.clone().downscale(2560);
                let g = ToneGuide::compute(&big);
                for (name, process) in [("v1", 1), ("v2", 2)] {
                    let st = DevelopSettings {
                        highlights: hl,
                        shadows: sh,
                        process,
                        ..Default::default()
                    };
                    let t = Instant::now();
                    let _ = safelight_pipeline::render_srgb8_guided(
                        &big,
                        &st,
                        Some(safelight_pipeline::Guided::whole(&g)),
                    );
                    eprintln!(
                        "  {name} render {}×{}: {:?}",
                        big.width,
                        big.height,
                        t.elapsed()
                    );
                }
                s.downscale(1000)
            }
            Err(e) => {
                eprintln!("{file}: {e}");
                continue;
            }
        };
        let t = Instant::now();
        let guide = ToneGuide::compute(&scene);
        eprintln!(
            "{file}: guide {}×{} in {:?}",
            guide.width,
            guide.height,
            t.elapsed()
        );
        let v1 = DevelopSettings {
            highlights: hl,
            shadows: sh,
            process: 1,
            ..Default::default()
        };
        let v2 = DevelopSettings {
            process: 2,
            ..v1.clone()
        };
        let panels: Vec<RgbImage> = [DevelopSettings::default(), v1, v2]
            .iter()
            .map(|s| {
                let mut img = DynamicImage::ImageRgb8(render_srgb8(&scene, s));
                if let Some(o) = Orientation::from_exif(scene.orientation as u8) {
                    img.apply_orientation(o);
                }
                img.to_rgb8()
            })
            .collect();
        let (w, h) = panels[0].dimensions();
        let mut strip = RgbImage::new(w * 3 + 20, h);
        for (i, p) in panels.iter().enumerate() {
            strip.copy_from(p, i as u32 * (w + 10), 0).unwrap();
        }
        let out = out_dir.join(format!(
            "{}.jpg",
            path.file_stem().unwrap().to_string_lossy()
        ));
        strip.save(&out).unwrap();
        println!("{}", out.display());
    }
}
