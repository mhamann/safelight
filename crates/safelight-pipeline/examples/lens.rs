//! Lens correction on real files: `cargo run --release -p safelight-pipeline --example lens -- OUT_DIR "LENS NAME" FOCAL APERTURE FILE`
use std::sync::Arc;

use image::{DynamicImage, GenericImage, RgbImage};
use safelight_pipeline::lens::find_lens;
use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, render_srgb8};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (out, lens, focal, ap, file) = (
        &a[0],
        &a[1],
        a[2].parse().unwrap(),
        a[3].parse().ok(),
        &a[4],
    );
    let t = std::time::Instant::now();
    let profile = find_lens(lens).expect("no profile for that lens");
    eprintln!("profile {} found in {:?}", profile.name, t.elapsed());
    let model = profile.model(focal, ap);
    eprintln!("{model:?}");
    let scene = raw::decode(
        Arc::new(std::fs::read(file).unwrap()),
        Demosaicing::HalfSize,
    )
    .unwrap()
    .downscale(900);
    let t = std::time::Instant::now();
    let fixed = model.correct(&scene);
    eprintln!("corrected in {:?}", t.elapsed());
    let s = DevelopSettings::default();
    let panels: Vec<RgbImage> = [scene, fixed]
        .iter()
        .map(|sc| {
            let mut img = DynamicImage::ImageRgb8(render_srgb8(sc, &s));
            if let Some(o) = image::metadata::Orientation::from_exif(sc.orientation as u8) {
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
    std::fs::create_dir_all(out).unwrap();
    strip.save(format!("{out}/lens.jpg")).unwrap();
}
