//! Profile looks installed with Adobe Camera Raw / Lightroom: the "Adobe Raw" profiles
//! (Adobe Color, Portrait, Landscape, Neutral, Vivid, Monochrome), read from their XMP
//! files. Each is Adobe Standard plus a look table, a tone curve and a few slider
//! offsets (see [`safelight_pipeline::look`]). Creative profiles (Artistic, Vintage,
//! Modern, B&W...) add a 3D RGB table.
//!
//! The look table is stored as `crs:Table_<hash>`: the DNG SDK's "big table" text
//! encoding (base 85, least significant digit first, in an XML-safe alphabet) of a
//! little-endian length and a zlib stream. Inside: a little-endian header (type,
//! version, hue/sat/value divisions), the entries (hue shift °, saturation scale,
//! value scale as f32, ordered value → hue → saturation, like a DCP look table), and
//! the value encoding (0 = linear). An RGB table (`crs:RGBTable`) is the same text
//! encoding of a `dng_rgb_table` stream: type 1, version 1, dimensions, divisions,
//! then per entry three u16 offsets from the identity, then primaries, encoding,
//! gamut handling (u32) and the min/max amount (f64).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use safelight_pipeline::dcp::HsvTable;
use safelight_pipeline::look::{Look, RgbTable};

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

/// Settings a look can carry that Safelight can't render: the AI-made tables and
/// gain maps of Adaptive profiles.
pub const UNSUPPORTED: [&str; 2] = ["RGBTables", "ProfileGainTableMap"];

/// A look's name, if it's one Safelight can render: a look on Adobe Standard (for any
/// camera) with a look table or an RGB table, and nothing in [`UNSUPPORTED`].
fn usable(xml: &str) -> Option<String> {
    (attr(xml, "PresetType")? == "Look"
        && attr(xml, "CameraProfile").is_none_or(|p| p == "Adobe Standard")
        && attr(xml, "CameraModelRestriction").is_none_or(|c| c.is_empty())
        && (attr(xml, "LookTable").is_some() || attr(xml, "RGBTable").is_some())
        && UNSUPPORTED.iter().all(|k| attr(xml, k).is_none()))
    .then(|| alt_text(xml, "Name"))
    .flatten()
}

/// The installed looks, found once.
fn installed() -> &'static [(String, PathBuf)] {
    static FOUND: OnceLock<Vec<(String, PathBuf)>> = OnceLock::new();
    FOUND.get_or_init(|| scan(&look_dirs()))
}

/// Safelight's own adaptive looks, under Adobe's names (so Lightroom edits using
/// Adobe's carry over): tone made for each photo, with Adobe's color table when
/// it's installed.
pub const ADAPTIVE: [&str; 2] = ["Adaptive Color", "Adaptive B&W"];

fn adaptive_look(name: &str) -> Option<Look> {
    if !ADAPTIVE.contains(&name) {
        return None;
    }
    // Adobe's file isn't usable as a whole (its tables are made per photo by an AI
    // model), but its look table is the same kind as any other.
    let table = look_dirs().iter().find_map(|d| {
        let xml = std::fs::read_to_string(d.join("Adaptive").join(format!("{name}.xmp"))).ok()?;
        let hash = attr(&xml, "LookTable")?;
        decode_table(&attr(&xml, &format!("Table_{hash}"))?)
    });
    Some(Look {
        name: name.to_owned(),
        table,
        settings: Box::default(),
        grayscale: name.contains("B&W"),
        rgb_table: None,
        rgb_amount: 0.0,
        adaptive: true,
    })
}

/// The installed looks as (group, name), for the profile menu: the group is the
/// folder Adobe files them in ("Adobe Raw", "B&W", "Modern"...), Adobe Raw first,
/// then Safelight's adaptive looks.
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
    out.extend(ADAPTIVE.map(|n| ("Adaptive".to_owned(), n.to_owned())));
    out.sort_by(|a, b| {
        let rank = |g: &str| match g {
            "Adobe Raw" => 0,
            "Adaptive" => 1,
            _ => 2,
        };
        (rank(&a.0), &a.0, &a.1).cmp(&(rank(&b.0), &b.0, &b.1))
    });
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
    let look = adaptive_look(name)
        .or_else(|| {
            installed()
                .iter()
                .find(|(n, _)| n == name)
                .and_then(|(_, path)| std::fs::read_to_string(path).ok())
                .and_then(|xml| parse(&xml))
        })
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
    let table = match attr(xml, "LookTable") {
        Some(hash) => Some(decode_table(&attr(xml, &format!("Table_{hash}"))?)?),
        None => None,
    };
    let rgb_table = match attr(xml, "RGBTable") {
        Some(hash) => Some(Arc::new(decode_rgb_table(&attr(
            xml,
            &format!("Table_{hash}"),
        )?)?)),
        None => None,
    };
    // The look's own settings, read like a preset.
    let mut settings = crate::lightroom_develop::parse_xmp_preset(xml)
        .map(|p| p.mapped.settings)
        .unwrap_or_default();
    settings.look = None;
    let grayscale = attr(xml, "ConvertToGrayscale").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    if grayscale {
        // `adjust` desaturates; the look's own saturation offset doesn't add to it.
        settings.saturation = 0.0;
        settings.vibrance = 0.0;
    }
    Some(Look {
        name,
        table,
        rgb_amount: attr(xml, "RGBTableAmount")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.0),
        rgb_table,
        settings: Box::new(settings),
        grayscale,
        adaptive: false,
    })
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

/// A big table's text → its (inflated) stream.
fn big_table(text: &str) -> Option<Vec<u8>> {
    let raw = base85(text)?;
    let size = u32::from_le_bytes(raw.get(..4)?.try_into().ok()?) as usize;
    if size > 128 << 20 {
        return None;
    }
    let data = miniz_oxide::inflate::decompress_to_vec_zlib(raw.get(4..)?).ok()?;
    (data.len() == size).then_some(data)
}

/// A 3D RGB table from its `crs:Table_…` text. 1D tables (per-channel curves) become
/// 3D ones.
pub fn decode_rgb_table(text: &str) -> Option<RgbTable> {
    let data = big_table(text)?;
    let mut at = 0usize;
    let mut u32_ = || -> Option<u32> {
        let v = u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?);
        at += 4;
        Some(v)
    };
    if u32_()? != 1 || u32_()? != 1 {
        return None;
    }
    let (dimensions, n) = (u32_()?, u32_()? as usize);
    let entries = match (dimensions, n) {
        (1, 2..=4096) => n,
        (3, 2..=32) => n * n * n,
        _ => return None,
    };
    let nop = |i: usize| ((i * 0xFFFF + (n >> 1)) / (n - 1)) as u16;
    let mut raw = Vec::with_capacity(entries);
    let mut pos = at;
    for e in 0..entries {
        let (ri, gi, bi) = if dimensions == 1 {
            (e, e, e)
        } else {
            (e / (n * n), (e / n) % n, e % n)
        };
        let mut v = [0f32; 3];
        for (k, idx) in [ri, gi, bi].into_iter().enumerate() {
            let d = u16::from_le_bytes(data.get(pos..pos + 2)?.try_into().ok()?);
            pos += 2;
            v[k] = d.wrapping_add(nop(idx)) as f32 / 65535.0;
        }
        raw.push(v);
    }
    let word = |i: usize| -> Option<u32> {
        Some(u32::from_le_bytes(data.get(i..i + 4)?.try_into().ok()?))
    };
    let (primaries, gamma, gamut) = (word(pos)?, word(pos + 4)?, word(pos + 8)?);
    let max = f64::from_le_bytes(data.get(pos + 20..pos + 28)?.try_into().ok()?);
    if primaries > 4 || gamma > 4 || gamut > 1 {
        return None;
    }
    // A 1D table: each channel through its own curve, as a 3D grid.
    let (divisions, samples) = if dimensions == 1 {
        let m = 33usize;
        let curve = |k: usize, x: f32| {
            let p = x * (n - 1) as f32;
            let i = (p as usize).min(n - 2);
            raw[i][k] + (raw[i + 1][k] - raw[i][k]) * (p - i as f32)
        };
        let samples = (0..m * m * m)
            .map(|e| {
                let idx = [e / (m * m), (e / m) % m, e % m];
                [0, 1, 2].map(|k| curve(k, idx[k] as f32 / (m - 1) as f32))
            })
            .collect();
        (m, samples)
    } else {
        (n, raw)
    };
    Some(RgbTable {
        divisions,
        samples,
        primaries: primaries as u8,
        gamma: gamma as u8,
        extend: gamut == 1,
        max_amount: (max as f32).max(1.0),
    })
}

/// A look table from its `crs:Table_…` text.
pub fn decode_table(text: &str) -> Option<HsvTable> {
    let data = big_table(text)?;
    let word = |i: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            data.get(i * 4..i * 4 + 4)?.try_into().ok()?,
        ))
    };
    // Version 1, or 2 (which adds the min/max amount after the encoding).
    if word(0)? != 0 || !(1..=2).contains(&word(1)?) {
        return None;
    }
    let (hue, sat, val) = (word(2)? as usize, word(3)? as usize, word(4)? as usize);
    let entries = hue.checked_mul(sat)?.checked_mul(val)?;
    if hue == 0 || sat < 2 || val == 0 || entries > 1 << 20 {
        return None;
    }
    // Then the value encoding: 0 linear, 1 sRGB.
    let encoding = word(5 + entries * 3)?;
    if encoding > 1 {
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
        srgb: encoding == 1,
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
            srgb: false,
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
        let curves = &look.settings.curves;
        assert_eq!(curves.master.len(), 3);
        assert!((curves.master[1][0] - 22.0 / 255.0).abs() < 1e-6);
        assert!(
            safelight_pipeline::adjust::curve_is_identity(&curves.red),
            "the straight line is no curve"
        );
        assert_eq!(
            (
                look.settings.clarity,
                look.settings.highlights,
                look.settings.shadows
            ),
            (10.0, -12.0, 0.0)
        );
        assert!(!look.grayscale);
        // A creative profile whose RGB table is missing isn't read; corrupt tables
        // aren't either.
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
                assert_eq!(look.settings.curves.master.len(), 7);
            }
            if name == "Adobe Monochrome" {
                assert!(look.grayscale);
            }
        }
    }

    /// Adobe's creative profiles, where installed: every one Safelight offers reads,
    /// with a 3D table.
    #[test]
    fn reads_installed_creative_profiles() {
        let dir = Path::new("/Library/Application Support/Adobe/CameraRaw/Settings/Adobe/Profiles");
        if !dir.join("Artistic").is_dir() {
            eprintln!("creative profiles not installed: skipping");
            return;
        }
        let found = scan(&[dir.to_path_buf()]);
        let mut creative = 0;
        for (name, path) in &found {
            let look = parse(&std::fs::read_to_string(path).unwrap()).expect(name);
            if let Some(t) = &look.rgb_table {
                creative += 1;
                assert_eq!(t.samples.len(), t.divisions.pow(3), "{name}");
                eprintln!(
                    "{name}: {}³ primaries {} gamma {} extend {} amount {} max {}",
                    t.divisions, t.primaries, t.gamma, t.extend, look.rgb_amount, t.max_amount
                );
            }
        }
        assert!(found.iter().any(|(n, _)| n == "Artistic 01"), "{found:?}");
        assert!(creative >= 20, "{creative}");
        // Camera-matching looks for other cameras aren't offered.
        assert!(
            !found
                .iter()
                .any(|(_, p)| p.to_string_lossy().contains("/Camera/"))
        );
    }

    /// Safelight's adaptive looks are always offered and found, under Adobe's names.
    #[test]
    fn adaptive_looks_are_built_in() {
        let names = names();
        for n in ADAPTIVE {
            assert!(
                names.iter().any(|(g, m)| g == "Adaptive" && m == n),
                "{names:?}"
            );
            let look = find(n).expect(n);
            assert!(look.adaptive);
            assert_eq!(look.grayscale, n.contains("B&W"));
        }
    }
}
