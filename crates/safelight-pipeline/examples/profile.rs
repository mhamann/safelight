//! Safelight color vs the camera's profile, side by side:
//! `cargo run --release -p safelight-pipeline --example profile -- OUT_DIR FILE...`

use std::path::Path;
use std::sync::Arc;

use image::metadata::Orientation;
use image::{DynamicImage, GenericImage, RgbImage};
use safelight_pipeline::dcp::Profile;
use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, ProfileChoice, render_srgb8};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out_dir = Path::new(&args[0]).to_path_buf();
    std::fs::create_dir_all(&out_dir).unwrap();
    for file in &args[1..] {
        let path = Path::new(file);
        let bytes = std::fs::read(path).unwrap();
        let profile = Profile::parse(&bytes);
        let Ok(scene) = raw::decode(Arc::new(bytes), Demosaicing::HalfSize) else {
            continue;
        };
        let mut scene = scene.downscale(800);
        eprintln!(
            "{}: {:?}",
            path.display(),
            profile.as_ref().map(|p| &p.name)
        );
        scene.color.profile = profile.map(Arc::new);
        let panels: Vec<RgbImage> = [ProfileChoice::Safelight, ProfileChoice::Camera]
            .iter()
            .map(|&profile| {
                let s = DevelopSettings {
                    profile,
                    ..Default::default()
                };
                let mut img = DynamicImage::ImageRgb8(render_srgb8(&scene, &s));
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
