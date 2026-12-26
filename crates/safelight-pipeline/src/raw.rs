//! Raw files → [`SceneImage`]: decode, normalize black/white levels, demosaic, crop.
//! Sensor-level work is delegated to rawler; everything after that is ours.

use std::sync::Arc;

use rawler::decoders::{Decoder, RawDecodeParams, WellKnownIFD};
use rawler::imgop::sensor::bayer::ppg::PPGDemosaic;
use rawler::imgop::sensor::bayer::superpixel::Superpixel3Channel;
use rawler::imgop::sensor::xtrans::bilinear::XTransBilinearDemosaic;
use rawler::imgop::sensor::{Demosaic, SensorType};
use rawler::imgop::xyz::Illuminant;
use rawler::imgop::{Dim2, Rect};
use rawler::pixarray::{Color2D, PixF32};
use rawler::rawimage::RawPhotometricInterpretation;
use rawler::rawsource::RawSource;
use rawler::tags::{DngTag, TiffCommonTag};
use rawler::{Orientation, RawImage};

use crate::color::{self, Mat3};
use crate::develop::{CameraColor, SceneImage};

#[derive(Debug, thiserror::Error)]
pub enum RawError {
    #[error("raw decoder: {0}")]
    Decode(String),
    #[error("unsupported sensor layout: {0}")]
    Unsupported(String),
}

/// How to turn the sensor mosaic into RGB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Demosaicing {
    /// Each 2×2 Bayer block becomes one pixel: half resolution, no interpolation
    /// artifacts, very fast. Ideal for previews and proxies.
    HalfSize,
    /// Full resolution (PPG for Bayer, bilinear for X-Trans). For export.
    Full,
}

fn err(e: impl std::fmt::Display) -> RawError {
    RawError::Decode(e.to_string())
}

/// Decode and demosaic a raw file held in memory.
pub fn decode(data: Arc<Vec<u8>>, demosaicing: Demosaicing) -> Result<SceneImage, RawError> {
    let embedded = crate::dcp::Profile::parse(&data);
    let src = RawSource::new_from_shared_vec(data);
    let decoder = rawler::get_decoder(&src).map_err(err)?;
    let params = RawDecodeParams::default();
    let mut raw = decoder.raw_image(&src, &params, false).map_err(err)?;
    if raw.fuji_rotation_width.is_some() {
        return Err(RawError::Unsupported(
            "rotated (Fuji SuperCCD) sensor".into(),
        ));
    }
    let orientation = exif_orientation(decoder.as_ref(), &src, &raw);
    let mut color = camera_color(&raw);
    match baseline_exposure(decoder.as_ref()) {
        Some(ev) => color.baseline_exposure = ev,
        None => color.model_exposure = model_exposure(decoder.as_ref(), &src, &raw),
    }
    // The camera's profile: embedded (DNG), or Adobe's installed one for the model.
    color.profile = embedded
        .map(Arc::new)
        .or_else(|| installed_profile(&raw.clean_make, &raw.clean_model));

    raw.apply_scaling().map_err(err)?;
    let (rgb, half) = demosaic(&raw, demosaicing)?;
    let rgb = crop_default(&raw, rgb, half);
    Ok(SceneImage {
        width: rgb.width,
        height: rgb.height,
        pixels: rgb.data,
        color,
        orientation,
    })
}

fn demosaic(raw: &RawImage, demosaicing: Demosaicing) -> Result<(Color2D<f32, 3>, bool), RawError> {
    let data = raw.data.as_f32().into_owned();
    match (&raw.photometric, raw.cpp) {
        (RawPhotometricInterpretation::Cfa(config), 1) => {
            let pixels = PixF32::new_with(data, raw.width, raw.height);
            let roi = raw.active_area.unwrap_or(pixels.rect());
            if !config.cfa.is_rgb() {
                return Err(RawError::Unsupported(format!(
                    "non-RGB color filter array {}",
                    config.cfa
                )));
            }
            Ok(match (config.sensor, demosaicing) {
                (SensorType::Bayer, Demosaicing::HalfSize) => (
                    Superpixel3Channel::new().demosaic(&pixels, &config.cfa, &config.colors, roi),
                    true,
                ),
                (SensorType::Bayer, Demosaicing::Full) => (
                    PPGDemosaic::new().demosaic(&pixels, &config.cfa, &config.colors, roi),
                    false,
                ),
                (SensorType::Xtrans, _) => (
                    XTransBilinearDemosaic::new().demosaic(
                        &pixels,
                        &config.cfa,
                        &config.colors,
                        roi,
                    ),
                    false,
                ),
            })
        }
        // Already demosaiced (e.g. phone DNGs, "linear" DNGs).
        (RawPhotometricInterpretation::LinearRaw, 3) => {
            let rgb = data.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect();
            Ok((Color2D::new_with(rgb, raw.width, raw.height), false))
        }
        (p, cpp) => Err(RawError::Unsupported(format!(
            "{p:?} with {cpp} samples per pixel"
        ))),
    }
}

/// Apply the camera's default crop (mirrors rawler's develop: the crop is relative to
/// the full sensor; demosaic already cut to the active area, and half-size halves it).
fn crop_default(raw: &RawImage, rgb: Color2D<f32, 3>, half: bool) -> Color2D<f32, 3> {
    let Some(mut crop) = raw.crop_area.or(raw.active_area) else {
        return rgb;
    };
    if let (Some(active), RawPhotometricInterpretation::Cfa(_)) =
        (&raw.active_area, &raw.photometric)
    {
        crop = crop.adapt(active);
    }
    if half {
        crop.scale(0.5);
    }
    let fits = crop.p.x + crop.d.w <= rgb.width && crop.p.y + crop.d.h <= rgb.height;
    if crop.d == Dim2::new(rgb.width, rgb.height) || !fits || crop.d.w == 0 || crop.d.h == 0 {
        return rgb;
    }
    rgb.crop(Rect::new(crop.p, crop.d))
}

/// DNG `BaselineExposure` lives in the root IFD (rawler's `dng_tags` only covers the raw
/// IFD); the virtual root also covers formats rawler maps onto DNG tags.
fn baseline_exposure(decoder: &dyn Decoder) -> Option<f32> {
    [WellKnownIFD::Root, WellKnownIFD::VirtualDngRootTags]
        .into_iter()
        .filter_map(|wk| decoder.ifd(wk).ok().flatten())
        .find_map(|ifd| {
            ifd.get_entry(DngTag::BaselineExposure)
                .map(|e| e.value.force_f32(0))
        })
        .filter(|v| v.is_finite() && v.abs() < 8.0)
}

/// What Safelight's own DNGs start their `Software` with.
pub const SOFTWARE: &str = "Safelight";

/// The camera's usual exposure ([`crate::baseline`]), for a file that doesn't say. A DNG
/// without the tag means 0, except the ones Safelight converted before it wrote it.
fn model_exposure(decoder: &dyn Decoder, src: &RawSource, raw: &RawImage) -> f32 {
    if let Some(root) = decoder.ifd(WellKnownIFD::Root).ok().flatten()
        && root.get_entry(DngTag::DNGVersion).is_some()
        && !root
            .get_entry(TiffCommonTag::Software)
            .and_then(|e| e.value.as_string().cloned())
            .is_some_and(|s| s.starts_with(SOFTWARE))
    {
        return 0.0;
    }
    let mean = |v: &mut dyn Iterator<Item = f32>| {
        let (sum, n) = v.fold((0.0, 0.0), |(s, n), x| (s + x, n + 1.0));
        if n > 0.0 { sum / n } else { 0.0 }
    };
    let range = mean(&mut raw.whitelevel.0.iter().map(|w| *w as f32))
        - mean(&mut raw.blacklevel.levels.iter().map(|b| b.as_f32()));
    let iso = decoder
        .raw_metadata(src, &RawDecodeParams::default())
        .ok()
        .and_then(|m| m.exif.iso_speed_ratings.map(u32::from).or(m.exif.iso_speed));
    crate::baseline::exposure(&raw.clean_make, &raw.clean_model, range, iso)
}

/// `dng` with `BaselineExposure` recorded, so every reader shows it as bright: a new
/// first directory with the tag, at the end of the file. (rawler's converter has no way
/// to add one.) `None` when it isn't a TIFF or has the tag already.
pub fn record_exposure(mut dng: Vec<u8>, ev: f32) -> Option<Vec<u8>> {
    const TAG: u16 = 50730;
    const SRATIONAL: u16 = 10;
    let little = match dng.get(..4)? {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let u16_of = |b: [u8; 2]| {
        if little {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        }
    };
    let u32_of = |b: [u8; 4]| {
        if little {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        }
    };
    let b16 = |v: u16| {
        if little {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    };
    let b32 = |v: u32| {
        if little {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    };
    let first = u32_of(dng.get(4..8)?.try_into().ok()?) as usize;
    let count = u16_of(dng.get(first..first + 2)?.try_into().ok()?) as usize;
    let entries_at = first + 2;
    let entries = dng.get(entries_at..entries_at + count * 12)?.to_vec();
    let next: [u8; 4] = dng
        .get(entries_at + count * 12..entries_at + count * 12 + 4)?
        .try_into()
        .ok()?;
    let tag_of = |e: &[u8]| u16_of([e[0], e[1]]);
    if entries.chunks_exact(12).any(|e| tag_of(e) == TAG) {
        return None;
    }
    if dng.len() % 2 == 1 {
        dng.push(0);
    }
    let value_at = u32::try_from(dng.len()).ok()?;
    dng.extend(b32((ev * 100.0).round() as i32 as u32));
    dng.extend(b32(100));
    let directory_at = u32::try_from(dng.len()).ok()?;
    let mut new = Vec::with_capacity(12);
    new.extend(b16(TAG));
    new.extend(b16(SRATIONAL));
    new.extend(b32(1));
    new.extend(b32(value_at));
    dng.extend(b16(u16::try_from(count + 1).ok()?));
    // Entries are in tag order.
    let before = entries
        .chunks_exact(12)
        .take_while(|e| tag_of(e) < TAG)
        .count()
        * 12;
    dng.extend(&entries[..before]);
    dng.extend(&new);
    dng.extend(&entries[before..]);
    dng.extend(next);
    dng[4..8].copy_from_slice(&b32(directory_at));
    Some(dng)
}

/// The exposure to record in a DNG converted from this raw file (`None`: it already says,
/// or can't be read).
pub fn exposure_to_record(data: Arc<Vec<u8>>) -> Option<f32> {
    let src = RawSource::new_from_shared_vec(data);
    let decoder = rawler::get_decoder(&src).ok()?;
    if baseline_exposure(decoder.as_ref()).is_some() {
        return None;
    }
    let raw = decoder
        .raw_image(&src, &RawDecodeParams::default(), true)
        .ok()?;
    Some(model_exposure(decoder.as_ref(), &src, &raw))
}

/// Adobe's profile for a camera model if one is installed (looked up once per model).
fn installed_profile(make: &str, model: &str) -> Option<Arc<crate::dcp::Profile>> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock, PoisonError};
    type Cache = Mutex<HashMap<(String, String), Option<Arc<crate::dcp::Profile>>>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let key = (make.to_owned(), model.to_owned());
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return hit.clone();
    }
    let found = crate::dcp::find_dcp(&crate::dcp::default_dcp_dirs(), make, model).map(Arc::new);
    cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, found.clone());
    found
}

fn camera_color(raw: &RawImage) -> CameraColor {
    let xyz_to_cam: Mat3 = raw
        .color_matrix_find_first([
            Illuminant::D65,
            Illuminant::Daylight,
            Illuminant::D55,
            Illuminant::D50,
            Illuminant::D75,
            Illuminant::FineWeather,
            Illuminant::Flash,
            Illuminant::A,
        ])
        .filter(|(_, m)| m.len() >= 9)
        .map(|(_, m)| [[m[0], m[1], m[2]], [m[3], m[4], m[5]], [m[6], m[7], m[8]]])
        .unwrap_or([raw.xyz_to_cam[0], raw.xyz_to_cam[1], raw.xyz_to_cam[2]]);

    let wb = raw.wb_coeffs;
    let as_shot = if wb[..3].iter().all(|v| v.is_finite() && *v > 0.0) {
        [wb[0] / wb[1], 1.0, wb[2] / wb[1]]
    } else {
        color::daylight_multipliers(&xyz_to_cam)
    };

    CameraColor {
        xyz_to_cam,
        as_shot,
        baseline_exposure: 0.0,
        model_exposure: 0.0,
        display_referred: false,
        profile: None,
    }
}

fn exif_orientation(decoder: &dyn Decoder, src: &RawSource, raw: &RawImage) -> u16 {
    if let Some(o) = decoder
        .raw_metadata(src, &RawDecodeParams::default())
        .ok()
        .and_then(|m| m.exif.orientation)
        .filter(|o| (1..=8).contains(o))
    {
        return o;
    }
    match raw.orientation {
        Orientation::Normal | Orientation::Unknown => 1,
        Orientation::HorizontalFlip => 2,
        Orientation::Rotate180 => 3,
        Orientation::VerticalFlip => 4,
        Orientation::Transpose => 5,
        Orientation::Rotate90 => 6,
        Orientation::Transverse => 7,
        Orientation::Rotate270 => 8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A TIFF with one directory of short tags.
    fn tiff(tags: &[u16]) -> Vec<u8> {
        let mut b = b"II*\0\x08\0\0\0".to_vec();
        b.extend((tags.len() as u16).to_le_bytes());
        for t in tags {
            b.extend(t.to_le_bytes());
            b.extend(3u16.to_le_bytes());
            b.extend(1u32.to_le_bytes());
            b.extend(7u32.to_le_bytes());
        }
        b.extend(0u32.to_le_bytes());
        b
    }

    #[test]
    fn exposure_is_recorded_in_tag_order() {
        let before = tiff(&[256, 50706, 50931]);
        let b = record_exposure(before.clone(), -0.09).unwrap();
        assert_eq!(b[8..before.len()], before[8..], "nothing else moves");
        let at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize;
        let dir = at(4);
        let tags: Vec<u16> = (0..4)
            .map(|i| u16::from_le_bytes([b[dir + 2 + i * 12], b[dir + 3 + i * 12]]))
            .collect();
        assert_eq!(tags, [256, 50706, 50730, 50931]);
        let value = at(dir + 2 + 2 * 12 + 8);
        assert_eq!((at(value) as u32 as i32, at(value + 4)), (-9, 100));
        assert_eq!(at(dir + 2 + 4 * 12), 0, "no further directory");
        // Not twice, and not in something else.
        assert!(record_exposure(b, 0.5).is_none());
        assert!(record_exposure(b"\xff\xd8\xff\xe0 a JPEG".to_vec(), 0.5).is_none());
        assert!(record_exposure(tiff(&[256])[..12].to_vec(), 0.5).is_none());
    }
}
