//! Time each stage of import for the given files:
//! `cargo run --release -p safelight-decode --example probe -- FILE...`

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use safelight_core::MediaKind;

fn main() {
    for arg in std::env::args().skip(1) {
        let path = Path::new(&arg);
        let Some(kind) = path
            .extension()
            .and_then(|e| e.to_str())
            .and_then(MediaKind::from_extension)
        else {
            eprintln!("{arg}: not a photo");
            continue;
        };
        let t = Instant::now();
        let data = Arc::new(std::fs::read(path).unwrap());
        let read = t.elapsed();
        let t = Instant::now();
        let _hash = blake3::hash(&data);
        let hash = t.elapsed();
        let t = Instant::now();
        let probe = match safelight_decode::probe(path, kind, data) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("{arg}: {e}");
                continue;
            }
        };
        let decode = t.elapsed();
        let t = Instant::now();
        let dims = probe.preview.as_ref().map(|p| (p.width(), p.height()));
        let rendered = probe.preview.as_ref().map(|p| {
            safelight_decode::render_jpegs(p, probe.metadata.orientation, &[512, 2048], 82).unwrap()
        });
        let render = t.elapsed();
        println!(
            "{:>7.1}ms {:<40} read {:>6.1?}  hash {:>6.1?}  probe {:>7.1?}  render {:>7.1?}  preview {:?}  jpegs {:?}",
            (read + hash + decode + render).as_secs_f64() * 1000.0,
            path.file_name().unwrap().to_string_lossy(),
            read,
            hash,
            decode,
            render,
            dims,
            rendered.map(|r| r.iter().map(|(_, b)| b.len() / 1024).collect::<Vec<_>>()),
        );
    }
}
