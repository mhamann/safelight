//! Minimal ICC v2 display profiles (matrix/TRC), generated from first principles so
//! Safelight's exports are explicitly tagged with the space they're encoded in.

use crate::color::{self, Mat3};

/// D50, the ICC profile connection space white.
const D50: [f64; 3] = [0.9642, 1.0, 0.8249];

/// Bradford chromatic adaptation D65 → D50 (ICC.1 Annex E / Lindbloom).
const BRADFORD_D65_TO_D50: [[f64; 3]; 3] = [
    [1.047_811_2, 0.022_886_6, -0.050_127],
    [0.029_542_4, 0.990_484_5, -0.017_049],
    [-0.009_234_5, 0.015_043_6, 0.752_131_6],
];

fn s15f16(v: f64) -> [u8; 4] {
    ((v * 65536.0).round() as i32).to_be_bytes()
}

fn xyz_tag(xyz: [f64; 3]) -> Vec<u8> {
    let mut t = b"XYZ \0\0\0\0".to_vec();
    for v in xyz {
        t.extend_from_slice(&s15f16(v));
    }
    t
}

fn text_desc(text: &str) -> Vec<u8> {
    let mut t = b"desc\0\0\0\0".to_vec();
    t.extend_from_slice(&((text.len() + 1) as u32).to_be_bytes());
    t.extend_from_slice(text.as_bytes());
    t.push(0);
    t.extend_from_slice(&[0; 4 + 4 + 2 + 1 + 67]); // empty Unicode + ScriptCode parts
    t
}

fn text(text: &str) -> Vec<u8> {
    let mut t = b"text\0\0\0\0".to_vec();
    t.extend_from_slice(text.as_bytes());
    t.push(0);
    t
}

fn curve(points: usize, eotf: impl Fn(f32) -> f32) -> Vec<u8> {
    let mut t = b"curv\0\0\0\0".to_vec();
    t.extend_from_slice(&(points as u32).to_be_bytes());
    for i in 0..points {
        let v = eotf(i as f32 / (points - 1) as f32).clamp(0.0, 1.0);
        t.extend_from_slice(&((v * 65535.0).round() as u16).to_be_bytes());
    }
    t
}

/// Build a display profile for RGB primaries `rgb_to_xyz` (D65 white) with transfer
/// function `eotf` (encoded → linear).
pub fn display_profile(description: &str, rgb_to_xyz: &Mat3, eotf: impl Fn(f32) -> f32) -> Vec<u8> {
    // Colorants adapted to the D50 connection space.
    let adapted: Vec<[f64; 3]> = (0..3)
        .map(|c| {
            let col = [
                rgb_to_xyz[0][c] as f64,
                rgb_to_xyz[1][c] as f64,
                rgb_to_xyz[2][c] as f64,
            ];
            let mut out = [0.0; 3];
            for (i, o) in out.iter_mut().enumerate() {
                *o = (0..3).map(|k| BRADFORD_D65_TO_D50[i][k] * col[k]).sum();
            }
            out
        })
        .collect();
    let trc = curve(1024, eotf);
    // (signature, data); identical TRC data is stored once and shared by r/g/bTRC.
    let tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
        (b"desc", text_desc(description)),
        (b"cprt", text("No copyright, use freely")),
        (b"wtpt", xyz_tag(D50)),
        (b"rXYZ", xyz_tag(adapted[0])),
        (b"gXYZ", xyz_tag(adapted[1])),
        (b"bXYZ", xyz_tag(adapted[2])),
        (b"rTRC", trc),
    ];
    let shared: [&[u8; 4]; 2] = [b"gTRC", b"bTRC"];
    let entries = tags.len() + shared.len();

    let table_len = 4 + 12 * entries;
    let mut data = Vec::new();
    let mut table = Vec::new();
    let mut trc_slot = (0u32, 0u32);
    for (sig, body) in &tags {
        while !(128 + table_len + data.len()).is_multiple_of(4) {
            data.push(0);
        }
        let offset = (128 + table_len + data.len()) as u32;
        table.push((**sig, offset, body.len() as u32));
        if *sig == b"rTRC" {
            trc_slot = (offset, body.len() as u32);
        }
        data.extend_from_slice(body);
    }
    for sig in shared {
        table.push((*sig, trc_slot.0, trc_slot.1));
    }
    while !data.len().is_multiple_of(4) {
        data.push(0);
    }
    let size = (128 + table_len + data.len()) as u32;

    let mut p = Vec::with_capacity(size as usize);
    p.extend_from_slice(&size.to_be_bytes());
    p.extend_from_slice(&[0; 4]); // preferred CMM
    p.extend_from_slice(&[0x02, 0x10, 0, 0]); // version 2.1
    p.extend_from_slice(b"mntr");
    p.extend_from_slice(b"RGB ");
    p.extend_from_slice(b"XYZ ");
    for v in [2026u16, 1, 1, 0, 0, 0] {
        p.extend_from_slice(&v.to_be_bytes()); // creation date
    }
    p.extend_from_slice(b"acsp");
    p.extend_from_slice(&[0; 4 + 4 + 4 + 4 + 8 + 4]); // platform, flags, manufacturer, model, attributes, intent
    for v in D50 {
        p.extend_from_slice(&s15f16(v));
    }
    p.extend_from_slice(&[0; 4 + 16 + 28]); // creator, profile ID, reserved
    debug_assert_eq!(p.len(), 128);
    p.extend_from_slice(&(entries as u32).to_be_bytes());
    for (sig, offset, len) in table {
        p.extend_from_slice(&sig);
        p.extend_from_slice(&offset.to_be_bytes());
        p.extend_from_slice(&len.to_be_bytes());
    }
    p.extend_from_slice(&data);
    debug_assert_eq!(p.len(), size as usize);
    p
}

/// The sRGB profile Safelight embeds in exports.
pub fn srgb() -> Vec<u8> {
    display_profile("sRGB (Safelight)", &color::SRGB_TO_XYZ, color::srgb_decode)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn be32(b: &[u8], at: usize) -> u32 {
        u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn srgb_profile_is_well_formed() {
        let p = srgb();
        assert_eq!(be32(&p, 0) as usize, p.len());
        assert_eq!(&p[36..40], b"acsp");
        assert_eq!(&p[12..20], b"mntrRGB ");
        let count = be32(&p, 128) as usize;
        assert_eq!(count, 9);
        for i in 0..count {
            let at = 132 + i * 12;
            let (offset, len) = (be32(&p, at + 4) as usize, be32(&p, at + 8) as usize);
            assert_eq!(offset % 4, 0, "tag data must be 4-byte aligned");
            assert!(offset + len <= p.len());
        }
        // Colorants sum to the D50 white (that's what makes white map to white).
        let xyz = |sig: &[u8]| {
            let i = (0..count)
                .find(|i| &p[132 + i * 12..136 + i * 12] == sig)
                .unwrap();
            let off = be32(&p, 132 + i * 12 + 4) as usize + 8;
            [0, 4, 8].map(|k| {
                i32::from_be_bytes(p[off + k..off + k + 4].try_into().unwrap()) as f64 / 65536.0
            })
        };
        let sum: Vec<f64> = (0..3)
            .map(|k| xyz(b"rXYZ")[k] + xyz(b"gXYZ")[k] + xyz(b"bXYZ")[k])
            .collect();
        for k in 0..3 {
            assert!((sum[k] - D50[k]).abs() < 2e-3, "{sum:?}");
        }
    }
}
