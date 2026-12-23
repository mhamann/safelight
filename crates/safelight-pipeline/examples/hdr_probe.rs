//! Round trip on a real raw: synthesize three brackets (¼×, 1×, 4×, clipped, shifted,
//! with noise), merge, write the DNG, decode it again, and render both:
//! `hdr_probe RAW OUT_DIR`.
use std::sync::Arc;

use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, SceneImage, hdr, render_srgb8};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let data = Arc::new(std::fs::read(&a[0]).unwrap());
    let scene = raw::decode(data.clone(), Demosaicing::HalfSize).unwrap();
    let (w, h) = (scene.width, scene.height);
    let mut seed = 12345u64;
    let mut noise = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((seed >> 33) as f32 / (1u64 << 31) as f32) - 0.5
    };
    let mut frames = Vec::new();
    for (exposure, shift) in [(0.25f32, [5i32, -3i32]), (1.0, [0, 0]), (4.0, [-6, 4])] {
        let mut f = scene.clone();
        for y in 0..h {
            for x in 0..w {
                let sx = (x as i32 - shift[0]).clamp(0, w as i32 - 1) as usize;
                let sy = (y as i32 - shift[1]).clamp(0, h as i32 - 1) as usize;
                let p = scene.pixels[sy * w + sx];
                f.pixels[y * w + x] = p.map(|v| (v * exposure + 0.002 * noise()).clamp(0.0, 1.0));
            }
        }
        frames.push(f);
    }
    let t = std::time::Instant::now();
    let m = hdr::merge(&frames).unwrap();
    println!(
        "merged {}×{} in {:?}: reference {}, shifts {:?}, exposures {:?}, baseline +{:.2} EV",
        w,
        h,
        t.elapsed(),
        m.reference,
        m.shifts,
        m.exposures,
        m.baseline_ev
    );
    let preview = image::DynamicImage::ImageRgb8(render_srgb8(
        &m.scene,
        &DevelopSettings::default(),
    ))
    .resize(1024, 1024, image::imageops::FilterType::Triangle);
    let compact = std::env::var("FLOAT").is_err();
    let dng = hdr::write_dng_with(data, &m, Some(&preview), compact).unwrap();
    std::fs::create_dir_all(&a[1]).unwrap();
    std::fs::write(format!("{}/merged.dng", a[1]), &dng).unwrap();
    println!("DNG {:.1} MB", dng.len() as f64 / 1e6);
    let back: SceneImage = raw::decode(Arc::new(dng), Demosaicing::Full).unwrap();
    println!(
        "decoded back {}×{}, baseline {:.2} (original {:.2})",
        back.width, back.height, back.color.baseline_exposure, scene.color.baseline_exposure
    );
    // Default renders: original, the reference bracket, the merge (as decoded), and
    // the merge with highlights pulled.
    let pulled = DevelopSettings {
        highlights: -100.0,
        shadows: 30.0,
        ..Default::default()
    };
    for (name, img, s) in [
        ("original", &scene, DevelopSettings::default()),
        ("bright", &frames[2], DevelopSettings::default()),
        ("merged", &back, DevelopSettings::default()),
        ("merged-pulled", &back, pulled),
    ] {
        let mut out = image::DynamicImage::ImageRgb8(render_srgb8(img, &s));
        if let Some(o) = image::metadata::Orientation::from_exif(img.orientation as u8) {
            out.apply_orientation(o);
        }
        out.resize(800, 800, image::imageops::FilterType::Triangle)
            .save(format!("{}/{name}.jpg", a[1]))
            .unwrap();
    }
    // How close is the decoded merge to the original scene (the merge is in
    // darkest-frame units: × ceiling = original units)?
    let k = 2f32.powf(m.baseline_ev);
    for (lo, hi) in [(0.0005f32, 0.003f32), (0.003, 0.02), (0.02, 0.9)] {
        let mut err = 0.0f64;
        let mut n = 0usize;
        for (a, b) in scene.pixels.iter().zip(&back.pixels).step_by(7) {
            if a[1] > lo && a[1] < hi {
                err += ((b[1] * k - a[1]).abs() / a[1]) as f64;
                n += 1;
            }
        }
        println!(
            "mean relative error for {lo}..{hi} ({n} px): {:.4}",
            err / n.max(1) as f64
        );
    }
}
