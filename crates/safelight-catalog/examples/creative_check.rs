//! A photo through several profile looks, side by side (each 600 px wide):
//! `creative_check CATALOG PHOTO_ID OUT.png "Adobe Color" "Artistic 01" ...`
//! (`name@150` for an amount of 150%).
use safelight_catalog::{Catalog, ExportOptions};

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let cat = Catalog::open(&a[0]).unwrap();
    let id = a[1].parse().unwrap();
    let base = cat.develop_settings(id).unwrap();
    let tiles: Vec<image::RgbImage> = a[3..]
        .iter()
        .map(|spec| {
            let (name, amount) = match spec.split_once('@') {
                Some((n, p)) => (n, p.parse::<f32>().unwrap() / 100.0),
                None => (spec.as_str(), 1.0),
            };
            let mut look = safelight_pipeline::look::LookRef::named(name);
            look.amount = amount;
            let e = cat
                .export_photo(
                    id,
                    &ExportOptions {
                        max_edge: Some(600),
                        develop: Some(safelight_pipeline::DevelopSettings {
                            profile: safelight_pipeline::ProfileChoice::Camera,
                            look: (name != "none").then_some(look),
                            ..base.clone()
                        }),
                        ..Default::default()
                    },
                )
                .unwrap();
            image::load_from_memory(&e.bytes).unwrap().to_rgb8()
        })
        .collect();
    let (w, h) = (tiles[0].width(), tiles[0].height());
    let mut out = image::RgbImage::new((w + 6) * tiles.len() as u32, h);
    for (i, t) in tiles.iter().enumerate() {
        image::imageops::replace(&mut out, t, ((w + 6) * i as u32) as i64, 0);
    }
    out.save(&a[2]).unwrap();
}
