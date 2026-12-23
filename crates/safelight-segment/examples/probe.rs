//! Subject and sky masks for images: `cargo run --release -p safelight-segment --example
//! probe -- OUT_DIR IMAGE...` (sRGB images; writes `<name>-subject.png`, `-sky.png`).
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    std::fs::create_dir_all(&a[0]).unwrap();
    for path in &a[1..] {
        let raw = path.to_lowercase();
        let img = if raw.ends_with(".dng") || raw.ends_with(".cr3") {
            use safelight_pipeline::raw::{self, Demosaicing};
            let scene = raw::decode(
                std::sync::Arc::new(std::fs::read(path).unwrap()),
                Demosaicing::HalfSize,
            )
            .unwrap()
            .downscale(512);
            let o = scene.orientation;
            let mut img = image::DynamicImage::ImageRgb8(safelight_pipeline::render_srgb8(
                &scene,
                &Default::default(),
            ));
            if let Some(o) = image::metadata::Orientation::from_exif(o as u8) {
                img.apply_orientation(o);
            }
            img
        } else {
            image::open(path).unwrap()
        };
        let img = img
            .resize(512, 512, image::imageops::FilterType::Triangle)
            .to_rgb8();
        let (w, h) = (img.width() as usize, img.height() as usize);
        let name = std::path::Path::new(path)
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let save = |alpha: &safelight_pipeline::masks::Alpha, kind: &str| {
            let g = image::GrayImage::from_fn(w as u32, h as u32, |x, y| {
                image::Luma([(alpha.data[y as usize * w + x as usize] * 255.0) as u8])
            });
            g.save(format!("{}/{name}-{kind}.png", a[0])).unwrap();
        };
        let t = std::time::Instant::now();
        match safelight_segment::subject(img.as_raw(), w, h) {
            Ok(s) => save(&s, "subject"),
            Err(e) => eprintln!("{name}: {e}"),
        }
        let ts = t.elapsed();
        let t = std::time::Instant::now();
        save(&safelight_segment::sky::sky(img.as_raw(), w, h), "sky");
        eprintln!("{name}: subject {ts:?}, sky {:?}", t.elapsed());
        img.save(format!("{}/{name}.jpg", a[0])).unwrap();
    }
}
