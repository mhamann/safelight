//! HEIF (HEIC from phones) and AVIF, decoded by a converter already on the system
//! rather than linking C libraries into Safelight: macOS's `sips` (always there),
//! libheif's `heif-dec` / `heif-convert`, or `ffmpeg`. The first that works wins.
//!
//! HEIF stores rotation as a transform the decoder applies, so decoded images are
//! already upright (their EXIF orientation must not be applied again).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use image::DynamicImage;

/// Whether `data` is a HEIF-family file (ISO BMFF with a HEIF or AVIF brand).
pub fn is_heif(data: &[u8]) -> bool {
    if data.len() < 12 || &data[4..8] != b"ftyp" {
        return false;
    }
    let brands = [
        b"heic", b"heix", b"hevc", b"hevx", b"heim", b"heis", b"mif1", b"msf1", b"avif", b"avis",
    ];
    let box_len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let end = box_len.clamp(12, data.len().min(64));
    // The major brand, then the compatible ones.
    std::iter::once(&data[8..12])
        .chain(data[16.min(end)..end].chunks_exact(4))
        .any(|b| brands.iter().any(|brand| b == brand.as_slice()))
}

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp(ext: &str) -> Temp {
    static N: AtomicU64 = AtomicU64::new(0);
    Temp(std::env::temp_dir().join(format!(
        "safelight-heif-{}-{}.{ext}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )))
}

/// Converters to try: program and arguments (the output path goes last).
fn converters(input: &Path) -> Vec<(String, Vec<OsString>)> {
    let input = input.as_os_str().to_owned();
    let os = |s: &str| OsString::from(s);
    let mut out = Vec::new();
    if cfg!(target_os = "macos") {
        out.push((
            "/usr/bin/sips".into(),
            vec![
                os("-s"),
                os("format"),
                os("png"),
                input.clone(),
                os("--out"),
            ],
        ));
    }
    out.push(("heif-dec".into(), vec![input.clone()]));
    out.push(("heif-convert".into(), vec![input.clone()]));
    out.push((
        "ffmpeg".into(),
        vec![
            os("-loglevel"),
            os("error"),
            os("-y"),
            os("-i"),
            input,
            os("-frames:v"),
            os("1"),
        ],
    ));
    out
}

/// Decode a HEIF/AVIF file's primary image (upright).
pub fn decode(data: &[u8]) -> Result<DynamicImage, String> {
    let input = temp("heic");
    std::fs::write(&input.0, data).map_err(|e| format!("writing a temporary file: {e}"))?;
    let mut tried = Vec::new();
    for (program, args) in converters(&input.0) {
        let output = temp("png");
        let found = if program.starts_with('/') {
            Some(PathBuf::from(&program))
        } else {
            crate::video::find_tool(&program)
        };
        let Some(exe) = found else {
            tried.push(format!("{program}: not installed"));
            continue;
        };
        match Command::new(exe).args(&args).arg(&output.0).output() {
            Ok(o) if o.status.success() && output.0.is_file() => {
                return image::open(&output.0).map_err(|e| format!("{program} output: {e}"));
            }
            Ok(o) => tried.push(format!(
                "{program}: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            )),
            Err(_) => tried.push(format!("{program}: not installed")),
        }
    }
    Err(format!(
        "no HEIF decoder worked (install libheif or ffmpeg): {}",
        tried.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_heif_and_avif() {
        let file = |brand: &[u8; 4], compat: &[u8; 4]| {
            let mut v = 24u32.to_be_bytes().to_vec();
            v.extend_from_slice(b"ftyp");
            v.extend_from_slice(brand);
            v.extend_from_slice(&0u32.to_be_bytes());
            v.extend_from_slice(compat);
            v.extend_from_slice(b"isom");
            v.extend_from_slice(&[0; 16]);
            v
        };
        assert!(is_heif(&file(b"heic", b"mif1")));
        assert!(is_heif(&file(b"avif", b"mif1")));
        assert!(is_heif(&file(b"isom", b"mif1")), "compatible brand");
        assert!(!is_heif(&file(b"isom", b"mp42")), "an MP4");
        assert!(!is_heif(b"\xff\xd8\xff\xe0 a jpeg file"));
    }

    /// One of macOS's own HEIC wallpapers, where present: decodes upright to its size.
    #[test]
    fn decodes_a_system_heic() {
        let path = Path::new("/System/Library/Desktop Pictures/Mac Blue.heic");
        let Ok(data) = std::fs::read(path) else {
            eprintln!("no system HEIC: skipping");
            return;
        };
        assert!(is_heif(&data));
        let img = decode(&data).expect("decodes");
        assert!(
            img.width() >= 1000 && img.height() >= 500,
            "{}x{}",
            img.width(),
            img.height()
        );
    }
}
