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
use rawler::tags::DngTag;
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
    let mut color = camera_color(&raw, baseline_exposure(decoder.as_ref()));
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
fn baseline_exposure(decoder: &dyn Decoder) -> f32 {
    [WellKnownIFD::Root, WellKnownIFD::VirtualDngRootTags]
        .into_iter()
        .filter_map(|wk| decoder.ifd(wk).ok().flatten())
        .find_map(|ifd| {
            ifd.get_entry(DngTag::BaselineExposure)
                .map(|e| e.value.force_f32(0))
        })
        .filter(|v| v.is_finite() && v.abs() < 8.0)
        .unwrap_or(0.0)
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

fn camera_color(raw: &RawImage, baseline_exposure: f32) -> CameraColor {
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
        baseline_exposure,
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
