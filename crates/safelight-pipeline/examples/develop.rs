//! Develop raw files with Safelight's default look and report timings:
//! `cargo run --release -p safelight-pipeline --example develop -- OUT_DIR FILE... [--full]`

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use image::DynamicImage;
use image::metadata::Orientation;
use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, Highlights, render_srgb8};

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let full = args.iter().any(|a| a == "--full");
    let clip = args.iter().any(|a| a == "--clip");
    args.retain(|a| a != "--full" && a != "--clip");
    let settings = DevelopSettings {
        highlight_mode: if clip {
            Highlights::Clip
        } else {
            Highlights::Blend
        },
        ..Default::default()
    };
    let out_dir = Path::new(&args[0]).to_path_buf();
    std::fs::create_dir_all(&out_dir).unwrap();
    let mode = if full {
        Demosaicing::Full
    } else {
        Demosaicing::HalfSize
    };

    for file in &args[1..] {
        let path = Path::new(file);
        let t = Instant::now();
        let data = Arc::new(std::fs::read(path).unwrap());
        let read = t.elapsed();
        let t = Instant::now();
        let scene = match raw::decode(data, mode) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{file}: {e}");
                continue;
            }
        };
        let decode = t.elapsed();
        let t = Instant::now();
        let rgb = render_srgb8(&scene, &settings);
        let render = t.elapsed();
        let mut img = DynamicImage::ImageRgb8(rgb);
        if let Some(o) = Orientation::from_exif(scene.orientation as u8) {
            img.apply_orientation(o);
        }
        let small = img.resize(1600, 1600, image::imageops::FilterType::Triangle);
        let out = out_dir.join(format!(
            "{}-{}.jpg",
            path.file_stem().unwrap().to_string_lossy(),
            if clip { "clip" } else { "blend" }
        ));
        small.to_rgb8().save(&out).unwrap();
        println!(
            "{:<22} {}x{}  read {:>6.1?}  decode+demosaic {:>7.1?}  develop {:>6.1?}  wb {:?}  as shot ≈ {:.0} K / {:+.0}  baseline {:+.2} EV",
            path.file_name().unwrap().to_string_lossy(),
            scene.width,
            scene.height,
            read,
            decode,
            render,
            scene.color.as_shot.map(|v| (v * 100.0).round() / 100.0),
            safelight_pipeline::wb::estimate(&scene.color.xyz_to_cam, scene.color.as_shot).0,
            safelight_pipeline::wb::estimate(&scene.color.xyz_to_cam, scene.color.as_shot).1,
            scene.color.baseline_exposure,
        );
    }
}
