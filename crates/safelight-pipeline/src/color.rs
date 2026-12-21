//! Color math: 3×3 matrices, RGB spaces, transfer functions. No I/O, WASM-safe.

pub type Mat3 = [[f32; 3]; 3];

pub const IDENTITY: Mat3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// Linear sRGB / Rec.709 primaries, D65 white → CIE XYZ.
pub const SRGB_TO_XYZ: Mat3 = [
    [0.412_456_4, 0.357_576_1, 0.180_437_5],
    [0.212_672_9, 0.715_152_2, 0.072_175],
    [0.019_333_9, 0.119_192, 0.950_304_1],
];

/// Linear Rec.2020 primaries, D65 white → CIE XYZ. Safelight's working space: wide
/// enough to hold any color a camera records without clipping during edits.
pub const REC2020_TO_XYZ: Mat3 = [
    [0.636_958, 0.144_616_9, 0.168_881],
    [0.262_700_2, 0.677_998_1, 0.059_301_7],
    [0.0, 0.028_072_7, 1.060_985_1],
];

/// D65 white point in XYZ (Y = 1).
pub const D65_WHITE: [f32; 3] = [0.950_47, 1.0, 1.088_83];

pub fn mul(a: &Mat3, b: &Mat3) -> Mat3 {
    let mut out = [[0.0; 3]; 3];
    for (i, row) in out.iter_mut().enumerate() {
        for (j, cell) in row.iter_mut().enumerate() {
            *cell = (0..3).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    out
}

#[inline]
pub fn apply(m: &Mat3, v: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

pub fn invert(m: &Mat3) -> Option<Mat3> {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    if det.abs() < 1e-12 || !det.is_finite() {
        return None;
    }
    let inv_det = 1.0 / det;
    Some([
        [
            (m[1][1] * m[2][2] - m[1][2] * m[2][1]) * inv_det,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) * inv_det,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) * inv_det,
        ],
        [
            (m[1][2] * m[2][0] - m[1][0] * m[2][2]) * inv_det,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) * inv_det,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) * inv_det,
        ],
        [
            (m[1][0] * m[2][1] - m[1][1] * m[2][0]) * inv_det,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) * inv_det,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) * inv_det,
        ],
    ])
}

/// Matrix taking *white-balanced* camera RGB to a linear RGB space (given by its
/// `space_to_xyz`), from the camera's XYZ→camera matrix (DNG `ColorMatrix` for D65).
///
/// This is dcraw's method: express the space's primaries in camera coordinates, scale
/// each row so the space's white lands on camera (1,1,1) (which is what white balance
/// produces for a neutral), then invert.
pub fn camera_to_space(xyz_to_cam: &Mat3, space_to_xyz: &Mat3) -> Option<Mat3> {
    let mut space_to_cam = mul(xyz_to_cam, space_to_xyz);
    for row in space_to_cam.iter_mut() {
        let sum: f32 = row.iter().sum();
        if sum.abs() < 1e-9 {
            return None;
        }
        row.iter_mut().for_each(|v| *v /= sum);
    }
    invert(&space_to_cam)
}

/// White-balance multipliers that make a D65 neutral come out neutral, normalized so
/// green = 1. Used when a file carries no as-shot white balance.
pub fn daylight_multipliers(xyz_to_cam: &Mat3) -> [f32; 3] {
    let cam = apply(xyz_to_cam, D65_WHITE);
    let m = [cam[1] / cam[0], 1.0, cam[1] / cam[2]];
    if m.iter().all(|v| v.is_finite() && *v > 0.0) {
        m
    } else {
        [1.0, 1.0, 1.0]
    }
}

/// sRGB encoding (linear → display), for 0..=1.
#[inline]
pub fn srgb_encode(x: f32) -> f32 {
    if x <= 0.003_130_8 {
        12.92 * x
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

#[inline]
pub fn srgb_decode(x: f32) -> f32 {
    if x <= 0.040_45 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

/// Relative luminance of linear Rec.2020 RGB.
#[inline]
pub fn rec2020_luminance(rgb: [f32; 3]) -> f32 {
    REC2020_TO_XYZ[1][0] * rgb[0] + REC2020_TO_XYZ[1][1] * rgb[1] + REC2020_TO_XYZ[1][2] * rgb[2]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() < eps
    }

    #[test]
    fn inverse_round_trips() {
        let inv = invert(&SRGB_TO_XYZ).unwrap();
        let id = mul(&SRGB_TO_XYZ, &inv);
        for i in 0..3 {
            for j in 0..3 {
                assert!(close(id[i][j], IDENTITY[i][j], 1e-5), "{id:?}");
            }
        }
        assert!(invert(&[[1.0, 2.0, 3.0], [2.0, 4.0, 6.0], [0.0, 0.0, 1.0]]).is_none());
    }

    #[test]
    fn white_balanced_neutral_maps_to_neutral() {
        // A made-up but realistic camera matrix (Canon-like ColorMatrix2).
        let xyz_to_cam: Mat3 = [
            [0.6602, -0.0841, -0.0939],
            [-0.4472, 1.2458, 0.2247],
            [-0.0975, 0.2039, 0.6148],
        ];
        for space in [SRGB_TO_XYZ, REC2020_TO_XYZ] {
            let m = camera_to_space(&xyz_to_cam, &space).unwrap();
            let out = apply(&m, [1.0, 1.0, 1.0]);
            for c in out {
                assert!(
                    close(c, 1.0, 1e-4),
                    "camera white should be space white, got {out:?}"
                );
            }
        }
        let wb = daylight_multipliers(&xyz_to_cam);
        assert_eq!(wb[1], 1.0);
        assert!(wb[0] > 1.0 && wb[2] > 1.0, "{wb:?}");
    }

    #[test]
    fn srgb_transfer_round_trips() {
        for i in 0..=100 {
            let x = i as f32 / 100.0;
            assert!(close(srgb_decode(srgb_encode(x)), x, 1e-5));
        }
        assert!(close(srgb_encode(0.18), 0.4613, 1e-3), "middle gray");
    }
}
