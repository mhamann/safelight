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
use serde::{Deserialize, Serialize};

/// Bump on any incompatible change to the types below.
pub const PROTOCOL_VERSION: u32 = 1;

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
    /// Rescan every root in the background; progress arrives as events.
    Rescan,
}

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
    },
    Grid {
        items: Vec<GridItem>,
    },
    Photo(Box<PhotoDetail>),
    Sidebar(Sidebar),
    Changed {
        count: u64,
    },
    ScanStarted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sidebar {
    pub total: u64,
    pub picks: u64,
    pub rejects: u64,
    pub folders: Vec<FolderInfo>,
    pub collections: Vec<CollectionInfo>,
    pub keywords: Vec<KeywordInfo>,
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
