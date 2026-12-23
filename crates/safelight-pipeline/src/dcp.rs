//! Camera profiles: DNG Camera Profiles (`.dcp`) and the same tags embedded in DNGs.
//!
//! A profile describes a camera's color more richly than a single matrix:
//! - forward matrices (white-balanced camera RGB → XYZ D50) for two calibration
//!   illuminants, interpolated by the scene's color temperature;
//! - a hue/saturation map (3D table over hue, saturation and value of linear ProPhoto
//!   RGB) for each illuminant, also interpolated;
//! - a look table, applied after it.
//!
//! The math follows the DNG specification and the DNG SDK's reference code
//! (`RefBaselineHueSatMap`), except that values above 1 aren't clipped: Safelight works
//! scene-linear and maps highlights later. Profile tone curves aren't used; Safelight's
//! own tone curve applies to every profile.

use std::sync::Arc;

use crate::color::{self, Mat3};

/// One entry of a hue/sat table: hue shift (degrees), saturation scale, value scale.
pub type HsvEntry = [f32; 3];

/// A hue/sat or look table.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HsvTable {
    pub hue_divisions: usize,
    pub sat_divisions: usize,
    pub val_divisions: usize,
    /// `[val][hue][sat]`, as stored.
    pub data: Vec<HsvEntry>,
    /// The value axis (and value scale) is sRGB-encoded (`ProfileLookTableEncoding`
    /// 1), not linear.
    #[serde(default)]
    pub srgb: bool,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Profile {
    pub name: String,
    /// Calibration illuminants' color temperatures (Kelvin) for the `1`/`2` data.
    pub temperature1: f32,
    pub temperature2: f32,
    pub forward1: Option<Mat3>,
    pub forward2: Option<Mat3>,
    pub hue_sat1: Option<HsvTable>,
    pub hue_sat2: Option<HsvTable>,
    pub look: Option<HsvTable>,
    /// The profile's default tone curve (`ProfileToneCurve`): linear-gamma (input,
    /// output) pairs in 0–1. Empty: Camera Raw's default curve.
    #[serde(default)]
    pub tone_curve: Vec<[f32; 2]>,
}

impl Profile {
    /// The profile's tone curve at `x` (linear, 0–1), interpolated linearly; Camera
    /// Raw's default ([`crate::acr3`]) when it has none, as Adobe Standard doesn't.
    pub fn tone(&self, x: f32) -> f32 {
        let c = &self.tone_curve;
        if c.len() < 2 {
            return crate::acr3::acr3(x);
        }
        let x = x.clamp(0.0, 1.0);
        let i = c.partition_point(|p| p[0] < x).clamp(1, c.len() - 1);
        let (a, b) = (c[i - 1], c[i]);
        let t = if b[0] > a[0] {
            (x - a[0]) / (b[0] - a[0])
        } else {
            0.0
        };
        a[1] + (b[1] - a[1]) * t.clamp(0.0, 1.0)
    }
}

/// EXIF LightSource codes → color temperature.
fn illuminant_kelvin(code: u32) -> f32 {
    match code {
        1 | 4 | 9 => 5500.0, // daylight, flash, fine weather
        2 => 4200.0,         // fluorescent
        3 => 2850.0,         // tungsten
        10 => 6500.0,        // cloudy
        11 => 7500.0,        // shade
        12 => 6430.0,        // daylight fluorescent
        13 => 5000.0,        // day white fluorescent
        14 => 4150.0,        // cool white fluorescent
        15 => 3450.0,        // white fluorescent
        16 => 2940.0,        // warm white fluorescent
        17 => 2856.0,        // standard light A
        18 => 4874.0,        // B
        19 => 6774.0,        // C
        20 => 5503.0,        // D55
        21 => 6504.0,        // D65
        22 => 7504.0,        // D75
        23 => 5003.0,        // D50
        24 => 3200.0,        // ISO studio tungsten
        _ => 5000.0,
    }
}

// ---- TIFF / DCP parsing ----------------------------------------------------------

struct Tiff<'a> {
    d: &'a [u8],
    le: bool,
}

impl Tiff<'_> {
    fn u16(&self, o: usize) -> Option<u16> {
        let b = self.d.get(o..o + 2)?;
        Some(if self.le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    }
    fn u32(&self, o: usize) -> Option<u32> {
        let b = self.d.get(o..o + 4)?;
        let a = [b[0], b[1], b[2], b[3]];
        Some(if self.le {
            u32::from_le_bytes(a)
        } else {
            u32::from_be_bytes(a)
        })
    }
}

/// A tag's values as numbers (or text for ASCII).
#[derive(Debug, Clone)]
enum TagValue {
    Nums(Vec<f64>),
    Text(String),
}

fn read_tags(bytes: &[u8]) -> Option<Vec<(u16, TagValue)>> {
    let le = match bytes.get(0..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let t = Tiff { d: bytes, le };
    let magic = t.u16(2)?;
    // 42: TIFF/DNG; 0x4352 ("CR"): DCP.
    if !matches!(magic, 42 | 0x4352) {
        return None;
    }
    let ifd = t.u32(4)? as usize;
    let count = t.u16(ifd)? as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let e = ifd + 2 + i * 12;
        let (tag, kind, n) = (t.u16(e)?, t.u16(e + 2)?, t.u32(e + 4)? as usize);
        let size = match kind {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 => 4,
            5 | 10 | 12 => 8,
            _ => continue,
        };
        let total = size * n;
        let at = if total <= 4 {
            e + 8
        } else {
            t.u32(e + 8)? as usize
        };
        if at.checked_add(total).is_none_or(|end| end > bytes.len()) {
            continue;
        }
        let value = match kind {
            2 => TagValue::Text(
                String::from_utf8_lossy(&bytes[at..at + n])
                    .trim_end_matches('\0')
                    .to_owned(),
            ),
            _ => TagValue::Nums(
                (0..n)
                    .filter_map(|k| {
                        let o = at + k * size;
                        Some(match kind {
                            1 | 7 => bytes[o] as f64,
                            6 => bytes[o] as i8 as f64,
                            3 => t.u16(o)? as f64,
                            8 => t.u16(o)? as i16 as f64,
                            4 => t.u32(o)? as f64,
                            9 => t.u32(o)? as i32 as f64,
                            11 => f32::from_bits(t.u32(o)?) as f64,
                            5 => t.u32(o)? as f64 / t.u32(o + 4)?.max(1) as f64,
                            10 => {
                                let den = t.u32(o + 4)? as i32;
                                t.u32(o)? as i32 as f64 / if den == 0 { 1.0 } else { den as f64 }
                            }
                            12 => {
                                let a: [u8; 8] = bytes.get(o..o + 8)?.try_into().ok()?;
                                if le {
                                    f64::from_le_bytes(a)
                                } else {
                                    f64::from_be_bytes(a)
                                }
                            }
                            _ => return None,
                        })
                    })
                    .collect(),
            ),
        };
        out.push((tag, value));
    }
    Some(out)
}

impl Profile {
    /// From a `.dcp` file, or a DNG's first IFD (where embedded profiles live).
    /// `None` without a usable forward matrix.
    pub fn parse(bytes: &[u8]) -> Option<Profile> {
        let tags = read_tags(bytes)?;
        let nums = |id: u16| {
            tags.iter().find_map(|(t, v)| match v {
                TagValue::Nums(n) if *t == id => Some(n.clone()),
                _ => None,
            })
        };
        let text = |id: u16| {
            tags.iter().find_map(|(t, v)| match v {
                TagValue::Text(s) if *t == id => Some(s.clone()),
                _ => None,
            })
        };
        let mat = |id: u16| {
            let n = nums(id)?;
            (n.len() == 9).then(|| {
                [
                    [n[0] as f32, n[1] as f32, n[2] as f32],
                    [n[3] as f32, n[4] as f32, n[5] as f32],
                    [n[6] as f32, n[7] as f32, n[8] as f32],
                ]
            })
        };
        // ProfileHueSatMapEncoding / ProfileLookTableEncoding: 1 = sRGB.
        let srgb = |id: u16| nums(id).and_then(|n| n.first().copied()) == Some(1.0);
        let table = |dims: u16, data: u16, encoding: u16| {
            let d = nums(dims)?;
            let v = nums(data)?;
            let (h, s, l) = (
                *d.first()? as usize,
                *d.get(1)? as usize,
                d.get(2).copied().unwrap_or(1.0).max(1.0) as usize,
            );
            (h >= 1 && s >= 2 && v.len() == h * s * l * 3).then(|| HsvTable {
                hue_divisions: h,
                sat_divisions: s,
                val_divisions: l,
                data: v
                    .chunks_exact(3)
                    .map(|c| [c[0] as f32, c[1] as f32, c[2] as f32])
                    .collect(),
                srgb: srgb(encoding),
            })
        };
        let illum = |id: u16| nums(id).and_then(|n| n.first().copied()).map(|c| c as u32);
        let profile = Profile {
            name: text(50936).unwrap_or_else(|| "Camera profile".to_owned()),
            temperature1: illuminant_kelvin(illum(50778).unwrap_or(17)),
            temperature2: illuminant_kelvin(illum(50779).unwrap_or(21)),
            forward1: mat(50964),
            forward2: mat(50965),
            hue_sat1: table(50937, 50938, 51107),
            hue_sat2: table(50937, 50939, 51107),
            look: table(50981, 50982, 51108),
            tone_curve: nums(50940)
                .map(|n| {
                    n.chunks_exact(2)
                        .map(|p| [p[0] as f32, p[1] as f32])
                        .collect()
                })
                .unwrap_or_default(),
        };
        (profile.forward1.is_some() || profile.forward2.is_some()).then_some(profile)
    }

    /// Weight of the `1` data at scene color temperature `kelvin` (interpolated in
    /// inverse temperature, as the DNG spec says).
    pub fn weight1(&self, kelvin: f32) -> f32 {
        let (t1, t2) = (self.temperature1, self.temperature2);
        if (t1 - t2).abs() < 1.0 {
            return 1.0;
        }
        let (lo, hi, lo_is_1) = if t1 < t2 {
            (t1, t2, true)
        } else {
            (t2, t1, false)
        };
        let w_lo = if kelvin <= lo {
            1.0
        } else if kelvin >= hi {
            0.0
        } else {
            (1.0 / kelvin - 1.0 / hi) / (1.0 / lo - 1.0 / hi)
        };
        if lo_is_1 { w_lo } else { 1.0 - w_lo }
    }

    /// Everything a render needs at this scene temperature.
    pub fn at(&self, kelvin: f32) -> ProfilePlan {
        let g = self.weight1(kelvin);
        let forward = match (self.forward1, self.forward2) {
            (Some(a), Some(b)) => mix_mat(&a, &b, g),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => color::IDENTITY,
        };
        let hue_sat = match (&self.hue_sat1, &self.hue_sat2) {
            (Some(a), Some(b)) if a.data.len() == b.data.len() => Some(HsvTable {
                data: a
                    .data
                    .iter()
                    .zip(&b.data)
                    .map(|(x, y)| {
                        [
                            x[0] * g + y[0] * (1.0 - g),
                            x[1] * g + y[1] * (1.0 - g),
                            x[2] * g + y[2] * (1.0 - g),
                        ]
                    })
                    .collect(),
                ..a.clone()
            }),
            (Some(a), _) | (None, Some(a)) => Some(a.clone()),
            (None, None) => None,
        };
        ProfilePlan {
            // White-balanced camera RGB → XYZ D50 → linear ProPhoto.
            cam_to_prophoto: color::mul(
                &color::invert(&PROPHOTO_TO_XYZ_D50).expect("invertible"),
                &forward,
            ),
            hue_sat: hue_sat.map(Arc::new),
            look: self.look.clone().map(Arc::new),
            preset_look: None,
        }
    }
}

fn mix_mat(a: &Mat3, b: &Mat3, g: f32) -> Mat3 {
    let mut m = [[0.0; 3]; 3];
    for (i, row) in m.iter_mut().enumerate() {
        for (j, cell) in row.iter_mut().enumerate() {
            *cell = a[i][j] * g + b[i][j] * (1.0 - g);
        }
    }
    m
}

/// Linear ProPhoto (ROMM) RGB → XYZ, D50.
pub const PROPHOTO_TO_XYZ_D50: Mat3 = [
    [0.797_674_9, 0.135_191_7, 0.031_353_4],
    [0.288_040_2, 0.711_874_1, 0.000_085_7],
    [0.0, 0.0, 0.825_21],
];

/// Bradford chromatic adaptation, D50 → D65.
pub const BRADFORD_D50_TO_D65: Mat3 = [
    [0.955_576_6, -0.023_039_3, 0.063_163_6],
    [-0.028_289_5, 1.009_941_6, 0.021_007_7],
    [0.012_298_2, -0.020_483_0, 1.329_909_8],
];

/// Linear ProPhoto → linear Rec.2020 (Safelight's working space, D65).
pub fn prophoto_to_rec2020() -> Mat3 {
    color::mul(
        &color::invert(&color::REC2020_TO_XYZ).expect("invertible"),
        &color::mul(&BRADFORD_D50_TO_D65, &PROPHOTO_TO_XYZ_D50),
    )
}

/// A profile resolved for one render.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfilePlan {
    pub cam_to_prophoto: Mat3,
    pub hue_sat: Option<Arc<HsvTable>>,
    pub look: Option<Arc<HsvTable>>,
    /// A profile look's table ([`crate::look::Look`]), after the profile's own.
    pub preset_look: Option<Arc<HsvTable>>,
}

/// RGB → HSV with hue in [0, 6) (the DNG SDK's convention).
#[inline]
pub fn rgb_to_hsv(c: [f32; 3]) -> [f32; 3] {
    let (r, g, b) = (c[0], c[1], c[2]);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let gap = max - min;
    if gap <= 0.0 || max <= 0.0 {
        return [0.0, 0.0, max];
    }
    let mut h = if r == max {
        (g - b) / gap
    } else if g == max {
        2.0 + (b - r) / gap
    } else {
        4.0 + (r - g) / gap
    };
    if h < 0.0 {
        h += 6.0;
    }
    [h, gap / max, max]
}

#[inline]
pub fn hsv_to_rgb(hsv: [f32; 3]) -> [f32; 3] {
    let [h, s, v] = hsv;
    if s <= 0.0 {
        return [v, v, v];
    }
    let h = h.rem_euclid(6.0);
    let i = (h as i32).min(5);
    let f = h - i as f32;
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    match i {
        0 => [v, t, p],
        1 => [q, v, p],
        2 => [p, v, t],
        3 => [p, q, v],
        4 => [t, p, v],
        _ => [v, p, q],
    }
}

impl HsvTable {
    #[inline]
    fn entry(&self, v: usize, h: usize, s: usize) -> HsvEntry {
        self.data[(v * self.hue_divisions + h) * self.sat_divisions + s]
    }

    /// Apply to one linear ProPhoto color (`RefBaselineHueSatMap`, trilinear; values
    /// above 1 keep their scale instead of clipping).
    #[inline]
    pub fn apply(&self, rgb: [f32; 3]) -> [f32; 3] {
        let [h, s, v] = rgb_to_hsv(rgb.map(|c| c.max(0.0)));
        let hue_scale = if self.hue_divisions < 2 {
            0.0
        } else {
            self.hue_divisions as f32 / 6.0
        };
        let h_scaled = h * hue_scale;
        let s_scaled = s * (self.sat_divisions - 1) as f32;
        let mut h0 = h_scaled as usize;
        let s0 = (s_scaled as usize).min(self.sat_divisions - 2);
        let mut h1 = h0 + 1;
        if h0 >= self.hue_divisions - 1 {
            h0 = self.hue_divisions - 1;
            h1 = 0;
        }
        let hf = h_scaled - h0 as f32;
        let sf = s_scaled - s0 as f32;
        // sRGB-encoded tables index and scale value encoded (as the DNG SDK does,
        // within 0–1; above, the scale at 1 carries on).
        let v_index = if self.srgb {
            color::srgb_encode(v.min(1.0))
        } else {
            v.min(1.0)
        };
        let (v0, v1, vf) = if self.val_divisions < 2 {
            (0, 0, 0.0)
        } else {
            let v_scaled = v_index * (self.val_divisions - 1) as f32;
            let v0 = (v_scaled as usize).min(self.val_divisions - 2);
            (v0, v0 + 1, v_scaled - v0 as f32)
        };
        let lerp = |a: HsvEntry, b: HsvEntry, t: f32| {
            [
                a[0] + (b[0] - a[0]) * t,
                a[1] + (b[1] - a[1]) * t,
                a[2] + (b[2] - a[2]) * t,
            ]
        };
        let bilinear = |vi: usize| {
            let lo = lerp(self.entry(vi, h0, s0), self.entry(vi, h1, s0), hf);
            let hi = lerp(self.entry(vi, h0, s0 + 1), self.entry(vi, h1, s0 + 1), hf);
            lerp(lo, hi, sf)
        };
        let e = if v1 == v0 {
            bilinear(v0)
        } else {
            lerp(bilinear(v0), bilinear(v1), vf)
        };
        let h = h + e[0] * (6.0 / 360.0);
        let s = (s * e[1]).min(1.0);
        let v = if !self.srgb {
            v * e[2]
        } else if v <= 1.0 {
            color::srgb_decode((v_index * e[2]).clamp(0.0, 1.0))
        } else {
            v * color::srgb_decode(e[2].min(1.0))
        };
        hsv_to_rgb([h, s, v])
    }
}

impl ProfilePlan {
    /// White-balanced camera RGB → linear ProPhoto with the profile's color applied.
    #[inline]
    pub fn apply(&self, balanced: [f32; 3]) -> [f32; 3] {
        let mut pp = color::apply(&self.cam_to_prophoto, balanced);
        if let Some(t) = &self.hue_sat {
            pp = t.apply(pp);
        }
        if let Some(t) = &self.look {
            pp = t.apply(pp);
        }
        if let Some(t) = &self.preset_look {
            pp = t.apply(pp);
        }
        pp
    }
}

/// Adobe's profile for a camera, from a directory of `.dcp` files named like
/// `Canon EOS R5 Adobe Standard.dcp` (Adobe's own install, or wherever the user keeps
/// them). Safelight can't ship Adobe's profiles, but can use the ones installed.
pub fn find_dcp(dirs: &[std::path::PathBuf], make: &str, model: &str) -> Option<Profile> {
    let (make, model) = (make.trim(), model.trim());
    let full = if make.is_empty() || model.to_lowercase().starts_with(&make.to_lowercase()) {
        model.to_owned()
    } else {
        format!("{make} {model}")
    };
    // Canon names some bodies differently in EXIF than Adobe does.
    let mut names = vec![format!("{full} Adobe Standard.dcp")];
    if let Some(alias) = canon_alias(&full) {
        names.push(format!("{alias} Adobe Standard.dcp"));
    }
    for dir in dirs {
        for name in &names {
            if let Ok(bytes) = std::fs::read(dir.join(name))
                && let Some(p) = Profile::parse(&bytes)
            {
                return Some(p);
            }
        }
    }
    None
}

/// Canon's US model names → the international names Adobe's profiles use.
fn canon_alias(model: &str) -> Option<&'static str> {
    Some(match model.to_lowercase().as_str() {
        "canon eos rebel t5i" => "Canon EOS 700D",
        "canon eos rebel t6i" => "Canon EOS 750D",
        "canon eos rebel t7i" => "Canon EOS 800D",
        "canon eos rebel t6" => "Canon EOS 1300D",
        "canon eos rebel t7" => "Canon EOS 2000D",
        "canon eos rebel sl2" => "Canon EOS 200D",
        "canon eos rebel sl3" => "Canon EOS 250D",
        "canon eos rebel t3i" => "Canon EOS 600D",
        "canon eos rebel t4i" => "Canon EOS 650D",
        _ => return None,
    })
}

/// Where Adobe installs camera profiles (macOS and Windows), plus `SAFELIGHT_DCP_DIR`.
pub fn default_dcp_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(d) = std::env::var("SAFELIGHT_DCP_DIR") {
        dirs.push(d.into());
    }
    dirs.push("/Library/Application Support/Adobe/CameraRaw/CameraProfiles/Adobe Standard".into());
    dirs.push(r"C:\ProgramData\Adobe\CameraRaw\CameraProfiles\Adobe Standard".into());
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsv_round_trips() {
        for c in [
            [0.2, 0.5, 0.9],
            [0.9, 0.1, 0.1],
            [0.3, 0.3, 0.3],
            [0.0, 0.7, 0.2],
        ] {
            let back = hsv_to_rgb(rgb_to_hsv(c));
            for k in 0..3 {
                assert!((back[k] - c[k]).abs() < 1e-5, "{c:?} → {back:?}");
            }
        }
    }

    fn identity_table(h: usize, s: usize, v: usize) -> HsvTable {
        HsvTable {
            hue_divisions: h,
            sat_divisions: s,
            val_divisions: v,
            data: vec![[0.0, 1.0, 1.0]; h * s * v],
            srgb: false,
        }
    }

    #[test]
    fn identity_tables_change_nothing_and_shifts_shift() {
        let t = identity_table(6, 4, 1);
        let c = [0.4, 0.2, 0.1];
        let out = t.apply(c);
        for k in 0..3 {
            assert!((out[k] - c[k]).abs() < 1e-5);
        }
        // A +60° hue shift everywhere turns red into yellow.
        let mut shift = identity_table(6, 4, 1);
        shift.data.iter_mut().for_each(|e| e[0] = 60.0);
        let y = shift.apply([1.0, 0.0, 0.0]);
        assert!(
            (y[0] - 1.0).abs() < 1e-4 && (y[1] - 1.0).abs() < 1e-4 && y[2].abs() < 1e-4,
            "{y:?}"
        );
        // Values above 1 keep their scale.
        let bright = t.apply([2.0, 1.0, 0.5]);
        assert!((bright[0] - 2.0).abs() < 1e-4);
        // 3D tables interpolate in value too.
        let t3 = identity_table(6, 4, 4);
        assert!((t3.apply(c)[0] - c[0]).abs() < 1e-5);
    }

    #[test]
    fn temperature_weights_interpolate_in_mireds() {
        let p = Profile {
            name: String::new(),
            temperature1: 2856.0,
            temperature2: 6504.0,
            forward1: Some(color::IDENTITY),
            forward2: None,
            hue_sat1: None,
            hue_sat2: None,
            look: None,
            tone_curve: Vec::new(),
        };
        assert_eq!(p.weight1(2000.0), 1.0);
        assert_eq!(p.weight1(9000.0), 0.0);
        let mid = p.weight1(4000.0);
        assert!(mid > 0.4 && mid < 0.6, "{mid}");
    }

    #[test]
    fn parses_real_profiles_when_available() {
        // EXIF says "Canon EOS Rebel T5i"; Adobe calls it the 700D.
        assert_eq!(canon_alias("Canon EOS Rebel T5i"), Some("Canon EOS 700D"));
        let Some(p) = find_dcp(&default_dcp_dirs(), "Canon", "Canon EOS R5") else {
            eprintln!("no Adobe profiles installed; skipping");
            return;
        };
        assert!(p.forward1.is_some() && p.forward2.is_some());
        let hs = p.hue_sat1.as_ref().unwrap();
        assert_eq!(
            (hs.hue_divisions, hs.sat_divisions, hs.val_divisions),
            (90, 30, 1)
        );
        assert_eq!(p.look.as_ref().unwrap().val_divisions, 16);
        // The forward matrix maps camera white to D50 white, i.e. ProPhoto (1, 1, 1).
        let plan = p.at(5000.0);
        let w = color::apply(&plan.cam_to_prophoto, [1.0, 1.0, 1.0]);
        assert!(w.iter().all(|c| (c - 1.0).abs() < 0.01), "{w:?}");
    }
}
