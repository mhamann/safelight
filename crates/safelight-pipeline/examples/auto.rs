//! Auto white balance + auto tone on real files, default | auto side by side:
//! `cargo run --release -p safelight-pipeline --example auto -- OUT_DIR FILE...`

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use image::metadata::Orientation;
use image::{DynamicImage, GenericImage, RgbImage};
use safelight_pipeline::auto::{auto_tone, auto_white_balance};
use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, render_srgb8};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out_dir = Path::new(&args[0]).to_path_buf();
    std::fs::create_dir_all(&out_dir).unwrap();
    for file in &args[1..] {
        let path = Path::new(file);
        let Ok(scene) = raw::decode(
            Arc::new(std::fs::read(path).unwrap()),
            Demosaicing::HalfSize,
        ) else {
            continue;
        };
        let scene = scene.downscale(1280);
        let (k0, t0) =
            safelight_pipeline::wb::estimate(&scene.color.xyz_to_cam, scene.color.as_shot);
        eprint!("as shot {k0:.0} K {t0:+.0} · ");
        let t = Instant::now();
        let wb = auto_white_balance(&scene);
        let s = auto_tone(
            &scene,
            &DevelopSettings {
                white_balance: wb,
                ..Default::default()
            },
        );
        eprintln!(
            "{}: {:?} → exp {:+.2} hl {} sh {} wh {} bl {} in {:?}",
            path.file_name().unwrap().to_string_lossy(),
            s.white_balance,
            s.exposure,
            s.highlights,
            s.shadows,
            s.whites,
            s.blacks,
            t.elapsed()
        );
        let panels: Vec<RgbImage> = [DevelopSettings::default(), s]
            .iter()
            .map(|st| {
                let mut img =
                    DynamicImage::ImageRgb8(render_srgb8(&scene.clone().downscale(700), st));
                if let Some(o) = Orientation::from_exif(scene.orientation as u8) {
                    img.apply_orientation(o);
                }
                img.to_rgb8()
            })
            .collect();
        let (w, h) = panels[0].dimensions();
        let mut strip = RgbImage::new(w * 2 + 10, h);
        for (i, p) in panels.iter().enumerate() {
            strip.copy_from(p, i as u32 * (w + 10), 0).unwrap();
        }
        strip
            .save(out_dir.join(format!(
                "{}.jpg",
                path.file_stem().unwrap().to_string_lossy()
            )))
            .unwrap();
    }
}
