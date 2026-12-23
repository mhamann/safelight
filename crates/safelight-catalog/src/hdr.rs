//! Merge to HDR: bracketed raws → a new linear DNG next to the reference shot, added
//! to the library as a photo of its own.
//!
//! The merge itself ([`merge_files`]) needs no catalog, so servers can run it without
//! holding the database; [`Catalog::merge_hdr`] does the whole thing.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use safelight_core::PhotoId;
use safelight_pipeline::raw::{self, Demosaicing};

use crate::{Catalog, CatalogError, Result};

/// What a merge made.
#[derive(Debug, Clone, serde::Serialize)]
pub struct HdrResult {
    pub path: PathBuf,
    /// Which input was the reference (middle exposure), and each input's exposure
    /// relative to it (2 = a stop brighter) and alignment shift (pixels).
    pub reference: usize,
    pub exposures: Vec<f32>,
    pub shifts: Vec<[i32; 2]>,
    pub elapsed_ms: u64,
}

impl Catalog {
    /// The files of photos to merge: all raw, all present.
    pub fn hdr_sources(&self, ids: &[PhotoId]) -> Result<Vec<PathBuf>> {
        ids.iter()
            .map(|&id| {
                let detail = self.photo(id)?;
                if !detail.summary.kind.is_raw() {
                    return Err(CatalogError::Invalid(format!(
                        "photo {id} isn't a raw file: merging needs raws"
                    )));
                }
                let file = detail.files.iter().find(|f| !f.missing).ok_or_else(|| {
                    CatalogError::NotFound(format!("photo {id}: every copy is missing"))
                })?;
                Ok(PathBuf::from(&file.path))
            })
            .collect()
    }

    /// Add one new file (inside a library root) and return its photo.
    pub fn add_file(&mut self, path: &Path) -> Result<PhotoId> {
        let root = self.root_for_path(path)?.ok_or_else(|| {
            CatalogError::Invalid(format!("{} isn't in a library folder", path.display()))
        })?;
        self.scan(&root.path, &Default::default(), &mut |_| {})?;
        crate::scan::photo_for_path(&self.conn, path)?
            .ok_or_else(|| CatalogError::NotFound(format!("{} after scanning", path.display())))
    }

    /// Merge bracketed raws into a new HDR photo next to the reference shot.
    pub fn merge_hdr(&mut self, ids: &[PhotoId]) -> Result<(PhotoId, HdrResult)> {
        let files = self.hdr_sources(ids)?;
        let result = merge_files(&files)?;
        let id = self.add_file(&result.path)?;
        Ok((id, result))
    }
}

/// Merge raw files (2–9 exposures of one scene) and write `<reference>-HDR.dng`
/// beside the reference (never overwriting: `-HDR-2`, …).
pub fn merge_files(files: &[PathBuf]) -> Result<HdrResult> {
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
    let merged = safelight_pipeline::hdr::merge(&frames)
        .map_err(|e| CatalogError::Invalid(e.to_string()))?;
    drop(frames);
    // An embedded preview, so other apps show it (oriented on display).
    let preview = {
        let small = merged.scene.clone().downscale(1024);
        safelight_pipeline::render_srgb8(&small, &Default::default())
    };
    let preview = image::DynamicImage::ImageRgb8(preview);
    let dng =
        safelight_pipeline::hdr::write_dng(data[merged.reference].clone(), &merged, Some(&preview))
            .map_err(|e| CatalogError::Invalid(e.to_string()))?;
    let reference = &files[merged.reference];
    let path = free_name(reference, "HDR");
    let tmp = path.with_extension("dng.part");
    std::fs::write(&tmp, &dng)?;
    std::fs::rename(&tmp, &path)?;
    Ok(HdrResult {
        path,
        reference: merged.reference,
        exposures: merged.exposures.clone(),
        shifts: merged.shifts.clone(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// `<dir>/<stem>-<tag>.dng`, or `-<tag>-2`, … if taken.
pub(crate) fn free_name(reference: &Path, tag: &str) -> PathBuf {
    let dir = reference.parent().unwrap_or(Path::new("."));
    let stem = reference
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "merged".into());
    (1..)
        .map(|n| {
            let suffix = if n == 1 {
                String::new()
            } else {
                format!("-{n}")
            };
            dir.join(format!("{stem}-{tag}{suffix}.dng"))
        })
        .find(|p| !p.exists())
        .expect("a free name")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three brackets of a real raw (¼×, 1×, 4×, shifted), written as linear DNGs.
    fn brackets(raw: &Path, dir: &Path) -> Vec<PathBuf> {
        let data = Arc::new(std::fs::read(raw).unwrap());
        let scene = raw::decode(data.clone(), Demosaicing::HalfSize).unwrap();
        let (w, h) = (scene.width, scene.height);
        [(0.25f32, [4i32, -2i32]), (1.0, [0, 0]), (4.0, [-3, 5])]
            .iter()
            .enumerate()
            .map(|(i, (exposure, shift))| {
                let mut f = scene.clone();
                for y in 0..h {
                    for x in 0..w {
                        let sx = (x as i32 - shift[0]).clamp(0, w as i32 - 1) as usize;
                        let sy = (y as i32 - shift[1]).clamp(0, h as i32 - 1) as usize;
                        f.pixels[y * w + x] =
                            scene.pixels[sy * w + sx].map(|v| (v * exposure).min(1.0));
                    }
                }
                // Write each bracket as a DNG, the way a merge writes its output.
                let m = safelight_pipeline::hdr::Merged {
                    scene: f,
                    baseline_ev: 0.0,
                    reference: 0,
                    shifts: vec![[0, 0]],
                    exposures: vec![1.0],
                };
                let dng = safelight_pipeline::hdr::write_dng(data.clone(), &m, None).unwrap();
                let path = dir.join(format!("BRK_{i}.dng"));
                std::fs::write(&path, dng).unwrap();
                path
            })
            .collect()
    }

    #[test]
    fn merges_brackets_into_a_new_photo() {
        let Ok(samples) = std::env::var("SAFELIGHT_SAMPLES") else {
            return;
        };
        let raw = Path::new(&samples).join("IMG_7277.dng");
        if !raw.exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        brackets(&raw, &lib);
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&lib, &Default::default(), &mut |_| {}).unwrap();
        let ids: Vec<PhotoId> = cat
            .query(&Default::default())
            .unwrap()
            .iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids.len(), 3);
        let (id, result) = cat.merge_hdr(&ids).unwrap();
        assert!(!ids.contains(&id));
        assert_eq!(result.path.file_name().unwrap(), "BRK_1-HDR.dng");
        assert_eq!(result.shifts, vec![[4, -2], [0, 0], [-3, 5]]);
        assert!(
            (result.exposures[2] - 4.0).abs() < 0.1,
            "{:?}",
            result.exposures
        );
        let photo = cat.photo(id).unwrap();
        assert!(photo.summary.kind.is_raw());
        assert!(cat.best_preview(id, 0).is_some(), "previewed");
        // A second merge doesn't overwrite.
        let again = merge_files(&cat.hdr_sources(&ids).unwrap()).unwrap();
        assert_eq!(again.path.file_name().unwrap(), "BRK_1-HDR-2.dng");
    }
}
