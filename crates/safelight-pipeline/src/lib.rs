//! Safelight's image pipeline: from raw sensor data to finished pixels.
//!
//! - [`color`] and [`develop`] are pure math (no I/O) and compile to WASM; they define
//!   the look, and the Stage 4 GPU shaders must match them.
//! - [`raw`] (feature `raw`, native) decodes camera files into a [`develop::SceneImage`].
//! - [`proxy`]: compact scene-linear editing proxies for GPU develop in the browser
//!   (decoding works everywhere; encoding needs feature `proxy-encode`).

pub mod acr3;
pub mod adjust;
pub mod auto;
pub mod baseline;
pub mod color;
pub mod dcp;
pub mod detail;
pub mod develop;
pub mod geometry;
#[cfg(feature = "raw")]
pub mod hdr;
pub mod histogram;
pub mod icc;
pub mod lens;
pub mod local;
pub mod look;
pub mod masks;
pub mod pano;
pub mod proxy;
#[cfg(feature = "raw")]
pub mod raw;
pub mod spots;
pub mod wb;

pub use detail::Detail;
pub use develop::{
    CURRENT_PROCESS, CameraColor, DevelopSettings, Guided, Highlights, ProfileChoice, RenderPlan,
    SceneImage, SettingGroups, WhiteBalance, plan, render_srgb8, render_srgb8_guided,
    render_srgb16,
};
pub use geometry::Crop;
pub use local::ToneGuide;
