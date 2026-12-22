//! Clarity −80 | 0 | +80 and texture: `cargo run --release -p safelight-pipeline --example clarity -- OUT FILE`
use std::sync::Arc;

use image::{DynamicImage, GenericImage, RgbImage};
use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, render_srgb8};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let scene = raw::decode(
        Arc::new(std::fs::read(&a[1]).unwrap()),
        Demosaicing::HalfSize,
    )
    .unwrap()
    .downscale(700);
    let panels: Vec<RgbImage> = [-80.0, 0.0, 80.0]
        .iter()
        .map(|&c| {
            let s = DevelopSettings {
                clarity: c,
                ..Default::default()
            };
            let mut img = DynamicImage::ImageRgb8(render_srgb8(&scene, &s));
            if let Some(o) = image::metadata::Orientation::from_exif(scene.orientation as u8) {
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
    std::fs::create_dir_all(&a[0]).unwrap();
    strip.save(format!("{}/clarity.jpg", a[0])).unwrap();
}
