//! AI denoise: a raw → a denoised linear DNG beside it (`<stem>-Denoised.dng`), added
//! to the library. See `safelight_segment::denoise`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use safelight_core::PhotoId;
use safelight_pipeline::raw::{self, Demosaicing};

use crate::{Catalog, CatalogError, Result};

#[derive(Debug, Clone, serde::Serialize)]
pub struct DenoiseResult {
    pub path: PathBuf,
    pub elapsed_ms: u64,
}

impl Catalog {
    /// Denoise a raw photo into a new photo beside it (`amount` 0–100; `progress` as
    /// for [`denoise_file`]).
    pub fn denoise(
        &mut self,
        id: PhotoId,
        amount: f32,
        progress: &(dyn Fn(usize, usize) -> bool + Sync),
    ) -> Result<(PhotoId, DenoiseResult)> {
        let file = self.hdr_sources(&[id])?.remove(0);
        let result = denoise_file(&file, amount, progress)?;
        let new = self.add_file(&result.path)?;
        Ok((new, result))
    }
}

/// Denoise one raw file and write `<stem>-Denoised.dng` beside it. `progress(done,
/// total)` counts model tiles; returning `false` cancels (nothing is written).
pub fn denoise_file(
    file: &Path,
    amount: f32,
    progress: &(dyn Fn(usize, usize) -> bool + Sync),
) -> Result<DenoiseResult> {
    let started = std::time::Instant::now();
    let invalid = |e: String| CatalogError::Invalid(format!("{}: {e}", file.display()));
    let data = Arc::new(std::fs::read(file)?);
    let scene = raw::decode(data.clone(), Demosaicing::Full).map_err(|e| invalid(e.to_string()))?;
    let out = safelight_segment::denoise::denoise(&scene, amount / 100.0, progress).map_err(
        |e| match e {
            safelight_segment::SegmentError::Cancelled => CatalogError::Cancelled,
            e => invalid(e.to_string()),
        },
    )?;
    let preview = {
        let small = out.clone().downscale(1024);
        let img = image::DynamicImage::ImageRgb8(safelight_pipeline::render_srgb8(
            &small,
            &Default::default(),
        ));
        safelight_decode::apply_orientation(img, Some(out.orientation))
    };
    let dng = safelight_pipeline::hdr::write_linear_dng(
        data,
        &out,
        &safelight_pipeline::hdr::LinearDng {
            preview: Some(&preview),
            compact: true,
            software: "Safelight AI denoise",
            ..Default::default()
        },
    )
    .map_err(CatalogError::Invalid)?;
    let path = crate::hdr::free_name(file, "Denoised");
    let tmp = path.with_extension("dng.part");
    std::fs::write(&tmp, &dng)?;
    std::fs::rename(&tmp, &path)?;
    Ok(DenoiseResult {
        path,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}
