//! Landscape masks (Lightroom's categories beyond Sky): water, vegetation, mountains,
//! architecture, natural ground and artificial ground. One pass of SegFormer-B0
//! trained on ADE20K's 150 scene classes (Xie et al. 2021; NVIDIA's weights, a
//! non-commercial license), its classes summed into the categories and the result
//! refined against the photo's edges.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use safelight_pipeline::masks::{Alpha, Target};
use tract_onnx::prelude::*;

use crate::{ModelFile, SegmentError, models_dir};

pub const LANDSCAPE: ModelFile = ModelFile {
    file: "segformer_b0_ade20k_512.onnx",
    url: "https://huggingface.co/Xenova/segformer-b0-finetuned-ade-512-512/resolve/main/onnx/model.onnx",
    sha256: "3e5c18a4be395f16646438d54c42377ddc202edfa33d5eced0c9506de75c44c2",
    bytes: 15_335_446,
};

pub fn installed(dir: &Path) -> bool {
    dir.join(LANDSCAPE.file).is_file()
}

/// ADE20K classes (0-based) making up each category.
pub fn classes(category: Target) -> &'static [usize] {
    match category {
        // water, sea, river, lake, waterfall, swimming pool
        Target::Water => &[21, 26, 60, 128, 113, 109],
        // tree, grass, plant, flower, palm
        Target::Vegetation => &[4, 9, 17, 66, 72],
        // mountain, hill, rock
        Target::Mountains => &[16, 68, 34],
        // building, house, skyscraper, tower, hovel, bridge, wall
        Target::Architecture => &[1, 25, 48, 84, 79, 61, 0],
        // earth, field, sand, land, dirt track
        Target::NaturalGround => &[13, 29, 46, 94, 91],
        // road, sidewalk, floor, path, runway
        Target::ArtificialGround => &[6, 11, 3, 52, 54],
        _ => &[],
    }
}

const SIZE: usize = 512;
const OUT: usize = SIZE / 4;
const CLASSES: usize = 150;

type Plan = Arc<TypedRunnableModel>;

fn model() -> Result<Plan, SegmentError> {
    static LOADED: Mutex<Option<Plan>> = Mutex::new(None);
    let mut loaded = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(m) = &*loaded {
        return Ok(m.clone());
    }
    let dir = models_dir();
    if !installed(&dir) {
        return Err(SegmentError::NoModel(dir));
    }
    let err = |e: TractError| SegmentError::Model(LANDSCAPE.file.to_owned(), e.to_string());
    let mut m = tract_onnx::onnx()
        .with_ignore_value_info(true)
        .with_ignore_output_shapes(true)
        .model_for_path(dir.join(LANDSCAPE.file))
        .map_err(err)?;
    m.set_input_fact(0, f32::fact([1, 3, SIZE, SIZE]).into())
        .map_err(err)?;
    let plan: Plan = m
        .into_optimized()
        .map_err(err)?
        .into_runnable()
        .map_err(err)?;
    *loaded = Some(plan.clone());
    Ok(plan)
}

/// Every landscape category of a `w × h` sRGB image (display orientation).
pub fn landscape(rgb: &[u8], w: usize, h: usize) -> Result<Vec<(Target, Alpha)>, SegmentError> {
    let plan = model()?;
    let mean = [0.485f32, 0.456, 0.406];
    let std = [0.229f32, 0.224, 0.225];
    // Stretched to 512 × 512 (as the model was trained), bilinear.
    let px = |x: usize, y: usize, c: usize| rgb[(y * w + x) * 3 + c] as f32 / 255.0;
    let sample = |fx: f32, fy: f32, c: usize| {
        let fx = fx.clamp(0.0, (w - 1) as f32);
        let fy = fy.clamp(0.0, (h - 1) as f32);
        let (x0, y0) = (fx as usize, fy as usize);
        let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
        let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
        let top = px(x0, y0, c) * (1.0 - tx) + px(x1, y0, c) * tx;
        let bottom = px(x0, y1, c) * (1.0 - tx) + px(x1, y1, c) * tx;
        top * (1.0 - ty) + bottom * ty
    };
    let input: Tensor = tract_ndarray::Array4::from_shape_fn((1, 3, SIZE, SIZE), |(_, c, y, x)| {
        let fx = (x as f32 + 0.5) * w as f32 / SIZE as f32 - 0.5;
        let fy = (y as f32 + 0.5) * h as f32 / SIZE as f32 - 0.5;
        (sample(fx, fy, c) - mean[c]) / std[c]
    })
    .into();
    let out = plan
        .run(tvec!(input.into()))
        .map_err(|e| SegmentError::Model(LANDSCAPE.file.to_owned(), e.to_string()))?;
    let logits = out[0]
        .to_plain_array_view::<f32>()
        .map_err(|e| SegmentError::Model(LANDSCAPE.file.to_owned(), e.to_string()))?;
    let logits: Vec<f32> = logits.iter().copied().collect();
    if logits.len() != CLASSES * OUT * OUT {
        return Err(SegmentError::Model(
            LANDSCAPE.file.to_owned(),
            format!("unexpected output size {}", logits.len()),
        ));
    }
    // Per-pixel softmax over the classes, then each category's share.
    let cats = Target::LANDSCAPE;
    let mut probs = vec![[0f32; 6]; OUT * OUT];
    for (i, p) in probs.iter_mut().enumerate() {
        let at = |k: usize| logits[k * OUT * OUT + i];
        let max = (0..CLASSES).map(at).fold(f32::NEG_INFINITY, f32::max);
        let total: f32 = (0..CLASSES).map(|k| (at(k) - max).exp()).sum();
        for (c, cat) in cats.iter().enumerate() {
            p[c] = classes(*cat)
                .iter()
                .map(|&k| (at(k) - max).exp())
                .sum::<f32>()
                / total;
        }
    }
    // Up to the image, bilinear, then refined against its edges.
    let rgb_f: Vec<f32> = rgb.iter().map(|v| *v as f32 / 255.0).collect();
    let radius = (w.max(h) / 128).max(2);
    Ok(cats
        .iter()
        .enumerate()
        .map(|(c, cat)| {
            let grid = |x: usize, y: usize| probs[y.min(OUT - 1) * OUT + x.min(OUT - 1)][c];
            let mask: Vec<f32> = (0..w * h)
                .map(|i| {
                    let (x, y) = (i % w, i / w);
                    let fx = ((x as f32 + 0.5) * OUT as f32 / w as f32 - 0.5).max(0.0);
                    let fy = ((y as f32 + 0.5) * OUT as f32 / h as f32 - 0.5).max(0.0);
                    let (x0, y0) = (fx as usize, fy as usize);
                    let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
                    let top = grid(x0, y0) * (1.0 - tx) + grid(x0 + 1, y0) * tx;
                    let bottom = grid(x0, y0 + 1) * (1.0 - tx) + grid(x0 + 1, y0 + 1) * tx;
                    top * (1.0 - ty) + bottom * ty
                })
                .collect();
            (
                *cat,
                crate::people::refine_with(&rgb_f, w, h, &mask, radius),
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_category_has_classes() {
        for c in Target::LANDSCAPE {
            assert!(!classes(c).is_empty(), "{c:?}");
            assert!(classes(c).iter().all(|&k| k < CLASSES));
        }
    }

    /// With the model installed: a synthetic lakeside (sky, a green band, blue water)
    /// finds water at the bottom and vegetation in the middle, not the other way round.
    #[test]
    fn finds_water_and_vegetation() {
        if !installed(&models_dir()) {
            eprintln!("landscape model not installed: skipping");
            return;
        }
        let (w, h) = (384usize, 256usize);
        let mut rgb = vec![0u8; w * h * 3];
        let mut seed = 7u32;
        for y in 0..h {
            for x in 0..w {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let n = ((seed >> 16) % 24) as i32 - 12;
                let p: [i32; 3] = if y < h / 3 {
                    [135, 185, 235]
                } else if y < 2 * h / 3 {
                    [40 + n, 110 + n, 35 + n]
                } else {
                    [25 + n / 3, 70 + n / 3, 120 + n / 3]
                };
                for c in 0..3 {
                    rgb[(y * w + x) * 3 + c] = p[c].clamp(0, 255) as u8;
                }
            }
        }
        let found = landscape(&rgb, w, h).unwrap();
        let mean = |t: Target, y0: usize, y1: usize| {
            let a = &found.iter().find(|(c, _)| *c == t).unwrap().1;
            let mut s = 0.0;
            for y in y0..y1 {
                for x in 0..w {
                    s += a.data[y * w + x];
                }
            }
            s / ((y1 - y0) * w) as f32
        };
        let (water_low, water_mid) = (
            mean(Target::Water, 5 * h / 6, h),
            mean(Target::Water, h / 2, h / 2 + 10),
        );
        let (veg_mid, veg_low) = (
            mean(Target::Vegetation, h / 2 - 10, h / 2 + 10),
            mean(Target::Vegetation, 5 * h / 6, h),
        );
        eprintln!("water {water_low:.2}/{water_mid:.2} vegetation {veg_mid:.2}/{veg_low:.2}");
        assert!(water_low > water_mid, "water at the bottom");
        assert!(veg_mid > veg_low, "vegetation in the middle");
    }
}
