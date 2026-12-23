//! Reading photos: technical metadata and embedded previews.
//!
//! Stage 1 only needs what the catalog needs: EXIF-ish metadata and a displayable image
//! for thumbnails. For raw files that image is the JPEG preview the camera (or DNG
//! converter) embedded, so no demosaicing happens here. Real raw development arrives with
//! the pipeline crate in Stage 3.
//!
//! Callers pass the file's bytes in memory: the catalog reads each file exactly once and
//! uses the same buffer for hashing and decoding, which matters on network storage.

pub mod exif_out;
pub mod heif;
pub mod video;

use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::codecs::jpeg::JpegEncoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageFormat};
use rawler::decoders::{Decoder, RawDecodeParams, RawMetadata, WellKnownIFD};
use rawler::rawsource::RawSource;
use rawler::tags::{DngTag, TiffCommonTag};
use safelight_core::{MediaKind, PhotoMetadata};

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("raw decoder: {0}")]
    Raw(String),
    #[error("image decoder: {0}")]
    Image(#[from] image::ImageError),
    #[error("resize: {0}")]
    Resize(String),
    #[error("HEIF: {0}")]
    Heif(String),
}

pub type Result<T> = std::result::Result<T, DecodeError>;

/// Everything the catalog learns from one pass over a file.
pub struct Probe {
    pub metadata: PhotoMetadata,
    /// Best available preview, *as stored* (not yet rotated: pass `metadata.orientation`
    /// to [`render_jpegs`], which rotates after downscaling where it's cheap). `None` if
    /// the format has no embedded preview we can read (e.g. HEIF for now).
    pub preview: Option<DynamicImage>,
    /// Non-fatal problems worth logging (e.g. metadata present but preview unreadable).
    pub warnings: Vec<String>,
}

/// Long edge, in pixels, that an embedded raw preview must reach before we prefer it over
/// decoding the (larger, slower) full-size embedded JPEG.
const GOOD_ENOUGH_PREVIEW_EDGE: u32 = 2048;

/// Metadata only (no preview decoding): cheap enough to run on every file of a card.
pub fn read_metadata(path: &Path, kind: MediaKind, data: Arc<Vec<u8>>) -> Result<PhotoMetadata> {
    if kind.is_video() {
        return Ok(video::probe(path).metadata);
    }
    if kind.is_raw() {
        let src = RawSource::new_from_shared_vec(data).with_path(path);
        let decoder = rawler::get_decoder(&src).map_err(|e| DecodeError::Raw(e.to_string()))?;
        let md = decoder
            .raw_metadata(&src, &RawDecodeParams::default())
            .map_err(|e| DecodeError::Raw(e.to_string()))?;
        Ok(metadata_from_raw(&md))
    } else {
        Ok(
            match exif::Reader::new().read_from_container(&mut Cursor::new(&data[..])) {
                Ok(exif) => metadata_from_exif(&exif),
                Err(_) => PhotoMetadata::default(),
            },
        )
    }
}

pub fn probe(path: &Path, kind: MediaKind, data: Arc<Vec<u8>>) -> Result<Probe> {
    if kind.is_video() {
        let v = video::probe(path);
        return Ok(Probe {
            metadata: v.metadata,
            preview: v.poster,
            warnings: v.warnings,
        });
    }
    if kind.is_raw() {
        probe_raw(path, kind, data)
    } else {
        probe_bitmap(kind, &data)
    }
}

/// Final image size of a DNG, read from tags. (rawler's DNG decoder ignores the `dummy`
/// flag and decompresses the whole sensor image, which made import ~4x slower.)
fn dng_dimensions(decoder: &dyn Decoder) -> Option<(u32, u32)> {
    let raw = decoder.ifd(WellKnownIFD::Raw).ok()??;
    if let Some(crop) = raw
        .get_entry(DngTag::DefaultCropSize)
        .filter(|e| e.value.count() >= 2)
    {
        let (w, h) = (
            crop.value.force_f32(0).round() as u32,
            crop.value.force_f32(1).round() as u32,
        );
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    let w = raw.get_entry(TiffCommonTag::ImageWidth)?.value.force_u32(0);
    let h = raw
        .get_entry(TiffCommonTag::ImageLength)?
        .value
        .force_u32(0);
    (w > 0 && h > 0).then_some((w, h))
}

fn probe_raw(path: &Path, kind: MediaKind, data: Arc<Vec<u8>>) -> Result<Probe> {
    let raw_err = |e: rawler::RawlerError| DecodeError::Raw(e.to_string());
    let src = RawSource::new_from_shared_vec(data).with_path(path);
    let decoder = rawler::get_decoder(&src).map_err(raw_err)?;
    let params = RawDecodeParams::default();
    let raw_md = decoder.raw_metadata(&src, &params).map_err(raw_err)?;
    let mut warnings = Vec::new();

    let mut metadata = metadata_from_raw(&raw_md);
    let dims = if kind == MediaKind::Dng {
        dng_dimensions(decoder.as_ref()).ok_or_else(|| "no image size tags".to_string())
    } else {
        // Proprietary-raw decoders honor `dummy`: headers only, no decompression.
        decoder
            .raw_image(&src, &params, true)
            .map(|raw| {
                let (w, h) = raw
                    .crop_area
                    .map(|r| (r.d.w, r.d.h))
                    .unwrap_or((raw.width, raw.height));
                (w as u32, h as u32)
            })
            .map_err(|e| e.to_string())
    };
    match dims {
        Ok((w, h)) => {
            metadata.width = Some(w);
            metadata.height = Some(h);
        }
        Err(e) => warnings.push(format!("dimensions unavailable: {e}")),
    }

    // Prefer the mid-size preview when it's big enough; otherwise the full-size embedded
    // JPEG; otherwise anything at all.
    let mut candidates: Vec<DynamicImage> = Vec::new();
    match decoder.preview_image(&src, &params) {
        Ok(Some(img)) => candidates.push(img),
        Ok(None) => {}
        Err(e) => warnings.push(format!("preview: {e}")),
    }
    let have_good = candidates
        .iter()
        .any(|i| i.width().max(i.height()) >= GOOD_ENOUGH_PREVIEW_EDGE);
    if !have_good {
        match decoder.full_image(&src, &params) {
            Ok(Some(img)) => candidates.push(img),
            Ok(None) => {}
            Err(e) => warnings.push(format!("full image: {e}")),
        }
    }
    if candidates.is_empty() {
        match decoder.thumbnail_image(&src, &params) {
            Ok(Some(img)) => candidates.push(img),
            Ok(None) => {}
            Err(e) => warnings.push(format!("thumbnail: {e}")),
        }
    }
    let preview = candidates
        .into_iter()
        .max_by_key(|i| i.width().max(i.height()));
    if preview.is_none() {
        warnings.push("no embedded preview".into());
    }

    Ok(Probe {
        metadata,
        preview,
        warnings,
    })
}

/// A rendered (non-raw) image: whatever the `image` crate reads, plus HEIF/AVIF
/// ([`heif`]; those come out upright).
pub fn load_bitmap(data: &[u8]) -> Result<DynamicImage> {
    if heif::is_heif(data) {
        return heif::decode(data).map_err(DecodeError::Heif);
    }
    Ok(image::load_from_memory(data)?)
}

fn probe_bitmap(kind: MediaKind, data: &[u8]) -> Result<Probe> {
    let mut warnings = Vec::new();
    let mut metadata = match exif::Reader::new().read_from_container(&mut Cursor::new(data)) {
        Ok(exif) => metadata_from_exif(&exif),
        Err(exif::Error::NotFound(_)) => PhotoMetadata::default(),
        Err(e) => {
            warnings.push(format!("exif: {e}"));
            PhotoMetadata::default()
        }
    };

    let format = match kind {
        MediaKind::Jpeg => Some(ImageFormat::Jpeg),
        MediaKind::Tiff => Some(ImageFormat::Tiff),
        MediaKind::Png => Some(ImageFormat::Png),
        MediaKind::Webp => Some(ImageFormat::WebP),
        MediaKind::Heif | MediaKind::Raw | MediaKind::Dng | MediaKind::Video => None,
    };
    if kind == MediaKind::Heif {
        // Decoded upright: the EXIF orientation is already applied.
        let preview = match heif::decode(data) {
            Ok(img) => {
                metadata.width = Some(img.width());
                metadata.height = Some(img.height());
                metadata.orientation = Some(1);
                Some(img)
            }
            Err(e) => {
                warnings.push(format!("decode: {e}"));
                None
            }
        };
        return Ok(Probe {
            metadata,
            preview,
            warnings,
        });
    }
    let preview = match format {
        Some(format) => match image::load_from_memory_with_format(data, format) {
            Ok(img) => {
                metadata.width = Some(img.width());
                metadata.height = Some(img.height());
                Some(img)
            }
            Err(e) => {
                warnings.push(format!("decode: {e}"));
                None
            }
        },
        None => {
            warnings.push(format!("no {} decoder yet", kind.as_str()));
            None
        }
    };
    Ok(Probe {
        metadata,
        preview,
        warnings,
    })
}

fn orient(mut img: DynamicImage, exif_orientation: Option<u16>) -> DynamicImage {
    if let Some(o) = exif_orientation
        .and_then(|o| u8::try_from(o).ok())
        .and_then(Orientation::from_exif)
    {
        img.apply_orientation(o);
    }
    img
}

/// Resize `img` so its long edge is at most each of `edges` (largest first is fastest:
/// each size is derived from the previous one), rotate upright per the EXIF
/// `orientation`, and encode as JPEG. Returns `(edge, jpeg_bytes)` in the order given.
pub fn render_jpegs(
    img: &DynamicImage,
    orientation: Option<u16>,
    edges: &[u32],
    quality: u8,
) -> Result<Vec<(u32, Vec<u8>)>> {
    let mut order: Vec<usize> = (0..edges.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(edges[i]));

    let mut resizer = Resizer::new();
    let mut current = DynamicImage::ImageRgb8(img.to_rgb8());
    let mut out: Vec<Option<(u32, Vec<u8>)>> = vec![None; edges.len()];
    for i in order {
        let edge = edges[i];
        current = fit_within(&mut resizer, current, edge)?;
        let upright = orient(current.clone(), orientation);
        let mut buf = Vec::with_capacity(256 * 1024);
        JpegEncoder::new_with_quality(&mut buf, quality).encode_image(&upright)?;
        out[i] = Some((edge, buf));
    }
    Ok(out.into_iter().flatten().collect())
}

/// Downscale so the long edge is at most `edge` (Lanczos3); smaller images pass through.
pub fn resize_to_fit(img: DynamicImage, edge: u32) -> Result<DynamicImage> {
    fit_within(&mut Resizer::new(), img, edge)
}

/// Rotate/flip per an EXIF orientation value (1–8).
pub fn apply_orientation(img: DynamicImage, exif_orientation: Option<u16>) -> DynamicImage {
    orient(img, exif_orientation)
}

#[cfg(test)]
pub(crate) fn metadata_from_exif_for_tests(exif: &exif::Exif) -> PhotoMetadata {
    metadata_from_exif(exif)
}

fn fit_within(resizer: &mut Resizer, img: DynamicImage, edge: u32) -> Result<DynamicImage> {
    let (w, h) = (img.width(), img.height());
    if w.max(h) <= edge {
        return Ok(img);
    }
    let scale = edge as f64 / w.max(h) as f64;
    let (nw, nh) = (
        ((w as f64 * scale).round() as u32).max(1),
        ((h as f64 * scale).round() as u32).max(1),
    );
    let mut dst = DynamicImage::new(nw, nh, img.color());
    let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
    resizer
        .resize(&img, &mut dst, &opts)
        .map_err(|e| DecodeError::Resize(e.to_string()))?;
    Ok(dst)
}

// ---------------------------------------------------------------------------------------
// Metadata mapping

fn metadata_from_raw(md: &RawMetadata) -> PhotoMetadata {
    let e = &md.exif;
    let ratio = |r: &rawler::formats::tiff::Rational| (r.d != 0).then(|| r.n as f64 / r.d as f64);
    let lens = md
        .lens
        .as_ref()
        .map(|l| join_make_model(&l.lens_make, &l.lens_model))
        .or_else(|| {
            e.lens_model
                .clone()
                .map(|m| join_make_model(e.lens_make.as_deref().unwrap_or(""), &m))
        })
        .filter(|s| !s.is_empty());
    let (gps_lat, gps_lon) = e
        .gps
        .as_ref()
        .and_then(|g| {
            let dms = |v: &[rawler::formats::tiff::Rational; 3]| {
                Some(ratio(&v[0])? + ratio(&v[1])? / 60.0 + ratio(&v[2])? / 3600.0)
            };
            let lat = dms(g.gps_latitude.as_ref()?)?;
            let lon = dms(g.gps_longitude.as_ref()?)?;
            let lat = if g
                .gps_latitude_ref
                .as_deref()
                .is_some_and(|r| r.starts_with('S'))
            {
                -lat
            } else {
                lat
            };
            let lon = if g
                .gps_longitude_ref
                .as_deref()
                .is_some_and(|r| r.starts_with('W'))
            {
                -lon
            } else {
                lon
            };
            Some((Some(lat), Some(lon)))
        })
        .unwrap_or((None, None));

    PhotoMetadata {
        duration: None,
        width: None,
        height: None,
        orientation: e.orientation,
        capture_time: e
            .date_time_original
            .as_deref()
            .and_then(|d| parse_exif_datetime(d, e.sub_sec_time_original.as_deref()))
            .or_else(|| {
                e.create_date
                    .as_deref()
                    .and_then(|d| parse_exif_datetime(d, None))
            }),
        capture_offset: clean(e.offset_time_original.clone()),
        camera_make: clean(Some(md.make.clone())),
        camera_model: clean(Some(md.model.clone())),
        camera_serial: clean(e.serial_number.clone()),
        lens,
        focal_length_mm: e.focal_length.as_ref().and_then(ratio).map(|v| v as f32),
        aperture: e.fnumber.as_ref().and_then(ratio).map(|v| v as f32),
        exposure_time: e.exposure_time.as_ref().and_then(ratio).map(|v| v as f32),
        iso: e
            .iso_speed_ratings
            .map(u32::from)
            .filter(|&v| v > 0 && v != u16::MAX as u32)
            .or(e.iso_speed)
            .or(e.recommended_exposure_index),
        exposure_bias: e
            .exposure_bias
            .as_ref()
            .and_then(|r| (r.d != 0).then(|| r.n as f32 / r.d as f32)),
        gps_lat,
        gps_lon,
        artist: clean(e.artist.clone()),
        copyright: clean(e.copyright.clone()),
        rating: md
            .rating
            .and_then(|r| u8::try_from(r).ok())
            .filter(|r| *r <= 5),
    }
}

fn metadata_from_exif(exif: &exif::Exif) -> PhotoMetadata {
    use exif::{In, Tag, Value};
    let field = |tag| exif.get_field(tag, In::PRIMARY);
    let ascii = |tag| -> Option<String> {
        match &field(tag)?.value {
            Value::Ascii(v) => clean(v.first().map(|b| String::from_utf8_lossy(b).into_owned())),
            _ => None,
        }
    };
    let rational = |tag| -> Option<f64> {
        match &field(tag)?.value {
            Value::Rational(v) => v.first().filter(|r| r.denom != 0).map(|r| r.to_f64()),
            Value::SRational(v) => v.first().filter(|r| r.denom != 0).map(|r| r.to_f64()),
            _ => None,
        }
    };
    let uint = |tag| field(tag).and_then(|f| f.value.get_uint(0));
    let gps = |coord, reference| -> Option<f64> {
        let Value::Rational(v) = &field(coord)?.value else {
            return None;
        };
        if v.len() < 3 || v.iter().any(|r| r.denom == 0) {
            return None;
        }
        let deg = v[0].to_f64() + v[1].to_f64() / 60.0 + v[2].to_f64() / 3600.0;
        let negative = ascii(reference).is_some_and(|r| r.starts_with('S') || r.starts_with('W'));
        Some(if negative { -deg } else { deg })
    };

    let make = ascii(Tag::Make);
    let lens = ascii(Tag::LensModel)
        .map(|m| join_make_model(ascii(Tag::LensMake).as_deref().unwrap_or(""), &m));
    PhotoMetadata {
        duration: None,
        width: None,
        height: None,
        orientation: uint(Tag::Orientation).and_then(|v| u16::try_from(v).ok()),
        capture_time: ascii(Tag::DateTimeOriginal)
            .and_then(|d| parse_exif_datetime(&d, ascii(Tag::SubSecTimeOriginal).as_deref()))
            .or_else(|| ascii(Tag::DateTime).and_then(|d| parse_exif_datetime(&d, None))),
        capture_offset: ascii(Tag::OffsetTimeOriginal),
        camera_model: ascii(Tag::Model).map(|m| strip_make_prefix(make.as_deref(), &m)),
        camera_make: make,
        camera_serial: ascii(Tag::BodySerialNumber),
        lens,
        focal_length_mm: rational(Tag::FocalLength).map(|v| v as f32),
        aperture: rational(Tag::FNumber).map(|v| v as f32),
        exposure_time: rational(Tag::ExposureTime).map(|v| v as f32),
        iso: uint(Tag::PhotographicSensitivity),
        exposure_bias: rational(Tag::ExposureBiasValue).map(|v| v as f32),
        gps_lat: gps(Tag::GPSLatitude, Tag::GPSLatitudeRef),
        gps_lon: gps(Tag::GPSLongitude, Tag::GPSLongitudeRef),
        artist: ascii(Tag::Artist),
        copyright: ascii(Tag::Copyright),
        rating: None,
    }
}

/// Parse EXIF's `YYYY:MM:DD HH:MM:SS` (some writers use `-` in the date or `T`).
/// The camera's crop factor (its sensor's diagonal against 36 × 24 mm), from the
/// EXIF focal-plane resolution of a `width × height` image; `None` when the file
/// doesn't say (Canon CR3, phones...). For lens profiles measured on another sensor
/// size.
pub fn crop_factor<R: std::io::BufRead + std::io::Seek>(
    reader: &mut R,
    width: u32,
    height: u32,
) -> Option<f32> {
    use exif::{In, Tag, Value};
    let exif = exif::Reader::new().read_from_container(reader).ok()?;
    let rational = |t: Tag| match exif.get_field(t, In::PRIMARY).map(|f| &f.value) {
        Some(Value::Rational(v)) => v.first().map(|r| r.to_f64()),
        _ => None,
    };
    let (xres, yres) = (
        rational(Tag::FocalPlaneXResolution)?,
        rational(Tag::FocalPlaneYResolution)?,
    );
    let unit_mm = match exif
        .get_field(Tag::FocalPlaneResolutionUnit, In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .unwrap_or(2)
    {
        3 => 10.0,
        4 => 1.0,
        5 => 0.001,
        _ => 25.4,
    };
    if xres <= 0.0 || yres <= 0.0 || width == 0 || height == 0 {
        return None;
    }
    // The resolution is along the sensor's long side.
    let (long, short) = (width.max(height) as f64, width.min(height) as f64);
    let (w_mm, h_mm) = (long / xres * unit_mm, short / yres * unit_mm);
    let crop = (36f64.hypot(24.0) / w_mm.hypot(h_mm)) as f32;
    (0.3..=12.0).contains(&crop).then_some(crop)
}

/// [`crop_factor`] of a file.
pub fn crop_factor_of(path: &Path, meta: &PhotoMetadata) -> Option<f32> {
    let file = std::fs::File::open(path).ok()?;
    crop_factor(
        &mut std::io::BufReader::new(file),
        meta.width?,
        meta.height?,
    )
}

/// [`crop_factor`] of a file already read.
pub fn crop_factor_in(data: &[u8], meta: &PhotoMetadata) -> Option<f32> {
    crop_factor(&mut Cursor::new(data), meta.width?, meta.height?)
}

pub fn parse_exif_datetime(s: &str, subsec: Option<&str>) -> Option<NaiveDateTime> {
    let s = s.trim().trim_end_matches('\0');
    if s.len() < 19 {
        return None;
    }
    let (date, time) = (&s[..10], &s[11..19]);
    let num = |x: &str| x.parse::<u32>().ok();
    let year = date[0..4].parse::<i32>().ok()?;
    let date = NaiveDate::from_ymd_opt(year, num(&date[5..7])?, num(&date[8..10])?)?;
    let millis = subsec
        .map(|s| s.trim().trim_end_matches('\0'))
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .map(|s| {
            let s = &s[..s.len().min(3)];
            s.parse::<u32>().unwrap_or(0) * 10u32.pow(3 - s.len() as u32)
        })
        .unwrap_or(0);
    let time = NaiveTime::from_hms_milli_opt(
        num(&time[0..2])?,
        num(&time[3..5])?,
        num(&time[6..8])?,
        millis,
    )?;
    Some(NaiveDateTime::new(date, time))
}

fn clean(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().trim_end_matches('\0').trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn join_make_model(make: &str, model: &str) -> String {
    let (make, model) = (make.trim(), model.trim());
    if make.is_empty() || model.to_lowercase().starts_with(&make.to_lowercase()) {
        model.to_owned()
    } else {
        format!("{make} {model}")
    }
}

/// "Canon" + "Canon EOS R5" -> "EOS R5", matching how rawler reports raw models.
fn strip_make_prefix(make: Option<&str>, model: &str) -> String {
    let first_word = make.and_then(|m| m.split_whitespace().next()).unwrap_or("");
    if !first_word.is_empty() && model.to_lowercase().starts_with(&first_word.to_lowercase()) {
        model[first_word.len()..].trim().to_owned()
    } else {
        model.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exif_datetime_parsing() {
        let dt = parse_exif_datetime("2025:12:25 14:18:33", Some("75")).unwrap();
        assert_eq!(dt.to_string(), "2025-12-25 14:18:33.750");
        assert!(parse_exif_datetime("0000:00:00 00:00:00", None).is_none());
        assert!(parse_exif_datetime("garbage", None).is_none());
        assert_eq!(
            parse_exif_datetime("2024-01-02T03:04:05", None)
                .unwrap()
                .to_string(),
            "2024-01-02 03:04:05"
        );
    }

    #[test]
    fn make_model_cleanup() {
        assert_eq!(strip_make_prefix(Some("Canon"), "Canon EOS R5"), "EOS R5");
        assert_eq!(
            strip_make_prefix(Some("NIKON CORPORATION"), "NIKON Z 8"),
            "Z 8"
        );
        assert_eq!(strip_make_prefix(Some("Google"), "Pixel 9"), "Pixel 9");
        assert_eq!(
            join_make_model("Canon", "RF24-105mm F4 L IS USM"),
            "Canon RF24-105mm F4 L IS USM"
        );
        assert_eq!(join_make_model("Canon", "Canon RF50mm"), "Canon RF50mm");
    }

    #[test]
    fn jpeg_round_trip_with_resize() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_fn(3000, 2000, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        }));
        let out = render_jpegs(&img, Some(6), &[512, 2048], 85).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, 512);
        let small = image::load_from_memory(&out[0].1).unwrap();
        let large = image::load_from_memory(&out[1].1).unwrap();
        // Orientation 6 = rotate 90° clockwise: landscape source becomes portrait.
        assert_eq!((small.width(), small.height()), (341, 512));
        assert_eq!((large.width(), large.height()), (1365, 2048));
    }

    #[test]
    fn bitmap_probe_reads_dimensions() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::new(64, 48));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Jpeg)
            .unwrap();
        let p = probe(Path::new("x.jpg"), MediaKind::Jpeg, Arc::new(buf)).unwrap();
        assert_eq!((p.metadata.width, p.metadata.height), (Some(64), Some(48)));
        assert!(p.preview.is_some());
    }

    /// Runs against real camera files when `SAFELIGHT_SAMPLES` points at a directory.
    #[test]
    fn real_samples() {
        let Ok(dir) = std::env::var("SAFELIGHT_SAMPLES") else {
            return;
        };
        for entry in std::fs::read_dir(dir).unwrap().flatten().take(20) {
            let path = entry.path();
            let Some(kind) = path
                .extension()
                .and_then(|e| e.to_str())
                .and_then(MediaKind::from_extension)
            else {
                continue;
            };
            let data = Arc::new(std::fs::read(&path).unwrap());
            let p = probe(&path, kind, data).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let pv = p.preview.as_ref().map(|i| (i.width(), i.height()));
            eprintln!(
                "{}: {:?} preview={pv:?} warnings={:?}",
                path.display(),
                p.metadata,
                p.warnings
            );
            assert!(
                p.metadata.capture_time.is_some(),
                "{}: no capture time",
                path.display()
            );
        }
    }
}
