//! People parts on an image, as a contact sheet: `people_probe IMAGE OUT.png [EDGE]`.
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let edge: u32 = a.get(2).map_or(2048, |v| v.parse().unwrap());
    let img = image::open(&a[0]).unwrap();
    let img = img
        .resize(edge, edge, image::imageops::FilterType::Triangle)
        .to_rgb8();
    let (w, h) = (img.width() as usize, img.height() as usize);
    let t = std::time::Instant::now();
    let (maps, faces) = safelight_segment::people::people(img.as_raw(), w, h).unwrap();
    println!(
        "{} faces in {:?}: {:?}",
        faces.len(),
        t.elapsed(),
        faces
            .iter()
            .map(|f| f.rect.map(|v| v.round()))
            .collect::<Vec<_>>()
    );
    let colors = [
        [255, 180, 120],
        [255, 120, 60],
        [120, 60, 20],
        [255, 255, 255],
        [40, 120, 255],
        [255, 0, 80],
        [255, 255, 0],
        [160, 0, 255],
        [0, 200, 120],
    ];
    let mut out = img.clone();
    for ((part, alpha), c) in maps.iter().zip(colors) {
        let cover = alpha.data.iter().filter(|v| **v > 0.5).count();
        println!("  {part:?}: {cover} px");
        for (i, p) in out.pixels_mut().enumerate() {
            let a = alpha.data[i] * 0.6;
            for k in 0..3 {
                p[k] = (p[k] as f32 * (1.0 - a) + c[k] as f32 * a) as u8;
            }
        }
    }
    out.save(&a[1]).unwrap();
}
