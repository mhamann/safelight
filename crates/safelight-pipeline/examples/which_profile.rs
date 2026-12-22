//! Which camera profile each raw gets: `cargo run -p safelight-pipeline --example which_profile -- FILE...`
fn main() {
    for f in std::env::args().skip(1) {
        let data = std::sync::Arc::new(std::fs::read(&f).unwrap());
        match safelight_pipeline::raw::decode(data, safelight_pipeline::raw::Demosaicing::HalfSize)
        {
            Ok(s) => println!(
                "{f}: {:?}",
                s.color.profile.as_ref().map(|p| p.name.clone())
            ),
            Err(e) => println!("{f}: {e}"),
        }
    }
}
