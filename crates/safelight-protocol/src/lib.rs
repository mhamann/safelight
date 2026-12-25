//! The wire protocol between the Safelight server and its clients.
//!
//! - Commands, queries and live events travel over one WebSocket (`/ws`) as binary
//!   frames: [`ClientMessage`] up, [`ServerMessage`] down, encoded with `postcard`.
//! - Pixels never go through the socket. Previews are plain HTTP (`/preview/...`) so the
//!   browser can cache and fetch them in parallel. See [`preview_url`].
//!
//! Both ends compile this crate, so the message types are the single source of truth.

use safelight_core::{
    CollectionId, CollectionInfo, ColorLabel, Flag, FolderInfo, GridItem, KeywordInfo, PhotoDetail,
    PhotoFilter, PhotoId,
};
pub use safelight_core::{DirEntry, DirListing};
pub use safelight_pipeline::{DevelopSettings, Highlights, SettingGroups, WhiteBalance};
use serde::{Deserialize, Serialize};

pub mod agent;
pub use agent::AgentInfo;

/// Bump on any incompatible change to the types below.
pub const PROTOCOL_VERSION: u32 = 41;

/// Preview sizes the server generates (long edge, px).
pub const GRID_EDGE: u32 = 512;
pub const LOUPE_EDGE: u32 = 2048;

/// URL for a preview. `rev` makes the URL change when the image does, so the server can
/// mark responses immutable and browsers never revalidate.
pub fn preview_url(id: PhotoId, edge: u32, rev: u32) -> String {
    format!("/preview/{id}/{edge}?r={rev}")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientMessage {
    /// Chosen by the client; echoed in the matching [`ServerMessage::Response`].
    pub id: u32,
    pub request: Request,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Request {
    Hello {
        protocol: u32,
    },
    /// Photos matching a filter, in display order.
    Grid {
        filter: PhotoFilter,
    },
    Photo {
        id: PhotoId,
    },
    /// Folders, collections, keywords and counts for navigation.
    Sidebar,
    SetRating {
        ids: Vec<PhotoId>,
        rating: u8,
    },
    SetFlag {
        ids: Vec<PhotoId>,
        flag: Flag,
    },
    SetColorLabel {
        ids: Vec<PhotoId>,
        label: Option<ColorLabel>,
    },
    SetCaption {
        ids: Vec<PhotoId>,
        caption: Option<String>,
    },
    /// Keyword path like `People/Charlotte`; created if needed.
    Tag {
        ids: Vec<PhotoId>,
        keyword: String,
    },
    Untag {
        ids: Vec<PhotoId>,
        keyword: String,
    },
    /// Collection path; created (as a manual collection) if needed.
    AddToCollection {
        ids: Vec<PhotoId>,
        collection: String,
    },
    RemoveFromCollection {
        ids: Vec<PhotoId>,
        collection: CollectionId,
    },
    /// Save a search as a smart collection at `path` (created, or its search
    /// replaced). Answered with `Changed`; everyone gets `LibraryChanged`.
    SaveSmartCollection {
        path: String,
        filter: PhotoFilter,
    },
    /// Delete a collection (and those inside it); photos are untouched. Answered
    /// with `Changed`; everyone gets `LibraryChanged`.
    DeleteCollection {
        collection: CollectionId,
    },
    /// Rescan every root in the background; progress arrives as events.
    Rescan,
    /// List a folder on the server, or on a paired computer (`agent`). With `path`
    /// `None`: the starting points (mounted volumes with memory cards first, then
    /// library roots and home; on a computer, its shared folders).
    Browse {
        path: Option<String>,
        agent: Option<i64>,
    },
    /// The photos in folder `path` and those inside it (on the server, or a paired
    /// computer), and which are new to the library. Only the start of each is read.
    /// Answered with `Look`; pictures of them come from [`source_picture_url`].
    LookInto {
        path: String,
        agent: Option<i64>,
    },
    /// Import what's new in `source` into `destination` (`YYYY/YYYY-MM-DD/` below it), in
    /// the background: photos show up as they come, and events report how it goes.
    Import {
        source: String,
        destination: String,
        convert_to_dng: bool,
        /// `source` is on this paired computer.
        agent: Option<i64>,
    },
    /// Current edit for a photo, plus what the sliders need (as-shot white balance).
    /// Also warms the server's render cache for that photo.
    GetDevelop {
        id: PhotoId,
    },
    /// Suggested settings for a photo: `settings` with auto white balance and/or auto
    /// tone applied (exposure, highlights, shadows, whites, blacks). Nothing is saved.
    Auto {
        id: PhotoId,
        settings: DevelopSettings,
        white_balance: bool,
        tone: bool,
    },
    /// Save an edit to one or more photos (e.g. paste settings); previews regenerate in
    /// the background and arrive as `PhotosChanged`.
    SetDevelop {
        ids: Vec<PhotoId>,
        settings: DevelopSettings,
        label: Option<String>,
    },
    /// Apply some groups of `settings` onto each photo's own edit (presets, sync).
    ApplyDevelop {
        ids: Vec<PhotoId>,
        settings: DevelopSettings,
        groups: SettingGroups,
        label: Option<String>,
    },
    /// A photo's edit history (newest first) and snapshots.
    GetHistory {
        id: PhotoId,
    },
    /// Save `settings` as a named snapshot of photo `id`; answers with its `History`.
    SaveSnapshot {
        id: PhotoId,
        name: String,
        settings: DevelopSettings,
    },
    /// Answers with the owning photo's `History`.
    DeleteSnapshot {
        snapshot: i64,
    },
    Presets,
    /// Create or (same name) replace a preset; answers with `Presets`. Everyone else
    /// gets `PresetsChanged`.
    SavePreset {
        name: String,
        settings: DevelopSettings,
        groups: SettingGroups,
    },
    DeletePreset {
        preset: i64,
    },
    /// Import Lightroom / Camera Raw presets: `(file name, XMP text)` pairs. Answered
    /// with `PresetsImported`; everyone gets `PresetsChanged`.
    ImportPresets {
        files: Vec<(String, String)>,
    },
    /// Merge bracketed raws into a new HDR photo (beside the middle exposure).
    /// Answered with `HdrMerged` (takes a few seconds); everyone gets
    /// `LibraryChanged`.
    MergeHdr {
        ids: Vec<PhotoId>,
    },
    /// Stitch overlapping raws into a new panorama photo. Answered with `Merged`;
    /// everyone gets `LibraryChanged`.
    MergePano {
        ids: Vec<PhotoId>,
    },
    /// AI denoise raws (`amount` 0–100), each into a new photo beside it. Answered
    /// with `Denoised` (takes a while: about a minute per 20 MP); everyone gets
    /// `LibraryChanged`.
    Denoise {
        ids: Vec<PhotoId>,
        amount: f32,
    },
    /// How many photos excluding a folder would forget (and how many of those are
    /// edited). Answered with `ExclusionImpact`.
    ExclusionImpact {
        path: String,
    },
    /// Leave a folder (and its subfolders) out of the library, forgetting the photos
    /// only there. Answered with `Changed`; everyone gets `LibraryChanged`.
    ExcludeFolder {
        path: String,
    },
    /// Stop excluding a folder, and rescan to bring its photos back. Answered with
    /// `ScanStarted`.
    IncludeFolder {
        path: String,
    },
    /// This account's signed-in devices. Answered with `Sessions`.
    Sessions,
    /// Sign one of this account's devices out (`key` from `Sessions`). Answered with
    /// `Changed`.
    SignOutSession {
        key: String,
    },
    /// Sign this account out everywhere but here. Answered with `Changed`.
    SignOutOthers,
    /// The faces found in a photo, for picking one person's People masks (detects
    /// people if not done yet: a few seconds). Answered with `Faces`.
    Faces {
        id: PhotoId,
        lens: bool,
    },
    /// Which of these files the library has already, going by each one's size and the
    /// BLAKE3 of its first [`peek::HEAD`] bytes. Answered with `Have`.
    HaveFiles {
        files: Vec<(u64, [u8; 32])>,
    },
    /// Upload photos from this browser (a phone's camera roll...): about `files` of them,
    /// `bytes` in all. Answered with `UploadStarted`; then PUT each file in parts to
    /// [`UploadPart::url`]. They're imported as they arrive.
    StartUpload {
        files: u32,
        bytes: u64,
        destination: String,
        convert_to_dng: bool,
    },
    /// Everything was sent. Answered with `ImportStarted`; the outcome arrives as an
    /// import event.
    FinishUpload {
        job: String,
    },
    /// Stop an upload. What arrived whole is in the library (or about to be).
    CancelUpload {
        job: String,
    },
    /// Keep `path`, a folder on paired computer `agent`, in the library where it is:
    /// its photos are read there (previews, metadata) and cataloged here, and rescanned
    /// whenever it connects. Answered with `ScanStarted`.
    AddAgentFolder {
        agent: i64,
        path: String,
    },
    /// Paired computers. Answered with `Agents`.
    Agents,
    /// Pair the computer showing `code` (from `safelight agent pair`). Answered with
    /// `AgentPaired`.
    PairAgent {
        code: String,
    },
    RenameAgent {
        id: i64,
        name: String,
    },
    /// Unpair a computer: it's disconnected and its token stops working.
    ForgetAgent {
        id: i64,
    },
    /// Stop the long-running work in progress (a denoise), if any: its request then
    /// fails with "cancelled". Answered with `Changed { count: 0 }`.
    CancelWork,
}

// Messages are decoded, handled and dropped one at a time; boxing the big variant
// would only add an allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMessage {
    Response {
        id: u32,
        body: Result<Response, String>,
    },
    Event(Event),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Response {
    Welcome {
        server_version: String,
        protocol: u32,
        /// This account can change things (`false`: view-only).
        can_edit: bool,
    },
    Sessions(Vec<DeviceSession>),
    Agents(Vec<AgentInfo>),
    /// Answer to `HaveFiles`, in the same order.
    Have(Vec<bool>),
    UploadStarted {
        job: String,
    },
    AgentPaired {
        id: i64,
        name: String,
    },
    Grid {
        items: Vec<GridItem>,
    },
    Photo(Box<PhotoDetail>),
    Sidebar(Sidebar),
    Changed {
        count: u64,
    },
    ExclusionImpact {
        photos: u64,
        edited: u64,
    },
    ScanStarted,
    Directory(DirListing),
    Look(FolderLook),
    ImportStarted,
    Develop(DevelopInfo),
    /// Answer to `ImportPresets`.
    PresetsImported {
        imported: Vec<String>,
        skipped: Vec<String>,
        /// Lightroom adjustments the presets use that Safelight doesn't have, with how
        /// many presets use each.
        unsupported: Vec<(String, u64)>,
    },
    /// Answer to `MergeHdr`: the new photo, and the inputs' exposures relative to the
    /// middle one (EV, darkest first).
    HdrMerged {
        id: PhotoId,
        name: String,
        stops: Vec<f32>,
    },
    /// Answer to `MergePano`: the new photo and its (cropped) size.
    Merged {
        id: PhotoId,
        name: String,
        width: u32,
        height: u32,
    },
    /// Answer to `Denoise`: the new photos.
    Denoised {
        ids: Vec<PhotoId>,
        names: Vec<String>,
    },
    /// Answer to `Faces`: face boxes `[x, y, w, h]` as fractions of the displayed
    /// photo, left to right, and its aspect ratio (width / height).
    Faces {
        id: PhotoId,
        faces: Vec<[f32; 4]>,
        aspect: f32,
    },
    /// Answer to `Auto`.
    AutoSettings {
        id: PhotoId,
        settings: DevelopSettings,
    },
    History {
        id: PhotoId,
        entries: Vec<HistoryItem>,
        snapshots: Vec<SnapshotInfo>,
    },
    Presets(Vec<PresetInfo>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryItem {
    pub id: i64,
    pub label: Option<String>,
    /// RFC 3339, UTC.
    pub created_at: String,
    pub settings: DevelopSettings,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotInfo {
    pub id: i64,
    pub name: String,
    pub created_at: String,
    pub settings: DevelopSettings,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetInfo {
    pub id: i64,
    pub name: String,
    pub settings: DevelopSettings,
    pub groups: SettingGroups,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DevelopInfo {
    pub id: PhotoId,
    pub settings: DevelopSettings,
    /// As-shot white balance expressed as temperature/tint, for the sliders.
    pub as_shot_kelvin: f32,
    pub as_shot_tint: f32,
    /// Displayed (oriented) size of the render.
    pub width: u32,
    pub height: u32,
    /// Displayed size of the original at full resolution (for 100% zoom; from the
    /// catalog, so it can be off by a few pixels from the decoded size).
    pub full_width: u32,
    pub full_height: u32,
    /// The camera profile available for this photo (`ProfileChoice::Camera`), if any.
    pub profile_name: Option<String>,
    /// Profile looks installed for it as (group, name): Adobe Color... (empty without
    /// a camera profile).
    pub looks: Vec<(String, String)>,
    /// The installed lens profile (for lens corrections), if any.
    pub lens_profile: Option<String>,
}

/// URL for a 100% (full-resolution) render of part of a photo: `region` is
/// `(x, y, w, h)` as fractions of the displayed image.
pub fn region_url(id: PhotoId, region: (f64, f64, f64, f64), settings: &DevelopSettings) -> String {
    let (x, y, w, h) = region;
    format!(
        "{}&region={x:.6},{y:.6},{w:.6},{h:.6}",
        render_url(id, 0, Some(settings))
    )
}

/// URL of a region of `id` at full resolution as an editing proxy (fractions of the
/// displayed photo), for 100% zoom on the GPU.
pub fn region_proxy_url(
    id: PhotoId,
    region: (f64, f64, f64, f64),
    lens: bool,
    spots: &[safelight_pipeline::spots::Spot],
) -> String {
    let (x, y, w, h) = region;
    let lens = if lens { "&lens=1" } else { "" };
    let spots = if spots.is_empty() {
        String::new()
    } else {
        format!("&spots={}", settings_query::hex(&encode(&spots)))
    };
    format!("/proxy/{id}/region?r={x:.6},{y:.6},{w:.6},{h:.6}{lens}{spots}")
}

/// Parse the `spots` query parameter of a region proxy URL.
pub fn spots_from_query(q: &str) -> Option<Vec<safelight_pipeline::spots::Spot>> {
    decode(&settings_query::unhex(q)?).ok()
}

/// URL that renders `id` with `settings` at most `width` px wide (`settings: None` =
/// the photo's saved edit). Served as JPEG, never cached.
pub fn render_url(id: PhotoId, width: u32, settings: Option<&DevelopSettings>) -> String {
    match settings {
        Some(s) => {
            let json = settings_query::to_query(s);
            format!("/render/{id}?w={width}&s={json}")
        }
        None => format!("/render/{id}?w={width}"),
    }
}

/// Settings travel in the query string as compact hex of their postcard encoding: no
/// JSON dependency on either side, and safe in URLs without escaping.
mod settings_query {
    use super::DevelopSettings;

    pub fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn unhex(q: &str) -> Option<Vec<u8>> {
        if !q.len().is_multiple_of(2) {
            return None;
        }
        (0..q.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(q.get(i..i + 2)?, 16).ok())
            .collect()
    }

    pub fn to_query(s: &DevelopSettings) -> String {
        hex(&super::encode(s))
    }

    pub fn from_query(q: &str) -> Option<DevelopSettings> {
        super::decode(&unhex(q)?).ok()
    }
}

/// Parse the `s` query parameter of a render URL.
pub fn settings_from_query(q: &str) -> Option<DevelopSettings> {
    settings_query::from_query(q)
}

/// Part of a file uploaded from a browser. Answers to its `PUT`:
/// - 200, with the bytes now held: send more.
/// - 201: that was the end, and the file arrived whole.
/// - 409, with the bytes held: `offset` isn't where it is.
/// - 422: the file arrived different from its hash; send it again.
/// - 404: no such upload (it was idle for long, or the server restarted): start another.
/// - 410: cancelled.
/// - 503, with why: what arrived can't be imported.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadPart<'a> {
    pub job: &'a str,
    /// Which of the files, as the page numbers them.
    pub index: u32,
    /// Where in the file this goes. 0 begins it (again).
    pub offset: u64,
    pub name: &'a str,
    pub size: u64,
    /// The file's modification time, ms since the epoch (0: unknown).
    pub modified_ms: i64,
    /// With the last part: BLAKE3 of the whole file.
    pub hash: Option<[u8; 32]>,
}

impl UploadPart<'_> {
    pub fn url(&self) -> String {
        let mut url = format!(
            "/upload/{}/{}?offset={}&size={}&modified={}&name={}",
            self.job,
            self.index,
            self.offset,
            self.size,
            self.modified_ms,
            query_value(self.name)
        );
        if let Some(hash) = self.hash {
            url.push_str("&hash=");
            url.extend(hash.iter().map(|b| format!("{b:02x}")));
        }
        url
    }
}

/// Bytes per upload request.
pub const UPLOAD_CHUNK: u64 = 8 << 20;

/// Answer to `LookInto`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FolderLook {
    pub files: Vec<SeenFile>,
    /// `(path, why)` for those that couldn't be read.
    pub failed: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeenFile {
    /// Below the folder looked into, `/`-separated.
    pub path: String,
    pub size: u64,
    /// Not in the library yet (or not twice, for copies in the folder).
    pub new: bool,
}

/// A small picture of `path`, a photo in `folder` (from [`Request::LookInto`]).
pub fn source_picture_url(folder: &str, path: &str, agent: Option<i64>) -> String {
    let mut url = format!(
        "/source-picture?folder={}&path={}",
        query_value(folder),
        query_value(path)
    );
    if let Some(agent) = agent {
        url.push_str(&format!("&agent={agent}"));
    }
    url
}

/// `text` as it goes into a URL's query.
fn query_value(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sidebar {
    pub total: u64,
    pub picks: u64,
    pub rejects: u64,
    /// Library root folders (import destinations).
    pub roots: Vec<String>,
    pub folders: Vec<FolderInfo>,
    pub collections: Vec<CollectionInfo>,
    pub keywords: Vec<KeywordInfo>,
    /// Folders left out of the library.
    pub excluded: Vec<String>,
}

/// One signed-in device of an account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceSession {
    /// Names it in `SignOutSession`.
    pub key: String,
    pub user_agent: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
    pub last_seen_at: i64,
    /// The device asking.
    pub current: bool,
}

impl Request {
    /// Whether a view-only account may make this request: looking, and managing its
    /// own sign-ins.
    pub fn allowed_to_viewers(&self) -> bool {
        matches!(
            self,
            Request::Hello { .. }
                | Request::Grid { .. }
                | Request::Photo { .. }
                | Request::Sidebar
                | Request::GetDevelop { .. }
                | Request::GetHistory { .. }
                | Request::Presets
                | Request::Sessions
                | Request::Agents
                | Request::SignOutSession { .. }
                | Request::SignOutOthers
        )
    }
}

/// Pushed to every connected client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    /// These photos changed (rating, flag, label, previews...). Patch them in place.
    PhotosChanged(Vec<GridItem>),
    /// Library structure changed (scan, keywords, collections): refresh views.
    LibraryChanged,
    ScanProgress {
        root: String,
        done: u64,
        total: u64,
    },
    ScanFinished {
        added: u64,
        updated: u64,
        moved: u64,
        missing: u64,
        failed: u64,
    },
    ImportProgress {
        done: u64,
        total: u64,
    },
    ImportFinished {
        imported: u64,
        converted: u64,
        already_in_library: u64,
        failed: u64,
        error: Option<String>,
    },
    PresetsChanged(Vec<PresetInfo>),
    /// Long-running work (denoise, merges) under way, or `None` when it's over.
    Work(Option<WorkProgress>),
    /// A computer was paired, unpaired, connected or disconnected.
    AgentsChanged,
}

/// How far along long-running work is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkProgress {
    /// What's being done, e.g. "Denoising IMG_7291.CR3 (1 of 2)".
    pub label: String,
    /// 0–1, or `None` when there's no telling.
    pub fraction: Option<f32>,
    /// Estimated seconds left, once there's enough to go on.
    pub remaining_s: Option<u32>,
    /// Whether `CancelWork` stops it.
    pub cancellable: bool,
}

pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    postcard::to_allocvec(msg).expect("protocol types always serialize")
}

pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, postcard::Error> {
    postcard::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use safelight_core::{RatingFilter, SortOrder};

    #[test]
    fn render_urls_round_trip_settings() {
        let s = DevelopSettings {
            exposure: 0.7,
            white_balance: WhiteBalance::Temperature {
                kelvin: 5200.0,
                tint: 8.0,
            },
            ..Default::default()
        };
        let url = render_url(59, 1280, Some(&s));
        let q = url.split("s=").nth(1).unwrap();
        assert!(q.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(settings_from_query(q), Some(s));
        assert_eq!(settings_from_query("zz"), None);
        assert_eq!(render_url(59, 1280, None), "/render/59?w=1280");
    }

    #[test]
    fn round_trip() {
        let msg = ClientMessage {
            id: 7,
            request: Request::Grid {
                filter: PhotoFilter {
                    rating: Some(RatingFilter::AtLeast(3)),
                    captured_from: chrono::NaiveDate::from_ymd_opt(2025, 12, 25)
                        .unwrap()
                        .and_hms_opt(0, 0, 0),
                    text: Some("christmas".into()),
                    sort: SortOrder::CaptureTimeDesc,
                    ..Default::default()
                },
            },
        };
        let bytes = encode(&msg);
        assert_eq!(decode::<ClientMessage>(&bytes).unwrap(), msg);

        let item = GridItem {
            id: 1215,
            width: 5184,
            height: 3456,
            rating: 4,
            flag: Flag::Pick,
            color_label: None,
            capture_time: None,
            preview_rev: 1,
            edited: false,
            duration: None,
        };
        let msg = ServerMessage::Response {
            id: 7,
            body: Ok(Response::Grid {
                items: vec![item; 1000],
            }),
        };
        let bytes = encode(&msg);
        assert!(
            bytes.len() < 20 * 1000,
            "grid items should be compact, got {} bytes",
            bytes.len()
        );
        assert_eq!(decode::<ServerMessage>(&bytes).unwrap(), msg);
    }
}
