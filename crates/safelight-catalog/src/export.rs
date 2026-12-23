//! Exporting finished images: raw files are developed at full resolution with
//! Safelight's pipeline; other formats are re-encoded. JPEG exports carry EXIF (capture
//! time, camera, exposure, GPS) so photo apps file them correctly.

use std::sync::Arc;

use image::DynamicImage;
use image::ImageEncoder;
use image::codecs::jpeg::JpegEncoder;
use safelight_core::PhotoId;
use safelight_pipeline::raw::{self, Demosaicing};
use safelight_pipeline::{DevelopSettings, render_srgb8, render_srgb16};

use crate::{Catalog, CatalogError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ExportFormat {
    #[default]
    Jpeg,
    /// 16-bit TIFF, for further editing elsewhere.
    Tiff16,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Jpeg => "jpg",
            ExportFormat::Tiff16 => "tif",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            ExportFormat::Jpeg => "image/jpeg",
            ExportFormat::Tiff16 => "image/tiff",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub format: ExportFormat,
    /// Limit the long edge; `None` = full resolution.
    pub max_edge: Option<u32>,
    pub jpeg_quality: u8,
    /// Override the photo's stored edit (`None` = use the photo's own edit).
    pub develop: Option<DevelopSettings>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: ExportFormat::Jpeg,
            max_edge: None,
            jpeg_quality: 92,
            develop: None,
        }
    }
}

pub struct Exported {
    /// Suggested file name, e.g. `IMG_6121.jpg`.
    pub file_name: String,
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl Catalog {
    pub fn export_photo(&self, id: PhotoId, opts: &ExportOptions) -> Result<Exported> {
        let detail = self.photo(id)?;
        let file =
            detail.files.iter().find(|f| !f.missing).ok_or_else(|| {
                CatalogError::NotFound(format!("photo {id}: every copy is missing"))
            })?;
        // Videos aren't rendered: they export as they are.
        if detail.summary.kind.is_video() {
            let (width, height) = detail.metadata.display_dimensions().unwrap_or((0, 0));
            return Ok(Exported {
                file_name: std::path::Path::new(&file.path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("{id}.mov")),
                bytes: std::fs::read(&file.path)?,
                width,
                height,
            });
        }
        let data = Arc::new(std::fs::read(&file.path)?);
        let mut develop = match &opts.develop {
            Some(d) => d.clone(),
            None => self.develop_settings(id)?,
        };
        if develop.needs_attachments() {
            let source = self.detect_source(id)?;
            let problems = crate::detect::attach(&source, &mut develop, Some(&data));
            if !problems.is_empty() {
                // An export must look like the edit: don't quietly drop a mask.
                return Err(CatalogError::Invalid(problems.join("; ")));
            }
        }
        let kind = detail.summary.kind;
        let meta = &detail.metadata;
        let invalid = |e: String| CatalogError::Invalid(format!("{}: {e}", file.path));

        let mut img = if kind.is_raw() {
            // Half-size demosaic is sharper than full + downscale for small exports, and
            // much faster; use it whenever it still covers the requested size.
            let long = meta.width.unwrap_or(0).max(meta.height.unwrap_or(0));
            let half_is_enough = opts.max_edge.is_some_and(|e| long > 0 && e <= long / 2);
            let mode = if half_is_enough {
                Demosaicing::HalfSize
            } else {
                Demosaicing::Full
            };
            let format = safelight_decode::crop_factor_in(&data, meta);
            let scene = raw::decode(data, mode).map_err(|e| invalid(e.to_string()))?;
            let scene = match crate::scan::lens_model(&develop, meta) {
                Some(m) => m.for_photo(format).correct(&scene),
                None => scene,
            };
            match opts.format {
                ExportFormat::Jpeg => DynamicImage::ImageRgb8(render_srgb8(&scene, &develop)),
                ExportFormat::Tiff16 => DynamicImage::ImageRgb16(render_srgb16(&scene, &develop)),
            }
        } else {
            let decoded =
                safelight_decode::load_bitmap(&data).map_err(|e| invalid(e.to_string()))?;
            if develop.is_default() {
                decoded
            } else {
                // Edited JPEG/PNG/...: develop from linear sRGB like a raw.
                let rgb = decoded.to_rgb8();
                // The orientation it'll be shown in (masks are drawn on that).
                let scene = safelight_pipeline::SceneImage::from_srgb8(
                    rgb.width() as usize,
                    rgb.height() as usize,
                    rgb.as_raw(),
                    meta.orientation.unwrap_or(1),
                );
                match opts.format {
                    ExportFormat::Jpeg => DynamicImage::ImageRgb8(render_srgb8(&scene, &develop)),
                    ExportFormat::Tiff16 => {
                        DynamicImage::ImageRgb16(render_srgb16(&scene, &develop))
                    }
                }
            }
        };
        let full_long = meta
            .width
            .zip(meta.height)
            .map(|(w, h)| w.max(h))
            .unwrap_or(img.width().max(img.height()))
            .max(1);
        let scale = img.width().max(img.height()) as f32 / full_long as f32;
        img = safelight_pipeline::detail::apply_detail_dynamic(img, &develop.detail, scale);
        img = safelight_decode::apply_orientation(img, meta.orientation);
        img = safelight_pipeline::geometry::apply_crop_dynamic(img, &develop.crop);
        if let Some(edge) = opts.max_edge {
            img = safelight_decode::resize_to_fit(img, edge).map_err(|e| invalid(e.to_string()))?;
        }

        let (width, height) = (img.width(), img.height());
        let bytes = match opts.format {
            ExportFormat::Jpeg => {
                let mut jpeg = Vec::with_capacity(4 << 20);
                let mut encoder =
                    JpegEncoder::new_with_quality(&mut jpeg, opts.jpeg_quality.clamp(1, 100));
                // Tag the pixels as sRGB for color-managed apps and print services.
                let _ = encoder.set_icc_profile(safelight_pipeline::icc::srgb());
                encoder
                    .encode_image(&img.to_rgb8())
                    .map_err(|e| invalid(e.to_string()))?;
                let software = concat!("Safelight ", env!("CARGO_PKG_VERSION"));
                match safelight_decode::exif_out::exif_block(meta, software) {
                    Some(exif) => safelight_decode::exif_out::jpeg_with_exif(jpeg, &exif),
                    None => jpeg,
                }
            }
            ExportFormat::Tiff16 => {
                let rgb = img.to_rgb16();
                let software = concat!("Safelight ", env!("CARGO_PKG_VERSION"));
                let icc = safelight_pipeline::icc::srgb();
                safelight_decode::exif_out::tiff_rgb16(
                    width,
                    height,
                    rgb.as_raw(),
                    meta,
                    software,
                    Some(&icc),
                )
                .ok_or_else(|| invalid("TIFF encoding failed".into()))?
            }
        };
        let stem = std::path::Path::new(&detail.summary.file_name)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("photo-{id}"));
        Ok(Exported {
            file_name: format!("{stem}.{}", opts.format.extension()),
            bytes,
            width,
            height,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::test_util::write_jpeg;

    #[test]
    fn exports_resized_jpeg_and_16bit_tiff() {
        let tmp = tempfile::tempdir().unwrap();
        write_jpeg(&tmp.path().join("lib/a.jpg"), 3);
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&tmp.path().join("lib"), &Default::default(), &mut |_| {})
            .unwrap();
        let id = cat.query(&Default::default()).unwrap()[0].id;

        let jpg = cat
            .export_photo(
                id,
                &ExportOptions {
                    max_edge: Some(48),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(jpg.file_name, "a.jpg");
        assert_eq!((jpg.width, jpg.height), (48, 32));
        assert!(image::load_from_memory(&jpg.bytes).is_ok());
        let exif = exif::Reader::new()
            .read_from_container(&mut Cursor::new(&jpg.bytes))
            .unwrap();
        assert!(
            exif.get_field(exif::Tag::Software, exif::In::PRIMARY)
                .is_some()
        );

        // The stored edit is applied (a brighter export of the same photo).
        let plain = image::load_from_memory(&jpg.bytes).unwrap().to_rgb8();
        cat.set_develop(
            &[id],
            &DevelopSettings {
                exposure: 1.0,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let edited = cat
            .export_photo(
                id,
                &ExportOptions {
                    max_edge: Some(48),
                    ..Default::default()
                },
            )
            .unwrap();
        let edited = image::load_from_memory(&edited.bytes).unwrap().to_rgb8();
        let mean = |i: &image::RgbImage| {
            i.as_raw().iter().map(|v| *v as f64).sum::<f64>() / i.as_raw().len() as f64
        };
        assert!(
            mean(&edited) > mean(&plain) + 10.0,
            "{} vs {}",
            mean(&edited),
            mean(&plain)
        );
        cat.set_develop(&[id], &DevelopSettings::default(), None)
            .unwrap();

        let tif = cat
            .export_photo(
                id,
                &ExportOptions {
                    format: ExportFormat::Tiff16,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(tif.file_name, "a.tif");
        let back = image::load_from_memory(&tif.bytes).unwrap();
        assert_eq!((back.width(), back.height()), (96, 64));
        assert!(matches!(back, DynamicImage::ImageRgb16(_)));
        let exif = exif::Reader::new()
            .read_from_container(&mut Cursor::new(&tif.bytes))
            .unwrap();
        assert!(
            exif.get_field(exif::Tag::Software, exif::In::PRIMARY)
                .is_some()
        );
        assert!(
            exif.get_field(exif::Tag(exif::Context::Tiff, 34675), exif::In::PRIMARY)
                .is_some(),
            "ICC"
        );
    }
}

#[cfg(test)]
mod heif_tests {
    use crate::{Catalog, ExportOptions, ScanOptions};

    /// A phone photo (HEIC; here one of macOS's wallpapers): cataloged with its size,
    /// previewed and exported upright.
    #[test]
    fn heic_photos_are_previewed_and_exported() {
        let src = std::path::Path::new("/System/Library/Desktop Pictures/Mac Blue.heic");
        if !src.is_file() {
            eprintln!("no system HEIC: skipping");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("Pictures");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::copy(src, lib.join("IMG_0001.HEIC")).unwrap();
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        let report = cat
            .scan(&lib, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        assert_eq!(report.added, 1, "{report:?}");
        let id = cat.query(&Default::default()).unwrap()[0].id;
        let d = cat.photo(id).unwrap();
        assert!(d.metadata.width.unwrap() >= 1000);
        assert_eq!(d.metadata.orientation, Some(1));
        assert!(cat.best_preview(id, 256).is_some(), "previewed");
        let e = cat
            .export_photo(
                id,
                &ExportOptions {
                    max_edge: Some(800),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(e.width.max(e.height), 800);
    }
}

#[cfg(test)]
mod video_tests {
    use crate::{Catalog, ExportOptions, ScanOptions};

    /// With ffmpeg: a clip is cataloged as a video with its length and a poster,
    /// shows in the grid with its duration, and exports as itself.
    #[test]
    fn videos_are_cataloged_with_a_poster() {
        let Some(ffmpeg) = safelight_decode::video::find_tool("ffmpeg") else {
            eprintln!("no ffmpeg: skipping");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("Pictures");
        std::fs::create_dir_all(&lib).unwrap();
        let clip = lib.join("IMG_0002.MOV");
        let made = std::process::Command::new(ffmpeg)
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=10",
                "-t",
                "4",
            ])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-y"])
            .arg(&clip)
            .status()
            .unwrap();
        if !made.success() {
            eprintln!("this ffmpeg can't make the test clip: skipping");
            return;
        }
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&lib, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        let grid = cat.grid(&Default::default()).unwrap();
        assert_eq!(grid.len(), 1);
        assert!((grid[0].duration.unwrap() - 4.0).abs() < 0.2);
        assert_eq!((grid[0].width, grid[0].height), (320, 240));
        let id = grid[0].id;
        assert!(cat.photo(id).unwrap().summary.kind.is_video());
        assert!(cat.best_preview(id, 128).is_some(), "a poster");
        let e = cat.export_photo(id, &ExportOptions::default()).unwrap();
        assert_eq!(e.file_name, "IMG_0002.MOV");
        assert_eq!(e.bytes, std::fs::read(&clip).unwrap());
    }
}
