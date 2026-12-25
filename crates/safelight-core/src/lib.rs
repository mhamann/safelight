//! Types shared by every Safelight component: catalog, server, and (eventually) the
//! WASM frontend. Keep this crate free of I/O and platform-specific dependencies so it
//! compiles to `wasm32-unknown-unknown`.

use std::fmt;
use std::str::FromStr;

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};

pub type PhotoId = i64;
pub type CollectionId = i64;
pub type KeywordId = i64;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("invalid {what}: {value:?}")]
pub struct ParseError {
    what: &'static str,
    value: String,
}

impl ParseError {
    fn new(what: &'static str, value: &str) -> Self {
        Self {
            what,
            value: value.to_owned(),
        }
    }
}

/// Pick flag, matching Lightroom's semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Flag {
    Reject,
    #[default]
    None,
    Pick,
}

impl Flag {
    pub fn as_i8(self) -> i8 {
        match self {
            Flag::Reject => -1,
            Flag::None => 0,
            Flag::Pick => 1,
        }
    }

    pub fn from_i8(v: i8) -> Self {
        match v {
            v if v < 0 => Flag::Reject,
            0 => Flag::None,
            _ => Flag::Pick,
        }
    }
}

impl FromStr for Flag {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "pick" | "picked" | "p" => Ok(Flag::Pick),
            "reject" | "rejected" | "x" => Ok(Flag::Reject),
            "none" | "unflagged" | "u" => Ok(Flag::None),
            _ => Err(ParseError::new("flag", s)),
        }
    }
}

impl fmt::Display for Flag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Flag::Reject => "reject",
            Flag::None => "none",
            Flag::Pick => "pick",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ColorLabel {
    Red,
    Yellow,
    Green,
    Blue,
    Purple,
}

impl ColorLabel {
    pub const ALL: [ColorLabel; 5] = [
        ColorLabel::Red,
        ColorLabel::Yellow,
        ColorLabel::Green,
        ColorLabel::Blue,
        ColorLabel::Purple,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ColorLabel::Red => "red",
            ColorLabel::Yellow => "yellow",
            ColorLabel::Green => "green",
            ColorLabel::Blue => "blue",
            ColorLabel::Purple => "purple",
        }
    }
}

impl FromStr for ColorLabel {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let lower = s.trim().to_ascii_lowercase();
        ColorLabel::ALL
            .into_iter()
            .find(|c| c.as_str() == lower)
            .ok_or_else(|| ParseError::new("color label", s))
    }
}

impl fmt::Display for ColorLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What kind of file a photo comes from. Determines which decoder handles it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MediaKind {
    /// Proprietary camera raw (CR3, NEF, ARW, ...).
    Raw,
    Dng,
    Jpeg,
    Tiff,
    Png,
    Webp,
    Heif,
    /// Movies (MOV, MP4...): cataloged with a poster frame, played as they are.
    Video,
}

const RAW_EXTENSIONS: &[&str] = &[
    "3fr", "ari", "arw", "cr2", "cr3", "crw", "dcr", "erf", "iiq", "kdc", "mef", "mos", "mrw",
    "nef", "nrw", "orf", "pef", "raf", "raw", "rw2", "rwl", "sr2", "srf", "srw", "x3f",
];

impl MediaKind {
    /// Classify a file by extension (case-insensitive). `None` means "not a photo we catalog".
    pub fn from_extension(ext: &str) -> Option<Self> {
        let ext = ext.to_ascii_lowercase();
        Some(match ext.as_str() {
            "dng" => MediaKind::Dng,
            "jpg" | "jpeg" | "jpe" => MediaKind::Jpeg,
            "tif" | "tiff" => MediaKind::Tiff,
            "png" => MediaKind::Png,
            "webp" => MediaKind::Webp,
            // (AVIF is a HEIF too, decoded the same way.)
            "heic" | "heif" | "hif" | "avif" => MediaKind::Heif,
            "mov" | "mp4" | "m4v" | "mts" | "m2ts" | "avi" | "3gp" | "mkv" | "webm" => {
                MediaKind::Video
            }
            e if RAW_EXTENSIONS.contains(&e) => MediaKind::Raw,
            _ => return None,
        })
    }

    pub fn is_raw(self) -> bool {
        matches!(self, MediaKind::Raw | MediaKind::Dng)
    }

    pub fn is_video(self) -> bool {
        self == MediaKind::Video
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MediaKind::Raw => "raw",
            MediaKind::Dng => "dng",
            MediaKind::Jpeg => "jpeg",
            MediaKind::Tiff => "tiff",
            MediaKind::Png => "png",
            MediaKind::Webp => "webp",
            MediaKind::Heif => "heif",
            MediaKind::Video => "video",
        }
    }
}

impl FromStr for MediaKind {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "raw" => MediaKind::Raw,
            "dng" => MediaKind::Dng,
            "jpeg" => MediaKind::Jpeg,
            "tiff" => MediaKind::Tiff,
            "png" => MediaKind::Png,
            "webp" => MediaKind::Webp,
            "heif" => MediaKind::Heif,
            "video" => MediaKind::Video,
            _ => return Err(ParseError::new("media kind", s)),
        })
    }
}

/// Technical metadata read from a file at import time.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PhotoMetadata {
    /// Pixel dimensions as stored (before applying orientation).
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// EXIF orientation, 1–8.
    pub orientation: Option<u16>,
    /// Capture time in the camera's local clock.
    pub capture_time: Option<NaiveDateTime>,
    /// UTC offset of `capture_time` if the camera recorded one, e.g. `-05:00`.
    pub capture_offset: Option<String>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub camera_serial: Option<String>,
    pub lens: Option<String>,
    pub focal_length_mm: Option<f32>,
    pub aperture: Option<f32>,
    /// Exposure time in seconds.
    pub exposure_time: Option<f32>,
    pub iso: Option<u32>,
    pub exposure_bias: Option<f32>,
    pub gps_lat: Option<f64>,
    pub gps_lon: Option<f64>,
    pub artist: Option<String>,
    pub copyright: Option<String>,
    /// Star rating embedded in the file's XMP (e.g. written by Lightroom).
    pub rating: Option<u8>,
    /// A video's length in seconds.
    #[serde(default)]
    pub duration: Option<f32>,
}

impl PhotoMetadata {
    /// Dimensions after applying orientation (what a viewer displays).
    pub fn display_dimensions(&self) -> Option<(u32, u32)> {
        let (w, h) = (self.width?, self.height?);
        Some(if self.orientation.is_some_and(|o| (5..=8).contains(&o)) {
            (h, w)
        } else {
            (w, h)
        })
    }
}

/// Format an exposure time the way photographers read it: `1/250`, `0.5`, `30"`.
pub fn format_exposure_time(seconds: f32) -> String {
    if seconds <= 0.0 {
        return "?".into();
    }
    if seconds >= 1.0 {
        let s = format!("{seconds:.1}");
        return format!("{}\"", s.trim_end_matches(".0"));
    }
    let denom = (1.0 / seconds).round();
    if (1.0 / denom - seconds).abs() / seconds < 0.05 {
        format!("1/{denom}")
    } else {
        format!("{seconds:.2}")
    }
}

/// A photo as shown in grids and lists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhotoSummary {
    pub id: PhotoId,
    pub file_name: String,
    /// Absolute path of the primary (first present) file.
    pub path: String,
    pub kind: MediaKind,
    pub capture_time: Option<NaiveDateTime>,
    pub rating: u8,
    pub flag: Flag,
    pub color_label: Option<ColorLabel>,
    pub camera_model: Option<String>,
    /// Display dimensions (orientation applied), for laying out grids.
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub file_count: u32,
    pub missing: bool,
}

/// The minimum the grid needs per photo; compact so 100k of them stay small on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GridItem {
    pub id: PhotoId,
    /// Display dimensions (orientation applied); 0 when unknown.
    pub width: u32,
    pub height: u32,
    pub rating: u8,
    pub flag: Flag,
    pub color_label: Option<ColorLabel>,
    pub capture_time: Option<NaiveDateTime>,
    /// Changes whenever previews are regenerated; part of the preview URL for caching.
    pub preview_rev: u32,
    /// Has develop settings (an edit).
    pub edited: bool,
    /// A video's length in seconds (`None`: a photo).
    #[serde(default)]
    pub duration: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FolderInfo {
    pub id: i64,
    pub root_id: i64,
    pub root_path: String,
    /// `''` for the root itself, `/`-separated.
    pub rel_path: String,
    /// Photos whose files sit directly in this folder (not in subfolders).
    pub photo_count: u64,
}

impl FolderInfo {
    pub fn abs_path(&self) -> String {
        if self.rel_path.is_empty() {
            self.root_path.clone()
        } else {
            format!("{}/{}", self.root_path.trim_end_matches('/'), self.rel_path)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: String,
    pub size: u64,
    pub missing: bool,
}

/// Everything known about one photo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhotoDetail {
    pub summary: PhotoSummary,
    pub metadata: PhotoMetadata,
    pub title: Option<String>,
    pub caption: Option<String>,
    pub files: Vec<FileInfo>,
    /// Full keyword paths, e.g. `People/Charlotte`.
    pub keywords: Vec<String>,
    /// Full collection paths.
    pub collections: Vec<String>,
    pub imported_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeywordInfo {
    pub id: KeywordId,
    pub parent_id: Option<KeywordId>,
    pub name: String,
    /// Full path, `/`-separated.
    pub path: String,
    /// Photos tagged with exactly this keyword.
    pub photo_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CollectionKind {
    Manual,
    /// A folder of collections; holds no photos itself.
    Group,
    Smart,
}

impl CollectionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CollectionKind::Manual => "manual",
            CollectionKind::Group => "group",
            CollectionKind::Smart => "smart",
        }
    }
}

impl FromStr for CollectionKind {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "manual" => Ok(CollectionKind::Manual),
            "group" => Ok(CollectionKind::Group),
            "smart" => Ok(CollectionKind::Smart),
            _ => Err(ParseError::new("collection kind", s)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CollectionInfo {
    pub id: CollectionId,
    pub parent_id: Option<CollectionId>,
    pub name: String,
    pub path: String,
    pub kind: CollectionKind,
    pub photo_count: u64,
}

/// Comparison used for rating filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RatingFilter {
    AtLeast(u8),
    Exactly(u8),
    AtMost(u8),
}

impl FromStr for RatingFilter {
    type Err = ParseError;
    /// Accepts `3`, `>=3`, `3+`, `<=2`, `=4`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let parse = |n: &str| -> Result<u8, ParseError> {
            n.trim()
                .parse::<u8>()
                .ok()
                .filter(|n| *n <= 5)
                .ok_or_else(|| ParseError::new("rating", s))
        };
        if let Some(n) = s.strip_prefix(">=") {
            Ok(RatingFilter::AtLeast(parse(n)?))
        } else if let Some(n) = s.strip_suffix('+') {
            Ok(RatingFilter::AtLeast(parse(n)?))
        } else if let Some(n) = s.strip_prefix("<=") {
            Ok(RatingFilter::AtMost(parse(n)?))
        } else if let Some(n) = s.strip_prefix('=') {
            Ok(RatingFilter::Exactly(parse(n)?))
        } else {
            Ok(RatingFilter::Exactly(parse(s)?))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SortOrder {
    #[default]
    CaptureTime,
    CaptureTimeDesc,
    FileName,
    Rating,
    ImportOrder,
}

/// A library query. All set fields must match (AND).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PhotoFilter {
    /// Restrict to these photos (e.g. the current selection).
    pub ids: Option<Vec<PhotoId>>,
    /// Inclusive capture-time range.
    pub captured_from: Option<NaiveDateTime>,
    pub captured_to: Option<NaiveDateTime>,
    pub rating: Option<RatingFilter>,
    pub flag: Option<Flag>,
    pub color_label: Option<ColorLabel>,
    /// Case-insensitive substring of camera make or model.
    pub camera: Option<String>,
    pub lens: Option<String>,
    /// Absolute folder path; matches photos in that folder and below.
    pub folder: Option<String>,
    pub keyword: Option<String>,
    pub collection: Option<CollectionId>,
    pub kind: Option<MediaKind>,
    /// Full-text search over file names, folders, keywords, camera, lens, caption.
    pub text: Option<String>,
    pub include_missing: bool,
    pub sort: SortOrder,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

/// What Safelight writes into a photo's XMP sidecar.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Organizing {
    pub rating: u8,
    pub label: Option<ColorLabel>,
    /// Keyword paths (`People/Ana`).
    pub keywords: Vec<String>,
    pub title: Option<String>,
    pub caption: Option<String>,
}

/// A photo or video found in a library folder (below its root).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedFile {
    /// `''` for the root itself, `/`-separated.
    pub rel_dir: String,
    pub name: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub kind: MediaKind,
}

/// What reading a file for the catalog learned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FileReading {
    /// The content is what the catalog already has (`expect`ed or known).
    Unchanged { hash: [u8; 32] },
    Read {
        hash: [u8; 32],
        metadata: Box<PhotoMetadata>,
        /// `(long edge, JPEG)`.
        previews: Vec<(u32, Vec<u8>)>,
        preview_edge: Option<u32>,
        /// Its XMP sidecar's text, if it has one.
        sidecar: Option<String>,
    },
}

/// A photo or video in a folder on another computer, as its agent found it (to plan an
/// import without moving anything yet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFile {
    /// Below the chosen folder, `/`-separated.
    pub rel_path: String,
    pub size: u64,
    /// Modification time (ns since the epoch): the date when there's no capture date.
    pub mtime_ns: i64,
    /// BLAKE3 of the whole file.
    pub hash: [u8; 32],
    /// When it was taken (else the file's date), for the `YYYY/YYYY-MM-DD` folder.
    pub date: Option<chrono::NaiveDate>,
}

/// A folder listing, for picking an import source (see `safelight_catalog::browse`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirListing {
    /// The folder listed; `None` for the starting-points view.
    pub path: Option<String>,
    pub parent: Option<String>,
    /// Subfolders (or starting points).
    pub entries: Vec<DirEntry>,
    /// Photos directly in this folder (not counting subfolders).
    pub photo_count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirEntry {
    pub name: String,
    pub path: String,
    /// A mounted volume with a `DCIM` folder: a camera card.
    pub is_card: bool,
    /// A Safelight library root.
    pub is_library: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_kind_from_extension() {
        assert_eq!(MediaKind::from_extension("CR3"), Some(MediaKind::Raw));
        assert_eq!(MediaKind::from_extension("dng"), Some(MediaKind::Dng));
        assert_eq!(MediaKind::from_extension("JPG"), Some(MediaKind::Jpeg));
        assert_eq!(MediaKind::from_extension("MOV"), Some(MediaKind::Video));
        assert_eq!(MediaKind::from_extension("avif"), Some(MediaKind::Heif));
        assert_eq!(MediaKind::from_extension("xmp"), None);
    }

    #[test]
    fn flag_round_trip() {
        for f in [Flag::Reject, Flag::None, Flag::Pick] {
            assert_eq!(Flag::from_i8(f.as_i8()), f);
            assert_eq!(f.to_string().parse::<Flag>().unwrap(), f);
        }
    }

    #[test]
    fn rating_filter_parse() {
        assert_eq!(">=3".parse(), Ok(RatingFilter::AtLeast(3)));
        assert_eq!("4+".parse(), Ok(RatingFilter::AtLeast(4)));
        assert_eq!("<=1".parse(), Ok(RatingFilter::AtMost(1)));
        assert_eq!("5".parse(), Ok(RatingFilter::Exactly(5)));
        assert!("6".parse::<RatingFilter>().is_err());
        assert!("lots".parse::<RatingFilter>().is_err());
    }

    #[test]
    fn exposure_time_formatting() {
        assert_eq!(format_exposure_time(1.0 / 250.0), "1/250");
        assert_eq!(format_exposure_time(1.0 / 8.0), "1/8");
        assert_eq!(format_exposure_time(30.0), "30\"");
        assert_eq!(format_exposure_time(2.5), "2.5\"");
        assert_eq!(format_exposure_time(0.3), "0.30");
    }

    #[test]
    fn display_dimensions_rotate() {
        let m = PhotoMetadata {
            width: Some(6000),
            height: Some(4000),
            orientation: Some(6),
            ..Default::default()
        };
        assert_eq!(m.display_dimensions(), Some((4000, 6000)));
        let m = PhotoMetadata {
            orientation: Some(1),
            ..m
        };
        assert_eq!(m.display_dimensions(), Some((6000, 4000)));
    }
}
