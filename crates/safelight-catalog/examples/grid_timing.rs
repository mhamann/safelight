//! Time grid pages on a catalog: `grid_timing CATALOG`.
fn main() {
    let path = std::env::args().nth(1).expect("catalog");
    let cat = safelight_catalog::Catalog::open(&path).unwrap();
    let total = cat.count(&Default::default()).unwrap() as u32;
    for offset in [0, total / 2, total.saturating_sub(1000)] {
        let t = std::time::Instant::now();
        let page = cat
            .grid(&safelight_core::PhotoFilter {
                limit: Some(10_000),
                offset: Some(offset),
                sort: safelight_core::SortOrder::CaptureTimeDesc,
                ..Default::default()
            })
            .unwrap();
        println!(
            "{total} photos: page at {offset}: {} items in {:?}",
            page.len(),
            t.elapsed()
        );
    }
    let t = std::time::Instant::now();
    let all = cat.grid(&Default::default()).unwrap();
    println!("everything at once: {} in {:?}", all.len(), t.elapsed());
}
