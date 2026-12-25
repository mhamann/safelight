//! Between the server and paired computers running `safelight agent`.
//!
//! The agent always dials out (so it works behind NAT), over WebSockets:
//! - `/agent/pair`: an unpaired agent says who it is and gets a short code to show; once
//!   someone signed in to Safelight enters that code, the agent gets its token.
//! - `/agent/ws` (`Authorization: Bearer <token>`): the control channel. The agent
//!   introduces itself ([`AgentUp::Hello`]); the server then makes [`AgentCall`]s,
//!   each answered by an [`AgentUp::Reply`] with the same id.
//!
//! Frames are `postcard`, like the app's own socket. Agent and server should run the
//! same Safelight release; [`AGENT_PROTOCOL`] mismatches are refused with a message.

use serde::{Deserialize, Serialize};

pub use safelight_core::DirListing;

/// Bump on any incompatible change below.
pub const AGENT_PROTOCOL: u32 = 1;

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentCall {
    /// List a folder (or, with `None`, the starting points: cards and other volumes,
    /// then shared folders). Answered with `Directory`.
    Browse { path: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentReply {
    Directory(DirListing),
}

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
