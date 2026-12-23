//! Three views of a camera turning inside a real raw, as DNGs, for trying the
//! panorama stitcher: `pano_views RAW OUT_DIR`.
use std::sync::Arc;

use safelight_pipeline::SceneImage;
use safelight_pipeline::hdr::{LinearDng, write_linear_dng};
use safelight_pipeline::raw::{self, Demosaicing};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let data = Arc::new(std::fs::read(&a[0]).unwrap());
    let src = raw::decode(data.clone(), Demosaicing::HalfSize).unwrap();
    let (sw, sh) = (src.width as f64, src.height as f64);
    let f = 0.9 * sw;
    let (vw, vh) = (1200usize, 1300usize);
    std::fs::create_dir_all(&a[1]).unwrap();
    for (i, yaw) in [-15.0f64, 0.0, 15.0].into_iter().enumerate() {
        let (s, c) = yaw.to_radians().sin_cos();
        let mut v = SceneImage::from_srgb8(vw, vh, &vec![0u8; vw * vh * 3], 1);
        v.color = src.color.clone();
        for y in 0..vh {
            for x in 0..vw {
                let d = [
                    x as f64 + 0.5 - vw as f64 / 2.0,
                    y as f64 + 0.5 - vh as f64 / 2.0,
                    f,
                ];
                let d = [c * d[0] + s * d[2], d[1], -s * d[0] + c * d[2]];
                let (px, py) = (sw / 2.0 + f * d[0] / d[2], sh / 2.0 + f * d[1] / d[2]);
                let (ix, iy) = (
                    (px as usize).min(src.width - 1),
                    (py as usize).min(src.height - 1),
                );
                v.pixels[y * vw + x] = src.pixels[iy * src.width + ix];
            }
        }
        let opts = LinearDng {
            compact: true,
            upright: true,
            ..Default::default()
        };
        std::fs::write(
            format!("{}/PAN_{i}.dng", a[1]),
            write_linear_dng(data.clone(), &v, &opts).unwrap(),
        )
        .unwrap();
    }
}
