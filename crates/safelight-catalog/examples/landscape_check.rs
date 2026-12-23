//! A photo with its landscape categories tinted: `landscape_check CATALOG ID OUT.png`.
use safelight_pipeline::masks::{Detect, Target};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let cat = safelight_catalog::Catalog::open(&a[0]).unwrap();
    let id = a[1].parse().unwrap();
    let source = cat.detect_source(id).unwrap();
    let preview = image::open(cat.best_preview(id, 512).unwrap())
        .unwrap()
        .to_rgb8();
    let colors = [
        (Target::Sky, [80, 160, 255]),
        (Target::Water, [0, 60, 255]),
        (Target::Vegetation, [40, 220, 40]),
        (Target::Mountains, [160, 90, 40]),
        (Target::Architecture, [255, 60, 60]),
        (Target::NaturalGround, [230, 200, 60]),
        (Target::ArtificialGround, [200, 60, 220]),
    ];
    let mut out = image::RgbImage::new(preview.width() * 2 + 6, preview.height());
    image::imageops::replace(&mut out, &preview, 0, 0);
    let mut tinted = preview.clone();
    for (t, c) in colors {
        let t0 = std::time::Instant::now();
        let alpha =
            safelight_catalog::detect::detection(&source, Detect::all(t), false, None).unwrap();
        println!(
            "{}: {:.0}% in {:?}",
            t.label(),
            100.0 * alpha.data.iter().filter(|v| **v > 0.5).count() as f32
                / alpha.data.len() as f32,
            t0.elapsed()
        );
        for (x, y, p) in tinted.enumerate_pixels_mut() {
            let ax = (x as usize * alpha.width / preview.width() as usize).min(alpha.width - 1);
            let ay = (y as usize * alpha.height / preview.height() as usize).min(alpha.height - 1);
            let v = alpha.data[ay * alpha.width + ax] * 0.6;
            for (out, tint) in p.0.iter_mut().zip(c) {
                *out = (*out as f32 * (1.0 - v) + tint as f32 * v) as u8;
            }
        }
    }
    image::imageops::replace(&mut out, &tinted, (preview.width() + 6) as i64, 0);
    out.save(&a[2]).unwrap();
}
