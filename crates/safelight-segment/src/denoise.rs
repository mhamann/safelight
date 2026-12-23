//! AI denoise: SCUNet (Zhang et al. 2023, "Practical Blind Denoising via
//! Swin-Conv-UNet and Data Synthesis"; Apache-2.0), the blind real-photo model, run
//! with tract on overlapping tiles.
//!
//! The model was trained on sRGB photos, so the scene-linear camera image is
//! white-balanced, scaled so no channel exceeds 1, and gamma-encoded for it; the
//! result is decoded back to camera RGB. Pixels clipped at the sensor keep their
//! values (there's nothing to denoise, and the model would round off their edges).

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use safelight_pipeline::SceneImage;
use safelight_pipeline::color::{srgb_decode, srgb_encode};
use tract_onnx::prelude::*;

use crate::{ModelFile, SegmentError, models_dir};

/// SCUNet, blind real-image denoising, PSNR-trained (faithful; the GAN variant invents
/// texture). ONNX export by Heliosoph (Apache-2.0, as upstream).
pub const SCUNET: [ModelFile; 2] = [
    ModelFile {
        file: "scunet_color_real_psnr.onnx",
        url: "https://huggingface.co/Heliosoph/scunet-onnx/resolve/main/scunet_color_real_psnr.onnx",
        sha256: "231be201ab413dbc999d7951caa9844846b93a12a40a41e037d6b5888ed4e88c",
        bytes: 3_798_678,
    },
    ModelFile {
        file: "scunet_color_real_psnr.onnx.data",
        url: "https://huggingface.co/Heliosoph/scunet-onnx/resolve/main/scunet_color_real_psnr.onnx.data",
        sha256: "98825ea1210b641c71e5f052f582c70c49fd44b35387ebe2c034268c17df3feb",
        bytes: 73_138_176,
    },
];

/// Tile edge (a multiple of SCUNet's 64 px window grid) and overlap between tiles.
const TILE: usize = 256;
const OVERLAP: usize = 32;

/// Whether the denoise model is installed.
pub fn installed(dir: &Path) -> bool {
    SCUNET.iter().all(|f| dir.join(f.file).is_file())
}

type Plan = Arc<TypedRunnableModel>;

fn load(dir: &Path) -> Result<Plan, SegmentError> {
    if !installed(dir) {
        return Err(SegmentError::NoModel(dir.to_owned()));
    }
    let err = |e: TractError| SegmentError::Model("scunet".into(), e.to_string());
    // The export records symbolic shapes inside the graph (batch, height, width);
    // ignore them and let tract work the shapes out from a fixed tile.
    let mut model = tract_onnx::onnx()
        .with_ignore_value_info(true)
        .with_ignore_output_shapes(true)
        .model_for_path(dir.join(SCUNET[0].file))
        .map_err(err)?;
    model
        .set_input_fact(0, f32::fact([1, 3, TILE, TILE]).into())
        .map_err(err)?;
    model
        .into_optimized()
        .map_err(err)?
        .into_runnable()
        .map_err(err)
}

/// The shared model, loaded on first use.
fn shared() -> Result<Plan, SegmentError> {
    static LOADED: Mutex<Option<Plan>> = Mutex::new(None);
    let mut loaded = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(p) = &*loaded {
        return Ok(p.clone());
    }
    let p = load(&models_dir())?;
    *loaded = Some(p.clone());
    Ok(p)
}

/// Denoise a scene (camera RGB, any orientation). `amount` 0–1 blends the result
/// with the original (1 = fully denoised). `progress(done, total)` counts tiles, and
/// returning `false` from it stops the work ([`SegmentError::Cancelled`]).
pub fn denoise(
    scene: &SceneImage,
    amount: f32,
    progress: &(dyn Fn(usize, usize) -> bool + Sync),
) -> Result<SceneImage, SegmentError> {
    let plan = shared()?;
    let model = |input: Vec<f32>| -> Result<Vec<f32>, SegmentError> {
        let t: Tensor = tract_ndarray::Array4::from_shape_vec((1, 3, TILE, TILE), input)
            .map_err(|e| SegmentError::Model("scunet".into(), e.to_string()))?
            .into();
        let out = plan
            .run(tvec!(t.into()))
            .map_err(|e| SegmentError::Model("scunet".into(), e.to_string()))?;
        Ok(out[0]
            .to_plain_array_view::<f32>()
            .map_err(|e| SegmentError::Model("scunet".into(), e.to_string()))?
            .iter()
            .copied()
            .collect())
    };
    denoise_with(scene, amount, &model, progress)
}

/// [`denoise`] with any tile model (`3 × TILE × TILE` planar RGB in, the same out).
fn denoise_with(
    scene: &SceneImage,
    amount: f32,
    model: &(dyn Fn(Vec<f32>) -> Result<Vec<f32>, SegmentError> + Sync),
    progress: &(dyn Fn(usize, usize) -> bool + Sync),
) -> Result<SceneImage, SegmentError> {
    let (w, h) = (scene.width, scene.height);
    // White balance, scaled so the brightest channel tops out at 1.
    let wb = scene.color.as_shot;
    let wb = {
        let max = wb.iter().copied().fold(0.0f32, f32::max).max(1e-6);
        wb.map(|v| v / max)
    };
    let encode = |p: [f32; 3]| [0, 1, 2].map(|k| srgb_encode((p[k] * wb[k]).clamp(0.0, 1.0)));
    let decode =
        |e: [f32; 3]| [0, 1, 2].map(|k| srgb_decode(e[k].clamp(0.0, 1.0)) / wb[k].max(1e-6));

    // Tile origins covering the image, each TILE wide, stepping TILE − OVERLAP.
    let starts = |len: usize| -> Vec<usize> {
        if len <= TILE {
            return vec![0];
        }
        let step = TILE - OVERLAP;
        let mut v: Vec<usize> = (0..)
            .map(|k| k * step)
            .take_while(|s| s + TILE < len)
            .collect();
        v.push(len - TILE);
        v
    };
    let tiles: Vec<(usize, usize)> = starts(h)
        .into_iter()
        .flat_map(|y| starts(w).into_iter().map(move |x| (x, y)))
        .collect();
    let total = tiles.len();
    let done = std::sync::atomic::AtomicUsize::new(0);
    // Each tile's output, with a feathered weight so overlaps blend.
    let run = |&(x0, y0): &(usize, usize)| -> Result<(usize, usize, Vec<[f32; 3]>), SegmentError> {
        let px = |x: usize, y: usize| {
            // Mirror past the edges (for images smaller than a tile).
            let x = if x < w {
                x
            } else {
                (2 * w).saturating_sub(x + 1).min(w - 1)
            };
            let y = if y < h {
                y
            } else {
                (2 * h).saturating_sub(y + 1).min(h - 1)
            };
            encode(scene.pixels[y * w + x])
        };
        let mut input = vec![0.0f32; 3 * TILE * TILE];
        for y in 0..TILE {
            for x in 0..TILE {
                let p = px(x0 + x, y0 + y);
                (0..3).for_each(|c| input[(c * TILE + y) * TILE + x] = p[c]);
            }
        }
        let v = model(input)?;
        let plane = TILE * TILE;
        let tile = (0..plane)
            .map(|i| decode([v[i], v[plane + i], v[2 * plane + i]]))
            .collect();
        let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if !progress(n, total) {
            return Err(SegmentError::Cancelled);
        }
        Ok((x0, y0, tile))
    };
    #[cfg(feature = "parallel")]
    let outputs: Vec<_> = {
        use rayon::prelude::*;
        tiles.par_iter().map(run).collect::<Result<_, _>>()?
    };
    #[cfg(not(feature = "parallel"))]
    let outputs: Vec<_> = tiles.iter().map(run).collect::<Result<_, _>>()?;

    // Blend tiles: weights ramp up over the overlap at inner edges.
    let ramp = |i: usize, start: usize, len: usize| -> f32 {
        let from_start = if start == 0 {
            f32::INFINITY
        } else {
            (i + 1) as f32
        };
        let from_end = if start + TILE >= len {
            f32::INFINITY
        } else {
            (TILE - i) as f32
        };
        (from_start.min(from_end) / OVERLAP as f32).min(1.0)
    };
    let mut acc = vec![[0.0f32; 3]; w * h];
    let mut wsum = vec![0.0f32; w * h];
    for (x0, y0, tile) in outputs {
        for ty in 0..TILE {
            let y = y0 + ty;
            if y >= h {
                break;
            }
            let wy = ramp(ty, y0, h);
            for tx in 0..TILE {
                let x = x0 + tx;
                if x >= w {
                    break;
                }
                let wt = wy * ramp(tx, x0, w);
                let p = tile[ty * TILE + tx];
                let i = y * w + x;
                (0..3).for_each(|k| acc[i][k] += wt * p[k]);
                wsum[i] += wt;
            }
        }
    }
    let mut denoised: Vec<[f32; 3]> = (0..w * h)
        .map(|i| {
            if wsum[i] > 0.0 {
                acc[i].map(|v| v / wsum[i])
            } else {
                scene.pixels[i]
            }
        })
        .collect();
    // Denoising in the gamma-encoded domain shifts local means a little (a few % in
    // deep shadows). Put them back: per channel, scale to the original's local mean
    // (radius ~24 px, where noise has averaged out).
    {
        use safelight_pipeline::local::box_filter;
        let r = 24;
        for k in 0..3 {
            let orig: Vec<f32> = scene.pixels.iter().map(|p| p[k]).collect();
            let den: Vec<f32> = denoised.iter().map(|p| p[k]).collect();
            let (mo, md) = (box_filter(&orig, w, h, r), box_filter(&den, w, h, r));
            for i in 0..w * h {
                let ratio = (mo[i].max(1e-6) / md[i].max(1e-6)).clamp(0.8, 1.25);
                denoised[i][k] *= ratio;
            }
        }
    }
    let amount = amount.clamp(0.0, 1.0);
    let pixels = scene
        .pixels
        .iter()
        .zip(&denoised)
        .map(|(orig, d)| {
            // Clipped at the sensor: keep.
            if orig.iter().any(|v| *v >= 0.99) {
                return *orig;
            }
            [0, 1, 2].map(|k| (orig[k] + (d[k] - orig[k]) * amount).max(0.0))
        })
        .collect();
    Ok(SceneImage {
        pixels,
        color: scene.color.clone(),
        ..*scene
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A noisy-looking scene, bigger than a tile and not a multiple of one.
    fn scene(w: usize, h: usize) -> SceneImage {
        let mut img = SceneImage::from_srgb8(w, h, &vec![0u8; w * h * 3], 1);
        img.color.as_shot = [2.0, 1.0, 1.5];
        for (i, p) in img.pixels.iter_mut().enumerate() {
            let (x, y) = (i % w, i / w);
            let n = ((x * 7919 + y * 104_729) % 97) as f32 / 97.0;
            *p = [0.02 + 0.3 * n, 0.05 + 0.2 * (x as f32 / w as f32), 0.1 * n];
        }
        img.pixels[5] = [1.0, 0.4, 0.3]; // clipped at the sensor
        img
    }

    #[test]
    fn tiles_reassemble_exactly() {
        let img = scene(600, 400);
        let tiles = std::sync::atomic::AtomicUsize::new(0);
        let identity = |v: Vec<f32>| Ok(v);
        let out = denoise_with(&img, 1.0, &identity, &|_, n| {
            tiles.store(n, std::sync::atomic::Ordering::Relaxed);
            true
        })
        .unwrap();
        assert_eq!(tiles.into_inner(), 6, "3 × 2 tiles");
        // Saying stop stops it.
        assert!(matches!(
            denoise_with(&img, 1.0, &identity, &|done, _| done < 2),
            Err(SegmentError::Cancelled)
        ));
        let worst = img
            .pixels
            .iter()
            .zip(&out.pixels)
            .flat_map(|(a, b)| (0..3).map(move |k| (a[k] - b[k]).abs() / a[k].max(1e-3)))
            .fold(0.0f32, f32::max);
        assert!(worst < 1e-3, "{worst}");
    }

    #[test]
    fn amount_blends_and_clipped_pixels_stay() {
        let img = scene(300, 280);
        // A "model" that smooths neighbours and darkens 5% (as encoded): the bias a
        // real one shows, exaggerated.
        let flat = |v: Vec<f32>| {
            Ok((0..v.len())
                .map(|i| 0.95 * (v[i] + v[i ^ 1]) / 2.0)
                .collect())
        };
        let half = denoise_with(&img, 0.5, &flat, &|_, _| true).unwrap();
        let none = denoise_with(&img, 0.0, &flat, &|_, _| true).unwrap();
        assert_eq!(none.pixels, img.pixels);
        assert_eq!(half.pixels[5], img.pixels[5], "clipped");
        // Local means are kept: the darkening is taken back out.
        let mean = |p: &[[f32; 3]]| p.iter().map(|v| v[1] as f64).sum::<f64>() / p.len() as f64;
        assert!((mean(&half.pixels) - mean(&img.pixels)).abs() / mean(&img.pixels) < 0.02);
        assert_ne!(half.pixels[1000], img.pixels[1000]);
    }
}
