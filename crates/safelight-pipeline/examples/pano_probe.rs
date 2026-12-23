//! Simulate a camera turning inside a real raw and stitch the views back:
//! `pano_probe RAW OUT_DIR`. Scenarios: a horizontal sweep (exposures ×0.9/1/1.15), the
//! same with a subject moving through one view's overlap, a 2 × 2 grid, and a vertical
//! sweep.
use std::sync::Arc;

use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, SceneImage, pano, render_srgb8};

struct View {
    yaw: f64,
    pitch: f64,
    gain: f32,
    blob: Option<[f64; 2]>,
}

fn render_view(src: &SceneImage, f: f64, (vw, vh): (usize, usize), v: &View) -> SceneImage {
    let (sw, sh) = (src.width as f64, src.height as f64);
    let (ys, yc) = v.yaw.to_radians().sin_cos();
    let (ps, pc) = v.pitch.to_radians().sin_cos();
    let mut out = SceneImage::from_srgb8(vw, vh, &vec![0u8; vw * vh * 3], 1);
    out.color = src.color.clone();
    for y in 0..vh {
        for x in 0..vw {
            let d = [
                x as f64 + 0.5 - vw as f64 / 2.0,
                y as f64 + 0.5 - vh as f64 / 2.0,
                f,
            ];
            // Pitch, then yaw, into the source camera.
            let d = [d[0], pc * d[1] + ps * d[2], -ps * d[1] + pc * d[2]];
            let d = [yc * d[0] + ys * d[2], d[1], -ys * d[0] + yc * d[2]];
            let (px, py) = (sw / 2.0 + f * d[0] / d[2], sh / 2.0 + f * d[1] / d[2]);
            let (ix, iy) = (
                (px.max(0.0) as usize).min(src.width - 1),
                (py.max(0.0) as usize).min(src.height - 1),
            );
            let mut p = src.pixels[iy * src.width + ix];
            if let Some(b) = v.blob
                && ((x as f64 - b[0]).powi(2) + (y as f64 - b[1]).powi(2)).sqrt() < 40.0
            {
                p = [0.02, 0.02, 0.02];
            }
            out.pixels[y * vw + x] = p.map(|c| (c * v.gain).min(1.0));
        }
    }
    out
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let src = raw::decode(
        Arc::new(std::fs::read(&a[0]).unwrap()),
        Demosaicing::HalfSize,
    )
    .unwrap();
    let f = 0.9 * src.width as f64;
    std::fs::create_dir_all(&a[1]).unwrap();
    let v = |yaw, pitch, gain, blob| View {
        yaw,
        pitch,
        gain,
        blob,
    };
    let scenarios: Vec<(&str, (usize, usize), Vec<View>)> = vec![
        (
            "sweep",
            (1200, 1300),
            vec![
                v(-15.0, 0.0, 0.9, None),
                v(0.0, 0.0, 1.0, None),
                v(15.0, 0.0, 1.15, None),
            ],
        ),
        // The blob sits in the left view's right part, which the middle view also sees.
        (
            "moving",
            (1200, 1300),
            vec![
                v(-15.0, 0.0, 1.0, Some([1000.0, 650.0])),
                v(0.0, 0.0, 1.0, None),
                v(15.0, 0.0, 1.0, None),
            ],
        ),
        (
            "grid",
            (1100, 800),
            vec![
                v(-10.0, -6.0, 1.0, None),
                v(10.0, -6.0, 1.0, None),
                v(-10.0, 6.0, 1.0, None),
                v(10.0, 6.0, 1.0, None),
            ],
        ),
        (
            "vertical",
            (1500, 700),
            vec![
                v(0.0, -10.0, 1.0, None),
                v(0.0, 0.0, 1.0, None),
                v(0.0, 10.0, 1.0, None),
            ],
        ),
    ];
    for (name, size, views) in scenarios {
        let frames: Vec<SceneImage> = views
            .iter()
            .map(|vw| render_view(&src, f, size, vw))
            .collect();
        let t = std::time::Instant::now();
        let p = pano::stitch(frames).unwrap();
        println!(
            "{name}: {}×{} in {:?}, focal {:?} (true {f:.0}), links {:?}, gains {:?}, crop {:?}",
            p.scene.width,
            p.scene.height,
            t.elapsed(),
            p.focal.map(|f| f.round()),
            p.links,
            p.gains
                .iter()
                .map(|g| (g * 1000.0).round() / 1000.0)
                .collect::<Vec<_>>(),
            p.crop
        );
        let (x, y, w, h) = p.crop;
        render_srgb8(
            &p.scene.crop((x, y, w, h)).downscale(1600),
            &DevelopSettings::default(),
        )
        .save(format!("{}/{name}.jpg", a[1]))
        .unwrap();
    }
}
