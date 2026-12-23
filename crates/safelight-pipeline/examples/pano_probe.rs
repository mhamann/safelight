//! Simulate a camera turning inside a real raw (three views, −15° / 0 / +15° pan, a
//! little tilt, exposure ×0.9 / 1 / 1.15), stitch them back:
//! `pano_probe RAW OUT_DIR`.
use std::sync::Arc;

use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, SceneImage, pano, render_srgb8};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let src = raw::decode(
        Arc::new(std::fs::read(&a[0]).unwrap()),
        Demosaicing::HalfSize,
    )
    .unwrap();
    let (sw, sh) = (src.width as f64, src.height as f64);
    let f = 0.9 * sw;
    let (vw, vh) = (1200usize, 1300usize);
    let views: Vec<SceneImage> = [
        (-15.0f64, 1.0f64, 0.9f32),
        (0.0, 0.0, 1.0),
        (15.0, -1.0, 1.15),
    ]
    .iter()
    .map(|&(yaw, tilt, gain)| {
        let (s, c) = yaw.to_radians().sin_cos();
        let (ts, tc) = tilt.to_radians().sin_cos();
        let mut v = SceneImage::from_srgb8(vw, vh, &vec![0u8; vw * vh * 3], 1);
        v.color = src.color.clone();
        for y in 0..vh {
            for x in 0..vw {
                // View ray, rotated into the source camera (yaw, then tilt).
                let d = [
                    x as f64 + 0.5 - vw as f64 / 2.0,
                    y as f64 + 0.5 - vh as f64 / 2.0,
                    f,
                ];
                let d = [c * d[0] + s * d[2], d[1], -s * d[0] + c * d[2]];
                let d = [d[0], tc * d[1] - ts * d[2], ts * d[1] + tc * d[2]];
                let (px, py) = (sw / 2.0 + f * d[0] / d[2], sh / 2.0 + f * d[1] / d[2]);
                let (ix, iy) = (
                    (px as usize).min(src.width - 1),
                    (py as usize).min(src.height - 1),
                );
                v.pixels[y * vw + x] = src.pixels[iy * src.width + ix].map(|p| (p * gain).min(1.0));
            }
        }
        v
    })
    .collect();
    std::fs::create_dir_all(&a[1]).unwrap();
    for (i, v) in views.iter().enumerate() {
        render_srgb8(&v.clone().downscale(600), &DevelopSettings::default())
            .save(format!("{}/view{i}.jpg", a[1]))
            .unwrap();
    }
    let t = std::time::Instant::now();
    let p = pano::stitch(views).unwrap();
    println!(
        "stitched {}×{} in {:?}: reference {}, focal {:?} (true {f:.0}), links {:?}, gains {:?}, crop {:?}",
        p.scene.width,
        p.scene.height,
        t.elapsed(),
        p.reference,
        p.focal,
        p.links,
        p.gains,
        p.crop
    );
    let (x, y, w, h) = p.crop;
    let cropped = p.scene.crop((x, y, w, h));
    render_srgb8(&cropped.downscale(1600), &DevelopSettings::default())
        .save(format!("{}/pano.jpg", a[1]))
        .unwrap();
    render_srgb8(&p.scene.downscale(1600), &DevelopSettings::default())
        .save(format!("{}/pano-uncropped.jpg", a[1]))
        .unwrap();
}
