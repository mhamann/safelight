//! Three synthetic brackets (¼×, 1×, 4×, shifted) of a real raw, as linear DNGs, for
//! trying HDR merge: `hdr_brackets RAW OUT_DIR`.
use std::sync::Arc;

use safelight_pipeline::hdr;
use safelight_pipeline::raw::{self, Demosaicing};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let data = Arc::new(std::fs::read(&a[0]).unwrap());
    let scene = raw::decode(data.clone(), Demosaicing::HalfSize).unwrap();
    let (w, h) = (scene.width, scene.height);
    std::fs::create_dir_all(&a[1]).unwrap();
    for (i, (exposure, shift)) in [(0.25f32, [4i32, -2i32]), (1.0, [0, 0]), (4.0, [-3, 5])]
        .into_iter()
        .enumerate()
    {
        let mut f = scene.clone();
        for y in 0..h {
            for x in 0..w {
                let sx = (x as i32 - shift[0]).clamp(0, w as i32 - 1) as usize;
                let sy = (y as i32 - shift[1]).clamp(0, h as i32 - 1) as usize;
                f.pixels[y * w + x] = scene.pixels[sy * w + sx].map(|v| (v * exposure).min(1.0));
            }
        }
        let m = hdr::Merged {
            scene: f,
            baseline_ev: 0.0,
            reference: 0,
            shifts: vec![[0, 0]],
            exposures: vec![1.0],
        };
        let dng = hdr::write_dng(data.clone(), &m, None).unwrap();
        std::fs::write(format!("{}/BRK_{i}.dng", a[1]), dng).unwrap();
    }
}
