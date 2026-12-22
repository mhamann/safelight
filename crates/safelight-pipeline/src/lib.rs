//! Safelight's image pipeline: from raw sensor data to finished pixels.
//!
//! - [`color`] and [`develop`] are pure math (no I/O) and compile to WASM; they define
//!   the look, and the Stage 4 GPU shaders must match them.
//! - [`raw`] (feature `raw`, native) decodes camera files into a [`develop::SceneImage`].
//! - [`proxy`]: compact scene-linear editing proxies for GPU develop in the browser
//!   (decoding works everywhere; encoding needs feature `proxy-encode`).

pub mod color;
pub mod develop;
pub mod histogram;
pub mod icc;
pub mod proxy;
#[cfg(feature = "raw")]
pub mod raw;
pub mod wb;

pub use develop::{
    CameraColor, DevelopSettings, Highlights, RenderPlan, SceneImage, SettingGroups, WhiteBalance,
    plan, render_srgb8, render_srgb16,
};
