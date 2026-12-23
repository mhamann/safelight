//! Profile looks installed with Adobe Camera Raw / Lightroom: the "Adobe Raw" profiles
//! (Adobe Color, Portrait, Landscape, Neutral, Vivid, Monochrome), read from their XMP
//! files. Each is Adobe Standard plus a look table, a tone curve and a few slider
//! offsets (see [`safelight_pipeline::look`]). Creative profiles built on a 3D RGB
//! table aren't supported.
//!
//! The look table is stored as `crs:Table_<hash>`: the DNG SDK's "big table" text
//! encoding (base 85, least significant digit first, in an XML-safe alphabet) of a
//! little-endian length and a zlib stream. Inside: a little-endian header (type,
//! version, hue/sat/value divisions), the entries (hue shift °, saturation scale,
//! value scale as f32, ordered value → hue → saturation, like a DCP look table), and
//! the value encoding (0 = linear).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use safelight_pipeline::adjust::{Curve, Curves};
use safelight_pipeline::dcp::HsvTable;
use safelight_pipeline::look::Look;

use crate::lightroom_develop::{alt_text, unescape};

/// Where Adobe installs profile XMPs (macOS, Windows; the user's own too), plus
/// `SAFELIGHT_LOOK_DIR`.
pub fn look_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(d) = std::env::var("SAFELIGHT_LOOK_DIR") {
        dirs.push(d.into());
    }
    dirs.push("/Library/Application Support/Adobe/CameraRaw/Settings/Adobe/Profiles".into());
    dirs.push(r"C:\ProgramData\Adobe\CameraRaw\Settings\Adobe\Profiles".into());
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(Path::new(&home).join("Library/Application Support/Adobe/CameraRaw/Settings"));
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(Path::new(&appdata).join(r"Adobe\CameraRaw\Settings"));
    }
    dirs
}

/// Usable looks found in `dirs`: name → file (the first found wins).
pub fn scan(dirs: &[PathBuf]) -> Vec<(String, PathBuf)> {
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for dir in dirs {
        let mut files: Vec<PathBuf> = walkdir::WalkDir::new(dir)
            .max_depth(4)
            .into_iter()
            .flatten()
            .map(|e| e.into_path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("xmp")))
            .collect();
        files.sort();
        for path in files {
            if std::fs::metadata(&path).map_or(true, |m| m.len() > 4 << 20) {
                continue;
            }
            let Ok(xml) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Some(name) = usable(&xml)
                && !found.iter().any(|(n, _)| *n == name)
            {
                found.push((name, path));
            }
        }
    }
    found
}

/// Settings a look can carry that Safelight can't render: 3D RGB tables (creative
/// profiles) and the gain maps of Adaptive profiles.
pub const UNSUPPORTED: [&str; 3] = ["RGBTable", "RGBTables", "ProfileGainTableMap"];

/// A look's name, if it's one Safelight can render: a look on Adobe Standard with a
/// look table and nothing in [`UNSUPPORTED`].
fn usable(xml: &str) -> Option<String> {
    (attr(xml, "PresetType")? == "Look"
        && attr(xml, "CameraProfile").is_none_or(|p| p == "Adobe Standard")
        && attr(xml, "LookTable").is_some()
        && UNSUPPORTED.iter().all(|k| attr(xml, k).is_none()))
    .then(|| alt_text(xml, "Name"))
    .flatten()
}

/// The installed looks, found once.
fn installed() -> &'static [(String, PathBuf)] {
    static FOUND: OnceLock<Vec<(String, PathBuf)>> = OnceLock::new();
    FOUND.get_or_init(|| scan(&look_dirs()))
}

/// The installed looks as (group, name), for the profile menu: the group is the
/// folder Adobe files them in ("Adobe Raw", "B&W", "Modern"...), Adobe Raw first.
pub fn names() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = installed()
        .iter()
        .map(|(n, path)| {
            let group = path
                .parent()
                .and_then(|p| p.file_name())
                .map(|g| g.to_string_lossy().into_owned())
                .unwrap_or_default();
            (group, n.clone())
        })
        .collect();
    out.sort_by(|a, b| (a.0 != "Adobe Raw", &a.0, &a.1).cmp(&(b.0 != "Adobe Raw", &b.0, &b.1)));
    out
}

/// An installed look by name (read once, then remembered).
pub fn find(name: &str) -> Option<Arc<Look>> {
    static LOADED: Mutex<Option<HashMap<String, Option<Arc<Look>>>>> = Mutex::new(None);
    let mut loaded = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
    let loaded = loaded.get_or_insert_with(HashMap::new);
    if let Some(l) = loaded.get(name) {
        return l.clone();
    }
    let look = installed()
        .iter()
        .find(|(n, _)| n == name)
        .and_then(|(_, path)| std::fs::read_to_string(path).ok())
        .and_then(|xml| parse(&xml))
        .map(Arc::new);
    if look.is_none() {
        tracing::debug!("look {name:?}: not installed or unreadable");
    }
    loaded.insert(name.to_owned(), look.clone());
    look
}

/// `crs:Key="value"` from the description's attributes.
fn attr(xml: &str, key: &str) -> Option<String> {
    let needle = format!("crs:{key}=\"");
    let start = xml.find(&needle)? + needle.len();
    let end = xml[start..].find('"')? + start;
    Some(unescape(&xml[start..end]))
}

/// A look from its XMP.
pub fn parse(xml: &str) -> Option<Look> {
    let name = usable(xml)?;
    let hash = attr(xml, "LookTable")?;
    let table = decode_table(&attr(xml, &format!("Table_{hash}"))?)?;
    let num = |k: &str| {
        attr(xml, k)
            .and_then(|v| v.trim_start_matches('+').parse::<f32>().ok())
            .unwrap_or(0.0)
    };
    Some(Look {
        name,
        table: Some(table),
        curves: Curves {
            master: curve(xml, "ToneCurvePV2012"),
            red: curve(xml, "ToneCurvePV2012Red"),
            green: curve(xml, "ToneCurvePV2012Green"),
            blue: curve(xml, "ToneCurvePV2012Blue"),
            ..Default::default()
        },
        clarity: num("Clarity2012"),
        highlights: num("Highlights2012"),
        shadows: num("Shadows2012"),
        grayscale: attr(xml, "ConvertToGrayscale").is_some_and(|v| v.eq_ignore_ascii_case("true")),
    })
}

/// `<crs:{tag}><rdf:Seq><rdf:li>x, y</rdf:li>…` (0–255) as a 0–1 curve; none if it's
/// the straight line.
fn curve(xml: &str, tag: &str) -> Curve {
    let Some(start) = xml.find(&format!("<crs:{tag}>")) else {
        return Vec::new();
    };
    let body = &xml[start..];
    let end = body.find(&format!("</crs:{tag}>")).unwrap_or(body.len());
    let points: Curve = body[..end]
        .split("<rdf:li>")
        .skip(1)
        .filter_map(|li| {
            let (x, y) = li.split("</rdf:li>").next()?.split_once(',')?;
            Some([
                x.trim().parse::<f32>().ok()? / 255.0,
                y.trim().parse::<f32>().ok()? / 255.0,
            ])
        })
        .collect();
    if safelight_pipeline::adjust::curve_is_identity(&points) {
        Vec::new()
    } else {
        points
    }
}

const BASE85: &[u8; 85] =
    b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ.-:+=^!/*?`'|()[]{}@%$#";

/// The DNG SDK's base-85 text → bytes (5 characters per 4 bytes, least significant
/// digit first; a short last group carries one character more than its bytes).
fn base85(text: &str) -> Option<Vec<u8>> {
    let mut value = [0u8; 128];
    value.fill(255);
    for (i, &c) in BASE85.iter().enumerate() {
        value[c as usize] = i as u8;
    }
    let chars: Vec<u8> = text.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(chars.len() / 5 * 4 + 4);
    for group in chars.chunks(5) {
        let mut x: u64 = 0;
        for &c in group.iter().rev() {
            let d = *value.get(c as usize)?;
            if d == 255 {
                return None;
            }
            x = x * 85 + d as u64;
        }
        let bytes = (x as u32).to_le_bytes();
        out.extend_from_slice(&bytes[..group.len().saturating_sub(1).min(4)]);
    }
    Some(out)
}

/// A look table from its `crs:Table_…` text.
pub fn decode_table(text: &str) -> Option<HsvTable> {
    let raw = base85(text)?;
    let size = u32::from_le_bytes(raw.get(..4)?.try_into().ok()?) as usize;
    let data = miniz_oxide::inflate::decompress_to_vec_zlib(raw.get(4..)?).ok()?;
    if data.len() != size {
        return None;
    }
    let word = |i: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            data.get(i * 4..i * 4 + 4)?.try_into().ok()?,
        ))
    };
    let (hue, sat, val) = (word(2)? as usize, word(3)? as usize, word(4)? as usize);
    let entries = hue.checked_mul(sat)?.checked_mul(val)?;
    if hue == 0 || sat < 2 || val == 0 || entries > 1 << 20 {
        return None;
    }
    // Then the value encoding; only linear (0) is supported.
    if word(5 + entries * 3)? != 0 {
        return None;
    }
    let f = |i: usize| f32::from_bits(word(5 + i).unwrap_or(0));
    Some(HsvTable {
        hue_divisions: hue,
        sat_divisions: sat,
        val_divisions: val,
        data: (0..entries)
            .map(|e| [f(e * 3), f(e * 3 + 1), f(e * 3 + 2)])
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encode like the DNG SDK, for round trips.
    fn encode(table: &HsvTable) -> String {
        let mut data = Vec::new();
        for v in [
            0u32,
            1,
            table.hue_divisions as u32,
            table.sat_divisions as u32,
            table.val_divisions as u32,
        ] {
            data.extend_from_slice(&v.to_le_bytes());
        }
        for e in &table.data {
            for v in e {
                data.extend_from_slice(&v.to_le_bytes());
            }
        }
        data.extend_from_slice(&0u32.to_le_bytes());
        let mut raw = (data.len() as u32).to_le_bytes().to_vec();
        raw.extend(miniz_oxide::deflate::compress_to_vec_zlib(&data, 6));
        let mut out = String::new();
        for group in raw.chunks(4) {
            let mut b = [0u8; 4];
            b[..group.len()].copy_from_slice(group);
            let mut x = u32::from_le_bytes(b);
            for _ in 0..group.len() + 1 {
                out.push(BASE85[(x % 85) as usize] as char);
                x /= 85;
            }
        }
        out
    }

    fn sample_table() -> HsvTable {
        HsvTable {
            hue_divisions: 6,
            sat_divisions: 3,
            val_divisions: 2,
            data: (0..36)
                .map(|i| {
                    [
                        i as f32 * 0.5 - 3.0,
                        1.0 + i as f32 * 0.01,
                        1.0 - i as f32 * 0.005,
                    ]
                })
                .collect(),
        }
    }

    fn xmp(table: &str, extra: &str) -> String {
        format!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF><rdf:Description rdf:about=""
   crs:PresetType="Look" crs:CameraProfile="Adobe Standard" crs:Clarity2012="+10"
   crs:Highlights2012="-12" crs:ConvertToGrayscale="False" {extra}
   crs:LookTable="ABC" crs:Table_ABC="{table}">
   <crs:Name><rdf:Alt><rdf:li xml:lang="x-default">Test Look</rdf:li></rdf:Alt></crs:Name>
   <crs:ToneCurvePV2012><rdf:Seq><rdf:li>0, 0</rdf:li><rdf:li>22, 16</rdf:li>
    <rdf:li>255, 255</rdf:li></rdf:Seq></crs:ToneCurvePV2012>
   <crs:ToneCurvePV2012Red><rdf:Seq><rdf:li>0, 0</rdf:li><rdf:li>255, 255</rdf:li>
    </rdf:Seq></crs:ToneCurvePV2012Red>
  </rdf:Description></rdf:RDF></x:xmpmeta>"#,
            table = table.replace('&', "&amp;"),
        )
    }

    #[test]
    fn reads_a_look() {
        let t = sample_table();
        let look = parse(&xmp(&encode(&t), "")).expect("parses");
        assert_eq!(look.name, "Test Look");
        assert_eq!(look.table, Some(t));
        assert_eq!(look.curves.master.len(), 3);
        assert!((look.curves.master[1][0] - 22.0 / 255.0).abs() < 1e-6);
        assert!(look.curves.red.is_empty(), "the straight line is no curve");
        assert_eq!(
            (look.clarity, look.highlights, look.shadows),
            (10.0, -12.0, 0.0)
        );
        assert!(!look.grayscale);
        // Creative profiles on a 3D table aren't usable; corrupt tables aren't read.
        assert!(parse(&xmp(&encode(&sample_table()), r#"crs:RGBTable="DEF""#)).is_none());
        // Adaptive profiles neither.
        assert!(
            parse(&xmp(
                &encode(&sample_table()),
                r#"crs:RGBTables="100" crs:ProfileGainTableMap="100""#
            ))
            .is_none()
        );
        assert!(decode_table("not~base85").is_none());
        let mut bad = encode(&sample_table());
        bad.truncate(bad.len() - 7);
        assert!(decode_table(&bad).is_none());
    }

    #[test]
    fn finds_looks_in_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Adobe Raw");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Test.xmp"), xmp(&encode(&sample_table()), "")).unwrap();
        std::fs::write(dir.join("Other.xmp"), "<x:xmpmeta/>").unwrap();
        let found = scan(&[tmp.path().to_path_buf()]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "Test Look");
    }

    /// Adobe's own, where installed: every Adobe Raw profile reads.
    #[test]
    fn reads_installed_adobe_raw_profiles() {
        let dir = Path::new(
            "/Library/Application Support/Adobe/CameraRaw/Settings/Adobe/Profiles/Adobe Raw",
        );
        if !dir.is_dir() {
            eprintln!("Adobe Raw profiles not installed: skipping");
            return;
        }
        let found = scan(&[dir.to_path_buf()]);
        assert!(found.iter().any(|(n, _)| n == "Adobe Color"), "{found:?}");
        for (name, path) in &found {
            let look = parse(&std::fs::read_to_string(path).unwrap()).expect(name);
            let t = look.table.as_ref().unwrap();
            assert_eq!(
                t.data.len(),
                t.hue_divisions * t.sat_divisions * t.val_divisions
            );
            if name == "Adobe Color" {
                assert_eq!(
                    (t.hue_divisions, t.sat_divisions, t.val_divisions),
                    (36, 16, 16)
                );
                assert_eq!(look.curves.master.len(), 7);
            }
            if name == "Adobe Monochrome" {
                assert!(look.grayscale);
            }
        }
    }
}
