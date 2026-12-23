//! Denoise a raw at full resolution and save 100% crops before/after:
//! `denoise_raw RAW OUT_DIR [AMOUNT]`.
use std::sync::Arc;

use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, render_srgb8};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let amount: f32 = a.get(2).map_or(1.0, |v| v.parse().unwrap());
    let scene = raw::decode(Arc::new(std::fs::read(&a[0]).unwrap()), Demosaicing::Full).unwrap();
    println!("{}×{}", scene.width, scene.height);
    let t = std::time::Instant::now();
    let out = safelight_segment::denoise::denoise(&scene, amount, &|d, n| {
        if d % 50 == 0 || d == n {
            eprintln!("  {d}/{n}");
        }
        true
    })
    .unwrap();
    println!("denoised in {:?}", t.elapsed());
    std::fs::create_dir_all(&a[1]).unwrap();
    // Brightened so the noise shows, like you'd look at it.
    let s = DevelopSettings {
        exposure: 1.0,
        shadows: 40.0,
        ..Default::default()
    };
    let (w, h) = (scene.width, scene.height);
    for (name, img) in [("before", &scene), ("after", &out)] {
        for (k, (cx, cy)) in [(w / 2, h / 2), (w / 4, h / 3)].into_iter().enumerate() {
            let crop = img.crop((cx - 300, cy - 200, 600, 400));
            render_srgb8(&crop, &s)
                .save(format!("{}/{name}{k}.png", a[1]))
                .unwrap();
        }
    }
}
