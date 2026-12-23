//! Finding a photo's subject and sky, for detected masks.
//!
//! **Subject**: a salient-object network from the U²-Net family (Qin et al. 2020),
//! run on the CPU with [tract] (pure Rust, no native runtime). The weights are a
//! separate download (`safelight models fetch`): U²-Netp (4.6 MB, the default) or ISNet
//! (179 MB, cleaner edges, ~4× slower). Both are Apache-2.0.
//!
//! **Sky**: no network. Sky is smooth, sky-colored and open to the top of the frame,
//! so it is grown from the top edge through low-texture, sky-colored pixels with
//! gradual color changes (stopping at horizons, trees and buildings), then extended to
//! the same colors seen through gaps (branches).
//!
//! Both work on a display-oriented sRGB image (long edge ~512 px) and finish with a
//! guided filter against it, so mask edges follow the photo's edges at that size.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use safelight_pipeline::local::{box_filter, guided_filter};
use safelight_pipeline::masks::Alpha;
use tract_onnx::prelude::*;

pub mod denoise;
pub mod landscape;
pub mod people;
pub mod sky;

#[derive(Debug, thiserror::Error)]
pub enum SegmentError {
    #[error("no subject model installed (run `safelight models fetch`, or put one in {0})")]
    NoModel(PathBuf),
    #[error("model {0}: {1}")]
    Model(String, String),
    #[error("download: {0}")]
    Download(String),
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

/// A downloadable subject model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelSpec {
    pub name: &'static str,
    pub file: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
    /// Square input edge.
    pub input: usize,
    pub mean: [f32; 3],
    pub std: [f32; 3],
    pub about: &'static str,
}

pub const U2NETP: ModelSpec = ModelSpec {
    name: "u2netp",
    file: "u2netp.onnx",
    url: "https://github.com/danielgatis/rembg/releases/download/v0.0.0/u2netp.onnx",
    sha256: "309c8469258dda742793dce0ebea8e6dd393174f89934733ecc8b14c76f4ddd8",
    bytes: 4_574_861,
    input: 320,
    mean: [0.485, 0.456, 0.406],
    std: [0.229, 0.224, 0.225],
    about: "U²-Netp: small and fast (~0.5 s per photo)",
};

pub const ISNET: ModelSpec = ModelSpec {
    name: "isnet",
    file: "isnet-general-use.onnx",
    url: "https://github.com/danielgatis/rembg/releases/download/v0.0.0/isnet-general-use.onnx",
    sha256: "60920e99c45464f2ba57bee2ad08c919a52bbf852739e96947fbb4358c0d964a",
    bytes: 178_648_008,
    input: 1024,
    mean: [0.5, 0.5, 0.5],
    std: [1.0, 1.0, 1.0],
    about: "ISNet: cleaner edges, slower (~2 s per photo)",
};

/// Known models, preferred first when several are installed.
pub const MODELS: [ModelSpec; 2] = [ISNET, U2NETP];

/// Where models live: `$SAFELIGHT_MODELS`, else `models/` in Safelight's data folder.
pub fn models_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SAFELIGHT_MODELS") {
        return PathBuf::from(dir);
    }
    directories::ProjectDirs::from("", "", "Safelight")
        .map(|d| d.data_dir().join("models"))
        .unwrap_or_else(|| PathBuf::from("models"))
}

/// The preferred installed model in `dir`.
pub fn installed(dir: &Path) -> Option<&'static ModelSpec> {
    MODELS.iter().find(|m| dir.join(m.file).is_file())
}

type Plan = Arc<TypedRunnableModel>;

/// A loaded subject model.
pub struct Segmenter {
    spec: &'static ModelSpec,
    plan: Plan,
}

impl Segmenter {
    pub fn load(dir: &Path) -> Result<Segmenter, SegmentError> {
        let spec = installed(dir).ok_or_else(|| SegmentError::NoModel(dir.to_owned()))?;
        Segmenter::load_spec(dir, spec)
    }

    pub fn load_spec(dir: &Path, spec: &'static ModelSpec) -> Result<Segmenter, SegmentError> {
        let err = |e: TractError| SegmentError::Model(spec.name.to_owned(), e.to_string());
        let n = spec.input;
        let plan = tract_onnx::onnx()
            .model_for_path(dir.join(spec.file))
            .map_err(err)?
            .with_input_fact(0, f32::fact([1, 3, n, n]).into())
            .map_err(err)?
            .into_optimized()
            .map_err(err)?
            .into_runnable()
            .map_err(err)?;
        Ok(Segmenter { spec, plan })
    }

    pub fn spec(&self) -> &'static ModelSpec {
        self.spec
    }

    /// The subject of a `w × h` sRGB image (display orientation), as an alpha map of
    /// the same size.
    pub fn subject(&self, rgb: &[u8], w: usize, h: usize) -> Result<Alpha, SegmentError> {
        let n = self.spec.input;
        let (mean, std) = (self.spec.mean, self.spec.std);
        // Squeeze to the model's square input (bilinear), normalized.
        let src = to_float(rgb);
        let input: Tensor = tract_ndarray::Array4::from_shape_fn((1, 3, n, n), |(_, c, y, x)| {
            let v = bilinear(
                &src,
                w,
                h,
                c,
                (x as f32 + 0.5) * w as f32 / n as f32,
                (y as f32 + 0.5) * h as f32 / n as f32,
            );
            (v - mean[c]) / std[c]
        })
        .into();
        let out = self
            .plan
            .run(tvec!(input.into()))
            .map_err(|e| SegmentError::Model(self.spec.name.to_owned(), e.to_string()))?;
        let pred: Vec<f32> = out[0]
            .to_plain_array_view::<f32>()
            .map_err(|e| SegmentError::Model(self.spec.name.to_owned(), e.to_string()))?
            .iter()
            .copied()
            .collect();
        if pred.len() != n * n {
            return Err(SegmentError::Model(
                self.spec.name.to_owned(),
                format!("output has {} values, expected {}", pred.len(), n * n),
            ));
        }
        // Both models end in a sigmoid; ISNet's is applied in the graph.
        let pred = Alpha {
            width: n,
            height: n,
            data: pred.iter().map(|v| v.clamp(0.0, 1.0)).collect(),
        }
        .resample(w, h);
        Ok(refine(&src, w, h, &pred.data, 0.004))
    }
}

/// The shared subject model, loaded on first use (and again if models change).
pub fn subject(rgb: &[u8], w: usize, h: usize) -> Result<Alpha, SegmentError> {
    static LOADED: Mutex<Option<(PathBuf, Arc<Segmenter>)>> = Mutex::new(None);
    let dir = models_dir();
    let segmenter = {
        let mut loaded = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
        let current = installed(&dir);
        match &*loaded {
            Some((d, s)) if *d == dir && Some(s.spec) == current => s.clone(),
            _ => {
                let s = Arc::new(Segmenter::load(&dir)?);
                *loaded = Some((dir, s.clone()));
                s
            }
        }
    };
    segmenter.subject(rgb, w, h)
}

/// Which model [`subject`] would use, if any.
pub fn subject_model() -> Option<&'static ModelSpec> {
    installed(&models_dir())
}

/// sRGB bytes → floats 0–1, interleaved.
pub(crate) fn to_float(rgb: &[u8]) -> Vec<f32> {
    rgb.iter().map(|v| *v as f32 / 255.0).collect()
}

/// Bilinear sample of channel `c` at pixel position `(x, y)` (centers at +0.5).
fn bilinear(img: &[f32], w: usize, h: usize, c: usize, x: f32, y: f32) -> f32 {
    let fx = (x - 0.5).clamp(0.0, (w - 1) as f32);
    let fy = (y - 0.5).clamp(0.0, (h - 1) as f32);
    let (x0, y0) = (fx as usize, fy as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
    let at = |x: usize, y: usize| img[(y * w + x) * 3 + c];
    let top = at(x0, y0) + (at(x1, y0) - at(x0, y0)) * tx;
    let bottom = at(x0, y1) + (at(x1, y1) - at(x0, y1)) * tx;
    top + (bottom - top) * ty
}

/// Snap a soft mask to the image's edges: a guided filter (radius ~1% of the long
/// edge) against the image's luminance.
pub(crate) fn refine(rgb: &[f32], w: usize, h: usize, mask: &[f32], eps: f32) -> Alpha {
    let luma: Vec<f32> = rgb
        .chunks_exact(3)
        .map(|p| 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2])
        .collect();
    let r = (w.max(h) / 100).max(2);
    let ab = guided_filter(&luma, mask, w, h, r, eps);
    let data = luma
        .iter()
        .zip(&ab)
        .map(|(i, [a, b])| (a * i + b).clamp(0.0, 1.0))
        .collect();
    Alpha {
        width: w,
        height: h,
        data,
    }
}

/// Local standard deviation of `v` over a `(2r+1)²` window.
pub(crate) fn local_std(v: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let sq: Vec<f32> = v.iter().map(|x| x * x).collect();
    let (m, m2) = (box_filter(v, w, h, r), box_filter(&sq, w, h, r));
    m.iter()
        .zip(&m2)
        .map(|(a, b)| (b - a * a).max(0.0).sqrt())
        .collect()
}

/// One downloadable file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelFile {
    pub file: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
}

impl ModelSpec {
    pub fn files(&self) -> [ModelFile; 1] {
        [ModelFile {
            file: self.file,
            url: self.url,
            sha256: self.sha256,
            bytes: self.bytes,
        }]
    }
}

/// Download a model into `dir` with `curl`, checking its SHA-256. Skips it if it's
/// already there and intact.
pub fn fetch(spec: &ModelSpec, dir: &Path) -> Result<PathBuf, SegmentError> {
    fetch_file(&spec.files()[0], dir)
}

/// Download one file into `dir` with `curl`, checking its SHA-256 (skipped if it's
/// already there and intact).
pub fn fetch_file(spec: &ModelFile, dir: &Path) -> Result<PathBuf, SegmentError> {
    use sha2::Digest;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(spec.file);
    let verify = |p: &Path| -> Result<bool, SegmentError> {
        let mut f = std::fs::File::open(p)?;
        let mut hasher = sha2::Sha256::new();
        std::io::copy(&mut f, &mut hasher)?;
        let hex: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Ok(hex == spec.sha256)
    };
    if path.is_file() && verify(&path)? {
        return Ok(path);
    }
    let tmp = dir.join(format!("{}.part", spec.file));
    let status = std::process::Command::new("curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--output",
        ])
        .arg(&tmp)
        .arg(spec.url)
        .status()
        .map_err(|e| SegmentError::Download(format!("running curl: {e}")))?;
    if !status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(SegmentError::Download(format!(
            "curl failed ({status}) for {}",
            spec.url
        )));
    }
    if !verify(&tmp)? {
        let _ = std::fs::remove_file(&tmp);
        return Err(SegmentError::Download(format!(
            "{} doesn't match its checksum",
            spec.file
        )));
    }
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}
