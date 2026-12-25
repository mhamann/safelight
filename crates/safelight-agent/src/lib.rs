//! `safelight agent`: connects this computer to a Safelight server, so the photos on
//! it (memory cards, external drives, shared folders) can be browsed and imported
//! from anywhere the app runs, a phone included.
//!
//! The agent dials out (it works behind NAT and firewalls) and keeps one WebSocket open,
//! reconnecting with backoff. The server can only list removable volumes and folders
//! shared here (`safelight agent share`), never the rest of the disk. See
//! `safelight_protocol::agent` for the messages, and [`connect`] for how the server is
//! reached (directly, or through a Tailscale node of the agent's own).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use safelight_catalog::browse::{Places, browse, canonical};
use safelight_protocol::agent::{
    AGENT_PROTOCOL, AgentCall, AgentDown, AgentHello, AgentReply, AgentUp, CHUNK, PairReply,
    PairRequest, UploadDown, UploadUp,
};
use safelight_protocol::{decode, encode};
use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite::Message;

pub mod connect;
mod watch;
pub use connect::Tailnet;

/// What pairing leaves behind: where the server is and how to prove who we are.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// As given to `pair`, e.g. `https://studio.tail1234.ts.net:8443`.
    pub server: String,
    /// Secret. Lets this computer act for the account that paired it.
    pub token: String,
    pub agent_id: i64,
    pub name: String,
    /// Folders the server may list (removable volumes always may be).
    #[serde(default)]
    pub shared: Vec<PathBuf>,
    /// Reach the server through a Tailscale node of the agent's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailnet: Option<Tailnet>,
    /// Let the server write XMP sidecars beside photos in shared folders. Otherwise
    /// it can only read here.
    #[serde(default)]
    pub write_xmp: bool,
}

/// Where the agent keeps its settings when it's a Windows service (only administrators
/// can open it). `None` elsewhere.
pub fn service_config_dir() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    Some(PathBuf::from(std::env::var_os("ProgramData")?).join("Safelight"))
}

/// The agent's settings on this computer: the Windows service's if that's installed,
/// else this user's.
pub fn default_config_path() -> anyhow::Result<PathBuf> {
    match service_config_dir().filter(|d| d.is_dir()) {
        Some(dir) => Ok(dir.join("agent.json")),
        None => user_config_path(),
    }
}

/// `~/Library/Application Support/app.safelight.Safelight/agent.json`,
/// `%APPDATA%\safelight\Safelight\config\agent.json`, `~/.config/safelight/agent.json`.
pub fn user_config_path() -> anyhow::Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("app", "safelight", "Safelight")
        .context("no home folder to keep the agent's settings in")?;
    Ok(dirs.config_dir().join("agent.json"))
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!(
                    "{} not found: pair this computer first (`safelight agent pair <server>`)",
                    path.display()
                )
            } else {
                let hint = if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied {
                    " (the agent runs as a Windows service: use an administrator terminal)"
                } else {
                    ""
                };
                anyhow::Error::new(e).context(format!("reading {}{hint}", path.display()))
            }
        })?;
        serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))
    }

    /// Write atomically, readable only by this user (it holds the token).
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Share a folder (canonical, deduplicated). Returns false if it already was.
    pub fn share(&mut self, folder: &Path) -> anyhow::Result<bool> {
        let folder = canonical(folder).with_context(|| format!("{}", folder.display()))?;
        if !folder.is_dir() {
            bail!("{} is not a folder", folder.display());
        }
        if self.shared.contains(&folder) {
            return Ok(false);
        }
        self.shared.push(folder);
        Ok(true)
    }

    pub fn unshare(&mut self, folder: &Path) -> bool {
        let folder = canonical(folder).unwrap_or_else(|_| folder.to_path_buf());
        let before = self.shared.len();
        self.shared.retain(|f| *f != folder);
        self.shared.len() != before
    }

    fn places(&self) -> Places {
        Places {
            shared: self.shared.clone(),
            restricted: true,
            ..Default::default()
        }
    }
}

/// This computer's name, to show in Safelight.
pub fn default_name() -> String {
    let from_command = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let name = if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else if cfg!(target_os = "macos") {
        from_command("scutil", &["--get", "ComputerName"])
    } else {
        from_command("hostname", &[])
    };
    name.unwrap_or_else(|| "Computer".into())
}

pub fn platform() -> String {
    std::env::consts::OS.into()
}

/// `https://host:8443` (or `http://`, `wss://`, or a bare host meaning https) →
/// `wss://host:8443/agent/<path>`.
pub fn socket_url(server: &str, path: &str) -> anyhow::Result<String> {
    let server = server.trim().trim_end_matches('/');
    let (scheme, rest) = match server.split_once("://") {
        Some(("https" | "wss", rest)) => ("wss", rest),
        Some(("http" | "ws", rest)) => ("ws", rest),
        Some((other, _)) => bail!("{other}:// isn't a Safelight server address"),
        None => ("wss", server),
    };
    if rest.is_empty() {
        bail!("no server address");
    }
    Ok(format!("{scheme}://{rest}/agent/{path}"))
}

fn tls_ready() {
    // ring rather than aws-lc-rs, which needs cmake and nasm to build for Windows. (Its
    // provider is deprecated only for lacking post-quantum key exchange; the agent's
    // traffic also rides inside Tailscale's WireGuard tunnel.) Installing twice is
    // harmless.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Pair with `server`: `show_code` gets the code to enter in Safelight (and how many
/// seconds it's good for); returns once someone has. With `tailnet`, the agent first
/// joins the tailnet itself (with the auth key, if given) and reaches the server that
/// way from then on.
pub async fn pair(
    server: &str,
    name: &str,
    tailnet: Option<(Tailnet, Option<String>)>,
    mut show_code: impl FnMut(&str, u32),
) -> anyhow::Result<Config> {
    tls_ready();
    let url = socket_url(server, "pair")?;
    let tailnet = match tailnet {
        Some((t, key)) => {
            connect::join(&t, key).await?;
            Some(t)
        }
        None => None,
    };
    let mut ws = connect::open(&url, None, tailnet.as_ref())
        .await
        .with_context(|| format!("connecting to {url}"))?;
    let hello = PairRequest {
        protocol: AGENT_PROTOCOL,
        name: name.to_owned(),
        platform: platform(),
        version: env!("CARGO_PKG_VERSION").into(),
    };
    ws.send(Message::Binary(encode(&hello).into())).await?;
    while let Some(msg) = ws.next().await {
        let Message::Binary(bytes) = msg? else {
            continue;
        };
        match decode::<PairReply>(&bytes)? {
            PairReply::Code { code, expires_s } => show_code(&code, expires_s),
            PairReply::Paired {
                agent_id,
                name,
                token,
            } => {
                let _ = ws.close(None).await;
                return Ok(Config {
                    server: server.trim().trim_end_matches('/').to_owned(),
                    token,
                    agent_id,
                    name,
                    shared: Vec::new(),
                    tailnet,
                    write_xmp: false,
                });
            }
            PairReply::Refused(why) => bail!("{why}"),
        }
    }
    bail!("the server hung up before pairing finished")
}

/// How a connection ended.
#[derive(Debug)]
pub enum Ended {
    /// Lost (network, server restart): try again.
    Lost(anyhow::Error),
    /// The server won't have us (unpaired, different release): don't retry.
    Refused(String),
}

/// Connect once and serve the server's calls until the connection ends. `config_path`
/// is re-read for each call, so newly shared folders apply at once.
pub async fn serve_once(config_path: &Path, on_welcome: impl FnOnce(&str)) -> Ended {
    match serve_inner(config_path, on_welcome).await {
        Ok(ended) => ended,
        Err(e) => Ended::Lost(e),
    }
}

async fn serve_inner(config_path: &Path, on_welcome: impl FnOnce(&str)) -> anyhow::Result<Ended> {
    tls_ready();
    let config = Config::load(config_path)?;
    let url = socket_url(&config.server, "ws")?;
    let ws = match connect::open(&url, Some(&config.token), config.tailnet.as_ref()).await {
        Ok(ws) => ws,
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status() == 401 => {
            return Ok(Ended::Refused(
                "the server doesn't know this computer (was it removed?); pair it again".into(),
            ));
        }
        Err(e) => return Err(anyhow::Error::new(e).context(format!("connecting to {url}"))),
    };
    let (mut sink, mut stream) = ws.split();
    let hello = AgentHello {
        protocol: AGENT_PROTOCOL,
        version: env!("CARGO_PKG_VERSION").into(),
        platform: platform(),
        shared: config
            .shared
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
    };
    sink.send(Message::Binary(encode(&AgentUp::Hello(hello)).into()))
        .await?;

    // Calls run concurrently (a slow folder listing doesn't hold up the next call); one
    // task owns the write half.
    let (out, mut out_rx) = tokio::sync::mpsc::channel::<Message>(64);
    let writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if sink.send(m).await.is_err() {
                break;
            }
        }
    });
    let mut on_welcome = Some(on_welcome);
    // Calls in flight end with the connection (an upload must not keep going on its
    // own socket while the server, having lost us, asks again on a new one).
    let mut calls = tokio::task::JoinSet::new();
    // Folders kept in the library, watched for changes while connected.
    let watched = watch::Roots::default();
    let (changed_tx, mut changed) = tokio::sync::mpsc::channel::<String>(16);
    watch::spawn(watched.clone(), changed_tx);
    let ended = loop {
        // The server pings every 20 s; silence for longer means the link is gone.
        let next = tokio::select! {
            next = tokio::time::timeout(Duration::from_secs(60), stream.next()) => next,
            Some(root) = changed.recv() => {
                let frame = encode(&AgentUp::Changed { root });
                let _ = out.send(Message::Binary(frame.into())).await;
                continue;
            }
        };
        let msg = match next {
            Ok(Some(Ok(m))) => m,
            Ok(Some(Err(e))) => break Ended::Lost(e.into()),
            Ok(None) => break Ended::Lost(anyhow::anyhow!("the server closed the connection")),
            Err(_) => break Ended::Lost(anyhow::anyhow!("no word from the server for a minute")),
        };
        let bytes = match msg {
            Message::Binary(b) => b,
            Message::Ping(p) => {
                let _ = out.send(Message::Pong(p)).await;
                continue;
            }
            Message::Close(_) => {
                break Ended::Lost(anyhow::anyhow!("the server closed the connection"));
            }
            _ => continue,
        };
        match decode::<AgentDown>(&bytes) {
            Ok(AgentDown::Welcome { name, .. }) => {
                if let Some(f) = on_welcome.take() {
                    f(&name);
                }
            }
            Ok(AgentDown::Refused(why)) => break Ended::Refused(why),
            Ok(AgentDown::Call {
                id,
                call: AgentCall::Watch { roots },
            }) => {
                watched.set(roots);
                let frame = encode(&AgentUp::Reply {
                    id,
                    body: Ok(AgentReply::Watching),
                });
                let _ = out.send(Message::Binary(frame.into())).await;
            }
            Ok(AgentDown::Call { id, call }) => {
                let (out, path) = (out.clone(), config_path.to_path_buf());
                // (Reap finished ones as we go.)
                while calls.try_join_next().is_some() {}
                calls.spawn(async move {
                    let body = answer(&path, id, call, &out).await;
                    let frame = encode(&AgentUp::Reply { id, body });
                    let _ = out.send(Message::Binary(frame.into())).await;
                });
            }
            Err(e) => tracing::warn!("undecodable message from the server: {e}"),
        }
    };
    calls.abort_all();
    drop(out);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    Ok(ended)
}

async fn answer(
    config_path: &Path,
    id: u32,
    call: AgentCall,
    out: &tokio::sync::mpsc::Sender<Message>,
) -> Result<AgentReply, String> {
    let config = Config::load(config_path).map_err(|e| e.to_string())?;
    let places = config.places();
    match call {
        AgentCall::Browse { path } => {
            tokio::task::spawn_blocking(move || browse(path.as_deref(), &places))
                .await
                .map_err(|e| e.to_string())?
                .map(AgentReply::Directory)
        }
        AgentCall::Survey { path } => {
            let folder = canonical(Path::new(&path)).map_err(|e| format!("{path}: {e}"))?;
            if !places.permits(&folder) {
                return Err(format!("{} isn't shared", folder.display()));
            }
            let out = out.clone();
            tokio::task::spawn_blocking(move || {
                // At most a few reports a second (dropped if the link is busy).
                let last = std::sync::Mutex::new(std::time::Instant::now());
                let progress = |done: u64, total: u64| {
                    let mut last = last
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if done == total || last.elapsed() >= Duration::from_millis(250) {
                        *last = std::time::Instant::now();
                        let frame = encode(&AgentUp::Progress { id, done, total });
                        let _ = out.try_send(Message::Binary(frame.into()));
                    }
                };
                safelight_catalog::survey(&folder, &|p| places.permits(p), &progress)
            })
            .await
            .map_err(|e| e.to_string())?
            .map(|s| AgentReply::Survey {
                files: s.files,
                failed: s.failed,
            })
            .map_err(|e| e.to_string())
        }
        AgentCall::Picture { path } => {
            let file = shared_folder(&places, &path)?;
            tokio::task::spawn_blocking(move || {
                AgentReply::Picture(safelight_catalog::small_picture(&file))
            })
            .await
            .map_err(|e| e.to_string())
        }
        AgentCall::WriteSidecars { files } => {
            if !config.write_xmp {
                return Err(
                    "it doesn't let Safelight write XMP sidecars (allow that there with `safelight agent allow-xmp`)"
                        .into(),
                );
            }
            tokio::task::spawn_blocking(move || {
                AgentReply::SidecarsWritten(
                    files
                        .iter()
                        .map(|(path, content)| write_sidecar(&places, path, content))
                        .collect(),
                )
            })
            .await
            .map_err(|e| e.to_string())
        }
        // (Handled as it arrives, in the connection loop.)
        AgentCall::Watch { .. } => Ok(AgentReply::Watching),
        AgentCall::Send { job, folder, files } => send_files(&config, &job, &folder, files)
            .await
            .map_err(|e| format!("{e:#}")),
        AgentCall::ListRoot(kept) => {
            let root = shared_folder(&places, &kept.path)?;
            tokio::task::spawn_blocking(move || {
                safelight_catalog::list_files(&root, &kept.excluded)
                    .map(|(files, problems)| AgentReply::Listed { files, problems })
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| e.to_string())?
        }
        AgentCall::ReadFiles {
            root,
            files,
            preview_edges,
            jpeg_quality,
            raw_previews,
        } => {
            let root = shared_folder(&places, &root)?;
            let opts = safelight_catalog::ScanOptions {
                preview_edges,
                jpeg_quality,
                force: false,
                raw_previews: raw_previews.parse().unwrap_or_default(),
            };
            tokio::task::spawn_blocking(move || {
                use rayon::prelude::*;
                let none = std::collections::HashSet::new();
                let readings = files
                    .par_iter()
                    .map(|(file, expect)| {
                        // Links may not lead out of what's shared.
                        let real = canonical(&safelight_catalog::listed_path(&root, file))
                            .map_err(|e| format!("{}: {e}", file.name))?;
                        if !places.permits(&real) {
                            return Err("links outside the shared folders".to_owned());
                        }
                        safelight_catalog::read_file(&root, file, *expect, &none, &opts)
                    })
                    .collect();
                AgentReply::Readings(readings)
            })
            .await
            .map_err(|e| e.to_string())
        }
    }
}

/// Write the sidecar beside the photo at `path`, which must be a photo or video in a
/// shared folder.
fn write_sidecar(
    places: &Places,
    path: &str,
    content: &safelight_protocol::agent::Organizing,
) -> Result<(), String> {
    let given = Path::new(path);
    let kind = given
        .extension()
        .and_then(|x| x.to_str())
        .and_then(safelight_catalog::core::MediaKind::from_extension);
    let (Some(_), Some(dir), Some(name)) = (kind, given.parent(), given.file_name()) else {
        return Err(format!("{path} isn't a photo"));
    };
    // The folder it's written in, links resolved, is what has to be shared.
    let dir = shared_folder(places, &dir.display().to_string())?;
    let file = dir.join(name);
    if !file.is_file() {
        return Err(format!("{path} isn't there"));
    }
    safelight_catalog::xmp::write_beside(&file, content)
        .map(|_| ())
        .map_err(|e| format!("{path}: {e}"))
}

/// `folder` (canonical), if the server may read it.
fn shared_folder(places: &Places, folder: &str) -> Result<PathBuf, String> {
    let path = canonical(Path::new(folder)).map_err(|e| format!("{folder}: {e}"))?;
    if !places.permits(&path) {
        return Err(format!("{} isn't shared", path.display()));
    }
    Ok(path)
}

/// Upload `files` (below `folder`) for import `job` on `/agent/upload`.
async fn send_files(
    config: &Config,
    job: &str,
    folder: &str,
    files: Vec<String>,
) -> anyhow::Result<AgentReply> {
    use tokio::io::AsyncReadExt;
    let places = config.places();
    let folder = canonical(Path::new(folder)).with_context(|| folder.to_owned())?;
    if !places.permits(&folder) {
        bail!("{} isn't shared", folder.display());
    }
    let url = socket_url(&config.server, "upload")?;
    let mut ws = connect::open(&url, Some(&config.token), config.tailnet.as_ref())
        .await
        .with_context(|| format!("connecting to {url}"))?;
    let send = |up: &UploadUp| Message::Binary(encode(up).into());
    ws.send(send(&UploadUp::Begin {
        job: job.to_owned(),
    }))
    .await?;
    async fn next_down<S>(ws: &mut S) -> anyhow::Result<UploadDown>
    where
        S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
            + Unpin,
    {
        loop {
            match tokio::time::timeout(Duration::from_secs(300), ws.next()).await {
                Err(_) => bail!("the server stopped answering"),
                Ok(None) => bail!("the server closed the upload"),
                Ok(Some(m)) => {
                    if let Message::Binary(b) = m? {
                        return Ok(decode::<UploadDown>(&b)?);
                    }
                }
            }
        }
    }
    let (mut stored, mut failed) = (0u64, Vec::new());
    for rel in files {
        let path = rel.split('/').fold(folder.clone(), |p, part| p.join(part));
        let real = match canonical(&path) {
            Ok(r) if places.permits(&r) => r,
            Ok(_) => {
                failed.push((rel, "not in a shared folder".to_owned()));
                continue;
            }
            Err(e) => {
                failed.push((rel, e.to_string()));
                continue;
            }
        };
        let mut file = match tokio::fs::File::open(&real).await {
            Ok(f) => f,
            Err(e) => {
                failed.push((rel, e.to_string()));
                continue;
            }
        };
        let size = file.metadata().await?.len();
        ws.send(send(&UploadUp::File {
            rel_path: rel.clone(),
            size,
        }))
        .await?;
        let offset = match next_down(&mut ws).await? {
            UploadDown::Have => {
                stored += 1;
                continue;
            }
            UploadDown::Resume { offset } => offset,
            UploadDown::Failed(why) => {
                failed.push((rel, why));
                continue;
            }
            UploadDown::Stop(why) => bail!("{why}"),
            UploadDown::Stored => bail!("the server answered out of turn"),
        };
        // (What was sent before counts in the hash too.)
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; CHUNK];
        let mut before = offset;
        while before > 0 {
            let want = (before as usize).min(CHUNK);
            file.read_exact(&mut buf[..want]).await?;
            hasher.update(&buf[..want]);
            before -= want as u64;
        }
        let mut left = size.saturating_sub(offset);
        while left > 0 {
            let want = (left as usize).min(CHUNK);
            let n = file.read(&mut buf[..want]).await?;
            if n == 0 {
                bail!("{rel} got shorter while it was being sent");
            }
            hasher.update(&buf[..n]);
            ws.send(send(&UploadUp::Chunk(buf[..n].to_vec()))).await?;
            left -= n as u64;
        }
        ws.send(send(&UploadUp::Hash(*hasher.finalize().as_bytes())))
            .await?;
        match next_down(&mut ws).await? {
            UploadDown::Stored => stored += 1,
            UploadDown::Failed(why) => failed.push((rel, why)),
            UploadDown::Stop(why) => bail!("{why}"),
            _ => bail!("the server answered out of turn"),
        }
    }
    ws.send(send(&UploadUp::Done)).await?;
    let _ = ws.close(None).await;
    Ok(AgentReply::Sent { stored, failed })
}

/// Stay connected: [`serve_once`] again after each loss, backing off up to a minute.
/// Returns only when the server refuses this agent.
pub async fn run(config_path: &Path) -> anyhow::Result<()> {
    let mut delay = Duration::from_secs(1);
    loop {
        let started = std::time::Instant::now();
        let name = Config::load(config_path)?.server;
        match serve_once(config_path, |as_name| {
            tracing::info!("connected to {name} as {as_name:?}");
        })
        .await
        {
            Ended::Refused(why) => bail!("{why}"),
            Ended::Lost(e) => {
                // A connection that lasted a while starts the backoff over.
                if started.elapsed() > Duration::from_secs(60) {
                    delay = Duration::from_secs(1);
                }
                tracing::warn!("{e:#}; reconnecting in {}s", delay.as_secs());
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(60));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_addresses_become_socket_urls() {
        let url = |s| socket_url(s, "ws").unwrap();
        assert_eq!(
            url("https://a.ts.net:8443/"),
            "wss://a.ts.net:8443/agent/ws"
        );
        assert_eq!(url("http://10.0.0.2:7420"), "ws://10.0.0.2:7420/agent/ws");
        assert_eq!(url("a.ts.net"), "wss://a.ts.net/agent/ws");
        assert!(socket_url("ftp://x", "ws").is_err());
    }

    #[test]
    fn config_round_trips_and_shares_folders_once() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sub/agent.json");
        let mut config = Config {
            server: "https://x".into(),
            token: "t".into(),
            agent_id: 3,
            name: "PC".into(),
            shared: vec![],
            tailnet: None,
            write_xmp: false,
        };
        assert!(config.share(tmp.path()).unwrap());
        assert!(!config.share(tmp.path()).unwrap());
        assert!(config.share(&tmp.path().join("nope")).is_err());
        config.save(&path).unwrap();
        let back = Config::load(&path).unwrap();
        assert_eq!(back, config);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let mut back = back;
        assert!(back.unshare(tmp.path()));
        assert!(back.shared.is_empty());
    }

    #[test]
    fn sidecars_are_only_written_beside_shared_photos() {
        let tmp = tempfile::tempdir().unwrap();
        let (shared, private) = (tmp.path().join("shared"), tmp.path().join("private"));
        for d in [&shared, &private] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("a.jpg"), b"x").unwrap();
            std::fs::write(d.join("notes.txt"), b"x").unwrap();
        }
        let places = Places {
            shared: vec![shared.clone()],
            restricted: true,
            ..Default::default()
        };
        let content = safelight_protocol::agent::Organizing {
            rating: 4,
            ..Default::default()
        };
        let write = |p: PathBuf| write_sidecar(&places, &p.display().to_string(), &content);
        write(shared.join("a.jpg")).unwrap();
        let xml = std::fs::read_to_string(shared.join("a.xmp")).unwrap();
        assert!(xml.contains("xmp:Rating=\"4\""), "{xml}");
        assert!(write(shared.join("notes.txt")).is_err());
        assert!(write(shared.join("gone.jpg")).is_err());
        assert!(write(private.join("a.jpg")).is_err());
        assert!(write(shared.join("../private/a.jpg")).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&private, shared.join("link")).unwrap();
            assert!(write(shared.join("link/a.jpg")).is_err());
        }
        assert!(!private.join("a.xmp").exists());
    }
}
