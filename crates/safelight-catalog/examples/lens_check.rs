//! A photo's top-left corner at 100% with lens corrections off and on, side by side
//! (2× enlarged): `lens_check CATALOG PHOTO_ID OUT.png`.
use safelight_catalog::{Catalog, ExportOptions};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let cat = Catalog::open(&a[0]).unwrap();
    let id = a[1].parse().unwrap();
    let base = cat.develop_settings(id).unwrap();
    let render = |lens: bool| {
        let e = cat
            .export_photo(
                id,
                &ExportOptions {
                    max_edge: None,
                    develop: Some(safelight_pipeline::DevelopSettings {
                        lens_correction: lens,
                        crop: safelight_pipeline::Crop::FULL,
                        ..base.clone()
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        image::load_from_memory(&e.bytes).unwrap().to_rgb8()
    };
    let (off, on) = (render(false), render(true));
    // FULL=1: the whole frames, downscaled, side by side.
    if std::env::var_os("FULL").is_some() {
        let small = |img: &image::RgbImage| {
            let w = 900;
            let h = img.height() * w / img.width();
            image::imageops::resize(img, w, h, image::imageops::FilterType::Triangle)
        };
        let (a2, b2) = (small(&off), small(&on));
        let mut out = image::RgbImage::new(a2.width() * 2 + 10, a2.height());
        image::imageops::replace(&mut out, &a2, 0, 0);
        image::imageops::replace(&mut out, &b2, (a2.width() + 10) as i64, 0);
        out.save(&a[2]).unwrap();
        return;
    }
    let (cw, ch) = (300, 220);
    let corner = |img: &image::RgbImage| {
        let c = image::imageops::crop_imm(img, 20, 20, cw, ch).to_image();
        image::imageops::resize(&c, cw * 2, ch * 2, image::imageops::FilterType::Nearest)
    };
    let mut out = image::RgbImage::new(cw * 4 + 10, ch * 2);
    image::imageops::replace(&mut out, &corner(&off), 0, 0);
    image::imageops::replace(&mut out, &corner(&on), (cw * 2 + 10) as i64, 0);
    out.save(&a[2]).unwrap();
    println!("{}×{}", off.width(), off.height());
}
