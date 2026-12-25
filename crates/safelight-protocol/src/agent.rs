//! Between the server and paired computers running `safelight agent`.
//!
//! The agent always dials out (so it works behind NAT), over WebSockets:
//! - `/agent/pair`: an unpaired agent says who it is and gets a short code to show; once
//!   someone signed in to Safelight enters that code, the agent gets its token.
//! - `/agent/ws` (`Authorization: Bearer <token>`): the control channel. The agent
//!   introduces itself ([`AgentUp::Hello`]); the server then makes [`AgentCall`]s,
//!   each answered by an [`AgentUp::Reply`] with the same id (long ones report
//!   [`AgentUp::Progress`] meanwhile).
//! - `/agent/upload` (same token): files for an import, one socket per transfer so the
//!   control channel stays responsive. See [`UploadUp`].
//!
//! Frames are `postcard`, like the app's own socket. Agent and server should run the
//! same Safelight release; [`AGENT_PROTOCOL`] mismatches are refused with a message.

use serde::{Deserialize, Serialize};

pub use safelight_core::{DirListing, FileReading, ListedFile, Organizing, SourceFile};

/// Bump on any incompatible change below.
pub const AGENT_PROTOCOL: u32 = 7;

/// First frame on `/agent/pair`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairRequest {
    pub protocol: u32,
    /// What to call this computer (its host name unless chosen).
    pub name: String,
    pub platform: String,
    pub version: String,
}

/// The server's frames on `/agent/pair`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PairReply {
    /// Show `code`; someone enters it in Safelight (Devices → Add a computer) within
    /// `expires_s` seconds.
    Code {
        code: String,
        expires_s: u32,
    },
    /// Paired. Keep `token` secret: it lets this computer act for the account that
    /// paired it.
    Paired {
        agent_id: i64,
        name: String,
        token: String,
    },
    Refused(String),
}

/// Agent → server on `/agent/ws`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentUp {
    Hello(AgentHello),
    Reply {
        id: u32,
        body: Result<AgentReply, String>,
    },
    /// How far along call `id` is.
    Progress {
        id: u32,
        done: u64,
        total: u64,
    },
    /// Files changed in `root` (one of those given in `Watch`) and have settled.
    Changed {
        root: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentHello {
    pub protocol: u32,
    pub version: String,
    pub platform: String,
    /// Folders the owner shared (besides removable volumes, always offered).
    pub shared: Vec<String>,
}

/// Server → agent on `/agent/ws`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentDown {
    Welcome {
        agent_id: i64,
        name: String,
    },
    Call {
        id: u32,
        call: AgentCall,
    },
    /// The server won't talk to this agent (unpaired, or a different release).
    Refused(String),
}

/// A folder on the agent's computer kept in the library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptRoot {
    pub path: String,
    /// Folders left out, relative to `path` and `/`-separated (`""`: all of it).
    pub excluded: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentCall {
    /// List a folder (or, with `None`, the starting points: cards and other volumes,
    /// then shared folders). Answered with `Directory`.
    Browse { path: Option<String> },
    /// Every photo and video in `path` (and below), looked at from the start of each,
    /// reporting progress by file. Answered with `Survey`.
    Survey { path: String },
    /// A small picture of the photo at `path`. Answered with `Picture`.
    Picture { path: String },
    /// Upload `files` (paths below `folder`, from a survey) on `/agent/upload` for
    /// import `job`. Answered with `Sent` once all were offered.
    Send {
        job: String,
        folder: String,
        files: Vec<String>,
    },
    /// Watch these folders kept in the library (replacing any watched before) and say
    /// `Changed` when files change in one. Answered with `Watching`.
    Watch { roots: Vec<KeptRoot> },
    /// Write these photos' ratings, labels, keywords, titles and captions into the XMP
    /// sidecars beside them (refused unless the computer's owner allowed it). Answered
    /// with `SidecarsWritten`, in the same order.
    WriteSidecars { files: Vec<(String, Organizing)> },
    /// Every photo and video in a folder kept in the library where it is. Answered
    /// with `Listed`.
    ListRoot(KeptRoot),
    /// Read these files below `root` for the catalog: hash, and unless the hash is the
    /// one given, metadata, previews (at `preview_edges`) and the XMP sidecar.
    /// Answered with `Readings`, in the same order.
    ReadFiles {
        root: String,
        files: Vec<(ListedFile, Option<[u8; 32]>)>,
        preview_edges: Vec<u32>,
        jpeg_quality: u8,
        /// `embedded`, `when-small` or `always`.
        raw_previews: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentReply {
    Directory(DirListing),
    Survey {
        files: Vec<SourceFile>,
        /// `(path below the folder, why)`.
        failed: Vec<(String, String)>,
    },
    /// A JPEG (`None`: no picture of it to be had quickly).
    Picture(Option<Vec<u8>>),
    Sent {
        /// Files now on the server (including ones it already had from an earlier try).
        stored: u64,
        failed: Vec<(String, String)>,
    },
    Listed {
        files: Vec<ListedFile>,
        /// `(path, why)` for what couldn't be looked at.
        problems: Vec<(String, String)>,
    },
    Readings(Vec<Result<(FileReading, Vec<String>), String>>),
    Watching,
    SidecarsWritten(Vec<Result<(), String>>),
}

/// Agent → server on `/agent/upload`: `Begin`, then per file `File` and (after the
/// server's `Resume`) its bytes from that offset as `Chunk`s and the whole file's `Hash`;
/// `Done` at the end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum UploadUp {
    Begin {
        job: String,
    },
    /// The next file (its size now).
    File {
        rel_path: String,
        size: u64,
    },
    Chunk(Vec<u8>),
    /// BLAKE3 of the file just sent, all of it.
    Hash([u8; 32]),
    Done,
}

/// Server → agent on `/agent/upload`, answering each `File`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum UploadDown {
    /// Already here (from an earlier try): skip it.
    Have,
    /// Send from byte `offset` (non-zero when an earlier try got partway).
    Resume { offset: u64 },
    /// Received and verified.
    Stored,
    /// Not taken (e.g. the content didn't match its hash); go on with the next.
    Failed(String),
    /// The import was cancelled or is gone: stop sending.
    Stop(String),
}

/// Bytes per `Chunk`.
pub const CHUNK: usize = 1 << 20;

/// A paired computer, as the app shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub id: i64,
    pub name: String,
    pub platform: Option<String>,
    pub version: Option<String>,
    pub online: bool,
    /// Unix seconds; `None`: never connected.
    pub last_seen_at: Option<i64>,
    /// Folders it shares (while online).
    pub shared: Vec<String>,
}

/// Pairing codes are typed by hand: uppercase, no look-alikes, dashes optional.
pub fn normalize_code(code: &str) -> String {
    code.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_compare_however_they_are_typed() {
        assert_eq!(normalize_code("k7qm-x4pd"), normalize_code("K7QM X4PD"));
        assert_eq!(normalize_code(" k7qm-x4pd "), "K7QMX4PD");
    }

    #[test]
    fn frames_round_trip() {
        let up = AgentUp::Reply {
            id: 3,
            body: Ok(AgentReply::Directory(DirListing {
                path: Some("E:\\DCIM".into()),
                parent: None,
                entries: vec![],
                photo_count: 2,
            })),
        };
        assert_eq!(crate::decode::<AgentUp>(&crate::encode(&up)).unwrap(), up);
    }
}
