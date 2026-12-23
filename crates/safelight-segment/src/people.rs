//! People: faces found by YuNet (MIT), each face parsed by an EasyPortrait model
//! (skin, brows, eyes, lips, teeth; SegFormer-B0 at 512 px, weights CC BY-SA 4.0),
//! hair, body skin and clothes by MediaPipe's selfie multiclass model (Apache-2.0),
//! eyes split into sclera and iris by brightness. All permissively licensed.
//!
//! Each pixel also gets an owner (see [`Owners`]): the person it belongs to, so a
//! mask can select one person's parts in a group.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use safelight_pipeline::masks::Alpha;
use tract_onnx::prelude::*;

use crate::{ModelFile, SegmentError, models_dir, to_float};

pub const PEOPLE: [ModelFile; 3] = [
    ModelFile {
        file: "face_detection_yunet_2023mar.onnx",
        url: "https://github.com/opencv/opencv_zoo/raw/main/models/face_detection_yunet/face_detection_yunet_2023mar.onnx",
        sha256: "8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4",
        bytes: 232_589,
    },
    ModelFile {
        file: "easyportrait_segformer_b0_fp_512.onnx",
        url: "https://huggingface.co/sadzip/EasyPortrait-ONNX/resolve/main/segformer_b0_fp_512.onnx",
        sha256: "6be671f5cd146ecaebc982d6f2598889e804bb3cb90a619fb95842afb7d22d0b",
        bytes: 15_181_982,
    },
    ModelFile {
        file: "selfie_multiclass_256x256.onnx",
        url: "https://huggingface.co/senty-au/selfie_multiclass_256x256-ONNX/resolve/main/onnx/model.onnx",
        sha256: "35ec1ecd9ee7f85073c99c00020b7f6751b69506eeacf683bc8665f6117f85b0",
        bytes: 16_454_560,
    },
];

pub fn installed(dir: &Path) -> bool {
    PEOPLE.iter().all(|f| dir.join(f.file).is_file())
}

/// The parts found (the people targets of detected masks).
pub use safelight_pipeline::masks::Target as Part;

type Plan = Arc<TypedRunnableModel>;

struct Models {
    faces: Plan,
    parse: Plan,
    body: Plan,
}

fn load_one(dir: &Path, file: &str, shape: &[usize]) -> Result<Plan, SegmentError> {
    let err = |e: TractError| SegmentError::Model(file.to_owned(), e.to_string());
    let mut m = tract_onnx::onnx()
        .with_ignore_value_info(true)
        .with_ignore_output_shapes(true)
        .model_for_path(dir.join(file))
        .map_err(err)?;
    m.set_input_fact(0, f32::fact(shape).into()).map_err(err)?;
    m.into_optimized()
        .map_err(err)?
        .into_runnable()
        .map_err(err)
}

fn shared() -> Result<Arc<Models>, SegmentError> {
    static LOADED: Mutex<Option<Arc<Models>>> = Mutex::new(None);
    let mut loaded = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(m) = &*loaded {
        return Ok(m.clone());
    }
    let dir = models_dir();
    if !installed(&dir) {
        return Err(SegmentError::NoModel(dir));
    }
    let m = Arc::new(Models {
        faces: load_one(&dir, PEOPLE[0].file, &[1, 3, 640, 640])?,
        parse: load_one(&dir, PEOPLE[1].file, &[1, 3, 512, 512])?,
        body: load_one(&dir, PEOPLE[2].file, &[1, 256, 256, 3])?,
    });
    *loaded = Some(m.clone());
    Ok(m)
}

fn run(plan: &Plan, input: Tensor, name: &str) -> Result<TVec<TValue>, SegmentError> {
    plan.run(tvec!(input.into()))
        .map_err(|e| SegmentError::Model(name.to_owned(), e.to_string()))
}

fn values(t: &TValue, name: &str) -> Result<Vec<f32>, SegmentError> {
    Ok(t.to_plain_array_view::<f32>()
        .map_err(|e| SegmentError::Model(name.to_owned(), e.to_string()))?
        .iter()
        .copied()
        .collect())
}

/// One alpha map per people part.
pub type Parts = Vec<(Part, Alpha)>;

/// A face: box `[x, y, w, h]` (image pixels) and confidence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Face {
    pub rect: [f32; 4],
    pub score: f32,
}

/// Bilinear sample of an interleaved float RGB image (0 outside).
fn sample(img: &[f32], w: usize, h: usize, x: f32, y: f32) -> [f32; 3] {
    if x < 0.0 || y < 0.0 || x >= w as f32 || y >= h as f32 {
        return [0.0; 3];
    }
    let (fx, fy) = (
        (x - 0.5).clamp(0.0, (w - 1) as f32),
        (y - 0.5).clamp(0.0, (h - 1) as f32),
    );
    let (x0, y0) = (fx as usize, fy as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
    let at = |x: usize, y: usize, c: usize| img[(y * w + x) * 3 + c];
    [0, 1, 2].map(|c| {
        let top = at(x0, y0, c) + (at(x1, y0, c) - at(x0, y0, c)) * tx;
        let bottom = at(x0, y1, c) + (at(x1, y1, c) - at(x0, y1, c)) * tx;
        top + (bottom - top) * ty
    })
}

/// Faces with YuNet on the image letterboxed into 640 × 640.
fn faces(m: &Models, img: &[f32], w: usize, h: usize) -> Result<Vec<Face>, SegmentError> {
    const N: usize = 640;
    let s = N as f32 / w.max(h) as f32;
    // BGR, 0–255.
    let input: Tensor = tract_ndarray::Array4::from_shape_fn((1, 3, N, N), |(_, c, y, x)| {
        let p = sample(img, w, h, (x as f32 + 0.5) / s, (y as f32 + 0.5) / s);
        p[2 - c] * 255.0
    })
    .into();
    let out = run(&m.faces, input, "yunet")?;
    let v: Vec<Vec<f32>> = out
        .iter()
        .map(|t| values(t, "yunet"))
        .collect::<Result<_, _>>()?;
    let mut found = Vec::new();
    for (k, stride) in [8usize, 16, 32].into_iter().enumerate() {
        let cols = N / stride;
        for idx in 0..cols * cols {
            let (cls, obj) = (v[k][idx].clamp(0.0, 1.0), v[3 + k][idx].clamp(0.0, 1.0));
            let score = (cls * obj).sqrt();
            if score < 0.6 {
                continue;
            }
            let (r, c) = ((idx / cols) as f32, (idx % cols) as f32);
            let b = &v[6 + k][idx * 4..idx * 4 + 4];
            let st = stride as f32;
            let (cx, cy) = ((c + b[0]) * st, (r + b[1]) * st);
            let (bw, bh) = (b[2].exp() * st, b[3].exp() * st);
            let rect = [(cx - bw / 2.0) / s, (cy - bh / 2.0) / s, bw / s, bh / s];
            if rect[2].min(rect[3]) >= 12.0 {
                found.push(Face { rect, score });
            }
        }
    }
    // Non-maximum suppression.
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    let iou = |a: &[f32; 4], b: &[f32; 4]| {
        let ix = (a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0]);
        let iy = (a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1]);
        let inter = ix.max(0.0) * iy.max(0.0);
        inter / (a[2] * a[3] + b[2] * b[3] - inter).max(1e-6)
    };
    let mut kept: Vec<Face> = Vec::new();
    for f in found {
        if kept.iter().all(|k| iou(&k.rect, &f.rect) < 0.3) {
            kept.push(f);
        }
    }
    Ok(kept)
}

/// Softmax over `classes` planes of `n × n` (NCHW `[classes, n, n]` or NHWC).
fn softmax(v: &[f32], classes: usize, n: usize, nhwc: bool) -> Vec<Vec<f32>> {
    let mut out = vec![vec![0.0f32; n * n]; classes];
    for i in 0..n * n {
        let at = |c: usize| {
            if nhwc {
                v[i * classes + c]
            } else {
                v[c * n * n + i]
            }
        };
        let max = (0..classes).map(at).fold(f32::NEG_INFINITY, f32::max);
        let sum: f32 = (0..classes).map(|c| (at(c) - max).exp()).sum();
        for (c, plane) in out.iter_mut().enumerate() {
            plane[i] = (at(c) - max).exp() / sum;
        }
    }
    out
}

/// A square crop `[x, y, side]` (image pixels) mapped to an `n × n` model input.
struct Crop {
    x: f32,
    y: f32,
    side: f32,
    n: usize,
}

impl Crop {
    /// Paste class probabilities back (max), fading out near the crop's border.
    fn paste(&self, planes: &[(usize, &[f32])], out: &mut [Vec<f32>], w: usize, h: usize) {
        let (x0, y0) = (
            self.x.floor().max(0.0) as usize,
            self.y.floor().max(0.0) as usize,
        );
        let x1 = ((self.x + self.side).ceil() as usize).min(w);
        let y1 = ((self.y + self.side).ceil() as usize).min(h);
        let n = self.n as f32;
        for y in y0..y1 {
            for x in x0..x1 {
                let (u, v) = (
                    (x as f32 + 0.5 - self.x) / self.side,
                    (y as f32 + 0.5 - self.y) / self.side,
                );
                if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                    continue;
                }
                let edge = (u.min(1.0 - u).min(v).min(1.0 - v) / 0.08).min(1.0);
                let (fx, fy) = (
                    (u * n - 0.5).clamp(0.0, n - 1.0),
                    (v * n - 0.5).clamp(0.0, n - 1.0),
                );
                let (ix, iy) = (fx as usize, fy as usize);
                let (jx, jy) = ((ix + 1).min(self.n - 1), (iy + 1).min(self.n - 1));
                let (tx, ty) = (fx - ix as f32, fy - iy as f32);
                for (target, plane) in planes {
                    let at = |x: usize, y: usize| plane[y * self.n + x];
                    let top = at(ix, iy) + (at(jx, iy) - at(ix, iy)) * tx;
                    let bottom = at(ix, jy) + (at(jx, jy) - at(ix, jy)) * tx;
                    let p = (top + (bottom - top) * ty) * edge;
                    let cell = &mut out[*target][y * w + x];
                    *cell = cell.max(p);
                }
            }
        }
    }
}

/// EasyPortrait's face-parsing classes, in output order.
const EP_SKIN: usize = 1;
const EP_BROWS: [usize; 2] = [2, 3];
const EP_EYES: [usize; 2] = [4, 5];
const EP_LIPS: usize = 6;
const EP_TEETH: usize = 7;
/// MediaPipe selfie multiclass classes.
const MP_BACKGROUND: usize = 0;
const MP_HAIR: usize = 1;
const MP_BODY_SKIN: usize = 2;
const MP_CLOTHES: usize = 4;

/// What [`people`] finds.
pub struct People {
    /// One alpha map per [`Part`], at the image's size, covering everyone.
    pub parts: Parts,
    /// Faces, left to right.
    pub faces: Vec<Face>,
    /// Whose each pixel is.
    pub owners: Owners,
}

/// People's parts in a `w × h` sRGB image (display orientation).
pub fn people(rgb: &[u8], w: usize, h: usize) -> Result<People, SegmentError> {
    let m = shared()?;
    let img = to_float(rgb);
    let mut faces = faces(&m, &img, w, h)?;
    // Left to right (by center), so "person 2" means the same one every time.
    faces.sort_by(|a, b| (a.rect[0] + a.rect[2] / 2.0).total_cmp(&(b.rect[0] + b.rect[2] / 2.0)));
    faces.truncate(Owners::MAX_PEOPLE);
    // Working planes, indexed by Part's position in Part::PEOPLE.
    let idx = |p: Part| Part::PEOPLE.iter().position(|q| *q == p).expect("part");
    let mut planes = vec![vec![0.0f32; w * h]; Part::PEOPLE.len()];
    let mut eyes = vec![0.0f32; w * h];

    // Face parts, per face.
    const EP_N: usize = 512;
    let mean = [143.552_67f32, 132.967_06, 126.949_24];
    let std = [60.262_535f32, 60.327_404, 59.309_887];
    for f in &faces {
        let side = 1.9 * f.rect[2].max(f.rect[3]);
        let crop = Crop {
            x: f.rect[0] + f.rect[2] / 2.0 - side / 2.0,
            y: f.rect[1] + f.rect[3] / 2.0 - side / 2.0,
            side,
            n: EP_N,
        };
        // BGR, normalized.
        let input: Tensor =
            tract_ndarray::Array4::from_shape_fn((1, 3, EP_N, EP_N), |(_, c, y, x)| {
                let p = sample(
                    &img,
                    w,
                    h,
                    crop.x + (x as f32 + 0.5) / EP_N as f32 * side,
                    crop.y + (y as f32 + 0.5) / EP_N as f32 * side,
                );
                (p[2 - c] * 255.0 - mean[c]) / std[c]
            })
            .into();
        let out = run(&m.parse, input, "easyportrait")?;
        let classes = out[0].shape()[1];
        let p = softmax(&values(&out[0], "easyportrait")?, classes, EP_N, false);
        let brows: Vec<f32> = (0..EP_N * EP_N)
            .map(|i| p[EP_BROWS[0]][i] + p[EP_BROWS[1]][i])
            .collect();
        let eye: Vec<f32> = (0..EP_N * EP_N)
            .map(|i| p[EP_EYES[0]][i] + p[EP_EYES[1]][i])
            .collect();
        let mut targets = std::mem::take(&mut planes);
        targets.push(std::mem::take(&mut eyes));
        let eyes_at = targets.len() - 1;
        crop.paste(
            &[
                (idx(Part::FaceSkin), &p[EP_SKIN]),
                (idx(Part::Eyebrows), &brows),
                (idx(Part::Lips), &p[EP_LIPS]),
                (idx(Part::Teeth), &p[EP_TEETH]),
                (eyes_at, &eye),
            ],
            &mut targets,
            w,
            h,
        );
        eyes = targets.pop().expect("eyes");
        planes = targets;
    }

    // Hair, body skin, clothes: the whole picture, plus a crop around each person
    // (head and shoulders) for detail.
    const MP_N: usize = 256;
    let body = |x: f32, y: f32, sw: f32, sh: f32| -> Result<Vec<Vec<f32>>, SegmentError> {
        let input: Tensor =
            tract_ndarray::Array4::from_shape_fn((1, MP_N, MP_N, 3), |(_, y2, x2, c)| {
                sample(
                    &img,
                    w,
                    h,
                    x + (x2 as f32 + 0.5) / MP_N as f32 * sw,
                    y + (y2 as f32 + 0.5) / MP_N as f32 * sh,
                )[c]
            })
            .into();
        let out = run(&m.body, input, "selfie multiclass")?;
        Ok(softmax(
            &values(&out[0], "selfie multiclass")?,
            6,
            MP_N,
            true,
        ))
    };
    let whole = body(0.0, 0.0, w as f32, h as f32)?;
    // The whole picture is stretched into the square: paste with that mapping.
    for y in 0..h {
        for x in 0..w {
            let (u, v) = ((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
            let (ix, iy) = (
                ((u * MP_N as f32) as usize).min(MP_N - 1),
                ((v * MP_N as f32) as usize).min(MP_N - 1),
            );
            for (part, class) in [
                (Part::Hair, MP_HAIR),
                (Part::BodySkin, MP_BODY_SKIN),
                (Part::Clothes, MP_CLOTHES),
            ] {
                let cell = &mut planes[idx(part)][y * w + x];
                *cell = cell.max(whole[class][iy * MP_N + ix]);
            }
            let cell = &mut planes[idx(Part::Person)][y * w + x];
            *cell = cell.max(1.0 - whole[MP_BACKGROUND][iy * MP_N + ix]);
        }
    }
    for f in &faces {
        let side = 3.2 * f.rect[2].max(f.rect[3]);
        let crop = Crop {
            x: f.rect[0] + f.rect[2] / 2.0 - side / 2.0,
            y: f.rect[1] + f.rect[3] * 0.8 - side / 2.0,
            side,
            n: MP_N,
        };
        let p = body(crop.x, crop.y, side, side)?;
        let person: Vec<f32> = p[MP_BACKGROUND].iter().map(|b| 1.0 - b).collect();
        crop.paste(
            &[
                (idx(Part::Person), &person),
                (idx(Part::Hair), &p[MP_HAIR]),
                (idx(Part::BodySkin), &p[MP_BODY_SKIN]),
                (idx(Part::Clothes), &p[MP_CLOTHES]),
            ],
            &mut planes,
            w,
            h,
        );
    }

    // Eyes → sclera (bright) and iris & pupil (dark), per face's eye pixels.
    let luma: Vec<f32> = img
        .chunks_exact(3)
        .map(|p| 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2])
        .collect();
    for f in &faces {
        let (x0, y0) = (f.rect[0].max(0.0) as usize, f.rect[1].max(0.0) as usize);
        let x1 = ((f.rect[0] + f.rect[2]) as usize).min(w);
        let y1 = ((f.rect[1] + f.rect[3]) as usize).min(h);
        let mut l: Vec<f32> = (y0..y1)
            .flat_map(|y| (x0..x1).map(move |x| y * w + x))
            .filter(|&i| eyes[i] > 0.5)
            .map(|i| luma[i])
            .collect();
        if l.len() < 8 {
            continue;
        }
        l.sort_unstable_by(f32::total_cmp);
        let t = (l[l.len() / 4] + l[l.len() * 9 / 10]) / 2.0;
        let soft = (l[l.len() * 9 / 10] - l[l.len() / 4]).max(0.02) * 0.15;
        for y in y0..y1 {
            for x in x0..x1 {
                let i = y * w + x;
                if eyes[i] <= 0.0 {
                    continue;
                }
                let bright = ((luma[i] - (t - soft)) / (2.0 * soft)).clamp(0.0, 1.0);
                planes[idx(Part::Sclera)][i] = planes[idx(Part::Sclera)][i].max(eyes[i] * bright);
                planes[idx(Part::Iris)][i] =
                    planes[idx(Part::Iris)][i].max(eyes[i] * (1.0 - bright));
            }
        }
    }

    // The whole person covers every part found.
    let person = idx(Part::Person);
    for i in 0..w * h {
        let most = (0..planes.len())
            .filter(|&k| k != person)
            .map(|k| planes[k][i])
            .fold(0.0f32, f32::max);
        planes[person][i] = planes[person][i].max(most);
    }
    let owners = Owners::new(&planes[person], w, h, &faces);
    // Snap to the photo's edges: fine parts with a small radius, big ones larger.
    let maps = Part::PEOPLE
        .iter()
        .zip(planes)
        .map(|(part, plane)| {
            let fine = !matches!(
                part,
                Part::Person | Part::Hair | Part::BodySkin | Part::Clothes
            );
            let r = if fine {
                (w.max(h) / 600).max(1)
            } else {
                (w.max(h) / 150).max(2)
            };
            (*part, refine_with(&img, w, h, &plane, r))
        })
        .collect();
    Ok(People {
        parts: maps,
        faces,
        owners,
    })
}

/// Guided filter of a mask against the image's luminance with radius `r`.
pub(crate) fn refine_with(rgb: &[f32], w: usize, h: usize, mask: &[f32], r: usize) -> Alpha {
    let luma: Vec<f32> = rgb
        .chunks_exact(3)
        .map(|p| 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2])
        .collect();
    let ab = safelight_pipeline::local::guided_filter(&luma, mask, w, h, r, 0.002);
    Alpha {
        width: w,
        height: h,
        data: luma
            .iter()
            .zip(&ab)
            .map(|(i, [a, b])| (a * i + b).clamp(0.0, 1.0))
            .collect(),
    }
}

/// Who each pixel belongs to, on a small grid: label `k` is the `k`th face (from 1),
/// 0 nobody (no faces found). Every pixel goes to the nearest face, measured along
/// the people's silhouettes (crossing background costs much more), with sideways
/// steps costing double: bodies hang below faces, so a person's body stays theirs
/// even beside someone nearer the camera, and touching people split between them.
#[derive(Debug, Clone, PartialEq)]
pub struct Owners {
    pub width: usize,
    pub height: usize,
    pub labels: Vec<u8>,
    /// Face boxes `[x, y, w, h]` as fractions of the image, left to right.
    pub faces: Vec<[f32; 4]>,
}

impl Owners {
    /// Long edge of the grid.
    pub const EDGE: usize = 512;
    /// Most people told apart.
    pub const MAX_PEOPLE: usize = 250;

    /// Owners for `faces` (image pixels) over `person` (the people's probability,
    /// `w × h`).
    pub fn new(person: &[f32], w: usize, h: usize, faces: &[Face]) -> Owners {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;
        let s = (Self::EDGE as f32 / w.max(h) as f32).min(1.0);
        let ow = ((w as f32 * s).round() as usize).max(1);
        let oh = ((h as f32 * s).round() as usize).max(1);
        // Mean person probability over each cell.
        let mut sum = vec![(0.0f32, 0u32); ow * oh];
        for y in 0..h {
            let cy = (y * oh / h).min(oh - 1);
            for x in 0..w {
                let c = &mut sum[cy * ow + (x * ow / w).min(ow - 1)];
                c.0 += person[y * w + x];
                c.1 += 1;
            }
        }
        let inside: Vec<bool> = sum.iter().map(|(v, n)| *v > 0.5 * *n as f32).collect();
        let boxes: Vec<[f32; 4]> = faces
            .iter()
            .take(Self::MAX_PEOPLE)
            .map(|f| {
                [
                    f.rect[0] / w as f32,
                    f.rect[1] / h as f32,
                    f.rect[2] / w as f32,
                    f.rect[3] / h as f32,
                ]
            })
            .collect();
        let mut labels = vec![0u8; ow * oh];
        let mut dist = vec![u64::MAX; ow * oh];
        let mut heap = BinaryHeap::new();
        // Seeds: each face's box (the first face claims any overlap).
        for (k, b) in boxes.iter().enumerate() {
            let x0 = ((b[0] * ow as f32).floor().max(0.0) as usize).min(ow - 1);
            let y0 = ((b[1] * oh as f32).floor().max(0.0) as usize).min(oh - 1);
            let x1 = (((b[0] + b[2]) * ow as f32).ceil() as usize).clamp(x0 + 1, ow);
            let y1 = (((b[1] + b[3]) * oh as f32).ceil() as usize).clamp(y0 + 1, oh);
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = y * ow + x;
                    if dist[i] == u64::MAX {
                        dist[i] = 0;
                        labels[i] = k as u8 + 1;
                        heap.push(Reverse((0u64, i)));
                    }
                }
            }
        }
        // (dx, dy, cost): sideways costs double.
        const STEPS: [(isize, isize, u64); 8] = [
            (-1, 0, 256),
            (1, 0, 256),
            (0, -1, 128),
            (0, 1, 128),
            (-1, -1, 286),
            (1, -1, 286),
            (-1, 1, 286),
            (1, 1, 286),
        ];
        while let Some(Reverse((d, i))) = heap.pop() {
            if d > dist[i] {
                continue;
            }
            let (x, y) = ((i % ow) as isize, (i / ow) as isize);
            let k = labels[i];
            for (dx, dy, cost) in STEPS {
                let (nx, ny) = (x + dx, y + dy);
                if nx < 0 || ny < 0 || nx >= ow as isize || ny >= oh as isize {
                    continue;
                }
                let j = ny as usize * ow + nx as usize;
                // Background is costly to cross: people with a gap between stay apart.
                let step = if inside[j] { cost } else { cost * 8 };
                if d + step < dist[j] {
                    dist[j] = d + step;
                    labels[j] = k;
                    heap.push(Reverse((d + step, j)));
                }
            }
        }
        Owners {
            width: ow,
            height: oh,
            labels,
            faces: boxes,
        }
    }

    /// Who's at `point` (fractions of the image): a label, or `None` with no faces.
    pub fn at(&self, point: [f32; 2]) -> Option<u8> {
        let x = ((point[0].max(0.0) * self.width as f32) as usize).min(self.width - 1);
        let y = ((point[1].max(0.0) * self.height as f32) as usize).min(self.height - 1);
        Some(self.labels[y * self.width + x]).filter(|&l| l > 0)
    }

    /// How much each pixel belongs to `label` (0–1, soft at the seams between
    /// people), at `width × height`.
    pub fn weight(&self, label: u8, width: usize, height: usize) -> Alpha {
        let (w, h) = (self.width, self.height);
        let mut a: Vec<f32> = self
            .labels
            .iter()
            .map(|&l| if l == label { 1.0 } else { 0.0 })
            .collect();
        // Two box passes (radius 2 cells, about a tent): a soft seam.
        for _ in 0..2 {
            a = safelight_pipeline::local::box_filter(&a, w, h, 2);
        }
        Alpha {
            width: w,
            height: h,
            data: a,
        }
        .resample(width, height)
    }

    /// Serialized: `"OWN1"`, width, height, face count (u32 LE), the face boxes (f32
    /// LE), then one label byte per cell.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = b"OWN1".to_vec();
        for v in [self.width, self.height, self.faces.len()] {
            out.extend_from_slice(&(v as u32).to_le_bytes());
        }
        for v in self.faces.iter().flatten() {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.labels);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Owners> {
        if bytes.get(0..4)? != b"OWN1" {
            return None;
        }
        let word = |at: usize| -> Option<[u8; 4]> { bytes.get(at..at + 4)?.try_into().ok() };
        let (width, height, count) = (
            u32::from_le_bytes(word(4)?) as usize,
            u32::from_le_bytes(word(8)?) as usize,
            u32::from_le_bytes(word(12)?) as usize,
        );
        if count > Self::MAX_PEOPLE {
            return None;
        }
        let mut faces = Vec::with_capacity(count);
        for k in 0..count {
            let at = 16 + k * 16;
            faces.push([0, 1, 2, 3].map(|c| word(at + c * 4).map(f32::from_le_bytes)));
        }
        let faces: Vec<[f32; 4]> = faces
            .into_iter()
            .map(|f| Some([f[0]?, f[1]?, f[2]?, f[3]?]))
            .collect::<Option<_>>()?;
        let labels = bytes.get(16 + count * 16..)?.to_vec();
        (width > 0 && labels.len() == width * height).then_some(Owners {
            width,
            height,
            labels,
            faces,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face(x: f32, y: f32, size: f32) -> Face {
        Face {
            rect: [x, y, size, size],
            score: 1.0,
        }
    }

    /// Two people side by side, touching at the shoulders.
    fn two_people(w: usize, h: usize) -> Vec<f32> {
        let mut person = vec![0.0f32; w * h];
        for y in 0..h {
            for x in 0..w {
                // Heads (circles) and bodies (rectangles below), meeting at x = 200.
                let head =
                    |cx: f32| ((x as f32 - cx).powi(2) + (y as f32 - 60.0).powi(2)).sqrt() < 30.0;
                let body = y > 85 && (100..300).contains(&x);
                if head(130.0) || head(270.0) || body {
                    person[y * w + x] = 1.0;
                }
            }
        }
        person
    }

    #[test]
    fn owners_split_touching_people_and_round_trip() {
        let (w, h) = (400, 300);
        let person = two_people(w, h);
        let faces = [face(105.0, 35.0, 50.0), face(245.0, 35.0, 50.0)];
        let o = Owners::new(&person, w, h, &faces);
        assert_eq!(
            (o.width, o.height),
            (400, 300),
            "small images aren't enlarged"
        );
        // Each body goes with its head; the seam is near the middle.
        assert_eq!(o.at([130.0 / 400.0, 250.0 / 300.0]), Some(1));
        assert_eq!(o.at([270.0 / 400.0, 250.0 / 300.0]), Some(2));
        let seam = (100..300)
            .find(|&x| o.labels[200 * w + x] == 2)
            .expect("a seam");
        assert!((190..=210).contains(&seam), "seam at {seam}");
        // Background is someone's too (the nearest).
        assert_eq!(o.at([0.01, 0.01]), Some(1));
        assert_eq!(o.at([0.99, 0.01]), Some(2));
        // Weights: 1 inside, soft at the seam, and the people's add up to 1.
        let (a, b) = (o.weight(1, w, h), o.weight(2, w, h));
        assert!(a.data[250 * w + 130] > 0.99 && b.data[250 * w + 130] < 0.01);
        let at_seam = a.data[200 * w + seam];
        assert!((0.2..0.8).contains(&at_seam), "{at_seam}");
        assert!(
            a.data
                .iter()
                .zip(&b.data)
                .all(|(x, y)| (x + y - 1.0).abs() < 1e-4)
        );
        // Saved and read back.
        assert_eq!(Owners::from_bytes(&o.to_bytes()), Some(o.clone()));
        assert_eq!(Owners::from_bytes(&o.to_bytes()[..30]), None);
        // No faces: nobody.
        let none = Owners::new(&person, w, h, &[]);
        assert_eq!(none.at([0.5, 0.5]), None);
    }

    #[test]
    fn a_body_stays_with_its_face_beside_someone_bigger() {
        // A big person in front (left) and a small one behind (right), touching: the
        // small one's body is the column under their face.
        let (w, h) = (400, 300);
        let mut person = vec![0.0f32; w * h];
        for y in 0..h {
            for x in 0..w {
                let big =
                    (y >= 40 && (60..180).contains(&x)) || (y >= 160 && (20..290).contains(&x));
                let small = y >= 60 && (290..340).contains(&x);
                if big || small {
                    person[y * w + x] = 1.0;
                }
            }
        }
        let faces = [face(60.0, 40.0, 120.0), face(300.0, 60.0, 30.0)];
        let o = Owners::new(&person, w, h, &faces);
        for y in [120, 200, 290] {
            assert_eq!(o.labels[y * w + 315], 2, "small body at row {y}");
            assert_eq!(o.labels[y * w + 120], 1, "big body at row {y}");
        }
        assert_eq!(o.labels[250 * w + 250], 1, "big shoulder");
    }
}
