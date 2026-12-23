//! Profile looks: Adobe's "Adobe Raw" profiles (Adobe Color, Portrait, Landscape,
//! Neutral, Vivid, Monochrome) are Adobe Standard plus a look: a hue/sat/value table
//! applied after the camera profile's own, a tone curve, and a few hidden slider
//! offsets. They live in Camera Raw's profile XMP files; Safelight can't ship them,
//! but uses the installed ones (read by the catalog, attached to settings before
//! rendering like detections).

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::adjust::Curves;
use crate::dcp::HsvTable;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Look {
    pub name: String,
    /// Applied in linear ProPhoto after the camera profile's tables.
    pub table: Option<HsvTable>,
    /// Applied before the edit's own curves (0–1 points; no parametric part).
    pub curves: Curves,
    /// Added to the edit's sliders (−100…100 each).
    pub clarity: f32,
    pub highlights: f32,
    pub shadows: f32,
    /// Black and white (Adobe Monochrome).
    pub grayscale: bool,
}

/// The look an edit uses, by name. The look itself isn't stored: callers attach it
/// (see [`crate::DevelopSettings::attach_look`]); unattached it changes nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LookRef {
    pub name: String,
    #[serde(skip)]
    pub data: AttachedLook,
}

impl LookRef {
    pub fn named(name: impl Into<String>) -> LookRef {
        LookRef {
            name: name.into(),
            data: AttachedLook::default(),
        }
    }
}

/// A look attached for rendering. Not part of the edit: it compares equal to any
/// other, so attaching one never makes settings look changed.
#[derive(Debug, Clone, Default)]
pub struct AttachedLook(pub Option<Arc<Look>>);

impl PartialEq for AttachedLook {
    fn eq(&self, _: &AttachedLook) -> bool {
        true
    }
}

impl Look {
    /// `settings` as the look renders them: its offsets added, black and white if it
    /// is, and its tone curve ahead of the edit's (see [`Look::lut`]).
    pub fn adjust(&self, settings: &crate::DevelopSettings) -> crate::DevelopSettings {
        let mut s = settings.clone();
        s.clarity = (s.clarity + self.clarity).clamp(-100.0, 100.0);
        s.highlights = (s.highlights + self.highlights).clamp(-100.0, 100.0);
        s.shadows = (s.shadows + self.shadows).clamp(-100.0, 100.0);
        if self.grayscale {
            s.saturation = -100.0;
            s.vibrance = 0.0;
        }
        s
    }

    /// The tone LUT through the look's curve (master; its per-channel curves are
    /// identity in every Adobe Raw profile, and only the master is used).
    pub fn curve_tone(&self, tone: &[f32]) -> Vec<f32> {
        if crate::adjust::curve_is_identity(&self.curves.master) {
            return tone.to_vec();
        }
        let only_master = Curves {
            master: self.curves.master.clone(),
            ..Default::default()
        };
        crate::adjust::apply_curves(tone, &only_master)
            .into_iter()
            .map(|c| c[0])
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_add_their_offsets_and_curve() {
        let look = Look {
            name: "Test".into(),
            table: None,
            curves: Curves {
                master: vec![[0.0, 0.0], [0.5, 0.6], [1.0, 1.0]],
                ..Default::default()
            },
            clarity: 10.0,
            highlights: -12.0,
            shadows: 12.0,
            grayscale: true,
        };
        let s = crate::DevelopSettings {
            clarity: 95.0,
            shadows: 20.0,
            saturation: 30.0,
            ..Default::default()
        };
        let a = look.adjust(&s);
        assert_eq!((a.clarity, a.highlights, a.shadows), (100.0, -12.0, 32.0));
        assert_eq!(a.saturation, -100.0);
        let tone: Vec<f32> = (0..=10).map(|i| i as f32 / 10.0).collect();
        let t = look.curve_tone(&tone);
        assert!((t[5] - 0.6).abs() < 1e-4, "{}", t[5]);
        assert_eq!((t[0], t[10]), (0.0, 1.0));
        // Attaching changes nothing about the edit.
        let mut with = LookRef::named("Test");
        with.data.0 = Some(Arc::new(look));
        assert_eq!(with, LookRef::named("Test"));
    }
}
