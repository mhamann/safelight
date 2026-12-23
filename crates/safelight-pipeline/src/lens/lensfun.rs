//! lensfun's lens database (<https://lensfun.github.io>; the database is CC BY-SA
//! 3.0), for lenses Adobe hasn't profiled. Safelight doesn't ship it: `safelight
//! models fetch lensfun` downloads it, or a system install is used.
//!
//! lensfun's calibrations convert to Adobe's camera model ([`Radial`]) directly:
//!
//! - Distortion (`ptlens`, `poly3`, `poly5`) and transverse chromatic aberration
//!   (`linear`, `poly3`) are in Hugin's units, r = 1 at half the short side of the
//!   calibration camera's frame. `ptlens` (`r_d = r_u·(a·r³ + b·r² + c·r + d)`, with
//!   `d = 1 − a − b − c`) becomes `1 + (c/d)·r + (b/d)·r² + (a/d)·r³` (dropping `d`
//!   only zooms the result, which the fill-the-frame zoom absorbs).
//! - Vignetting (`pa`, `1 + k1·r² + k2·r⁴ + k3·r⁶`) has r = 1 at the frame's corner.
//! - As in lensfun, red and blue are offset from green's distorted position.
//!
//! The models are centered on the frame, and their units are fractions of its
//! diagonal ([`LensModel::centered`]); the calibration camera's crop factor scales
//! them to other sensors like Adobe's.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use super::{Chromatic, Entry, LensProfile, Radial, normalize};

/// Where `safelight models fetch lensfun` downloads the database from.
pub const LENSFUN_DB_URL: &str = "https://lensfun.github.io/db/version_2.tar.bz2";

/// Where lensfun databases are looked for: `SAFELIGHT_LENSFUN_DIR`, `lensfun/` in
/// Safelight's models folder (where `safelight models fetch lensfun` puts it), then
/// lensfun's own update and install folders.
pub fn default_lensfun_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = std::env::var_os("SAFELIGHT_LENSFUN_DIR") {
        dirs.push(d.into());
    }
    if let Some(d) = std::env::var_os("SAFELIGHT_MODELS") {
        dirs.push(PathBuf::from(d).join("lensfun"));
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(d) = directories::ProjectDirs::from("", "", "Safelight") {
        dirs.push(d.data_dir().join("models").join("lensfun"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".local/share/lensfun/updates/version_2"));
    }
    for prefix in ["/opt/homebrew", "/usr/local", "/usr"] {
        dirs.push(PathBuf::from(prefix).join("share/lensfun/version_2"));
    }
    dirs
}

/// One `<lens>` of the database.
struct Lens {
    /// Its names (all languages), normalized, with and without the maker.
    keys: Vec<String>,
    profile: LensProfile,
}

/// `name="value"` in a tag.
fn attr(tag: &str, name: &str) -> Option<String> {
    let key = format!(" {name}=\"");
    let start = tag.find(&key)? + key.len();
    let end = tag[start..].find('"')? + start;
    Some(tag[start..end].to_owned())
}

fn attr_f(tag: &str, name: &str) -> Option<f32> {
    attr(tag, name)?.trim().parse().ok()
}

/// The text of every `<name ...>text</name>` in `xml`.
fn texts<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{name}"), format!("</{name}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        // `<model>` but not `<models>`.
        if !after.starts_with(['>', ' ']) {
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else { break };
        let body = &after[gt + 1..];
        let Some(end) = body.find(&close) else { break };
        out.push(body[..end].trim());
        rest = &body[end..];
    }
    out
}

/// Every `<name .../>` tag in `xml` (its attributes).
fn tags<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let open = format!("<{name} ");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len() - 1..];
        let end = after.find('>').unwrap_or(after.len());
        out.push(&after[..end]);
        rest = &after[end..];
    }
    out
}

fn without_comments(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(i) = rest.find("<!--") {
        out.push_str(&rest[..i]);
        rest = rest[i..].find("-->").map_or("", |e| &rest[i + e + 3..]);
    }
    out.push_str(rest);
    out
}

/// "4:3" or "1.333".
fn aspect(s: &str) -> Option<f32> {
    match s.split_once(':') {
        Some((a, b)) => Some(a.trim().parse::<f32>().ok()? / b.trim().parse::<f32>().ok()?),
        None => s.trim().parse().ok(),
    }
    .filter(|a| a.is_finite() && *a > 0.0)
    .map(|a| a.max(1.0 / a))
}

/// A radial model centered on the frame with `unit` (diagonal fractions) as r = 1.
fn radial(unit: f32, k: [f32; 3], odd: [f32; 2]) -> Radial {
    Radial {
        cx: 0.5,
        cy: 0.5,
        fx: unit,
        fy: unit,
        k,
        odd,
    }
}

/// Parse one database file's lenses.
fn parse(xml: &str) -> Vec<Lens> {
    let xml = without_comments(xml);
    let mut lenses = Vec::new();
    for block in xml.split("<lens>").skip(1) {
        let block = block.split("</lens>").next().unwrap_or(block);
        let maker = texts(block, "maker")
            .first()
            .map_or(String::new(), |m| normalize(m));
        let names: Vec<&str> = texts(block, "model");
        let Some(display) = names.first() else {
            continue;
        };
        let crop = texts(block, "cropfactor")
            .first()
            .and_then(|c| c.parse::<f32>().ok())
            .filter(|c| *c > 0.0)
            .unwrap_or(1.0);
        let ratio = texts(block, "aspect-ratio")
            .first()
            .and_then(|a| aspect(a))
            .unwrap_or(1.5);
        let rectilinear = texts(block, "type")
            .first()
            .is_none_or(|t| t.eq_ignore_ascii_case("rectilinear"));
        // Hugin's unit (half the short side) and the corner, as diagonal fractions.
        let hugin = 0.5 / ratio.hypot(1.0);
        let corner = 0.5;
        let entry = |focal: f32| Entry {
            focal,
            aperture: 0.0,
            focus: f32::INFINITY,
            raw: true,
            format: crop,
            distortion: None,
            vignette: None,
            chromatic: None,
        };
        let mut entries = Vec::new();
        for tag in tags(block, "distortion")
            .into_iter()
            .filter(|_| rectilinear)
        {
            let Some(focal) = attr_f(tag, "focal") else {
                continue;
            };
            let get = |n: &str| attr_f(tag, n).unwrap_or(0.0);
            let model = match attr(tag, "model").as_deref() {
                Some("ptlens") => {
                    let (a, b, c) = (get("a"), get("b"), get("c"));
                    let d = 1.0 - a - b - c;
                    radial(hugin, [b / d, 0.0, 0.0], [c / d, a / d])
                }
                Some("poly3") => {
                    let k1 = get("k1");
                    radial(hugin, [k1 / (1.0 - k1), 0.0, 0.0], [0.0; 2])
                }
                Some("poly5") => radial(hugin, [get("k1"), get("k2"), 0.0], [0.0; 2]),
                _ => continue,
            };
            entries.push(Entry {
                distortion: Some(model),
                ..entry(focal)
            });
        }
        for tag in tags(block, "tca") {
            let Some(focal) = attr_f(tag, "focal") else {
                continue;
            };
            let get = |n: &str, default: f32| attr_f(tag, n).unwrap_or(default);
            let chromatic = match attr(tag, "model").as_deref() {
                Some("linear") => Chromatic {
                    red: radial(hugin, [0.0; 3], [0.0; 2]),
                    red_scale: get("kr", 1.0),
                    blue: radial(hugin, [0.0; 3], [0.0; 2]),
                    blue_scale: get("kb", 1.0),
                },
                Some("poly3") => {
                    let (vr, vb) = (get("vr", 1.0), get("vb", 1.0));
                    Chromatic {
                        red: radial(
                            hugin,
                            [get("br", 0.0) / vr, 0.0, 0.0],
                            [get("cr", 0.0) / vr, 0.0],
                        ),
                        red_scale: vr,
                        blue: radial(
                            hugin,
                            [get("bb", 0.0) / vb, 0.0, 0.0],
                            [get("cb", 0.0) / vb, 0.0],
                        ),
                        blue_scale: vb,
                    }
                }
                _ => continue,
            };
            entries.push(Entry {
                chromatic: Some(chromatic),
                ..entry(focal)
            });
        }
        for tag in tags(block, "vignetting") {
            let (Some(focal), Some(aperture)) = (attr_f(tag, "focal"), attr_f(tag, "aperture"))
            else {
                continue;
            };
            if attr(tag, "model").as_deref() != Some("pa") {
                continue;
            }
            let get = |n: &str| attr_f(tag, n).unwrap_or(0.0);
            entries.push(Entry {
                // APEX, like Adobe's.
                aperture: 2.0 * aperture.max(0.5).log2(),
                // Meters; lensfun's "1000" is infinity.
                focus: attr_f(tag, "distance").unwrap_or(f32::INFINITY),
                vignette: Some(radial(corner, [get("k1"), get("k2"), get("k3")], [0.0; 2])),
                ..entry(focal)
            });
        }
        if entries.is_empty() {
            continue;
        }
        let mut keys = Vec::new();
        for n in &names {
            let key = normalize(n);
            if let Some(bare) = key
                .strip_prefix(maker.as_str())
                .filter(|b| !b.is_empty() && !maker.is_empty())
            {
                keys.push(bare.to_owned());
            }
            keys.push(key);
        }
        lenses.push(Lens {
            keys,
            profile: LensProfile {
                name: format!("{display} (lensfun)"),
                entries,
                centered: true,
            },
        });
    }
    lenses
}

/// The folder whose lensfun database is used, if any.
pub fn lensfun_database() -> Option<PathBuf> {
    database_files(&default_lensfun_dirs())
        .first()
        .and_then(|f| f.parent())
        .map(Path::to_owned)
}

fn database_files(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "xml"))
            .collect();
        found.sort();
        if !found.is_empty() {
            // The first folder with a database wins (an update over an install).
            files = found;
            break;
        }
    }
    files
}

/// Normalized lens name → profile, over the database files.
fn load(files: &[PathBuf]) -> HashMap<String, Arc<LensProfile>> {
    let mut map: HashMap<String, Arc<LensProfile>> = HashMap::new();
    for f in files {
        let Ok(xml) = std::fs::read_to_string(f) else {
            continue;
        };
        for lens in parse(&xml) {
            let profile = Arc::new(lens.profile);
            for key in lens.keys {
                // Several entries for one name (mount variants): keep the fullest.
                let keep = map
                    .get(&key)
                    .is_none_or(|old| old.entries.len() < profile.entries.len());
                if keep {
                    map.insert(key, profile.clone());
                }
            }
        }
    }
    map
}

/// lensfun's profile for an EXIF lens name, if a database is installed.
pub(super) fn find(lens: &str) -> Option<Arc<LensProfile>> {
    static DB: OnceLock<HashMap<String, Arc<LensProfile>>> = OnceLock::new();
    let db = DB.get_or_init(|| load(&database_files(&default_lensfun_dirs())));
    db.get(&normalize(lens)).cloned()
}

/// A database folder's files (for tests and tools).
#[allow(dead_code)]
pub(super) fn find_in(dir: &Path, lens: &str) -> Option<Arc<LensProfile>> {
    load(&database_files(&[dir.to_owned()]))
        .get(&normalize(lens))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::super::{LensModel, SceneImage};
    use super::*;
    use crate::develop::CameraColor;

    const DB: &str = r#"<lensdatabase version="2">
    <camera><maker>Canon</maker><model>Canon EOS 5D</model><cropfactor>1</cropfactor></camera>
    <lens>
        <maker>Canon</maker>
        <model>Canon EF 24mm f/2.8</model>
        <mount>Canon EF</mount>
        <cropfactor>1</cropfactor>
        <!-- <type>fisheye</type> commented out -->
        <calibration>
            <distortion model="ptlens" focal="24" a="0.017412" b="-0.039315" c="0"/>
            <tca model="poly3" focal="24" vr="1.0004" vb="0.9997" br="-0.0001"/>
            <vignetting model="pa" focal="24" aperture="2.8" distance="1000" k1="-1.9042" k2="1.8775" k3="-0.7656"/>
            <vignetting model="pa" focal="24" aperture="8" distance="1000" k1="-0.5534" k2="0.0775" k3="0.0466"/>
        </calibration>
    </lens>
    </lensdatabase>"#;

    #[test]
    fn reads_lensfun_calibrations_by_exif_name() {
        let lenses = parse(DB);
        assert_eq!(lenses.len(), 1, "cameras aren't lenses");
        let lens = &lenses[0];
        assert!(
            lens.keys.contains(&normalize("EF24mm f/2.8")),
            "{:?}",
            lens.keys
        );
        let m = lens.profile.model(24.0, Some(2.8));
        assert!(m.centered);
        assert_eq!(m.profile_format, 1.0);
        let d = m.distortion.unwrap();
        let dd = 1.0 - 0.017412 + 0.039315;
        assert!(
            (d.k[0] - (-0.039315 / dd)).abs() < 1e-6 && (d.odd[1] - 0.017412 / dd).abs() < 1e-6
        );
        // Half the short side of a 3:2 frame, in diagonals.
        assert!((d.fx - 0.5 / 1.5f32.hypot(1.0)).abs() < 1e-6);
        assert_eq!(m.vignette.unwrap().k[0], -1.9042, "f/2.8's");
        assert_eq!(
            lens.profile.model(24.0, Some(8.0)).vignette.unwrap().k[0],
            -0.5534
        );
        let c = m.chromatic.unwrap();
        assert_eq!((c.red_scale, c.blue_scale), (1.0004, 0.9997));
    }

    /// A full-frame lensfun calibration on its own frame: the corner, at r = 1 of the
    /// `pa` model, is lifted by exactly 1 / (1 + k1 + k2 + k3); on an APS-C photo the
    /// corner is nearer the middle and lifted less.
    #[test]
    fn lensfun_vignetting_reaches_the_corner() {
        let lens = &parse(DB)[0];
        let mut m: LensModel = lens.profile.model(24.0, Some(2.8));
        m.distortion = None;
        m.chromatic = None;
        let (w, h) = (300usize, 200usize);
        let scene = SceneImage {
            width: w,
            height: h,
            pixels: vec![[0.5; 3]; w * h],
            color: CameraColor::srgb(),
            orientation: 1,
        };
        let falloff: f32 = 1.0 - 1.9042 + 1.8775 - 0.7656;
        // The corner pixel's center is a hair inside the corner.
        let corner = m.correct(&scene).pixels[0][0];
        assert!(
            (corner - 0.5 / falloff).abs() < 0.5 / falloff * 0.05,
            "{corner} vs {}",
            0.5 / falloff
        );
        let aps = m.for_photo(Some(1.6)).correct(&scene).pixels[0][0];
        assert!(aps < corner * 0.8 && aps > 0.55, "{aps}");
        // The middle is untouched.
        let mid = m.correct(&scene).pixels[100 * w + 150][0];
        assert!((mid - 0.5).abs() < 0.01, "{mid}");
    }

    /// Barrel distortion from `ptlens`: a straight line near the frame's edge, curved
    /// by the lens model, comes out straight.
    #[test]
    fn lensfun_distortion_straightens_lines() {
        let lens = &parse(DB)[0];
        let mut m = lens.profile.model(24.0, None);
        m.vignette = None;
        m.chromatic = None;
        // Exaggerate it so the bend is several pixels.
        let mut d = m.distortion.unwrap();
        d.k[0] *= 4.0;
        d.odd[1] *= 4.0;
        m.distortion = Some(d);
        let (w, h) = (600usize, 400usize);
        let long = 600.0f32;
        let fixed = m.on_photo(w as f32, h as f32);
        let fd = fixed.distortion.unwrap();
        // A horizontal line y = 60 in the undistorted scene, drawn where the lens puts
        // it: for each column, its captured row.
        let captured_row = |x: f32| fixed.source(&fd, x, 60.0, long).1;
        let bend = (captured_row(300.0) - captured_row(5.0)).abs();
        assert!(bend > 2.0, "the lens bends it: {bend}");
        // Each captured pixel shows the scene point the lens maps there (inverted
        // numerically): on the line or not.
        let pixels = (0..w * h)
            .map(|i| {
                let (x, y) = ((i % w) as f32 + 0.5, (i / w) as f32 + 0.5);
                let (mut ux, mut uy) = (x, y);
                for _ in 0..30 {
                    let (sx, sy) = fixed.source(&fd, ux, uy, long);
                    ux += x - sx;
                    uy += y - sy;
                }
                let v = (1.5 - (uy - 60.0).abs()).clamp(0.0, 1.0);
                [v; 3]
            })
            .collect();
        let scene = SceneImage {
            width: w,
            height: h,
            pixels,
            color: CameraColor::srgb(),
            orientation: 1,
        };
        let out = m.correct(&scene);
        // The line's row (weighted) in each column: constant after correction.
        let row_at = |x: usize| {
            let (mut sum, mut weight) = (0.0f32, 0.0f32);
            for y in 0..h {
                let v = out.pixels[y * w + x][0];
                sum += v * y as f32;
                weight += v;
            }
            sum / weight.max(1e-6)
        };
        let (edge, mid) = (row_at(40), row_at(300));
        assert!((edge - mid).abs() < 1.0, "straight: {edge} vs {mid}");
    }

    /// Where lensfun's database is installed: the Canon EF 24mm f/2.8 (which Adobe
    /// hasn't profiled) is found by its EXIF name.
    #[test]
    fn finds_installed_lensfun_lenses() {
        let files = database_files(&default_lensfun_dirs());
        if files.is_empty() {
            eprintln!("no lensfun database installed: skipping");
            return;
        }
        let db = load(&files);
        let p = db.get(&normalize("EF24mm f/2.8")).expect("EF 24mm f/2.8");
        let m = p.model(24.0, Some(4.0));
        assert!(m.distortion.is_some() && m.vignette.is_some(), "{}", p.name);
    }
}
