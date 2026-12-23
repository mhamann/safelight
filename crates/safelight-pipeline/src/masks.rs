//! Local adjustments: linear-gradient, radial, brush and detected (subject/sky) masks.
//!
//! A mask's geometry lives on the *displayed* photo (EXIF orientation applied,
//! uncropped): points in fractions of its width/height, radii in fractions of its long
//! edge. Rendering evaluates masks per pixel through a [`MaskFrame`], the affine map from
//! a render's pixels to display coordinates in long-edge units (so circles stay round),
//! which accounts for orientation and for renders of part of the photo (100% zoom
//! tiles, server regions).
//!
//! Each mask carries its own adjustments, weighted by the mask (0–1) and summed over
//! masks: exposure (EV), contrast, highlights, shadows, temperature, tint and
//! saturation. Highlights and shadows work like the global ones (process version 2):
//! by the brightness of the pixel's neighborhood (the tone guide's base layer), so
//! local contrast survives.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Most masks per photo (the GPU's fixed uniform array).
pub const MAX_MASKS: usize = 8;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MaskShape {
    /// Full effect on the `start` side, fading to none at `end` (display fractions).
    Linear { start: [f32; 2], end: [f32; 2] },
    /// An ellipse: center (display fractions), radii (long-edge fractions), rotation
    /// (degrees), and how much of the radius fades (0 = hard edge, 1 = all of it).
    Radial {
        center: [f32; 2],
        radius: [f32; 2],
        angle: f32,
        feather: f32,
    },
    /// Painted: strokes rasterized into an alpha map (see [`Stroke`]).
    Brush { strokes: Vec<Stroke> },
    /// What a detector found (the photo's subject, or its sky), refined by brush
    /// strokes painted over it. The detection itself isn't stored: callers attach it
    /// before rendering (see [`DevelopSettings::attach_detections`]); unattached it
    /// counts as nothing detected.
    ///
    /// [`DevelopSettings::attach_detections`]: crate::DevelopSettings::attach_detections
    Detected {
        target: Target,
        #[serde(default)]
        strokes: Vec<Stroke>,
        /// People parts: whose, as a point on that person (display fractions, like
        /// Lightroom's reference point); `None` is everyone. Ignored for others.
        #[serde(default)]
        person: Option<[f32; 2]>,
        #[serde(skip)]
        detection: Attached,
    },
}

impl MaskShape {
    /// A detected mask with nothing painted over it.
    pub fn detected(target: Target) -> MaskShape {
        MaskShape::Detected {
            target,
            strokes: Vec::new(),
            person: None,
            detection: Attached::default(),
        }
    }

    /// The detection a detected mask renders through (`None` for other shapes).
    pub fn detect(&self) -> Option<Detect> {
        match self {
            MaskShape::Detected { target, person, .. } => Some(Detect {
                target: *target,
                person: person.filter(|_| target.is_people()),
            }),
            _ => None,
        }
    }

    /// Brush strokes, for shapes that take them (brush and detected masks).
    pub fn strokes(&self) -> Option<&Vec<Stroke>> {
        match self {
            MaskShape::Brush { strokes } | MaskShape::Detected { strokes, .. } => Some(strokes),
            _ => None,
        }
    }

    pub fn strokes_mut(&mut self) -> Option<&mut Vec<Stroke>> {
        match self {
            MaskShape::Brush { strokes } | MaskShape::Detected { strokes, .. } => Some(strokes),
            _ => None,
        }
    }

    /// Evaluated through an alpha map (rasterized per render) rather than a formula.
    pub fn uses_alpha(&self) -> bool {
        self.strokes().is_some()
    }
}

impl MaskShape {
    /// The alpha map this shape renders through, for a display of `size`.
    pub fn alpha(&self, size: [f32; 2]) -> Option<Alpha> {
        match self {
            MaskShape::Brush { strokes } => Some(Alpha::paint(strokes, size)),
            MaskShape::Detected {
                strokes, detection, ..
            } => Some(Alpha::paint_over(detection.0.as_deref(), strokes, size)),
            _ => None,
        }
    }
}

/// What a detected mask selects: the subject, the sky, or a part of the people in
/// the photo (as Lightroom's Select People offers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Target {
    Subject,
    Sky,
    Person,
    FaceSkin,
    BodySkin,
    Eyebrows,
    Sclera,
    Iris,
    Lips,
    Teeth,
    Hair,
    Clothes,
    // Landscape (beyond the sky):
    Water,
    Vegetation,
    Mountains,
    Architecture,
    NaturalGround,
    ArtificialGround,
}

impl Target {
    /// The landscape categories (found together, by the landscape model).
    pub const LANDSCAPE: [Target; 6] = [
        Target::Water,
        Target::Vegetation,
        Target::Mountains,
        Target::Architecture,
        Target::NaturalGround,
        Target::ArtificialGround,
    ];

    pub fn is_landscape(self) -> bool {
        Target::LANDSCAPE.contains(&self)
    }

    pub const ALL: [Target; 18] = [
        Target::Subject,
        Target::Sky,
        Target::Person,
        Target::FaceSkin,
        Target::BodySkin,
        Target::Eyebrows,
        Target::Sclera,
        Target::Iris,
        Target::Lips,
        Target::Teeth,
        Target::Hair,
        Target::Clothes,
        Target::Water,
        Target::Vegetation,
        Target::Mountains,
        Target::Architecture,
        Target::NaturalGround,
        Target::ArtificialGround,
    ];

    /// The people parts (found together, by the people models).
    pub const PEOPLE: [Target; 10] = [
        Target::Person,
        Target::FaceSkin,
        Target::BodySkin,
        Target::Eyebrows,
        Target::Sclera,
        Target::Iris,
        Target::Lips,
        Target::Teeth,
        Target::Hair,
        Target::Clothes,
    ];

    pub fn is_people(self) -> bool {
        Target::PEOPLE.contains(&self)
    }

    pub fn name(self) -> &'static str {
        match self {
            Target::Subject => "subject",
            Target::Sky => "sky",
            Target::Person => "person",
            Target::FaceSkin => "face-skin",
            Target::BodySkin => "body-skin",
            Target::Eyebrows => "eyebrows",
            Target::Sclera => "sclera",
            Target::Iris => "iris",
            Target::Lips => "lips",
            Target::Teeth => "teeth",
            Target::Hair => "hair",
            Target::Clothes => "clothes",
            Target::Water => "water",
            Target::Vegetation => "vegetation",
            Target::Mountains => "mountains",
            Target::Architecture => "architecture",
            Target::NaturalGround => "natural-ground",
            Target::ArtificialGround => "artificial-ground",
        }
    }

    /// For people: what's shown.
    pub fn label(self) -> &'static str {
        match self {
            Target::Subject => "Subject",
            Target::Sky => "Sky",
            Target::Person => "People",
            Target::FaceSkin => "Face skin",
            Target::BodySkin => "Body skin",
            Target::Eyebrows => "Eyebrows",
            Target::Sclera => "Eye sclera",
            Target::Iris => "Iris & pupil",
            Target::Lips => "Lips",
            Target::Teeth => "Teeth",
            Target::Hair => "Hair",
            Target::Clothes => "Clothes",
            Target::Water => "Water",
            Target::Vegetation => "Vegetation",
            Target::Mountains => "Mountains",
            Target::Architecture => "Architecture",
            Target::NaturalGround => "Natural ground",
            Target::ArtificialGround => "Artificial ground",
        }
    }

    pub fn from_name(s: &str) -> Option<Target> {
        Target::ALL.into_iter().find(|t| t.name() == s)
    }
}

/// What a detected mask needs attached: a target's detection, for everyone or (people
/// parts) one person.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Detect {
    pub target: Target,
    /// A point on the person (display fractions).
    pub person: Option<[f32; 2]>,
}

impl Detect {
    pub fn all(target: Target) -> Detect {
        Detect {
            target,
            person: None,
        }
    }

    /// The person's point as text (`"0.6516,0.5269"`), for keys and URLs: four places
    /// is well within a pixel of the owner grid, and keeps equal points equal.
    pub fn person_key(&self) -> Option<String> {
        self.person.map(|[x, y]| format!("{x:.4},{y:.4}"))
    }

    /// Parse [`Self::person_key`].
    pub fn parse_person(s: &str) -> Option<[f32; 2]> {
        let (x, y) = s.split_once(',')?;
        let p = [x.trim().parse().ok()?, y.trim().parse().ok()?];
        p.iter().all(|v: &f32| (0.0..=1.0).contains(v)).then_some(p)
    }
}

/// A detection attached to a mask for rendering. Not part of the edit: it compares
/// equal to any other, so attaching one never makes settings look changed.
#[derive(Debug, Clone, Default)]
pub struct Attached(pub Option<Arc<Alpha>>);

impl PartialEq for Attached {
    fn eq(&self, _: &Attached) -> bool {
        true
    }
}

impl Attached {
    /// Whether both hold the same detection (by identity; `==` ignores it).
    pub fn same(&self, other: &Attached) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

/// One brush stroke: a polyline on the displayed photo (fractions), its radius
/// (long-edge fraction) and feather (0 hard … 1 soft); erasing strokes remove mask.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stroke {
    pub points: Vec<[f32; 2]>,
    pub radius: f32,
    pub feather: f32,
    #[serde(default)]
    pub erase: bool,
}

/// Where a pixel is for masks: display position and size (long-edge units), and
/// the brush masks' alpha maps.
pub type MaskAt<'a> = ([f32; 2], [f32; 2], &'a [Option<Alpha>]);

/// Long edge of brush masks' alpha maps.
pub const BRUSH_EDGE: usize = 1024;

/// A rasterized brush mask on the displayed photo (`width × height` covers it).
#[derive(Debug, Clone, PartialEq)]
pub struct Alpha {
    pub width: usize,
    pub height: usize,
    pub data: Vec<f32>,
}

impl Alpha {
    /// The alpha map size for a display of `size` (long-edge units).
    pub fn dims(size: [f32; 2]) -> (usize, usize) {
        (
            ((BRUSH_EDGE as f32 * size[0]).round() as usize).clamp(1, BRUSH_EDGE),
            ((BRUSH_EDGE as f32 * size[1]).round() as usize).clamp(1, BRUSH_EDGE),
        )
    }

    /// Rasterize strokes for a display of `size` (long-edge units).
    pub fn paint(strokes: &[Stroke], size: [f32; 2]) -> Alpha {
        Alpha::paint_over(None, strokes, size)
    }

    /// Rasterize strokes over `base` (a detection, resampled to this display's alpha
    /// map size), or over nothing.
    pub fn paint_over(base: Option<&Alpha>, strokes: &[Stroke], size: [f32; 2]) -> Alpha {
        let (w, h) = Alpha::dims(size);
        let mut data = match base {
            Some(b) => b.resample(w, h).data,
            None => vec![0.0f32; w * h],
        };
        // Long-edge units → alpha pixels.
        let px = BRUSH_EDGE as f32;
        for s in strokes {
            let r = (s.radius * px).max(0.5);
            let inner = r * (1.0 - s.feather.clamp(0.0, 1.0));
            let pts: Vec<[f32; 2]> = s
                .points
                .iter()
                .map(|p| [p[0] * size[0] * px, p[1] * size[1] * px])
                .collect();
            let segments: Vec<([f32; 2], [f32; 2])> = match pts.len() {
                0 => Vec::new(),
                1 => vec![(pts[0], pts[0])],
                _ => pts.windows(2).map(|w| (w[0], w[1])).collect(),
            };
            for (a, b) in segments {
                let (x0, x1) = (a[0].min(b[0]) - r, a[0].max(b[0]) + r);
                let (y0, y1) = (a[1].min(b[1]) - r, a[1].max(b[1]) + r);
                let d = [b[0] - a[0], b[1] - a[1]];
                let len2 = d[0] * d[0] + d[1] * d[1];
                for y in (y0.floor().max(0.0) as usize)..(y1.ceil().max(0.0) as usize).min(h) {
                    for x in (x0.floor().max(0.0) as usize)..(x1.ceil().max(0.0) as usize).min(w) {
                        let p = [x as f32 + 0.5, y as f32 + 0.5];
                        let t = if len2 > 0.0 {
                            (((p[0] - a[0]) * d[0] + (p[1] - a[1]) * d[1]) / len2).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let q = [a[0] + d[0] * t - p[0], a[1] + d[1] * t - p[1]];
                        let dist = (q[0] * q[0] + q[1] * q[1]).sqrt();
                        if dist >= r {
                            continue;
                        }
                        let v = if dist <= inner {
                            1.0
                        } else {
                            1.0 - smoothstep((dist - inner) / (r - inner).max(1e-6))
                        };
                        let cell = &mut data[y * w + x];
                        *cell = if s.erase {
                            cell.min(1.0 - v)
                        } else {
                            cell.max(v)
                        };
                    }
                }
            }
        }
        Alpha {
            width: w,
            height: h,
            data,
        }
    }

    /// Bilinear resample to `width × height` (pixel centers aligned).
    pub fn resample(&self, width: usize, height: usize) -> Alpha {
        if (width, height) == (self.width, self.height) {
            return self.clone();
        }
        let (sx, sy) = (
            self.width as f32 / width as f32,
            self.height as f32 / height as f32,
        );
        let (w, h) = (self.width, self.height);
        let mut data = Vec::with_capacity(width * height);
        for y in 0..height {
            let fy = ((y as f32 + 0.5) * sy - 0.5).clamp(0.0, (h - 1) as f32);
            let (y0, ty) = (fy as usize, fy.fract());
            let y1 = (y0 + 1).min(h - 1);
            for x in 0..width {
                let fx = ((x as f32 + 0.5) * sx - 0.5).clamp(0.0, (w - 1) as f32);
                let (x0, tx) = (fx as usize, fx.fract());
                let x1 = (x0 + 1).min(w - 1);
                let at = |x: usize, y: usize| self.data[y * w + x];
                let top = at(x0, y0) + (at(x1, y0) - at(x0, y0)) * tx;
                let bottom = at(x0, y1) + (at(x1, y1) - at(x0, y1)) * tx;
                data.push(top + (bottom - top) * ty);
            }
        }
        Alpha {
            width,
            height,
            data,
        }
    }

    /// 8-bit serialization: width and height (u32 LE), then one byte per pixel.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.data.len());
        out.extend_from_slice(&(self.width as u32).to_le_bytes());
        out.extend_from_slice(&(self.height as u32).to_le_bytes());
        out.extend(
            self.data
                .iter()
                .map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8),
        );
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Alpha> {
        let width = u32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?) as usize;
        let height = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
        let px = bytes.get(8..)?;
        (width > 0 && height > 0 && px.len() == width * height).then(|| Alpha {
            width,
            height,
            data: px.iter().map(|v| *v as f32 / 255.0).collect(),
        })
    }

    /// Bilinear lookup at display position `p` (long-edge units) on a display of
    /// `size`. The GPU shader does exactly this.
    #[inline]
    pub fn sample(&self, p: [f32; 2], size: [f32; 2]) -> f32 {
        let (w, h) = (self.width, self.height);
        let x = (p[0] / size[0] * w as f32 - 0.5).clamp(0.0, (w - 1) as f32);
        let y = (p[1] / size[1] * h as f32 - 0.5).clamp(0.0, (h - 1) as f32);
        let (x0, y0) = (x as usize, y as usize);
        let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
        let (tx, ty) = (x - x0 as f32, y - y0 as f32);
        let at = |x: usize, y: usize| self.data[y * w + x];
        let top = at(x0, y0) + (at(x1, y0) - at(x0, y0)) * tx;
        let bottom = at(x0, y1) + (at(x1, y1) - at(x0, y1)) * tx;
        top + (bottom - top) * ty
    }
}

/// What a mask changes.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalAdjust {
    /// EV.
    pub exposure: f32,
    /// −100…100.
    pub contrast: f32,
    /// −100…100, like the global sliders.
    pub highlights: f32,
    pub shadows: f32,
    pub temperature: f32,
    pub tint: f32,
    pub saturation: f32,
    /// −100…100: mid-tone local contrast, like the global slider.
    pub clarity: f32,
    /// −100…100: like the global slider (camera RGB, before white balance).
    pub dehaze: f32,
    /// A color cast: hue (degrees) at a strength of 0…100 (luminance kept).
    pub color_hue: f32,
    pub color_saturation: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mask {
    pub shape: MaskShape,
    /// Affect the outside instead.
    #[serde(default)]
    pub invert: bool,
    #[serde(default)]
    pub adjust: LocalAdjust,
}

/// Render pixel → display position in long-edge units: `p = m · (x + ½, y + ½, 1)`,
/// plus the display's size in those units (for converting mask fractions).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaskFrame {
    pub m: [[f32; 3]; 2],
    /// Display width and height in long-edge units (one of them is 1).
    pub size: [f32; 2],
}

/// Where a point of the stored image (fractions) appears on the displayed one, for
/// EXIF orientation 1–8.
pub fn orient_point(orientation: u16, x: f32, y: f32) -> (f32, f32) {
    match orientation {
        2 => (1.0 - x, y),
        3 => (1.0 - x, 1.0 - y),
        4 => (x, 1.0 - y),
        5 => (y, x),
        6 => (1.0 - y, x),
        7 => (1.0 - y, 1.0 - x),
        8 => (y, 1.0 - x),
        _ => (x, y),
    }
}

impl MaskFrame {
    /// For a `width × height` render of `rect` (`[x0, y0, x1, y1]` fractions of the
    /// stored image, unrotated) of a stored image `full_w × full_h` with EXIF
    /// `orientation`.
    pub fn new(
        width: usize,
        height: usize,
        rect: [f32; 4],
        orientation: u16,
        full: (f32, f32),
    ) -> MaskFrame {
        let rotated = (5..=8).contains(&orientation);
        let (dw, dh) = if rotated { (full.1, full.0) } else { full };
        let long = dw.max(dh).max(1.0);
        let size = [dw / long, dh / long];
        // Stored fraction of pixel (x, y): affine in (x, y)...
        let (sx, sy) = (
            (rect[2] - rect[0]) / width.max(1) as f32,
            (rect[3] - rect[1]) / height.max(1) as f32,
        );
        let stored = |x: f32, y: f32| (rect[0] + x * sx, rect[1] + y * sy);
        // ...and orientation is affine too, so sample three points.
        let at = |x: f32, y: f32| {
            let (u, v) = stored(x, y);
            let (dx, dy) = orient_point(orientation, u, v);
            (dx * size[0], dy * size[1])
        };
        let (o, ex, ey) = (at(0.0, 0.0), at(1.0, 0.0), at(0.0, 1.0));
        MaskFrame {
            m: [[ex.0 - o.0, ey.0 - o.0, o.0], [ex.1 - o.1, ey.1 - o.1, o.1]],
            size,
        }
    }

    #[inline]
    pub fn at(&self, x: usize, y: usize) -> [f32; 2] {
        let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
        [
            self.m[0][0] * x + self.m[0][1] * y + self.m[0][2],
            self.m[1][0] * x + self.m[1][1] * y + self.m[1][2],
        ]
    }
}

#[inline]
fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

impl Mask {
    /// The mask's strength (0–1) at display position `p` (long-edge units) on a
    /// display of `size`.
    #[inline]
    pub fn weight(&self, p: [f32; 2], size: [f32; 2]) -> f32 {
        self.weight_with(p, size, None)
    }

    /// [`Mask::weight`], with a brush mask's rasterized alpha.
    #[inline]
    pub fn weight_with(&self, p: [f32; 2], size: [f32; 2], alpha: Option<&Alpha>) -> f32 {
        let w = match &self.shape {
            MaskShape::Brush { .. } | MaskShape::Detected { .. } => {
                alpha.map_or(0.0, |a| a.sample(p, size))
            }
            &MaskShape::Linear { start, end } => {
                let (a, b) = (
                    [start[0] * size[0], start[1] * size[1]],
                    [end[0] * size[0], end[1] * size[1]],
                );
                let d = [b[0] - a[0], b[1] - a[1]];
                let len2 = d[0] * d[0] + d[1] * d[1];
                if len2 <= 1e-12 {
                    0.0
                } else {
                    let t = ((p[0] - a[0]) * d[0] + (p[1] - a[1]) * d[1]) / len2;
                    1.0 - smoothstep(t)
                }
            }
            &MaskShape::Radial {
                center,
                radius,
                angle,
                feather,
            } => {
                let c = [center[0] * size[0], center[1] * size[1]];
                let (s, co) = angle.to_radians().sin_cos();
                let (dx, dy) = (p[0] - c[0], p[1] - c[1]);
                let (u, v) = (dx * co + dy * s, -dx * s + dy * co);
                let r =
                    ((u / radius[0].max(1e-4)).powi(2) + (v / radius[1].max(1e-4)).powi(2)).sqrt();
                let f = feather.clamp(0.001, 1.0);
                1.0 - smoothstep((r - (1.0 - f)) / f)
            }
        };
        if self.invert { 1.0 - w } else { w }
    }
}

/// Masks resolved for a render: per mask, what to evaluate and the adjustment in
/// render-ready units (see [`Adjust`]).
#[derive(Debug, Clone, PartialEq)]
pub struct MaskPlan {
    pub masks: Vec<(Mask, Adjust)>,
    /// Some mask has highlights, shadows or clarity: rendering needs each pixel's
    /// neighborhood (the tone guide).
    pub tone: bool,
    /// Some mask dehazes (rendering needs the guide's haze map too).
    pub dehaze: bool,
}

/// Number of render-ready adjustment values per mask.
pub const ADJUST: usize = 11;

/// A mask's adjustments in render-ready units, summed over masks per pixel (weighted):
/// exposure (EV), contrast (power), temperature, tint (log₂ gains), saturation,
/// shadows and highlights (EV at full weight), clarity (EV per EV of detail), dehaze
/// (amount), and the color cast as a chroma vector (strength · cos/sin hue).
pub type Adjust = [f32; ADJUST];

/// What masks need to know about a pixel's neighborhood: its brightness
/// (display-encoded 0–1) and the pixel's local detail (EV above the neighborhood).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Neighborhood {
    pub tone: f32,
    pub detail: f32,
}

/// Temperature/tint ±100 move the working channels by this much (log₂).
const WB_RANGE: f32 = 0.4;
/// Contrast ±100: power around mid-gray of ±this.
const CONTRAST_RANGE: f32 = 0.35;

/// Linear sRGB → linear Rec.2020 (the working space). Rounded to 6 places; the GPU
/// shader uses the same numbers.
pub const SRGB_TO_WORKING: [[f32; 3]; 3] = [
    [0.627_504, 0.329_275, 0.043_303],
    [0.069_108, 0.919_519, 0.011_36],
    [0.016_394, 0.088_011, 0.895_38],
];

/// What a full-strength color cast multiplies by: the hue (degrees, as on an sRGB
/// color wheel) as a pastel (halfway to white, so at most about a stop on any
/// channel), in working RGB, scaled to luminance 1 so brightness is kept.
pub fn cast_color(hue: f32, luma: [f32; 3]) -> [f32; 3] {
    let pure = crate::dcp::hsv_to_rgb([hue.rem_euclid(360.0) / 60.0, 1.0, 1.0]);
    let pastel = pure.map(|v| 0.5 + 0.5 * v);
    let m = SRGB_TO_WORKING;
    let rgb = [0, 1, 2].map(|r| m[r][0] * pastel[0] + m[r][1] * pastel[1] + m[r][2] * pastel[2]);
    let y = (luma[0] * rgb[0] + luma[1] * rgb[1] + luma[2] * rgb[2]).max(1e-6);
    rgb.map(|v| v / y)
}

impl MaskPlan {
    /// Brush and detected masks rasterized for a display of `size` (`None` for
    /// other shapes).
    pub fn paint(&self, size: [f32; 2]) -> Vec<Option<Alpha>> {
        self.masks
            .iter()
            .map(|(m, _)| m.shape.alpha(size))
            .collect()
    }

    pub fn new(masks: &[Mask]) -> Option<MaskPlan> {
        let masks: Vec<(Mask, Adjust)> = masks
            .iter()
            .take(MAX_MASKS)
            .filter(|m| m.adjust != LocalAdjust::default())
            .map(|m| {
                let a = m.adjust;
                let strength = (a.color_saturation / 100.0).clamp(0.0, 1.0);
                let (sin, cos) = a.color_hue.to_radians().sin_cos();
                (
                    m.clone(),
                    [
                        a.exposure,
                        a.contrast / 100.0 * CONTRAST_RANGE,
                        a.temperature / 100.0 * WB_RANGE,
                        a.tint / 100.0 * WB_RANGE,
                        a.saturation / 100.0,
                        a.shadows / 100.0 * crate::develop::SHADOWS_EV,
                        a.highlights / 100.0 * crate::develop::HIGHLIGHTS_EV,
                        a.clarity.clamp(-100.0, 100.0) / 100.0 * crate::develop::CLARITY_SCALE,
                        a.dehaze.clamp(-100.0, 100.0) / 100.0,
                        strength * cos,
                        strength * sin,
                    ],
                )
            })
            .collect();
        let tone = masks
            .iter()
            .any(|(_, a)| a[5] != 0.0 || a[6] != 0.0 || a[7] != 0.0);
        let dehaze = masks.iter().any(|(_, a)| a[8] != 0.0);
        (!masks.is_empty()).then_some(MaskPlan {
            masks,
            tone,
            dehaze,
        })
    }

    /// The masks' adjustments at display position `p`, weighted and summed (`None`
    /// where no mask reaches).
    #[inline]
    pub fn sum(&self, p: [f32; 2], size: [f32; 2], alphas: &[Option<Alpha>]) -> Option<Adjust> {
        let mut acc = [0.0f32; ADJUST];
        for (i, (mask, adj)) in self.masks.iter().enumerate() {
            let w = mask.weight_with(p, size, alphas.get(i).and_then(Option::as_ref));
            if w > 0.0 {
                for k in 0..ADJUST {
                    acc[k] += w * adj[k];
                }
            }
        }
        acc.iter().any(|v| *v != 0.0).then_some(acc)
    }

    /// Apply summed adjustments (from [`MaskPlan::sum`]; dehaze is applied earlier,
    /// in camera RGB) to a linear working color (Rec.2020).
    #[inline]
    pub fn apply(
        &self,
        working: [f32; 3],
        acc: &Adjust,
        luma: [f32; 3],
        hood: Neighborhood,
    ) -> [f32; 3] {
        let [
            exposure,
            contrast,
            temperature,
            tint,
            saturation,
            shadows,
            highlights,
            clarity,
            _dehaze,
            cast_a,
            cast_b,
        ] = *acc;
        // Exposure, highlights/shadows (by the neighborhood), clarity (local detail
        // at mid-tones) and white balance: per-channel gains.
        let t = hood.tone;
        let mid = 1.0 - (2.0 * t - 1.0) * (2.0 * t - 1.0);
        let ev = exposure
            + shadows * crate::local::shadow_weight(t)
            + highlights * crate::local::highlight_weight(t)
            + clarity * hood.detail * mid;
        let gain = [
            (ev + temperature).exp2(),
            (ev - tint).exp2(),
            (ev - temperature).exp2(),
        ];
        let mut c = [
            working[0] * gain[0],
            working[1] * gain[1],
            working[2] * gain[2],
        ];
        let y = (luma[0] * c[0] + luma[1] * c[1] + luma[2] * c[2]).max(1e-6);
        // Contrast: a power curve on luminance around mid-gray (hue kept).
        if contrast != 0.0 {
            let scale = (y / 0.18).powf(contrast);
            c = c.map(|v| v * scale);
        }
        if saturation != 0.0 {
            let y = luma[0] * c[0] + luma[1] * c[1] + luma[2] * c[2];
            let k = (1.0 + saturation).max(0.0);
            c = c.map(|v| y + k * (v - y));
        }
        // Color cast: toward the hue's color at the same luminance.
        let strength = (cast_a * cast_a + cast_b * cast_b).sqrt().min(1.0);
        if strength > 0.0 {
            let tint = cast_color(cast_b.atan2(cast_a).to_degrees(), luma);
            c = [0, 1, 2].map(|k| c[k] * (1.0 + strength * (tint[k] - 1.0)));
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orientation_matches_the_pixel_rotation() {
        // A 3 × 2 stored image; mark pixel (2, 0) and see where proxy::orient puts it.
        for o in 1..=8u16 {
            let (w, h) = (3usize, 2usize);
            let mut px = vec![0u8; w * h];
            px[2] = 1;
            let (out, ow, oh) = crate::proxy::orient(&px, w, h, o);
            let i = out.iter().position(|v| *v == 1).unwrap();
            let (ex, ey) = ((i % ow) as f32 + 0.5, (i / ow) as f32 + 0.5);
            let (dx, dy) = orient_point(o, 2.5 / 3.0, 0.5 / 2.0);
            assert!(
                (dx * ow as f32 - ex).abs() < 1e-4 && (dy * oh as f32 - ey).abs() < 1e-4,
                "orientation {o}: ({dx}, {dy}) vs pixel ({ex}, {ey}) of {ow}×{oh}"
            );
        }
    }

    #[test]
    fn frames_map_pixels_to_display_units() {
        // 400 × 200 stored, rotated 90° for display (200 wide, 400 tall).
        let f = MaskFrame::new(400, 200, [0.0, 0.0, 1.0, 1.0], 6, (400.0, 200.0));
        assert_eq!(f.size, [0.5, 1.0]);
        // Stored top-left pixel shows at the display's top-right.
        let p = f.at(0, 0);
        assert!(
            (p[0] - 0.5 * (1.0 - 0.5 / 200.0)).abs() < 1e-5 && p[1] < 0.01,
            "{p:?}"
        );
        // A tile of the right half, unrotated, 100 px wide.
        let t = MaskFrame::new(100, 100, [0.5, 0.0, 1.0, 1.0], 1, (200.0, 100.0));
        let q = t.at(0, 0);
        assert!((q[0] - (0.5 + 0.5 / 200.0)).abs() < 1e-5, "{q:?}");
    }

    #[test]
    fn shapes_weigh_as_drawn() {
        let size = [1.0, 0.5];
        let lin = Mask {
            shape: MaskShape::Linear {
                start: [0.0, 0.2],
                end: [0.0, 0.6],
            },
            invert: false,
            adjust: LocalAdjust::default(),
        };
        // Display y 0.1 (fraction) → 0.05 units: before start: full.
        assert_eq!(lin.weight([0.5, 0.05], size), 1.0);
        assert_eq!(lin.weight([0.5, 0.45], size), 0.0);
        let mid = lin.weight([0.5, 0.2], size);
        assert!((mid - 0.5).abs() < 1e-5);
        let rad = Mask {
            shape: MaskShape::Radial {
                center: [0.5, 0.5],
                radius: [0.2, 0.1],
                angle: 0.0,
                feather: 0.5,
            },
            invert: false,
            adjust: LocalAdjust::default(),
        };
        assert_eq!(rad.weight([0.5, 0.25], size), 1.0, "center");
        assert_eq!(rad.weight([0.75, 0.25], size), 0.0, "outside");
        let inv = Mask {
            invert: true,
            ..rad.clone()
        };
        assert_eq!(inv.weight([0.75, 0.25], size), 1.0);
    }

    #[test]
    fn adjustments_apply_where_masked() {
        let luma = crate::color::REC2020_TO_XYZ[1];
        let mask = Mask {
            shape: MaskShape::Linear {
                start: [0.0, 0.0],
                end: [1.0, 0.0],
            },
            invert: false,
            adjust: LocalAdjust {
                exposure: 1.0,
                saturation: -100.0,
                ..Default::default()
            },
        };
        let plan = MaskPlan::new(std::slice::from_ref(&mask)).unwrap();
        let c = [0.3, 0.2, 0.1];
        let at = |x: f32| {
            plan.sum([x, 0.5], [1.0, 1.0], &[])
                .map_or(c, |acc| plan.apply(c, &acc, luma, Neighborhood::default()))
        };
        let left = at(0.0);
        assert!((left[0] - left[2]).abs() < 1e-5, "desaturated: {left:?}");
        let right = at(1.0);
        assert_eq!(right, c, "no effect past the end");
        assert!(
            MaskPlan::new(&[Mask {
                adjust: LocalAdjust::default(),
                ..mask
            }])
            .is_none()
        );
    }
    #[test]
    fn brush_strokes_paint_and_erase() {
        let size = [1.0, 0.5];
        let paint = Stroke {
            points: vec![[0.2, 0.5], [0.8, 0.5]],
            radius: 0.05,
            feather: 0.5,
            erase: false,
        };
        let erase = Stroke {
            points: vec![[0.5, 0.5]],
            radius: 0.04,
            feather: 0.0,
            erase: true,
        };
        let a = Alpha::paint(std::slice::from_ref(&paint), size);
        assert_eq!((a.width, a.height), (BRUSH_EDGE, BRUSH_EDGE / 2));
        // On the line: full; far off it: none.
        assert!(a.sample([0.5, 0.25], size) > 0.99);
        assert!(a.sample([0.5, 0.45], size) < 0.01);
        let b = Alpha::paint(&[paint, erase], size);
        assert!(b.sample([0.5, 0.25], size) < 0.01, "erased in the middle");
        assert!(b.sample([0.3, 0.25], size) > 0.99, "kept elsewhere");
    }

    #[test]
    fn detected_masks_paint_strokes_over_their_detection() {
        let size = [1.0, 0.5];
        // Left half detected.
        let det = Alpha {
            width: 100,
            height: 50,
            data: (0..5000)
                .map(|i| if i % 100 < 50 { 1.0 } else { 0.0 })
                .collect(),
        };
        let mut shape = MaskShape::detected(Target::Sky);
        assert_eq!(
            shape.alpha(size).unwrap().data.iter().sum::<f32>(),
            0.0,
            "unattached"
        );
        if let MaskShape::Detected {
            strokes, detection, ..
        } = &mut shape
        {
            detection.0 = Some(Arc::new(det.clone()));
            strokes.push(Stroke {
                points: vec![[0.25, 0.5]],
                radius: 0.05,
                feather: 0.0,
                erase: true,
            });
            strokes.push(Stroke {
                points: vec![[0.75, 0.5]],
                radius: 0.05,
                feather: 0.0,
                erase: false,
            });
        }
        let a = shape.alpha(size).unwrap();
        assert_eq!((a.width, a.height), (BRUSH_EDGE, BRUSH_EDGE / 2));
        assert!(a.sample([0.1, 0.25], size) > 0.99, "detected");
        assert!(a.sample([0.25, 0.25], size) < 0.01, "erased");
        assert!(a.sample([0.75, 0.25], size) > 0.99, "painted");
        assert!(a.sample([0.9, 0.25], size) < 0.01, "neither");
        // Attaching never changes the edit; `same` tells detections apart.
        let bare = MaskShape::detected(Target::Sky);
        let mut with = bare.clone();
        if let MaskShape::Detected { detection, .. } = &mut with {
            detection.0 = Some(Arc::new(det));
        }
        assert_eq!(bare, with);
        let (MaskShape::Detected { detection: a, .. }, MaskShape::Detected { detection: b, .. }) =
            (&bare, &with)
        else {
            unreachable!()
        };
        assert!(!a.same(b));
        // And it isn't saved.
        let json = serde_json::to_string(&with).unwrap();
        assert!(!json.contains("detection"), "{json}");
        assert_eq!(serde_json::from_str::<MaskShape>(&json).unwrap(), bare);
    }

    #[test]
    fn detected_masks_say_whose() {
        // Saved before people could be picked: everyone.
        let old: MaskShape =
            serde_json::from_str(r#"{"Detected":{"target":"Teeth","strokes":[]}}"#).unwrap();
        assert_eq!(old.detect(), Some(Detect::all(Target::Teeth)));
        let one = MaskShape::Detected {
            target: Target::Teeth,
            strokes: Vec::new(),
            person: Some([0.65164, 0.5269]),
            detection: Attached::default(),
        };
        let d = one.detect().unwrap();
        assert_eq!(d.person_key().as_deref(), Some("0.6516,0.5269"));
        assert_eq!(
            Detect::parse_person("0.6516,0.5269"),
            Some([0.6516, 0.5269])
        );
        assert_eq!(Detect::parse_person("2,0.5"), None);
        let back: MaskShape = serde_json::from_str(&serde_json::to_string(&one).unwrap()).unwrap();
        assert_eq!(back, one);
        // Only people parts are per person.
        let sky = MaskShape::Detected {
            target: Target::Sky,
            strokes: Vec::new(),
            person: Some([0.5, 0.5]),
            detection: Attached::default(),
        };
        assert_eq!(sky.detect(), Some(Detect::all(Target::Sky)));
        assert_eq!(
            MaskShape::detected(Target::Sky).detect().unwrap().person,
            None
        );
    }

    #[test]
    fn alpha_bytes_round_trip() {
        let a = Alpha {
            width: 3,
            height: 2,
            data: vec![0.0, 0.5, 1.0, 0.25, 0.75, 1.0],
        };
        let b = Alpha::from_bytes(&a.to_bytes()).unwrap();
        assert_eq!((b.width, b.height), (3, 2));
        assert!(
            a.data
                .iter()
                .zip(&b.data)
                .all(|(x, y)| (x - y).abs() < 0.003)
        );
        assert!(Alpha::from_bytes(&a.to_bytes()[..9]).is_none());
        let r = a.resample(6, 4);
        assert_eq!(r.data.len(), 24);
        assert_eq!(r.data[0], 0.0);
        assert_eq!(r.data[5], 1.0);
    }

    #[test]
    fn mask_highlights_and_shadows_key_on_the_neighborhood() {
        let luma = crate::color::REC2020_TO_XYZ[1];
        let mask = Mask {
            shape: MaskShape::Linear {
                start: [0.0, 0.0],
                end: [1.0, 0.0],
            },
            invert: false,
            adjust: LocalAdjust {
                highlights: -100.0,
                shadows: 100.0,
                ..Default::default()
            },
        };
        let plan = MaskPlan::new(std::slice::from_ref(&mask)).unwrap();
        assert!(plan.tone);
        let c = [0.2, 0.2, 0.2];
        let at = |base: f32, x: f32| {
            let hood = Neighborhood {
                tone: base,
                detail: 0.0,
            };
            plan.sum([x, 0.5], [1.0, 1.0], &[])
                .map_or(c, |acc| plan.apply(c, &acc, luma, hood))[1]
        };
        // Bright neighborhood: darker; dark one: brighter; mid-gray in between: little.
        assert!(at(0.97, 0.0) < 0.2 * 0.4, "{}", at(0.97, 0.0));
        assert!(at(0.02, 0.0) > 0.2 * 3.5, "{}", at(0.02, 0.0));
        assert!((at(0.5, 0.0) / 0.2 - 1.0).abs() < 0.6);
        // Weighted by the mask: none past its end.
        assert_eq!(at(0.97, 1.0), 0.2);
        // Every pixel of a neighborhood gets the same gain, so detail is kept.
        let acc = plan.sum([0.0, 0.5], [1.0, 1.0], &[]).unwrap();
        let hood = Neighborhood {
            tone: 0.97,
            detail: 0.0,
        };
        let bright = plan.apply([0.4; 3], &acc, luma, hood)[1];
        assert!((bright / at(0.97, 0.0) - 2.0).abs() < 1e-4);
    }

    #[test]
    fn color_cast_keeps_luminance_and_dehaze_stays_in_the_mask() {
        let luma = crate::color::REC2020_TO_XYZ[1];
        let cast = Mask {
            shape: MaskShape::Linear {
                start: [0.0, 0.0],
                end: [1.0, 0.0],
            },
            invert: false,
            adjust: LocalAdjust {
                color_hue: 240.0,
                color_saturation: 50.0,
                ..Default::default()
            },
        };
        let plan = MaskPlan::new(std::slice::from_ref(&cast)).unwrap();
        let gray = [0.2, 0.2, 0.2];
        let acc = plan.sum([0.0, 0.5], [1.0, 1.0], &[]).unwrap();
        let c = plan.apply(gray, &acc, luma, Neighborhood::default());
        let y = |c: [f32; 3]| luma[0] * c[0] + luma[1] * c[1] + luma[2] * c[2];
        assert!((y(c) - y(gray)).abs() < 1e-4, "luminance kept");
        assert!(c[2] > c[1] && c[2] > c[0], "blue: {c:?}");

        // Dehaze in a mask: the render changes only where the mask reaches.
        // Stripes: dark ones for dehaze to work on, against hazy bright ones.
        let stripes: Vec<u8> = (0..64 * 8)
            .flat_map(|i| if i % 8 < 4 { [90u8; 3] } else { [200u8; 3] })
            .collect();
        let scene = crate::SceneImage::from_srgb8(64, 8, &stripes, 1);
        let mut haze = crate::DevelopSettings {
            masks: vec![Mask {
                adjust: LocalAdjust {
                    dehaze: 80.0,
                    ..Default::default()
                },
                ..cast
            }],
            ..Default::default()
        };
        haze.masks[0].shape = MaskShape::Linear {
            start: [0.3, 0.0],
            end: [0.4, 0.0],
        };
        let plain = crate::render_srgb8(&scene, &Default::default());
        let hazed = crate::render_srgb8(&scene, &haze);
        // Bright stripes (x % 8 ≥ 4) move away from the haze color.
        assert_ne!(hazed.get_pixel(6, 4), plain.get_pixel(6, 4), "masked");
        assert_eq!(hazed.get_pixel(62, 4), plain.get_pixel(62, 4), "unmasked");
    }
}
