//! How close Safelight's render of Lightroom-edited DNGs is to Lightroom's own (the
//! preview Lightroom embeds when it updates a DNG), with and without the profile
//! look: `look_check CATALOG [N]`. Mean ΔE (CIE76) and lightness difference per photo.
use safelight_catalog::{Catalog, ExportOptions};
use safelight_core::PhotoFilter;

fn lab(p: [u8; 3]) -> [f32; 3] {
    let lin = p.map(|v| safelight_pipeline::color::srgb_decode(v as f32 / 255.0));
    let m = safelight_pipeline::color::SRGB_TO_XYZ;
    let xyz = [0, 1, 2].map(|r| m[r][0] * lin[0] + m[r][1] * lin[1] + m[r][2] * lin[2]);
    let white = [0.9505, 1.0, 1.089];
    let f = |t: f32| {
        if t > 0.008856 {
            t.cbrt()
        } else {
            7.787 * t + 16.0 / 116.0
        }
    };
    let (fx, fy, fz) = (
        f(xyz[0] / white[0]),
        f(xyz[1] / white[1]),
        f(xyz[2] / white[2]),
    );
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

fn compare(a: &image::RgbImage, b: &image::RgbImage) -> (f32, f32, f32) {
    let b = image::imageops::resize(
        b,
        a.width(),
        a.height(),
        image::imageops::FilterType::Triangle,
    );
    let (mut de, mut dl, mut dc, mut n) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    for (p, q) in a.pixels().zip(b.pixels()) {
        let (x, y) = (lab(p.0), lab(q.0));
        de +=
            (((x[0] - y[0]).powi(2) + (x[1] - y[1]).powi(2) + (x[2] - y[2]).powi(2)).sqrt()) as f64;
        dl += (y[0] - x[0]) as f64;
        dc += ((y[1].hypot(y[2])) - (x[1].hypot(x[2]))) as f64;
        n += 1.0;
    }
    ((de / n) as f32, (dl / n) as f32, (dc / n) as f32)
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let cat = Catalog::open(&a[0]).unwrap();
    let limit: usize = a.get(1).map_or(12, |v| v.parse().unwrap());
    let mut rows = Vec::new();
    // Every STRIDE-th photo, to spread over shoots.
    let stride: usize = std::env::var("STRIDE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    for p in cat
        .query(&PhotoFilter::default())
        .unwrap()
        .into_iter()
        .step_by(stride.max(1))
    {
        if rows.len() >= limit {
            break;
        }
        if !p.path.to_lowercase().ends_with(".dng") {
            continue;
        }
        let settings = cat.develop_settings(p.id).unwrap();
        if settings.look.is_none() || !settings.masks.is_empty() || !settings.spots.is_empty() {
            continue;
        }
        let data = std::sync::Arc::new(std::fs::read(&p.path).unwrap());
        let probe = safelight_decode::probe(std::path::Path::new(&p.path), p.kind, data).unwrap();
        let Some(preview) = probe.preview else {
            continue;
        };
        let lr = safelight_decode::apply_orientation(preview, probe.metadata.orientation).to_rgb8();
        if lr.width().max(lr.height()) < 800 {
            continue;
        }
        let render = |s: &safelight_pipeline::DevelopSettings| {
            let e = cat
                .export_photo(
                    p.id,
                    &ExportOptions {
                        max_edge: Some(lr.width().max(lr.height())),
                        develop: Some(s.clone()),
                        ..Default::default()
                    },
                )
                .unwrap();
            image::load_from_memory(&e.bytes).unwrap().to_rgb8()
        };
        let with = render(&settings);
        let without = render(&safelight_pipeline::DevelopSettings {
            look: None,
            ..settings.clone()
        });
        let own = render(&safelight_pipeline::DevelopSettings {
            look: None,
            profile: safelight_pipeline::ProfileChoice::Safelight,
            ..settings.clone()
        });
        let aspect = |i: &image::RgbImage| i.width() as f32 / i.height() as f32;
        if (aspect(&with) / aspect(&lr) - 1.0).abs() > 0.02 {
            println!("{}: aspect differs (crop?), skipped", p.path);
            continue;
        }
        let (c, s) = (compare(&lr, &with), compare(&lr, &without));
        // SWEEP=1: how the match changes with the tone sliders scaled (0, ½, 1, 1½).
        if std::env::var("SWEEP").is_ok_and(|f| p.path.contains(&f)) {
            for k in [0.0f32, 0.5, 1.0, 1.5] {
                let t = render(&safelight_pipeline::DevelopSettings {
                    exposure: settings.exposure * k,
                    shadows: settings.shadows * k,
                    highlights: settings.highlights * k,
                    whites: settings.whites * k,
                    blacks: settings.blacks * k,
                    ..settings.clone()
                });
                let m = compare(&lr, &t);
                println!(
                    "    {} tone ×{k}: ΔE {:.2} (L {:+.1})",
                    p.path.rsplit('/').next().unwrap_or(""),
                    m.0,
                    m.1
                );
            }
        }
        let o = compare(&lr, &own);
        if std::env::var("DUMP").is_ok_and(|d| p.path.contains(&d)) {
            println!("settings: {}", serde_json::to_string(&settings).unwrap());
            let h = 400;
            let row: Vec<image::RgbImage> = [&lr, &with, &without]
                .iter()
                .map(|i| {
                    image::imageops::resize(
                        *i,
                        i.width() * h / i.height(),
                        h,
                        image::imageops::FilterType::Triangle,
                    )
                })
                .collect();
            let mut out = image::RgbImage::new(row.iter().map(|i| i.width()).sum(), h);
            let mut x = 0;
            for i in &row {
                image::imageops::replace(&mut out, i, x as i64, 0);
                x += i.width();
            }
            out.save("/tmp/sl-looks/compare.jpg").unwrap();
        }
        println!(
            "{:<14} look ΔE {:5.2} (L {:+5.1}, C {:+5.1})  no look {:5.2} (L {:+5.1})  Safelight {:5.2} (L {:+5.1})",
            p.path.rsplit('/').next().unwrap_or(&p.path),
            c.0,
            c.1,
            c.2,
            s.0,
            s.1,
            o.0,
            o.1
        );
        rows.push((c, s, o));
    }
    let n = rows.len().max(1) as f32;
    type Row = ((f32, f32, f32), (f32, f32, f32), (f32, f32, f32));
    let mean = |f: &dyn Fn(&Row) -> f32| rows.iter().map(f).sum::<f32>() / n;
    println!(
        "{} photos: mean ΔE with look {:.2}, without {:.2}, Safelight profile {:.2}; lightness {:+.2} vs {:+.2}; chroma {:+.2} vs {:+.2}",
        rows.len(),
        mean(&|r| r.0.0),
        mean(&|r| r.1.0),
        mean(&|r| r.2.0),
        mean(&|r| r.0.1),
        mean(&|r| r.1.1),
        mean(&|r| r.0.2),
        mean(&|r| r.1.2),
    );
}
