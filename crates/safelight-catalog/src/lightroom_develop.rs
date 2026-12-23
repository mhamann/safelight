//! Lightroom Classic develop settings → Safelight's.
//!
//! Lightroom stores each photo's settings as a Lua table literal
//! (`Adobe_imageDevelopSettings.text`: `s = { Exposure2012 = 1.09, ... }`). This parses
//! that literal and maps what Safelight has an equivalent for. Lightroom's PV2012+ Basic
//! panel (exposure, contrast, highlights, shadows, whites, blacks; highlights/shadows
//! are local there too, so they map onto process version 2), white balance, presence,
//! and sharpening/noise reduction where they differ from Lightroom's defaults. The
//! values carry over as-is: the sliders mean the same thing, though the two engines
//! render them a little differently. Everything else that's set (tone curves, HSL,
//! masks, crops for now...) is reported, not silently dropped.

use std::collections::BTreeMap;

use safelight_pipeline::{Detail, DevelopSettings, WhiteBalance};

/// A Lua value as Lightroom writes them.
#[derive(Debug, Clone, PartialEq)]
pub enum Lua {
    Nil,
    Bool(bool),
    Num(f64),
    Str(String),
    /// Keyed entries and positional ones (keys `None`).
    Table(Vec<(Option<String>, Lua)>),
}

impl Lua {
    fn get(&self, key: &str) -> Option<&Lua> {
        match self {
            Lua::Table(entries) => entries
                .iter()
                .find(|(k, _)| k.as_deref() == Some(key))
                .map(|(_, v)| v),
            _ => None,
        }
    }
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() {
            match self.s[self.i] {
                b' ' | b'\t' | b'\n' | b'\r' => self.i += 1,
                b'-' if self.s.get(self.i + 1) == Some(&b'-') => {
                    while self.i < self.s.len() && self.s[self.i] != b'\n' {
                        self.i += 1;
                    }
                }
                _ => break,
            }
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn ident(&mut self) -> Option<String> {
        self.ws();
        let start = self.i;
        while self.i < self.s.len()
            && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'_')
        {
            self.i += 1;
        }
        (self.i > start && !self.s[start].is_ascii_digit())
            .then(|| String::from_utf8_lossy(&self.s[start..self.i]).into_owned())
            .or_else(|| {
                self.i = start;
                None
            })
    }

    fn string(&mut self) -> Option<String> {
        self.ws();
        let quote = *self.s.get(self.i)?;
        if quote != b'"' && quote != b'\'' {
            return None;
        }
        self.i += 1;
        let mut out = Vec::new();
        while self.i < self.s.len() {
            let c = self.s[self.i];
            self.i += 1;
            match c {
                b'\\' => {
                    let e = *self.s.get(self.i)?;
                    self.i += 1;
                    out.push(match e {
                        b'n' => b'\n',
                        b't' => b'\t',
                        b'r' => b'\r',
                        other => other,
                    });
                }
                c if c == quote => return Some(String::from_utf8_lossy(&out).into_owned()),
                c => out.push(c),
            }
        }
        None
    }

    fn value(&mut self) -> Option<Lua> {
        self.ws();
        match *self.s.get(self.i)? {
            b'{' => self.table(),
            b'"' | b'\'' => self.string().map(Lua::Str),
            b'-' | b'+' | b'.' | b'0'..=b'9' => {
                let start = self.i;
                self.i += 1;
                while self.i < self.s.len()
                    && matches!(
                        self.s[self.i],
                        b'0'..=b'9' | b'.' | b'e' | b'E' | b'-' | b'+'
                    )
                {
                    self.i += 1;
                }
                std::str::from_utf8(&self.s[start..self.i])
                    .ok()?
                    .parse()
                    .ok()
                    .map(Lua::Num)
            }
            _ => match self.ident()?.as_str() {
                "true" => Some(Lua::Bool(true)),
                "false" => Some(Lua::Bool(false)),
                "nil" => Some(Lua::Nil),
                _ => None,
            },
        }
    }

    fn table(&mut self) -> Option<Lua> {
        if !self.eat(b'{') {
            return None;
        }
        let mut entries = Vec::new();
        loop {
            if self.eat(b'}') {
                return Some(Lua::Table(entries));
            }
            // `[ "key" ] = v`, `key = v` or a positional `v`.
            let save = self.i;
            let key = if self.eat(b'[') {
                let k = match self.value()? {
                    Lua::Str(s) => s,
                    Lua::Num(n) => n.to_string(),
                    _ => return None,
                };
                if !self.eat(b']') || !self.eat(b'=') {
                    return None;
                }
                Some(k)
            } else if let Some(name) = self.ident() {
                if self.eat(b'=') {
                    Some(name)
                } else {
                    self.i = save;
                    None
                }
            } else {
                None
            };
            entries.push((key, self.value()?));
            if !self.eat(b',') && !self.eat(b';') {
                return self.eat(b'}').then_some(Lua::Table(entries));
            }
        }
    }
}

/// Parse `s = { ... }` (or a bare `{ ... }`).
pub fn parse_settings(text: &str) -> Option<Lua> {
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
    };
    let save = p.i;
    if p.ident().is_some() && !p.eat(b'=') {
        p.i = save;
    }
    p.table()
}

/// What a Lightroom develop record maps to.
#[derive(Debug, Clone, PartialEq)]
pub struct MappedDevelop {
    pub settings: DevelopSettings,
    /// Adjustments set in Lightroom that Safelight doesn't have (yet).
    pub unsupported: Vec<&'static str>,
}

/// The photo a Lightroom record belongs to, for placing its masks: Lightroom stores
/// mask geometry on the stored (unrotated) image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LrFrame {
    /// EXIF-style orientation (1–8) Lightroom shows the photo in.
    pub orientation: u16,
    /// Stored width / height, if known.
    pub aspect: Option<f32>,
}

impl Default for LrFrame {
    fn default() -> Self {
        LrFrame {
            orientation: 1,
            aspect: None,
        }
    }
}

/// Lightroom's orientation codes (`Adobe_images.orientation`: where the stored image's
/// top-left and top-right corners end up) as EXIF orientations.
pub fn lr_orientation(code: &str) -> Option<u16> {
    Some(match code {
        "AB" => 1,
        "BA" => 2,
        "CD" => 3,
        "DC" => 4,
        "CB" => 5,
        "BC" => 6,
        "AD" => 7,
        "DA" => 8,
        _ => return None,
    })
}

/// Map one photo's Lightroom settings. `None` if the text doesn't parse.
pub fn map_develop(text: &str) -> Option<MappedDevelop> {
    map_develop_in(text, LrFrame::default())
}

/// [`map_develop`] for a photo shown as `frame` (places masks correctly).
pub fn map_develop_in(text: &str, frame: LrFrame) -> Option<MappedDevelop> {
    Some(map_settings_in(&parse_settings(text)?, frame))
}

/// Map an already-parsed settings table.
pub fn map_settings(lua: &Lua) -> MappedDevelop {
    map_settings_in(lua, LrFrame::default())
}

fn map_settings_in(lua: &Lua, frame: LrFrame) -> MappedDevelop {
    let num = |k: &str| match lua.get(k) {
        Some(Lua::Num(n)) => Some(*n as f32),
        _ => None,
    };
    let string = |k: &str| match lua.get(k) {
        Some(Lua::Str(s)) => Some(s.as_str()),
        _ => None,
    };
    let set = |k: &str| num(k).is_some_and(|v| v.abs() > 1e-6);
    let mut s = DevelopSettings::default();
    let mut unsupported = Vec::new();
    let masks = map_masks(lua, frame);
    let spots = map_spots(lua, frame);

    match string("WhiteBalance") {
        None | Some("As Shot") => {}
        Some(_) => match (num("Temperature"), num("Tint")) {
            // Raw files: absolute Kelvin. Rendered files (JPEG...) use a relative
            // −100…100 scale with no Safelight equivalent.
            (Some(k), tint) if k >= 1000.0 => {
                s.white_balance = WhiteBalance::Temperature {
                    kelvin: k,
                    tint: tint.unwrap_or(0.0),
                }
            }
            (Some(_), _) => unsupported.push("white balance (rendered file)"),
            _ => {}
        },
    }
    if num("Exposure2012").is_some() || num("Highlights2012").is_some() {
        s.exposure = num("Exposure2012").unwrap_or(0.0);
        s.contrast = num("Contrast2012").unwrap_or(0.0);
        s.highlights = num("Highlights2012").unwrap_or(0.0);
        s.shadows = num("Shadows2012").unwrap_or(0.0);
        s.whites = num("Whites2012").unwrap_or(0.0);
        s.blacks = num("Blacks2012").unwrap_or(0.0);
    } else if set("Exposure") || set("Recovery") || set("FillLight") {
        // Process 2010 and older: only exposure means the same thing.
        s.exposure = num("Exposure").unwrap_or(0.0);
        unsupported.push("process version 2010 tone");
    }
    // Lightroom always renders through a camera profile: use the camera's too. Adobe
    // Standard is what Safelight finds (in DNGs or Adobe's install); others aren't.
    if let Some(name) = string("CameraProfile") {
        s.profile = safelight_pipeline::ProfileChoice::Camera;
        // "Embedded": the DNG's own profile (what Safelight uses), or a rendered
        // file's colors as they are.
        if name != "Adobe Standard" && name != "Embedded" {
            unsupported.push("camera profile other than Adobe Standard");
        }
    }
    // A profile look (Adobe Color, the default since 2018...): on Adobe Standard
    // with a look table, Safelight renders it from Adobe's installed copy.
    if let Some(look) = lua.get("Look") {
        let params = look.get("Parameters");
        let param = |k: &str| params.and_then(|p| p.get(k));
        let name = match look.get("Name") {
            Some(Lua::Str(n)) if !n.is_empty() => Some(n.clone()),
            _ => None,
        };
        if let Some(name) = name {
            let on_standard = match param("CameraProfile") {
                Some(Lua::Str(p)) => p == "Adobe Standard",
                _ => true,
            };
            if crate::looks::ADAPTIVE.contains(&name.as_str()) {
                // Safelight's own adaptive tone stands in for Adobe's AI-made one.
                let mut r = safelight_pipeline::look::LookRef::named(name);
                if let Some(Lua::Num(a)) = look.get("Amount") {
                    r.amount = (*a as f32).clamp(0.0, 2.0);
                }
                s.look = Some(r);
            } else if crate::looks::UNSUPPORTED.iter().any(|k| param(k).is_some()) || !on_standard {
                unsupported.push("adaptive profile");
            } else if param("LookTable").is_some() || param("RGBTable").is_some() {
                let mut r = safelight_pipeline::look::LookRef::named(name);
                if let Some(Lua::Num(a)) = look.get("Amount") {
                    r.amount = (*a as f32).clamp(0.0, 2.0);
                }
                s.look = Some(r);
            }
        }
    }
    s.lens_correction = num("LensProfileEnable") == Some(1.0);
    // Black & white: Safelight has no channel mixer, but full desaturation is the
    // same conversion with an even mix.
    let grayscale = matches!(lua.get("ConvertToGrayscale"), Some(Lua::Bool(true)));
    s.vibrance = num("Vibrance").unwrap_or(0.0);
    s.saturation = num("Saturation").unwrap_or(0.0);
    if grayscale {
        s.saturation = -100.0;
        s.vibrance = 0.0;
    }

    // Sharpening / noise reduction, only where changed from Lightroom's defaults
    // (it applies 40 sharpening and 25 color NR to every raw).
    let sharpness = num("Sharpness").unwrap_or(40.0);
    let radius = num("SharpenRadius").unwrap_or(1.0);
    let masking = num("SharpenEdgeMasking").unwrap_or(0.0);
    let luma = num("LuminanceSmoothing").unwrap_or(0.0);
    let color = num("ColorNoiseReduction").unwrap_or(25.0);
    let detail_changed = sharpness != 40.0 || radius != 1.0 || masking != 0.0;
    s.detail = Detail {
        sharpen: if detail_changed { sharpness } else { 0.0 },
        sharpen_radius: radius.clamp(0.5, 3.0),
        masking: if detail_changed { masking } else { 0.0 },
        noise: luma,
        color_noise: if color != 25.0 { color } else { 0.0 },
        texture: num("Texture").unwrap_or(0.0),
    };
    s.clarity = num("Clarity2012").unwrap_or(0.0);
    s.dehaze = num("Dehaze").unwrap_or(0.0);

    // Point curves: Lightroom's 0–255 points, applied in Safelight's display space.
    let points = |k: &str| match lua.get(k) {
        Some(Lua::Table(entries)) => {
            let v: Vec<f32> = entries
                .iter()
                .filter_map(|(_, p)| match p {
                    Lua::Num(n) => Some(*n as f32 / 255.0),
                    _ => None,
                })
                .collect();
            let curve: Vec<[f32; 2]> = v.chunks_exact(2).map(|p| [p[0], p[1]]).collect();
            // Lightroom stores the straight line too; that's no curve.
            if safelight_pipeline::adjust::curve_is_identity(&curve) {
                Vec::new()
            } else {
                curve
            }
        }
        _ => Vec::new(),
    };
    s.curves = safelight_pipeline::adjust::Curves {
        master: points("ToneCurvePV2012"),
        red: points("ToneCurvePV2012Red"),
        green: points("ToneCurvePV2012Green"),
        blue: points("ToneCurvePV2012Blue"),
        parametric: safelight_pipeline::adjust::Parametric {
            shadows: num("ParametricShadows").unwrap_or(0.0),
            darks: num("ParametricDarks").unwrap_or(0.0),
            lights: num("ParametricLights").unwrap_or(0.0),
            highlights: num("ParametricHighlights").unwrap_or(0.0),
            shadow_split: num("ParametricShadowSplit").unwrap_or(25.0),
            midtone_split: num("ParametricMidtoneSplit").unwrap_or(50.0),
            highlight_split: num("ParametricHighlightSplit").unwrap_or(75.0),
        },
    };
    if s.curves.parametric.is_identity() {
        // Splits alone are no edit.
        s.curves.parametric = Default::default();
    }
    // HSL: the same eight bands and ranges.
    for (i, c) in safelight_pipeline::adjust::BAND_NAMES.iter().enumerate() {
        s.hsl.hue[i] = num(&format!("HueAdjustment{c}")).unwrap_or(0.0);
        s.hsl.saturation[i] = num(&format!("SaturationAdjustment{c}")).unwrap_or(0.0);
        s.hsl.luminance[i] = num(&format!("LuminanceAdjustment{c}")).unwrap_or(0.0);
    }
    // Color grading. Shadows and highlights keep split toning's names for hue and
    // saturation (and its balance); the rest is ColorGrade*.
    let wheel = |hue: &str, sat: &str, lum: &str| safelight_pipeline::adjust::Wheel {
        hue: num(hue).unwrap_or(0.0),
        saturation: num(sat).unwrap_or(0.0),
        luminance: num(lum).unwrap_or(0.0),
    };
    s.color_grading = safelight_pipeline::adjust::ColorGrading {
        shadows: wheel(
            "SplitToningShadowHue",
            "SplitToningShadowSaturation",
            "ColorGradeShadowLum",
        ),
        midtones: wheel(
            "ColorGradeMidtoneHue",
            "ColorGradeMidtoneSat",
            "ColorGradeMidtoneLum",
        ),
        highlights: wheel(
            "SplitToningHighlightHue",
            "SplitToningHighlightSaturation",
            "ColorGradeHighlightLum",
        ),
        global: wheel(
            "ColorGradeGlobalHue",
            "ColorGradeGlobalSat",
            "ColorGradeGlobalLum",
        ),
        blending: num("ColorGradeBlending").unwrap_or(50.0),
        balance: num("SplitToningBalance").unwrap_or(0.0),
    };
    if s.color_grading.is_identity() {
        // Hues without saturation are no edit.
        s.color_grading = Default::default();
    }

    // What Lightroom has that Safelight doesn't map yet.
    let checks: [(&'static str, bool); 7] = [
        (
            "black & white mixer",
            grayscale
                && [
                    "Red", "Orange", "Yellow", "Green", "Aqua", "Blue", "Purple", "Magenta",
                ]
                .iter()
                .any(|c| set(&format!("GrayMixer{c}"))),
        ),
        (
            "vignette / grain",
            set("PostCropVignetteAmount") || set("GrainAmount"),
        ),
        // Profile corrections map (see above); manual distortion/vignetting don't.
        (
            "manual lens corrections",
            set("LensManualDistortionAmount") || set("VignetteAmount"),
        ),
        ("crop", matches!(lua.get("HasCrop"), Some(Lua::Bool(true)))),
        ("masks", masks.skipped),
        (
            "mask adjustments other than exposure, contrast, highlights, shadows, white balance, saturation, clarity, dehaze, color",
            masks.partial,
        ),
        ("spot removal (generative or brushed)", spots.skipped),
    ];
    unsupported.extend(checks.iter().filter(|(_, on)| *on).map(|(name, _)| *name));
    s.masks = masks.masks;
    s.spots = spots.spots;
    MappedDevelop {
        settings: s,
        unsupported,
    }
}

/// Lightroom masks that map, and what didn't.
struct MappedMasks {
    masks: Vec<safelight_pipeline::masks::Mask>,
    /// Masks left out (people parts, objects, gradients, radial, brush, combined).
    skipped: bool,
    /// A mapped mask also had adjustments Safelight's masks don't have.
    partial: bool,
}

/// Lightroom masks with one component each (Select Subject / Select Sky, linear and
/// radial gradients, brush), with exposure, contrast, temperature, tint and
/// saturation. Local sliders are stored as −1…1 (exposure: ±4 EV), scaled by the
/// correction's amount.
fn map_masks(lua: &Lua, frame: LrFrame) -> MappedMasks {
    use safelight_pipeline::masks::{LocalAdjust, MAX_MASKS, Mask};
    let mut out = MappedMasks {
        masks: Vec::new(),
        skipped: false,
        partial: false,
    };
    let Some(Lua::Table(corrections)) = lua.get("MaskGroupBasedCorrections") else {
        return out;
    };
    let num = |t: &Lua, k: &str| match t.get(k) {
        Some(Lua::Num(n)) => Some(*n as f32),
        _ => None,
    };
    for (_, c) in corrections {
        if matches!(c.get("CorrectionActive"), Some(Lua::Bool(false))) {
            continue;
        }
        let parts: Vec<&Lua> = match c.get("CorrectionMasks") {
            Some(Lua::Table(m)) => m.iter().map(|(_, v)| v).collect(),
            _ => Vec::new(),
        };
        let shape = match parts[..] {
            [m] if !matches!(m.get("MaskActive"), Some(Lua::Bool(false))) => {
                map_component(m, frame).map(|shape| (shape, m))
            }
            _ => None,
        };
        let Some((shape, m)) = shape else {
            out.skipped = true;
            continue;
        };
        if out.masks.len() >= MAX_MASKS {
            out.skipped = true;
            continue;
        }
        let amount = num(c, "CorrectionAmount").unwrap_or(1.0);
        let local = |k: &str| num(c, k).unwrap_or(0.0) * amount;
        let adjust = LocalAdjust {
            exposure: local("LocalExposure2012") * 4.0,
            contrast: local("LocalContrast2012") * 100.0,
            highlights: local("LocalHighlights2012") * 100.0,
            shadows: local("LocalShadows2012") * 100.0,
            clarity: local("LocalClarity2012") * 100.0,
            dehaze: local("LocalDehaze") * 100.0,
            // Hue is an angle: not scaled by the amount (the strength is).
            color_hue: num(c, "LocalToningHue").unwrap_or(0.0),
            color_saturation: local("LocalToningSaturation") * 100.0,
            temperature: local("LocalTemperature") * 100.0,
            tint: local("LocalTint") * 100.0,
            saturation: local("LocalSaturation") * 100.0,
        };
        let other = [
            "LocalWhites2012",
            "LocalBlacks2012",
            "LocalTexture",
            "LocalSharpness",
            "LocalLuminanceNoise",
            "LocalMoire",
            "LocalDefringe",
            "LocalHue",
            "LocalExposure",
            "LocalContrast",
            "LocalClarity",
            "LocalBrightness",
        ];
        out.partial |= other.iter().any(|k| local(k).abs() > 1e-6);
        out.masks.push(Mask {
            shape,
            invert: matches!(m.get("MaskInverted"), Some(Lua::Bool(true))),
            adjust,
        });
    }
    out
}

struct MappedSpots {
    spots: Vec<safelight_pipeline::spots::Spot>,
    /// Spots Safelight can't redo: generative removal, brushed heals.
    skipped: bool,
}

/// Lightroom's circular heal and clone spots. `RetouchAreas` (current Lightroom) holds
/// each as an ellipse mask (center and radius) plus `SourceX` / `OffsetY` (the
/// source's center), feather and opacity; older catalogs only have `RetouchInfo`
/// (center, radius, source, no feather). Positions are on the stored image; radii
/// are long-edge fractions.
fn map_spots(lua: &Lua, frame: LrFrame) -> MappedSpots {
    use safelight_pipeline::spots::{MAX_SPOTS, Spot, SpotMode, stored_to_display};
    let num = |t: &Lua, k: &str| match t.get(k) {
        Some(Lua::Num(n)) => Some(*n as f32),
        _ => None,
    };
    let string = |t: &Lua, k: &str| match t.get(k) {
        Some(Lua::Str(v)) => Some(v.clone()),
        _ => None,
    };
    let mut out = MappedSpots {
        spots: Vec::new(),
        skipped: false,
    };
    let show = |x: f32, y: f32| stored_to_display(frame.orientation, [x, y]);
    let mode = |t: &str| match t {
        "heal" => Some(SpotMode::Heal),
        "clone" => Some(SpotMode::Clone),
        _ => None,
    };
    let areas: Vec<&Lua> = match lua.get("RetouchAreas") {
        Some(Lua::Table(t)) => t.iter().map(|(_, v)| v).collect(),
        _ => Vec::new(),
    };
    if !areas.is_empty() {
        for a in areas {
            let ellipse = match a.get("Masks") {
                Some(Lua::Table(m)) => match &m[..] {
                    [(_, e)] if string(e, "What").as_deref() == Some("Mask/Ellipse") => Some(e),
                    _ => None,
                },
                _ => None,
            };
            let spot = (|| {
                let e = ellipse?;
                let mode = mode(&string(a, "SpotType")?)?;
                Some(Spot {
                    dest: show(num(e, "X")?, num(e, "Y")?),
                    source: show(num(a, "SourceX")?, num(a, "OffsetY")?),
                    radius: num(e, "SizeX")?,
                    feather: num(a, "Feather").unwrap_or(0.5).clamp(0.0, 1.0),
                    opacity: num(a, "Opacity").unwrap_or(1.0).clamp(0.0, 1.0),
                    mode,
                })
            })();
            match spot {
                Some(s) if out.spots.len() < MAX_SPOTS => out.spots.push(s),
                _ => out.skipped = true,
            }
        }
        return out;
    }
    if let Some(Lua::Table(info)) = lua.get("RetouchInfo") {
        for (_, r) in info {
            let spot = (|| {
                Some(Spot {
                    dest: show(num(r, "centerX")?, num(r, "centerY")?),
                    source: show(num(r, "sourceX")?, num(r, "sourceY")?),
                    radius: num(r, "radius")?,
                    feather: 0.5,
                    opacity: num(r, "opacity").unwrap_or(1.0).clamp(0.0, 1.0),
                    mode: mode(&string(r, "spotType")?)?,
                })
            })();
            match spot {
                Some(s) if out.spots.len() < MAX_SPOTS => out.spots.push(s),
                _ => out.skipped = true,
            }
        }
    }
    out
}

/// One Lightroom mask component as a Safelight mask shape, carried from the stored
/// image to the displayed one. `None` for kinds Safelight doesn't have.
fn map_component(m: &Lua, frame: LrFrame) -> Option<safelight_pipeline::masks::MaskShape> {
    use safelight_pipeline::masks::{MaskShape, Stroke, Target, orient_point};
    let num = |t: &Lua, k: &str| match t.get(k) {
        Some(Lua::Num(n)) => Some(*n as f32),
        _ => None,
    };
    let o = frame.orientation;
    let shown = |x: f32, y: f32| {
        let (u, v) = orient_point(o, x, y);
        [u, v]
    };
    let swaps = (5..=8).contains(&o);
    // Stored width / height; shown width and height in long-edge units.
    let aspect = frame.aspect.filter(|a| a.is_finite() && *a > 0.0);
    let shown_size = {
        let a = aspect.unwrap_or(1.5);
        let a = if swaps { 1.0 / a } else { a };
        if a >= 1.0 { [1.0, 1.0 / a] } else { [a, 1.0] }
    };
    let what = match m.get("What") {
        Some(Lua::Str(w)) => w.as_str(),
        _ => return None,
    };
    let paint = |p: &Lua| -> Option<Stroke> {
        let Some(Lua::Table(dabs)) = p.get("Dabs") else {
            return None;
        };
        // "d x y" / "M x y" are points along the stroke; "r", "f", "h" set per-dab
        // radius, flow and hardness (the stroke's own fields are used instead).
        let points: Vec<[f32; 2]> = dabs
            .iter()
            .filter_map(|(_, d)| match d {
                Lua::Str(t) => {
                    let mut it = t.split_whitespace();
                    match (it.next(), it.next(), it.next()) {
                        (Some("d" | "M"), Some(x), Some(y)) => {
                            Some(shown(x.parse().ok()?, y.parse().ok()?))
                        }
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect();
        (!points.is_empty()).then(|| Stroke {
            points,
            radius: num(p, "Radius").unwrap_or(0.05).max(1e-4),
            // CenterWeight is the hard core's share: 1 hard, 0 fully soft.
            feather: (1.0 - num(p, "CenterWeight").unwrap_or(0.0)).clamp(0.0, 1.0),
            erase: num(p, "MaskValue") == Some(0.0),
        })
    };
    Some(match what {
        // Select Subject (1), Sky (2), People (3: by part) and Landscape (0: by
        // category: 50001 architecture, 50002 mountains, 50003 artificial ground,
        // 50004 natural ground, 50005 vegetation, 50006 sky, 50007 water; Safelight
        // has no snow, 50008).
        "Mask/Image" => match (num(m, "MaskSubType"), num(m, "MaskSubCategoryID")) {
            (Some(1.0), _) => MaskShape::detected(Target::Subject),
            (Some(2.0), _) | (Some(0.0), Some(50006.0)) => MaskShape::detected(Target::Sky),
            (Some(0.0), Some(id)) => MaskShape::detected(match id as u32 {
                50001 => Target::Architecture,
                50002 => Target::Mountains,
                50003 => Target::ArtificialGround,
                50004 => Target::NaturalGround,
                50005 => Target::Vegetation,
                50007 => Target::Water,
                _ => return None,
            }),
            (Some(3.0), category) => {
                let target = match category {
                    None | Some(13.0) => Target::Person,
                    Some(2.0) => Target::FaceSkin,
                    Some(3.0) => Target::Iris,
                    Some(4.0) => Target::BodySkin,
                    Some(5.0) => Target::Hair,
                    Some(6.0) => Target::Lips,
                    Some(8.0) => Target::Sclera,
                    Some(9.0) => Target::Eyebrows,
                    Some(11.0) => Target::Clothes,
                    Some(12.0) => Target::Teeth,
                    // Facial hair (7) and anything newer.
                    _ => return None,
                };
                // Lightroom's People masks are one person's: the one at the reference
                // point ("x y", stored fractions).
                let person = match m.get("ReferencePoint") {
                    Some(Lua::Str(p)) => {
                        let mut it = p.split_whitespace().map(|v| v.parse::<f32>().ok());
                        match (it.next().flatten(), it.next().flatten()) {
                            (Some(x), Some(y)) => Some(shown(x, y)),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                MaskShape::Detected {
                    target,
                    strokes: Vec::new(),
                    person,
                    detection: Default::default(),
                }
            }
            _ => return None,
        },
        "Mask/Gradient" => MaskShape::Linear {
            start: shown(num(m, "FullX")?, num(m, "FullY")?),
            end: shown(num(m, "ZeroX")?, num(m, "ZeroY")?),
        },
        "Mask/CircularGradient" => {
            let (left, right) = (num(m, "Left")?, num(m, "Right")?);
            let (top, bottom) = (num(m, "Top")?, num(m, "Bottom")?);
            let angle = num(m, "Angle").unwrap_or(0.0);
            // Lightroom stores the box the ellipse's rotated semi-axes span, in stored
            // fractions; rotation is clockwise. Undo that (with the stored aspect, in
            // height units) to get the ellipse's own width and height.
            let ratio = if angle == 0.0 { 1.0 } else { aspect? };
            let (s, c) = angle.to_radians().sin_cos();
            let (bw, bh) = ((right - left) / 2.0 * ratio, (bottom - top) / 2.0);
            let width = 2.0 * (bw * c + bh * s).abs() / ratio;
            let height = 2.0 * (bh * c - bw * s).abs();
            let (width, height) = if swaps {
                (height, width)
            } else {
                (width, height)
            };
            // Mirroring reverses the turn.
            let angle = if matches!(o, 2 | 4 | 5 | 7) {
                -angle
            } else {
                angle
            };
            MaskShape::Radial {
                center: shown((left + right) / 2.0, (top + bottom) / 2.0),
                radius: [width / 2.0 * shown_size[0], height / 2.0 * shown_size[1]],
                angle,
                feather: (num(m, "Feather").unwrap_or(50.0) / 100.0).clamp(0.01, 1.0),
            }
        }
        "Mask/Paint" => MaskShape::Brush {
            strokes: vec![paint(m)?],
        },
        "Mask/Aggregate" => {
            let Some(Lua::Table(parts)) = m.get("Masks") else {
                return None;
            };
            let strokes: Vec<Stroke> = parts
                .iter()
                .map(|(_, p)| match p.get("What") {
                    Some(Lua::Str(w)) if w == "Mask/Paint" => paint(p),
                    _ => None,
                })
                .collect::<Option<_>>()?;
            MaskShape::Brush { strokes }
        }
        _ => return None,
    })
}

/// A Lightroom / Camera Raw preset (`.xmp`).
#[derive(Debug, Clone, PartialEq)]
pub struct XmpPreset {
    pub name: String,
    pub group: Option<String>,
    pub mapped: MappedDevelop,
    /// Which groups the preset sets (presets carry only some settings).
    pub groups: safelight_pipeline::SettingGroups,
}

pub(crate) fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The `x-default` text of an `<crs:{tag}><rdf:Alt><rdf:li ...>text</rdf:li>`.
pub(crate) fn alt_text(xml: &str, tag: &str) -> Option<String> {
    let start = xml.find(&format!("<crs:{tag}>"))?;
    let rest = &xml[start..];
    let end = rest.find(&format!("</crs:{tag}>"))?;
    let body = &rest[..end];
    let li = body.find("<rdf:li")?;
    let open_end = body[li..].find('>')? + li;
    if body[li..open_end].ends_with('/') {
        return None; // empty
    }
    let close = body[open_end..].find("</rdf:li>")? + open_end;
    let text = unescape(body[open_end + 1..close].trim());
    (!text.is_empty()).then_some(text)
}

/// Parse an XMP preset into the same table the catalog records use, then map it.
pub fn parse_xmp_preset(xml: &str) -> Option<XmpPreset> {
    let desc = xml.find("<rdf:Description")?;
    let head_end = xml[desc..].find('>')? + desc;
    let head = &xml[desc..head_end];
    let mut entries: Vec<(Option<String>, Lua)> = Vec::new();
    // crs:Key="value" attributes.
    let mut rest = head;
    while let Some(i) = rest.find("crs:") {
        rest = &rest[i + 4..];
        let Some(eq) = rest.find("=\"") else { break };
        let key = rest[..eq].trim().to_owned();
        let after = &rest[eq + 2..];
        let Some(close) = after.find('"') else { break };
        let raw = unescape(&after[..close]);
        rest = &after[close..];
        if key.contains(char::is_whitespace) {
            continue;
        }
        let value = match raw.as_str() {
            "True" | "true" => Lua::Bool(true),
            "False" | "false" => Lua::Bool(false),
            v => match v.trim_start_matches('+').parse::<f64>() {
                Ok(n) => Lua::Num(n),
                Err(_) => Lua::Str(raw.clone()),
            },
        };
        entries.push((Some(key), value));
    }
    // Tone curves are element sequences of "x, y" points.
    for curve in [
        "ToneCurvePV2012",
        "ToneCurvePV2012Red",
        "ToneCurvePV2012Green",
        "ToneCurvePV2012Blue",
    ] {
        let open = format!("<crs:{curve}>");
        if let Some(start) = xml.find(&open) {
            let body = &xml[start..];
            let end = body.find(&format!("</crs:{curve}>")).unwrap_or(body.len());
            let points: Vec<(Option<String>, Lua)> = body[..end]
                .split("<rdf:li>")
                .skip(1)
                .filter_map(|li| li.split("</rdf:li>").next())
                .flat_map(|p| {
                    p.split(',')
                        .map(|n| n.trim().parse::<f64>().ok())
                        .collect::<Vec<_>>()
                })
                .flatten()
                .map(|n| (None, Lua::Num(n)))
                .collect();
            entries.push((Some(curve.to_owned()), Lua::Table(points)));
        }
    }
    if entries.is_empty() {
        return None;
    }
    let has = |k: &str| entries.iter().any(|(key, _)| key.as_deref() == Some(k));
    let any = |ks: &[&str]| ks.iter().any(|k| has(k));
    let groups = safelight_pipeline::SettingGroups {
        white_balance: any(&["WhiteBalance", "Temperature", "Tint"]),
        exposure: has("Exposure2012"),
        tone: any(&[
            "Contrast2012",
            "Highlights2012",
            "Shadows2012",
            "Whites2012",
            "Blacks2012",
        ]),
        presence: any(&[
            "Vibrance",
            "Saturation",
            "CameraProfile",
            "ConvertToGrayscale",
            "Clarity2012",
            "Dehaze",
        ]),
        highlight_mode: false,
        crop: has("HasCrop"),
        detail: any(&[
            "Sharpness",
            "SharpenRadius",
            "SharpenEdgeMasking",
            "LuminanceSmoothing",
            "ColorNoiseReduction",
            "Texture",
        ]),
        lens: has("LensProfileEnable"),
        masks: false,
        spots: false,
        curve: any(&[
            "ToneCurvePV2012",
            "ToneCurvePV2012Red",
            "ToneCurvePV2012Green",
            "ToneCurvePV2012Blue",
        ]) || [
            "ParametricShadows",
            "ParametricDarks",
            "ParametricLights",
            "ParametricHighlights",
        ]
        .iter()
        .any(|k| has(k)),
        color_mixer: safelight_pipeline::adjust::BAND_NAMES.iter().any(|c| {
            has(&format!("HueAdjustment{c}"))
                || has(&format!("SaturationAdjustment{c}"))
                || has(&format!("LuminanceAdjustment{c}"))
        }),
        color_grading: [
            "SplitToningShadowSaturation",
            "SplitToningHighlightSaturation",
            "ColorGradeShadowLum",
            "ColorGradeHighlightLum",
            "ColorGradeMidtoneSat",
            "ColorGradeMidtoneLum",
            "ColorGradeGlobalSat",
            "ColorGradeGlobalLum",
        ]
        .iter()
        .any(|k| has(k)),
    };
    let lua = Lua::Table(entries);
    let mapped = map_settings(&lua);
    let name = alt_text(xml, "Name").unwrap_or_else(|| "Imported preset".to_owned());
    Some(XmpPreset {
        name,
        group: alt_text(xml, "Group"),
        mapped,
        groups,
    })
}

/// Tally of unsupported adjustments across many photos.
pub fn tally(into: &mut BTreeMap<String, u64>, unsupported: &[&'static str]) {
    for u in unsupported {
        *into.entry((*u).to_owned()).or_default() += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"s = { AutoLateralCA = 0,
Blacks2012 = -11,
CameraProfile = "Adobe Standard",
ColorNoiseReduction = 25,
Contrast2012 = 6,
ConvertToGrayscale = false,
Exposure2012 = 1.09,
Highlights2012 = -58,
LensBlur = {  },
Look = { Amount = 1,
Group = { ["x-default"] = "Profiles" },
Name = "Adobe Color",
Parameters = { CameraProfile = "Adobe Standard",
LookTable = "E1095149FDB39D7A057BAB208837E2E1",
ToneCurvePV2012 = { 0,
0,
22,
16,
255,
255 } } },
Shadows2012 = 57,
Sharpness = 40,
SharpenRadius = 1,
Temperature = 4054,
Tint = 0,
ToneCurvePV2012 = { 0,
0,
255,
255 },
Vibrance = 15,
WhiteBalance = "Custom",
Whites2012 = 6 }
"#;

    #[test]
    fn parses_lightroom_lua() {
        let t = parse_settings(SAMPLE).unwrap();
        assert_eq!(t.get("Exposure2012"), Some(&Lua::Num(1.09)));
        assert_eq!(
            t.get("Look")
                .and_then(|l| l.get("Group"))
                .and_then(|g| g.get("x-default")),
            Some(&Lua::Str("Profiles".into()))
        );
        assert!(parse_settings(r#"s = { a = "q\"uote", b = { 1, 2, }, c = -2.5e1 }"#).is_some());
        assert!(parse_settings("s = { a = ").is_none());
    }

    #[test]
    fn maps_basic_panel_and_defaults() {
        let m = map_develop(SAMPLE).unwrap();
        let s = &m.settings;
        assert_eq!(
            (
                s.exposure,
                s.contrast,
                s.highlights,
                s.shadows,
                s.whites,
                s.blacks
            ),
            (1.09, 6.0, -58.0, 57.0, 6.0, -11.0)
        );
        assert_eq!(s.vibrance, 15.0);
        assert_eq!(
            s.white_balance,
            WhiteBalance::Temperature {
                kelvin: 4054.0,
                tint: 0.0
            }
        );
        assert_eq!(
            s.process,
            safelight_pipeline::CURRENT_PROCESS,
            "PV2012 highlights are local"
        );
        assert_eq!(s.profile, safelight_pipeline::ProfileChoice::Camera);
        assert_eq!(
            s.look.as_ref().map(|l| l.name.as_str()),
            Some("Adobe Color")
        );
        assert!(
            s.detail.is_identity(),
            "Lightroom's default sharpening isn't an edit"
        );
        assert!(
            m.unsupported.is_empty(),
            "the profile's own curve isn't the user's: {:?}",
            m.unsupported
        );
    }

    #[test]
    fn reports_what_it_cannot_map() {
        let m = map_develop(
            r#"s = { WhiteBalance = "As Shot", Exposure2012 = 0, Clarity2012 = 20,
                ToneCurvePV2012 = { 0, 10, 255, 255 }, HueAdjustmentRed = -5, HasCrop = true,
                Sharpness = 70, ColorNoiseReduction = 40, Temperature = 12, Tint = 3 }"#,
        )
        .unwrap();
        assert_eq!(m.settings.white_balance, WhiteBalance::AsShot);
        assert_eq!(m.settings.detail.sharpen, 70.0);
        assert_eq!(m.settings.detail.color_noise, 40.0);
        assert_eq!(m.unsupported, vec!["crop"]);
        assert_eq!(m.settings.clarity, 20.0);
        // A JPEG's relative white balance has no equivalent.
        let jpeg =
            map_develop(r#"s = { WhiteBalance = "Custom", Temperature = 12, Tint = 3 }"#).unwrap();
        assert_eq!(jpeg.settings.white_balance, WhiteBalance::AsShot);
        assert_eq!(jpeg.unsupported, vec!["white balance (rendered file)"]);
    }

    #[test]
    fn maps_subject_and_sky_masks() {
        use safelight_pipeline::masks::{MaskShape, Target};
        let m = map_develop(
            r#"s = { MaskGroupBasedCorrections = {
                { CorrectionActive = true, CorrectionAmount = 1,
                  CorrectionMasks = { { MaskActive = true, MaskInverted = false, MaskSubType = 1,
                    What = "Mask/Image" } },
                  LocalExposure2012 = 0.25, LocalSaturation = -0.2, What = "Correction" },
                { CorrectionActive = true, CorrectionAmount = 0.5,
                  CorrectionMasks = { { MaskInverted = true, MaskSubType = 2, What = "Mask/Image" } },
                  LocalTemperature = -0.4, LocalTexture = 0.3, LocalShadows2012 = 0.5,
                  LocalToningHue = 243.4, LocalToningSaturation = 0.9, LocalDehaze = 0.2,
                  What = "Correction" },
                { CorrectionActive = true, CorrectionAmount = 1,
                  CorrectionMasks = { { MaskSubType = 3, MaskSubCategoryID = 12,
                    ReferencePoint = "0.651639 0.526908", What = "Mask/Image" } },
                  LocalExposure2012 = 0.05, What = "Correction" },
                { CorrectionActive = true, CorrectionAmount = 1,
                  CorrectionMasks = { { MaskSubType = 3, MaskSubCategoryID = 7,
                    What = "Mask/Image" } },
                  LocalExposure2012 = 0.05, What = "Correction" },
                { CorrectionActive = false, CorrectionMasks = { { MaskSubType = 1,
                    What = "Mask/Image" } }, LocalExposure2012 = 1 } } }"#,
        )
        .unwrap();
        let masks = &m.settings.masks;
        // Subject, sky and teeth; facial hair has no counterpart.
        assert_eq!(masks.len(), 3);
        assert!(matches!(
            masks[2].shape,
            MaskShape::Detected {
                target: Target::Teeth,
                person: Some([x, y]),
                ..
            } if (x - 0.651639).abs() < 1e-6 && (y - 0.526908).abs() < 1e-6
        ));
        assert!(matches!(
            masks[0].shape,
            MaskShape::Detected {
                target: Target::Subject,
                ..
            }
        ));
        assert_eq!(masks[0].adjust.exposure, 1.0);
        assert!((masks[0].adjust.saturation + 20.0).abs() < 1e-4);
        assert!(matches!(
            masks[1].shape,
            MaskShape::Detected {
                target: Target::Sky,
                ..
            }
        ));
        assert!(masks[1].invert);
        assert!(
            (masks[1].adjust.temperature + 20.0).abs() < 1e-4,
            "amount 0.5"
        );
        assert_eq!(
            m.unsupported,
            vec![
                "masks",
                "mask adjustments other than exposure, contrast, highlights, shadows, white balance, saturation, clarity, dehaze, color"
            ]
        );
    }

    /// A correction holding one mask component (Lua text).
    fn correction(component: &str) -> String {
        format!(
            r#"s = {{ MaskGroupBasedCorrections = {{ {{ CorrectionActive = true, CorrectionAmount = 1,
                CorrectionMasks = {{ {component} }}, LocalExposure2012 = 0.25, What = "Correction" }} }} }}"#
        )
    }

    /// Lightroom's stored box for a radial gradient (as the Lightroom plugin writes it,
    /// for rotations within ±45°): center, width and height (fractions of the stored
    /// image), clockwise degrees, stored aspect.
    fn radial_box(center: [f32; 2], w: f32, h: f32, angle: f32, ratio: f32) -> [f32; 4] {
        let (s, c) = angle.to_radians().sin_cos();
        let (a, b) = (w / 2.0 * ratio, h / 2.0);
        let half_w = (a * c - b * s) / ratio;
        let half_h = a * s + b * c;
        [
            center[0] - half_w,
            center[1] - half_h,
            center[0] + half_w,
            center[1] + half_h,
        ]
    }

    #[test]
    fn maps_gradients_and_brushes_onto_the_displayed_photo() {
        use safelight_pipeline::masks::MaskShape;
        let near = |a: f32, b: f32| (a - b).abs() < 1e-4;
        // Radial, 30° on a 3:2 photo shown as stored.
        let [l, t, r, b] = radial_box([0.4, 0.6], 0.3, 0.2, 30.0, 1.5);
        let text = correction(&format!(
            r#"{{ What = "Mask/CircularGradient", Left = {l}, Top = {t}, Right = {r}, Bottom = {b},
                Angle = 30, Feather = 40, Midpoint = 50, Roundness = 0, MaskInverted = true }}"#
        ));
        let frame = LrFrame {
            orientation: 1,
            aspect: Some(1.5),
        };
        let m = map_develop_in(&text, frame).unwrap();
        assert!(m.unsupported.is_empty(), "{:?}", m.unsupported);
        let mask = &m.settings.masks[0];
        assert!(mask.invert);
        assert_eq!(mask.adjust.exposure, 1.0);
        let MaskShape::Radial {
            center,
            radius,
            angle,
            feather,
        } = mask.shape
        else {
            panic!("{:?}", mask.shape)
        };
        assert!(near(center[0], 0.4) && near(center[1], 0.6), "{center:?}");
        // Half of 0.3 of the width (long edge) and of 0.2 of the height (2/3 of it).
        assert!(
            near(radius[0], 0.15) && near(radius[1], 0.1 / 1.5),
            "{radius:?}"
        );
        assert!(near(angle, 30.0) && near(feather, 0.4));

        // Shown rotated 90° clockwise (Lightroom "BC"): stored top-left goes top-right,
        // and width and height trade places.
        let rotated = LrFrame {
            orientation: lr_orientation("BC").unwrap(),
            aspect: Some(1.5),
        };
        let [l, t, r, b] = radial_box([0.25, 0.5], 0.3, 0.2, 0.0, 1.5);
        let text = correction(&format!(
            r#"{{ What = "Mask/CircularGradient", Left = {l}, Top = {t}, Right = {r}, Bottom = {b},
                Angle = 0, Feather = 50 }}"#
        ));
        let MaskShape::Radial { center, radius, .. } =
            map_develop_in(&text, rotated).unwrap().settings.masks[0]
                .shape
                .clone()
        else {
            panic!()
        };
        // Shown 2:3: stored x 0.25 → shown y 0.25; the stored height (0.2 of it) now
        // runs across the shown width (2/3 of the long edge).
        assert!(near(center[0], 0.5) && near(center[1], 0.25), "{center:?}");
        assert!(
            near(radius[0], 0.1 / 1.5) && near(radius[1], 0.15),
            "{radius:?}"
        );

        // Linear: full effect at FullX/Y.
        let text = correction(
            r#"{ What = "Mask/Gradient", FullX = 0.5, FullY = 0.1, ZeroX = 0.5, ZeroY = 0.4 }"#,
        );
        let m = map_develop_in(&text, rotated).unwrap();
        assert_eq!(
            m.settings.masks[0].shape,
            MaskShape::Linear {
                start: [0.9, 0.5],
                end: [0.6, 0.5]
            }
        );

        // Brush: an aggregate of paints, one erasing; per-dab tokens are skipped.
        let text = correction(
            r#"{ What = "Mask/Aggregate", Masks = {
                { What = "Mask/Paint", Radius = 0.05, CenterWeight = 0, MaskValue = 1, Flow = 1,
                  Dabs = { "M 0.1 0.2", "M 0.2 0.2", "M 0.3 0.25" } },
                { What = "Mask/Paint", Radius = 0.02, CenterWeight = 1, MaskValue = 0, Flow = 1,
                  Dabs = { "h 0.5000", "d 0.2 0.2", "r 0.02" } } } }"#,
        );
        let m = map_develop_in(&text, frame).unwrap();
        let MaskShape::Brush { strokes } = &m.settings.masks[0].shape else {
            panic!()
        };
        assert_eq!(strokes.len(), 2);
        assert_eq!(strokes[0].points, vec![[0.1, 0.2], [0.2, 0.2], [0.3, 0.25]]);
        assert!(!strokes[0].erase && strokes[0].feather == 1.0 && strokes[0].radius == 0.05);
        assert!(strokes[1].erase && strokes[1].feather == 0.0);
        assert_eq!(strokes[1].points, vec![[0.2, 0.2]]);

        // A rotated radial needs the photo's aspect; without it, it's left out.
        let text = correction(
            r#"{ What = "Mask/CircularGradient", Left = 0.2, Top = 0.2, Right = 0.6, Bottom = 0.6,
                Angle = 20, Feather = 50 }"#,
        );
        let m = map_develop(&text).unwrap();
        assert!(m.settings.masks.is_empty());
        assert_eq!(m.unsupported, vec!["masks"]);
    }

    #[test]
    fn maps_heal_and_clone_spots() {
        use safelight_pipeline::spots::SpotMode;
        let text = r#"s = { RetouchAreas = {
            { Feather = 0.35, Masks = { { What = "Mask/Ellipse", X = 0.78, Y = 0.47,
                SizeX = 0.002, SizeY = 0.002 } },
              Method = "gaussian", OffsetY = 0.48, Opacity = 1, SourceX = 0.70,
              SpotType = "heal" },
            { Feather = 0, Masks = { { What = "Mask/Ellipse", X = 0.2, Y = 0.3,
                SizeX = 0.01, SizeY = 0.01 } },
              OffsetY = 0.35, Opacity = 0.5, SourceX = 0.25, SpotType = "clone" },
            { Masks = { { What = "Mask/Paint", Radius = 0.01 } }, Method = "poisson",
              SpotType = "heal_patchmatch" } },
          RetouchInfo = { { centerX = 0.78, centerY = 0.47, radius = 0.002, sourceX = 0.70,
              sourceY = 0.48, spotType = "heal" } } }"#;
        // Shown rotated 90° counterclockwise ("DA", EXIF 8): stored (x, y) → (y, 1 − x).
        let frame = LrFrame {
            orientation: lr_orientation("DA").unwrap(),
            aspect: Some(1.5),
        };
        let m = map_develop_in(text, frame).unwrap();
        let spots = &m.settings.spots;
        assert_eq!(spots.len(), 2);
        let near =
            |a: [f32; 2], b: [f32; 2]| (a[0] - b[0]).abs() < 1e-5 && (a[1] - b[1]).abs() < 1e-5;
        assert!(near(spots[0].dest, [0.47, 0.22]), "{:?}", spots[0].dest);
        assert!(near(spots[0].source, [0.48, 0.30]), "{:?}", spots[0].source);
        assert_eq!(spots[0].mode, SpotMode::Heal);
        assert!((spots[0].feather - 0.35).abs() < 1e-6 && spots[0].radius == 0.002);
        assert_eq!(spots[1].mode, SpotMode::Clone);
        assert_eq!(spots[1].opacity, 0.5);
        assert_eq!(m.unsupported, vec!["spot removal (generative or brushed)"]);
        // Older catalogs: RetouchInfo only.
        let old = map_develop(
            r#"s = { RetouchInfo = { { centerX = 0.5, centerY = 0.5, radius = 0.01,
                sourceX = 0.6, sourceY = 0.5, spotType = "clone", opacity = 1 } } }"#,
        )
        .unwrap();
        assert_eq!(old.settings.spots.len(), 1);
        assert!(old.unsupported.is_empty());
    }

    #[test]
    fn maps_color_grading_and_split_toning() {
        let m = map_develop(
            r#"s = { SplitToningShadowHue = 220, SplitToningShadowSaturation = 30,
                ColorGradeShadowLum = -10, SplitToningHighlightHue = 45,
                SplitToningHighlightSaturation = 20, SplitToningBalance = 15,
                ColorGradeMidtoneHue = 100, ColorGradeMidtoneSat = 5, ColorGradeBlending = 70,
                ColorGradeGlobalHue = 0, ColorGradeGlobalSat = 0, ColorGradeGlobalLum = 0 }"#,
        )
        .unwrap();
        let g = m.settings.color_grading;
        assert!(m.unsupported.is_empty(), "{:?}", m.unsupported);
        assert_eq!(
            (g.shadows.hue, g.shadows.saturation, g.shadows.luminance),
            (220.0, 30.0, -10.0)
        );
        assert_eq!((g.highlights.hue, g.highlights.saturation), (45.0, 20.0));
        assert_eq!((g.midtones.hue, g.midtones.saturation), (100.0, 5.0));
        assert_eq!((g.blending, g.balance), (70.0, 15.0));
        // Hues alone (Lightroom writes them with zero saturation): no grading.
        let none = map_develop(r#"s = { SplitToningShadowHue = 220, ColorGradeMidtoneHue = 30 }"#)
            .unwrap();
        assert!(none.settings.color_grading.is_identity());
        assert_eq!(none.settings.color_grading, Default::default());
    }

    #[test]
    fn maps_the_parametric_curve() {
        let m = map_develop(
            r#"s = { ParametricShadows = 20, ParametricHighlights = -30, ParametricDarks = 0,
                ParametricLights = 0, ParametricShadowSplit = 30, ParametricMidtoneSplit = 50,
                ParametricHighlightSplit = 70 }"#,
        )
        .unwrap();
        let p = m.settings.curves.parametric;
        assert!(m.unsupported.is_empty());
        assert_eq!(
            (p.shadows, p.highlights, p.shadow_split, p.highlight_split),
            (20.0, -30.0, 30.0, 70.0)
        );
        let splits = map_develop(r#"s = { ParametricShadowSplit = 30 }"#).unwrap();
        assert!(splits.settings.curves.is_identity());
    }

    #[test]
    fn parses_xmp_presets() {
        let xml = r#"<x:xmpmeta><rdf:RDF><rdf:Description rdf:about=""
           crs:PresetType="Normal" crs:Version="10.3"
           crs:Exposure2012="+0.35" crs:Contrast2012="+20" crs:Blacks2012="-25"
           crs:Clarity2012="-30" crs:Vibrance="+10" crs:ConvertToGrayscale="True"
           crs:HasSettings="True">
           <crs:Name><rdf:Alt><rdf:li xml:lang="x-default">B&amp;W Soft</rdf:li></rdf:Alt></crs:Name>
           <crs:Group><rdf:Alt><rdf:li xml:lang="x-default">B&amp;W</rdf:li></rdf:Alt></crs:Group>
           <crs:ToneCurvePV2012><rdf:Seq><rdf:li>0, 0</rdf:li><rdf:li>128, 140</rdf:li><rdf:li>255, 255</rdf:li></rdf:Seq></crs:ToneCurvePV2012>
           </rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let p = parse_xmp_preset(xml).unwrap();
        assert_eq!(p.name, "B&W Soft");
        assert_eq!(p.group.as_deref(), Some("B&W"));
        let s = &p.mapped.settings;
        assert_eq!((s.exposure, s.contrast, s.blacks), (0.35, 20.0, -25.0));
        assert_eq!(
            (s.saturation, s.vibrance),
            (-100.0, 0.0),
            "B&W by desaturation"
        );
        assert!(p.groups.exposure && p.groups.tone && p.groups.presence);
        assert!(!p.groups.white_balance && !p.groups.detail && !p.groups.crop);
        assert!(
            p.mapped.unsupported.is_empty(),
            "{:?}",
            p.mapped.unsupported
        );
        assert_eq!(p.mapped.settings.clarity, -30.0);
        assert_eq!(p.mapped.settings.curves.master.len(), 3);
    }
}
