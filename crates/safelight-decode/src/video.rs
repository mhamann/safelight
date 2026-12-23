//! Videos: metadata from `ffprobe` and a poster frame from `ffmpeg` (or, on macOS
//! without ffmpeg, Quick Look's thumbnail). Safelight catalogs and plays videos; it
//! doesn't edit them.
//!
//! Posters come out upright (ffmpeg applies the display rotation), so the recorded
//! size is the displayed one and the orientation 1.

use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::{DateTime, NaiveDateTime};
use image::DynamicImage;
use safelight_core::PhotoMetadata;
use serde_json::Value;

/// Find a command-line tool: on `PATH`, or where Homebrew and friends put them
/// (services started at login get a minimal `PATH`).
pub fn find_tool(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    for extra in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/snap/bin",
    ] {
        dirs.push(extra.into());
    }
    let exe = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    dirs.into_iter().map(|d| d.join(&exe)).find(|p| p.is_file())
}

/// A video's metadata and poster frame (`None` without a way to make one).
pub struct VideoProbe {
    pub metadata: PhotoMetadata,
    pub poster: Option<DynamicImage>,
    pub warnings: Vec<String>,
}

/// What ffprobe's JSON says about a video.
pub(crate) fn metadata_from_ffprobe(v: &Value) -> PhotoMetadata {
    let video = v["streams"]
        .as_array()
        .and_then(|s| s.iter().find(|s| s["codec_type"] == "video"));
    let tag = |key: &str| -> Option<String> {
        v["format"]["tags"][key]
            .as_str()
            .or_else(|| video.and_then(|s| s["tags"][key].as_str()))
            .map(str::to_owned)
    };
    let mut m = PhotoMetadata::default();
    if let Some(s) = video {
        let (w, h) = (s["width"].as_u64(), s["height"].as_u64());
        let rotation = s["side_data_list"]
            .as_array()
            .and_then(|l| l.iter().find_map(|d| d["rotation"].as_f64()))
            .or_else(|| s["tags"]["rotate"].as_str().and_then(|r| r.parse().ok()))
            .unwrap_or(0.0);
        let quarter = (rotation / 90.0).round() as i64 % 2 != 0;
        let (w, h) = if quarter { (h, w) } else { (w, h) };
        m.width = w.map(|v| v as u32);
        m.height = h.map(|v| v as u32);
    }
    m.orientation = Some(1);
    m.duration = v["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse::<f32>().ok())
        .filter(|d| d.is_finite() && *d > 0.0);
    // Capture time: the phone's local time with its offset when recorded, else UTC.
    if let Some(local) = tag("com.apple.quicktime.creationdate")
        .and_then(|d| DateTime::parse_from_str(&d, "%Y-%m-%dT%H:%M:%S%z").ok())
    {
        m.capture_time = Some(local.naive_local());
        let off = local.offset().local_minus_utc() / 60;
        m.capture_offset = Some(format!(
            "{}{:02}:{:02}",
            if off < 0 { '-' } else { '+' },
            off.abs() / 60,
            off.abs() % 60
        ));
    } else if let Some(utc) = tag("creation_time").and_then(|d| {
        DateTime::parse_from_rfc3339(&d)
            .ok()
            .map(|t| t.naive_utc())
            .or_else(|| NaiveDateTime::parse_from_str(&d, "%Y-%m-%d %H:%M:%S").ok())
    }) {
        m.capture_time = Some(utc);
        m.capture_offset = Some("+00:00".into());
    }
    m.camera_make = tag("com.apple.quicktime.make").or_else(|| tag("make"));
    m.camera_model = tag("com.apple.quicktime.model").or_else(|| tag("model"));
    // ISO 6709: "+35.7796-078.6382+100.000/".
    if let Some((lat, lon)) = tag("com.apple.quicktime.location.ISO6709")
        .or_else(|| tag("location"))
        .and_then(|l| iso6709(&l))
    {
        m.gps_lat = Some(lat);
        m.gps_lon = Some(lon);
    }
    m
}

/// Latitude and longitude from ISO 6709 (`+35.7796-078.6382+100.000/`).
fn iso6709(s: &str) -> Option<(f64, f64)> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    for c in s.trim_end_matches('/').chars() {
        if (c == '+' || c == '-') && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        }
        cur.push(c);
    }
    parts.push(cur);
    Some((parts.first()?.parse().ok()?, parts.get(1)?.parse().ok()?))
}

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        if self.0.is_dir() {
            let _ = std::fs::remove_dir_all(&self.0);
        } else {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

fn temp(what: &str) -> Temp {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    Temp(std::env::temp_dir().join(format!(
        "safelight-video-{}-{}-{what}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )))
}

/// A frame about a second in (the first, for very short clips), at most 2048 px.
fn poster_ffmpeg(
    ffmpeg: &Path,
    path: &Path,
    duration: Option<f32>,
) -> Result<DynamicImage, String> {
    let out = temp("poster.png");
    let at = if duration.is_some_and(|d| d > 2.0) {
        "1"
    } else {
        "0"
    };
    let o = Command::new(ffmpeg)
        .args(["-loglevel", "error", "-y", "-ss", at, "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-vf", "scale='min(2048,iw)':-2"])
        .arg(&out.0)
        .output()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    if !o.status.success() || !out.0.is_file() {
        return Err(format!(
            "ffmpeg: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ));
    }
    image::open(&out.0).map_err(|e| format!("poster: {e}"))
}

/// macOS's Quick Look thumbnail (no ffmpeg needed).
fn poster_quicklook(path: &Path) -> Result<DynamicImage, String> {
    let dir = temp("ql");
    std::fs::create_dir_all(&dir.0).map_err(|e| e.to_string())?;
    let o = Command::new("/usr/bin/qlmanage")
        .args(["-t", "-s", "2048", "-o"])
        .arg(&dir.0)
        .arg(path)
        .output()
        .map_err(|e| format!("qlmanage: {e}"))?;
    let made = std::fs::read_dir(&dir.0)
        .ok()
        .and_then(|mut d| d.next())
        .and_then(|e| e.ok())
        .map(|e| e.path());
    match made {
        Some(p) if o.status.success() => image::open(&p).map_err(|e| format!("poster: {e}")),
        _ => Err("Quick Look made no thumbnail".into()),
    }
}

pub fn probe(path: &Path) -> VideoProbe {
    let mut warnings = Vec::new();
    let mut metadata = match find_tool("ffprobe") {
        Some(ffprobe) => match Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
            ])
            .arg(path)
            .output()
        {
            Ok(o) if o.status.success() => match serde_json::from_slice::<Value>(&o.stdout) {
                Ok(v) => metadata_from_ffprobe(&v),
                Err(e) => {
                    warnings.push(format!("ffprobe output: {e}"));
                    PhotoMetadata::default()
                }
            },
            Ok(o) => {
                warnings.push(format!(
                    "ffprobe: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ));
                PhotoMetadata::default()
            }
            Err(e) => {
                warnings.push(format!("ffprobe: {e}"));
                PhotoMetadata::default()
            }
        },
        None => {
            warnings.push("no ffprobe: video details unknown (install ffmpeg)".into());
            PhotoMetadata::default()
        }
    };
    let poster = match find_tool("ffmpeg") {
        Some(ffmpeg) => poster_ffmpeg(&ffmpeg, path, metadata.duration),
        None if cfg!(target_os = "macos") => poster_quicklook(path),
        None => Err("no ffmpeg to make a poster frame".into()),
    };
    let poster = match poster {
        Ok(img) => {
            // Without ffprobe, at least the shape.
            if metadata.width.is_none() {
                metadata.width = Some(img.width());
                metadata.height = Some(img.height());
            }
            metadata.orientation = Some(1);
            Some(img)
        }
        Err(e) => {
            warnings.push(e);
            None
        }
    };
    VideoProbe {
        metadata,
        poster,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_phone_video_metadata() {
        let v: Value = serde_json::from_str(
            r#"{"streams":[{"codec_type":"audio"},{"codec_type":"video","width":1920,"height":1080,
                "side_data_list":[{"side_data_type":"Display Matrix","rotation":-90}]}],
               "format":{"duration":"12.480000","tags":{
                 "creation_time":"2026-05-23T17:09:38.000000Z",
                 "com.apple.quicktime.creationdate":"2026-05-23T13:09:38-0400",
                 "com.apple.quicktime.make":"Apple","com.apple.quicktime.model":"iPhone 15",
                 "com.apple.quicktime.location.ISO6709":"+35.7796-078.6382+100.000/"}}}"#,
        )
        .unwrap();
        let m = metadata_from_ffprobe(&v);
        assert_eq!((m.width, m.height), (Some(1080), Some(1920)), "portrait");
        assert_eq!(m.duration, Some(12.48));
        assert_eq!(
            m.capture_time.unwrap().to_string(),
            "2026-05-23 13:09:38",
            "local time"
        );
        assert_eq!(m.capture_offset.as_deref(), Some("-04:00"));
        assert_eq!(m.camera_model.as_deref(), Some("iPhone 15"));
        assert_eq!((m.gps_lat, m.gps_lon), (Some(35.7796), Some(-78.6382)));
        // Only UTC known.
        let utc: Value = serde_json::from_str(
            r#"{"streams":[],"format":{"tags":{"creation_time":"2026-05-23T17:09:38.000000Z"}}}"#,
        )
        .unwrap();
        let m = metadata_from_ffprobe(&utc);
        assert_eq!(m.capture_time.unwrap().to_string(), "2026-05-23 17:09:38");
        assert_eq!(m.capture_offset.as_deref(), Some("+00:00"));
    }

    /// With ffmpeg installed: a rotated clip gets its upright size and a poster.
    #[test]
    fn probes_a_real_clip() {
        let (Some(ffmpeg), Some(_)) = (find_tool("ffmpeg"), find_tool("ffprobe")) else {
            eprintln!("no ffmpeg: skipping");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.mov");
        let clip = dir.path().join("clip.mov");
        let ok = Command::new(&ffmpeg)
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=10",
                "-t",
                "3",
            ])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-y"])
            .arg(&plain)
            .status()
            .unwrap()
            .success()
            && Command::new(&ffmpeg)
                .args(["-loglevel", "error", "-display_rotation", "90", "-i"])
                .arg(&plain)
                .args(["-c", "copy", "-y"])
                .arg(&clip)
                .status()
                .unwrap()
                .success();
        if !ok {
            eprintln!("this ffmpeg can't make the test clip: skipping");
            return;
        }
        let p = probe(&clip);
        assert_eq!(
            (p.metadata.width, p.metadata.height),
            (Some(240), Some(320))
        );
        assert!((p.metadata.duration.unwrap() - 3.0).abs() < 0.2);
        let poster = p.poster.expect("a poster");
        assert_eq!((poster.width(), poster.height()), (240, 320), "upright");
    }
}
