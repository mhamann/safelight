//! Panorama: overlapping raws → a stitched linear DNG next to the reference (most
//! connected) shot, added to the library. See `safelight_pipeline::pano`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use safelight_core::PhotoId;
use safelight_pipeline::raw::{self, Demosaicing};

use crate::{Catalog, CatalogError, Result};

#[derive(Debug, Clone, serde::Serialize)]
pub struct PanoResult {
    pub path: PathBuf,
    pub width: usize,
    pub height: usize,
    /// The suggested (default) crop's size.
    pub crop: (usize, usize),
    /// Focal length in pixels (`None`: stitched flat).
    pub focal: Option<f32>,
    pub elapsed_ms: u64,
}

impl Catalog {
    /// Stitch photos into a new panorama photo.
    pub fn merge_pano(&mut self, ids: &[PhotoId]) -> Result<(PhotoId, PanoResult)> {
        let files = self.hdr_sources(ids)?;
        let result = stitch_files(&files)?;
        let id = self.add_file(&result.path)?;
        Ok((id, result))
    }
}

/// Stitch raw files and write `<reference>-Pano.dng` beside the reference frame.
pub fn stitch_files(files: &[PathBuf]) -> Result<PanoResult> {
    let started = std::time::Instant::now();
    let invalid = |p: &Path, e: String| CatalogError::Invalid(format!("{}: {e}", p.display()));
    let data: Vec<Arc<Vec<u8>>> = files
        .iter()
        .map(|p| Ok(Arc::new(std::fs::read(p)?)))
        .collect::<Result<_>>()?;
    let frames = files
        .iter()
        .zip(&data)
        .map(|(p, d)| {
            raw::decode(d.clone(), Demosaicing::Full).map_err(|e| invalid(p, e.to_string()))
        })
        .collect::<Result<Vec<_>>>()?;
    let pano = safelight_pipeline::pano::stitch(frames)
        .map_err(|e| CatalogError::Invalid(e.to_string()))?;
    let (cx, cy, cw, ch) = pano.crop;
    let preview = {
        let small = pano.scene.crop((cx, cy, cw, ch)).downscale(1024);
        image::DynamicImage::ImageRgb8(safelight_pipeline::render_srgb8(
            &small,
            &Default::default(),
        ))
    };
    let dng = safelight_pipeline::hdr::write_linear_dng(
        data[pano.reference].clone(),
        &pano.scene,
        &safelight_pipeline::hdr::LinearDng {
            preview: Some(&preview),
            compact: true,
            upright: true,
            crop: Some(pano.crop),
            software: "Safelight panorama",
        },
    )
    .map_err(CatalogError::Invalid)?;
    let path = crate::hdr::free_name(&files[pano.reference], "Pano");
    let tmp = path.with_extension("dng.part");
    std::fs::write(&tmp, &dng)?;
    std::fs::rename(&tmp, &path)?;
    Ok(PanoResult {
        path,
        width: pano.scene.width,
        height: pano.scene.height,
        crop: (cw, ch),
        focal: pano.focal,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use safelight_pipeline::SceneImage;

    /// Three views of a turning camera inside a real raw, written as DNGs.
    fn views(raw: &Path, dir: &Path) {
        let data = Arc::new(std::fs::read(raw).unwrap());
        let src = raw::decode(data.clone(), Demosaicing::HalfSize).unwrap();
        let (sw, sh) = (src.width as f64, src.height as f64);
        let f = 0.9 * sw;
        let (vw, vh) = (1000usize, 1100usize);
        for (i, yaw) in [-12.0f64, 0.0, 12.0].into_iter().enumerate() {
            let (s, c) = yaw.to_radians().sin_cos();
            let mut v = SceneImage::from_srgb8(vw, vh, &vec![0u8; vw * vh * 3], 1);
            v.color = src.color.clone();
            for y in 0..vh {
                for x in 0..vw {
                    let d = [
                        x as f64 + 0.5 - vw as f64 / 2.0,
                        y as f64 + 0.5 - vh as f64 / 2.0,
                        f,
                    ];
                    let d = [c * d[0] + s * d[2], d[1], -s * d[0] + c * d[2]];
                    let (px, py) = (sw / 2.0 + f * d[0] / d[2], sh / 2.0 + f * d[1] / d[2]);
                    let (ix, iy) = (
                        (px as usize).min(src.width - 1),
                        (py as usize).min(src.height - 1),
                    );
                    v.pixels[y * vw + x] = src.pixels[iy * src.width + ix];
                }
            }
            let dng = safelight_pipeline::hdr::write_linear_dng(
                data.clone(),
                &v,
                &safelight_pipeline::hdr::LinearDng {
                    compact: true,
                    upright: true,
                    ..Default::default()
                },
            )
            .unwrap();
            std::fs::write(dir.join(format!("PAN_{i}.dng")), dng).unwrap();
        }
    }

    #[test]
    fn stitches_views_into_a_new_photo() {
        let Ok(samples) = std::env::var("SAFELIGHT_SAMPLES") else {
            return;
        };
        let raw = Path::new(&samples).join("IMG_7256.dng");
        if !raw.exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        views(&raw, &lib);
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&lib, &Default::default(), &mut |_| {}).unwrap();
        let ids: Vec<PhotoId> = cat
            .query(&Default::default())
            .unwrap()
            .iter()
            .map(|p| p.id)
            .collect();
        let (id, r) = cat.merge_pano(&ids).unwrap();
        assert_eq!(r.path.file_name().unwrap(), "PAN_1-Pano.dng");
        assert!(r.crop.0 > 1500, "wider than one view: {:?}", r.crop);
        let f = r.focal.unwrap();
        assert!((f - 0.9 * 2592.0).abs() / (0.9 * 2592.0) < 0.05, "{f}");
        // Read back upright, at the suggested crop.
        let back =
            raw::decode(Arc::new(std::fs::read(&r.path).unwrap()), Demosaicing::Full).unwrap();
        assert_eq!((back.width, back.height), r.crop);
        assert_eq!(back.orientation, 1);
        assert!(cat.best_preview(id, 0).is_some());
    }
}
