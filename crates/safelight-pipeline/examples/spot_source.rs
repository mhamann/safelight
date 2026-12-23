//! Where `find_source` heals spots from, drawn on the photo:
//! `spot_source PROXY.slpx OUT.png RADIUS U,V [U,V...]`.
use image::{Rgb, RgbImage};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let scene = safelight_pipeline::proxy::decode(&std::fs::read(&a[0]).unwrap()).unwrap();
    let radius: f32 = a[2].parse().unwrap();
    let rgb = safelight_pipeline::render_srgb8(&scene, &Default::default());
    let mut img = RgbImage::from_raw(rgb.width(), rgb.height(), rgb.into_raw()).unwrap();
    let (w, h) = (scene.width as f32, scene.height as f32);
    let r = radius * w.max(h);
    let ring = |img: &mut RgbImage, c: [f32; 2], color: Rgb<u8>| {
        for i in 0..360 {
            let t = (i as f32).to_radians();
            for dr in [-1.0, 0.0, 1.0] {
                let (x, y) = (c[0] * w + (r + dr) * t.cos(), c[1] * h + (r + dr) * t.sin());
                if x >= 0.0 && y >= 0.0 && (x as u32) < img.width() && (y as u32) < img.height() {
                    img.put_pixel(x as u32, y as u32, color);
                }
            }
        }
    };
    for p in &a[3..] {
        let (u, v) = p.split_once(',').unwrap();
        let d = [u.parse().unwrap(), v.parse().unwrap()];
        let s = safelight_pipeline::spots::find_source(&scene, d, radius);
        println!("{d:?} → {s:?}");
        ring(&mut img, d, Rgb([255, 0, 0]));
        ring(&mut img, s, Rgb([0, 255, 0]));
    }
    img.save(&a[1]).unwrap();
}
