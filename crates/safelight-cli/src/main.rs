//! `safelight`: command-line access to a Safelight catalog. Until the server and web UI
//! exist, this is the way to drive the catalog; afterwards it stays useful for scripting.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
mod mcp;
mod service;
#[cfg(windows)]
mod win_service;

use clap::{Args, Parser, Subcommand, ValueEnum};
use indicatif::{ProgressBar, ProgressStyle};
use safelight_catalog::{
    Catalog, ExportFormat, ExportOptions, LightroomImportOptions, RawPreviews, ScanEvent,
    ScanOptions,
};
use safelight_core::{
    CollectionKind, ColorLabel, Flag, MediaKind, PhotoFilter, PhotoId, PhotoSummary, RatingFilter,
    SortOrder, format_exposure_time,
};

#[derive(Parser)]
#[command(
    name = "safelight",
    version,
    about = "Self-hosted photo library",
    propagate_version = true
)]
struct Cli {
    /// Catalog database. Must be on a local disk; photos can live anywhere.
    #[arg(long, global = true, env = "SAFELIGHT_CATALOG")]
    catalog: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum ModelsAction {
    /// Show where models live and which are installed (the default).
    List,
    /// Download a model (checksum-verified): `u2netp` (4.6 MB, the default) or `isnet`
    /// (179 MB, cleaner edges, slower) for Subject masks, `people` (32 MB) for People
    /// masks, `scunet` (77 MB) for AI denoise, `lensfun` (lensfun's lens database, CC
    /// BY-SA 3.0) for lenses Adobe hasn't profiled, `landscape` (15 MB) for water,
    /// vegetation, mountains, architecture and ground masks.
    Fetch {
        #[arg(default_value = "u2netp")]
        name: String,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Add a folder (local or network share) to the library and scan it.
    Add {
        path: PathBuf,
        /// Register without scanning.
        #[arg(long)]
        no_scan: bool,
        /// Raw previews: `when-small` (develop if the embedded JPEG is small), `always`,
        /// or `embedded` (keep the camera's/Lightroom's embedded preview).
        #[arg(long, default_value = "when-small")]
        previews: RawPreviews,
    },
    /// Rescan roots for new, changed, moved and missing photos (all roots by default).
    Scan {
        paths: Vec<PathBuf>,
        /// Re-read every file even if it looks unchanged.
        #[arg(long)]
        force: bool,
        /// Raw previews for new/changed files: `when-small`, `always`, or `embedded`.
        #[arg(long, default_value = "when-small")]
        previews: RawPreviews,
    },
    /// Import from a memory card or folder into `<to>/YYYY/YYYY-MM-DD/` and catalog it.
    /// The source is only read; re-importing the same card skips what's already in.
    Import {
        source: PathBuf,
        /// Library folder to import into.
        #[arg(long, short = 'o')]
        to: PathBuf,
        /// Convert proprietary raws (CR3, NEF, ARW...) to lossless DNG.
        #[arg(long)]
        dng: bool,
        /// Show what would be imported without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Regenerate previews (all photos, or the given ones).
    Previews {
        targets: Vec<String>,
        /// Raw previews: `when-small`, `always` (Safelight's look everywhere), or `embedded`.
        #[arg(long, default_value = "when-small")]
        source: RawPreviews,
    },
    /// Export finished images (raw files are developed at full resolution).
    Export {
        #[arg(required = true)]
        targets: Vec<String>,
        /// Output folder (created if needed). Existing files are never overwritten.
        #[arg(long, short = 'o', default_value = ".")]
        to: PathBuf,
        /// Limit the long edge in pixels (default: full resolution).
        #[arg(long)]
        size: Option<u32>,
        #[arg(long, default_value_t = 92)]
        quality: u8,
        /// Write 16-bit TIFF instead of JPEG.
        #[arg(long)]
        tiff: bool,
        /// Exposure adjustment in EV, added to the photo's own edit.
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        exposure: f32,
    },
    /// List library roots.
    Roots,
    /// Forget a root and photos that only exist there. Never touches files on disk.
    RemoveRoot { path: PathBuf },
    /// List photos matching filters (and optional search text).
    Ls(ListArgs),
    /// Show everything known about one photo.
    Show {
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Print (or open) the path of a photo's generated preview.
    Preview {
        target: String,
        #[arg(long, default_value_t = 2048)]
        size: u32,
        #[arg(long)]
        open: bool,
    },
    /// Set star rating (0-5).
    Rate {
        rating: u8,
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// Set pick flag: pick, reject, or none.
    Flag {
        flag: Flag,
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// Set color label (red, yellow, green, blue, purple, or none).
    Label {
        label: String,
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// Set caption ("" clears).
    Caption {
        caption: String,
        #[arg(required = true)]
        targets: Vec<String>,
    },
    #[command(subcommand)]
    Keyword(KeywordCmd),
    #[command(subcommand)]
    Collection(CollectionCmd),
    /// Photos stored as more than one file.
    Dupes,
    /// Library totals.
    Stats,
    /// Copy ratings, flags, labels, captions, keywords and collections from Lightroom Classic.
    ImportLightroom {
        lrcat: PathBuf,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        /// Don't import develop settings.
        #[arg(long)]
        no_develop: bool,
        /// Replace edits already made in Safelight with Lightroom's.
        #[arg(long)]
        overwrite_develop: bool,
    },
    /// Merge bracketed raws (2–9 exposures of one scene) into an HDR DNG beside the
    /// middle exposure, and add it to the library.
    Hdr {
        #[arg(required = true, num_args = 2..=9)]
        targets: Vec<String>,
    },
    /// Stitch overlapping raws (taken by turning the camera) into a panorama DNG
    /// beside the middle shot, and add it to the library.
    Pano {
        #[arg(required = true, num_args = 2..=30)]
        targets: Vec<String>,
    },
    /// AI denoise raws (SCUNet; `safelight models fetch scunet` first): each becomes a
    /// new `-Denoised.dng` photo beside it.
    Denoise {
        #[arg(required = true)]
        targets: Vec<String>,
        /// 0–100: how much of the denoised result to use.
        #[arg(long, default_value_t = 50.0)]
        amount: f32,
    },
    /// Subject-detection models for Subject masks (downloaded separately).
    Models {
        #[command(subcommand)]
        action: Option<ModelsAction>,
    },
    /// Import Lightroom / Camera Raw presets (`.xmp` files, or folders of them) as
    /// Safelight presets.
    ImportPresets {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Check database integrity and rebuild the search index.
    Maintain,
    /// Leave a folder (and its subfolders) out of the library: scans skip it, and the
    /// photos only there are forgotten (files aren't touched). Shows what would go
    /// unless `--yes`.
    Exclude {
        path: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// Bring an excluded folder back (then rescans its root).
    Include { path: PathBuf },
    /// List excluded folders.
    Excluded,
    /// Write photos' ratings, labels, keywords, titles and captions into XMP
    /// sidecars beside them (all photos when none are given), keeping whatever else
    /// a sidecar holds.
    WriteXmp { targets: Vec<String> },
    /// Run a Model Context Protocol server on stdin/stdout, so an AI assistant
    /// (Claude Desktop, Claude Code...) can search, view, organize, edit and export
    /// this library. Add it to the assistant as a stdio server running `safelight mcp`.
    Mcp,
    /// Connect this computer to a Safelight server elsewhere, so its memory cards,
    /// drives and shared folders can be browsed and imported from the app (a phone
    /// included). Start with `safelight agent pair <server address>`.
    Agent(AgentArgs),
    /// Run the server: web app, previews, and the live-sync API.
    Serve {
        /// Listen address. `0.0.0.0:7420` makes it reachable from your network (sign-in
        /// required). For access from outside your network, put it behind HTTPS.
        #[arg(long, default_value = "127.0.0.1:7420")]
        addr: std::net::SocketAddr,
        /// Built web app directory (defaults to the one built into this binary, else
        /// the in-tree `safelight-web/dist`).
        #[arg(long, env = "SAFELIGHT_WEB_DIR")]
        web_dir: Option<PathBuf>,
        /// Rescan all roots at startup.
        #[arg(long)]
        scan: bool,
        /// Always mark session cookies Secure (when this server itself is served over
        /// HTTPS; behind a proxy, `X-Forwarded-Proto: https` is detected automatically).
        #[arg(long)]
        secure_cookies: bool,
        /// Disk space for editing proxies (in-browser develop), in MB. Each photo opened
        /// in Develop takes ~8 MB; least recently used go first.
        #[arg(long, default_value_t = 4096)]
        proxy_cache_mb: u64,
        /// Don't watch the library's folders for new or changed photos.
        #[arg(long)]
        no_watch: bool,
        /// Write ratings, labels, keywords, titles and captions into XMP sidecars
        /// beside the photos as they change (for Lightroom, Bridge, darktable...).
        #[arg(long)]
        write_xmp: bool,
    },
    /// Manage accounts that can sign in to the web app.
    #[command(subcommand)]
    User(UserCmd),
    /// Run the server in the background whenever you're logged in (restarted if it
    /// stops): a launchd agent on macOS, a systemd user service on Linux.
    #[command(subcommand)]
    Service(ServiceCmd),
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// Install (or update) and start it, serving this catalog (or, with `--agent`,
    /// keeping this computer connected to its server).
    Install {
        /// Listen address (see `serve`).
        #[arg(long, default_value = "127.0.0.1:7420")]
        addr: std::net::SocketAddr,
        /// Write ratings, labels, keywords, titles and captions into XMP sidecars (see
        /// `serve --write-xmp`).
        #[arg(long, conflicts_with = "agent")]
        write_xmp: bool,
        /// The agent (`safelight agent run`) rather than the server.
        #[arg(long)]
        agent: bool,
        /// Windows, agent only: a real Windows service, running from startup whether or
        /// not anyone logs in (needs an administrator terminal). Without this, the
        /// agent starts when you log in.
        #[arg(long, requires = "agent")]
        at_boot: bool,
        /// Agent settings (see `safelight agent --config`).
        #[arg(long, env = "SAFELIGHT_AGENT_CONFIG")]
        agent_config: Option<PathBuf>,
    },
    /// Stop it and remove it.
    Uninstall {
        #[arg(long)]
        agent: bool,
    },
    /// Whether it's installed and running.
    Status {
        #[arg(long)]
        agent: bool,
    },
}

#[derive(Args)]
struct AgentArgs {
    /// Where the pairing (server, token) and shared folders are kept.
    #[arg(long, env = "SAFELIGHT_AGENT_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    action: AgentCmd,
}

#[derive(Subcommand)]
enum AgentCmd {
    /// Pair with a server (e.g. `https://studio.tail1234.ts.net:8443`): shows a code to
    /// enter in Safelight under Devices → Add a computer.
    Pair {
        server: String,
        /// What Safelight calls this computer (default: its name).
        #[arg(long)]
        name: Option<String>,
        /// Join the tailnet with this auth key, as a node of the agent's own: this
        /// computer needn't run Tailscale (or be on the rest of your tailnet). Make a
        /// tagged key and an ACL that lets that tag reach only the Safelight server.
        #[arg(long, env = "TS_AUTHKEY", hide_env_values = true)]
        tailscale_key: Option<String>,
        /// The node's name on the tailnet (default: `safelight-<computer name>`).
        #[arg(long, requires = "tailscale_key")]
        tailscale_hostname: Option<String>,
    },
    /// Stay connected, reconnecting as needed (what the service runs).
    Run {
        /// Log here instead of to the terminal.
        #[arg(long)]
        log_file: Option<PathBuf>,
        /// Started by Windows as a service.
        #[arg(long, hide = true)]
        service: bool,
    },
    /// Let the server list and import from a folder (removable drives and memory
    /// cards always may be).
    Share { folder: PathBuf },
    /// Stop sharing a folder.
    Unshare { folder: PathBuf },
    /// Let the server write XMP sidecars (ratings, labels, keywords, titles, captions)
    /// beside photos in this computer's shared folders and drives. Until then it can
    /// only read here. (The server writes them when run with `--write-xmp`.)
    AllowXmp {
        /// Stop allowing it.
        #[arg(long)]
        off: bool,
    },
    /// Pairing, shared folders and the background service.
    Status,
    /// Forget the pairing here (remove the computer in Safelight's Devices too).
    Unpair,
}

#[derive(Subcommand)]
enum UserCmd {
    /// Create an account (prompts for the password).
    Add {
        username: String,
        /// Read the password from the first line of stdin instead of prompting.
        #[arg(long)]
        password_stdin: bool,
        /// The account can look at the library but not change anything.
        #[arg(long)]
        viewer: bool,
    },
    /// Make an account view-only (`viewer`) or able to edit (`editor`).
    Role { username: String, role: String },
    /// List accounts and their active sessions.
    Ls,
    /// Delete an account and sign it out everywhere.
    Rm { username: String },
    /// Change a password; signs the account out everywhere.
    Passwd {
        username: String,
        #[arg(long)]
        password_stdin: bool,
    },
}

#[derive(Subcommand)]
enum KeywordCmd {
    /// List keywords with photo counts.
    Ls,
    /// Tag photos. Keyword paths use `/`, e.g. `People/Charlotte`.
    Add {
        keyword: String,
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// Remove a keyword from photos.
    Rm {
        keyword: String,
        #[arg(required = true)]
        targets: Vec<String>,
    },
}

#[derive(Subcommand)]
enum CollectionCmd {
    /// List collections.
    Ls,
    /// Create a collection; parent path components become groups (`Family/2025/Christmas`).
    New {
        path: String,
        /// Create a group (folder of collections) instead.
        #[arg(long)]
        group: bool,
    },
    /// Add photos to a collection (created if needed).
    Add {
        collection: String,
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// Remove photos from a collection.
    Rm {
        collection: String,
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// Delete a collection (photos are untouched).
    Delete { collection: String },
}

#[derive(Args)]
struct ListArgs {
    /// Search text (file and folder names, camera, lens, keywords, captions, dates).
    text: Vec<String>,
    /// Captured on this day (YYYY-MM-DD).
    #[arg(long, conflicts_with_all = ["from", "to"])]
    on: Option<NaiveDate>,
    /// Captured at or after (YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS).
    #[arg(long)]
    from: Option<String>,
    /// Captured at or before (a bare date includes that whole day).
    #[arg(long)]
    to: Option<String>,
    /// e.g. `3`, `>=3`, `4+`, `<=1`
    #[arg(long)]
    rating: Option<RatingFilter>,
    #[arg(long)]
    flag: Option<Flag>,
    #[arg(long)]
    label: Option<ColorLabel>,
    #[arg(long)]
    camera: Option<String>,
    #[arg(long)]
    lens: Option<String>,
    #[arg(long)]
    folder: Option<PathBuf>,
    #[arg(long)]
    keyword: Option<String>,
    #[arg(long)]
    collection: Option<String>,
    #[arg(long, value_parser = parse_kind)]
    kind: Option<MediaKind>,
    #[arg(long, value_enum, default_value_t = Sort::Time)]
    sort: Sort,
    #[arg(long)]
    limit: Option<u32>,
    #[arg(long)]
    offset: Option<u32>,
    /// Include photos whose files are all missing.
    #[arg(long)]
    missing: bool,
    #[arg(long)]
    json: bool,
    /// Print only photo ids (for piping into other commands).
    #[arg(long, short = 'q')]
    ids: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Sort {
    Time,
    TimeDesc,
    Name,
    Rating,
    Imported,
}

fn parse_kind(s: &str) -> Result<MediaKind, String> {
    s.parse()
        .map_err(|e: safelight_core::ParseError| e.to_string())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let filter = || {
        tracing_subscriber::EnvFilter::try_from_env("SAFELIGHT_LOG").unwrap_or_else(|_| {
            tracing_subscriber::EnvFilter::new(
                "warn,rawler=error,safelight_server=info,safelight_agent=info",
            )
        })
    };
    let log_file = match &cli.command {
        Command::Agent(AgentArgs {
            action:
                AgentCmd::Run {
                    log_file: Some(path),
                    ..
                },
            ..
        }) => Some(path.clone()),
        _ => None,
    };
    match log_file.map(|path| {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))
    }) {
        Some(Ok(file)) => tracing_subscriber::fmt()
            .with_env_filter(filter())
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init(),
        Some(Err(e)) => {
            eprintln!("error: {e:#}");
            return ExitCode::FAILURE;
        }
        None => tracing_subscriber::fmt()
            .with_env_filter(filter())
            .with_writer(std::io::stderr)
            .init(),
    }
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn default_catalog() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "Safelight").context("no home directory")?;
    Ok(dirs.data_dir().join("catalog.sqlite"))
}

/// Download lensfun's database into `dir/lensfun` (replacing an older one): a
/// tar.bz2 of XML files, unpacked with the system's `tar`.
fn fetch_lensfun(dir: &Path, url: &str) -> Result<PathBuf> {
    let target = dir.join("lensfun");
    let part = dir.join("lensfun.part");
    let _ = std::fs::remove_dir_all(&part);
    std::fs::create_dir_all(&part)?;
    let archive = part.join("db.tar.bz2");
    let ok = std::process::Command::new("curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--output",
        ])
        .arg(&archive)
        .arg(url)
        .status()
        .context("running curl")?
        .success();
    anyhow::ensure!(ok, "downloading {url} failed");
    let ok = std::process::Command::new("tar")
        .arg("-xjf")
        .arg(&archive)
        .arg("-C")
        .arg(&part)
        .status()
        .context("running tar")?
        .success();
    anyhow::ensure!(ok, "unpacking {} failed", archive.display());
    std::fs::remove_file(&archive)?;
    let xml = std::fs::read_dir(&part)?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "xml"))
        .count();
    anyhow::ensure!(xml > 0, "{url} held no lens database");
    let _ = std::fs::remove_dir_all(&target);
    std::fs::rename(&part, &target)?;
    Ok(target)
}

fn models(action: Option<ModelsAction>) -> Result<()> {
    let dir = safelight_segment::models_dir();
    match action.unwrap_or(ModelsAction::List) {
        ModelsAction::List => {
            println!(
                "models folder: {} (set SAFELIGHT_MODELS to change)",
                dir.display()
            );
            let used = safelight_segment::installed(&dir);
            for m in safelight_segment::MODELS {
                let here = dir.join(m.file).is_file();
                let mark = if used == Some(&m) {
                    "in use"
                } else if here {
                    "installed"
                } else {
                    "-"
                };
                println!(
                    "  {:<8} {:>6.1} MB  {:<9}  {}",
                    m.name,
                    m.bytes as f64 / 1e6,
                    mark,
                    m.about
                );
            }
            let mb: u64 = safelight_segment::denoise::SCUNET
                .iter()
                .map(|f| f.bytes)
                .sum();
            println!(
                "  scunet   {:>6.1} MB  {:<9}  SCUNet: AI denoise (`safelight denoise`)",
                mb as f64 / 1e6,
                if safelight_segment::denoise::installed(&dir) {
                    "installed"
                } else {
                    "-"
                },
            );
            let mb: u64 = safelight_segment::people::PEOPLE
                .iter()
                .map(|f| f.bytes)
                .sum();
            println!(
                "  people   {:>6.1} MB  {:<9}  YuNet, EasyPortrait, MediaPipe: People masks",
                mb as f64 / 1e6,
                if safelight_segment::people::installed(&dir) {
                    "installed"
                } else {
                    "-"
                },
            );
            println!(
                "  landscape {:>6.1} MB  {:<9}  SegFormer-B0 (ADE20K): water, vegetation, mountains, architecture, ground masks",
                safelight_segment::landscape::LANDSCAPE.bytes as f64 / 1e6,
                if safelight_segment::landscape::installed(&dir) {
                    "installed"
                } else {
                    "-"
                },
            );
            match safelight_pipeline::lens::lensfun_database() {
                Some(d) => println!(
                    "  lensfun             installed  lens corrections Adobe lacks ({})",
                    d.display()
                ),
                None => println!(
                    "  lensfun    ~0.5 MB  -          lens corrections Adobe lacks (lensfun's database)"
                ),
            }
            if used.is_none() {
                println!("No subject model installed: run `safelight models fetch`.");
            }
        }
        ModelsAction::Fetch { name } if name == "landscape" => {
            let f = safelight_segment::landscape::LANDSCAPE;
            if !dir.join(f.file).is_file() {
                println!(
                    "Downloading {} ({:.1} MB; SegFormer-B0 / ADE20K, non-commercial license) from {}",
                    f.file,
                    f.bytes as f64 / 1e6,
                    f.url
                );
            }
            let path = safelight_segment::fetch_file(&f, &dir)?;
            println!("Installed {}", path.display());
        }
        ModelsAction::Fetch { name } if name == "lensfun" => {
            let url = safelight_pipeline::lens::LENSFUN_DB_URL;
            println!("Downloading lensfun's lens database (CC BY-SA 3.0) from {url}");
            let path = fetch_lensfun(&dir, url)?;
            println!("Installed {}", path.display());
        }
        ModelsAction::Fetch { name } if name == "scunet" || name == "people" => {
            let files: &[safelight_segment::ModelFile] = if name == "people" {
                &safelight_segment::people::PEOPLE
            } else {
                &safelight_segment::denoise::SCUNET
            };
            for f in files.iter().copied() {
                if !dir.join(f.file).is_file() {
                    println!(
                        "Downloading {} ({:.1} MB) from {}",
                        f.file,
                        f.bytes as f64 / 1e6,
                        f.url
                    );
                }
                let path = safelight_segment::fetch_file(&f, &dir)?;
                println!("Installed {}", path.display());
            }
        }
        ModelsAction::Fetch { name } => {
            let spec = safelight_segment::MODELS
                .iter()
                .find(|m| m.name == name)
                .with_context(|| {
                    format!(
                        "unknown model {name} (u2netp, isnet, scunet, people, landscape or lensfun)"
                    )
                })?;
            if !dir.join(spec.file).is_file() {
                println!(
                    "Downloading {} ({:.1} MB) from {}",
                    spec.name,
                    spec.bytes as f64 / 1e6,
                    spec.url
                );
            }
            let path = safelight_segment::fetch(spec, &dir)?;
            println!("Installed {}", path.display());
        }
    }
    Ok(())
}

fn agent(args: AgentArgs) -> Result<()> {
    let path = match args.config {
        Some(p) => std::path::absolute(p)?,
        None => safelight_agent::default_config_path()?,
    };
    let runtime = || tokio::runtime::Runtime::new().context("starting the async runtime");
    match args.action {
        AgentCmd::Pair {
            server,
            name,
            tailscale_key,
            tailscale_hostname,
        } => {
            let name = name.unwrap_or_else(safelight_agent::default_name);
            let previous = safelight_agent::Config::load(&path).ok();
            // A new key joins anew; without one, re-pairing keeps an earlier node.
            let tailnet = match tailscale_key {
                Some(key) => {
                    let hostname = tailscale_hostname.unwrap_or_else(|| {
                        let slug: String = name
                            .to_lowercase()
                            .chars()
                            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                            .collect();
                        format!("safelight-{}", slug.trim_matches('-'))
                    });
                    let key_file = path
                        .parent()
                        .unwrap_or(Path::new("."))
                        .join("tailnet-keys.json");
                    // Fresh identity for a fresh key.
                    let _ = std::fs::remove_file(&key_file);
                    println!("Joining the tailnet as {hostname}…");
                    Some((safelight_agent::Tailnet { key_file, hostname }, Some(key)))
                }
                None => previous
                    .as_ref()
                    .and_then(|p| p.tailnet.clone())
                    .map(|t| (t, None)),
            };
            let mut config = runtime()?.block_on(safelight_agent::pair(
                &server,
                &name,
                tailnet,
                |code, expires_s| {
                    println!(
                        "In Safelight, open Devices → Add a computer and enter:\n\n    {code}\n\n(Good for {} minutes.) Waiting…",
                        expires_s / 60
                    );
                },
            ))?;
            // Re-pairing keeps what was shared.
            if let Some(previous) = previous {
                config.shared = previous.shared;
                config.write_xmp = previous.write_xmp;
            }
            config.save(&path)?;
            println!(
                "Paired as {:?}. Settings saved in {}.\n\nShare folders with `safelight agent share <folder>` (memory cards and external drives are always offered), then stay connected with `safelight agent run`, or in the background: `safelight service install --agent`.",
                config.name,
                path.display()
            );
        }
        #[cfg(windows)]
        AgentCmd::Run { service: true, .. } => win_service::run(path)?,
        AgentCmd::Run { .. } => {
            safelight_agent::Config::load(&path)?;
            runtime()?.block_on(safelight_agent::run(&path))?;
        }
        AgentCmd::AllowXmp { off } => {
            let mut config = safelight_agent::Config::load(&path)?;
            config.write_xmp = !off;
            config.save(&path)?;
            println!(
                "{}",
                if off {
                    "Safelight can only read on this computer."
                } else {
                    "Safelight may write XMP sidecars beside photos in shared folders and on removable drives."
                }
            );
        }
        AgentCmd::Share { folder } => {
            let mut config = safelight_agent::Config::load(&path)?;
            if config.share(&folder)? {
                config.save(&path)?;
                println!(
                    "Shared {}. (A running agent lists it from now on; Safelight shows it as shared after the agent reconnects.)",
                    config.shared.last().expect("just added").display()
                );
            } else {
                println!("Already shared.");
            }
        }
        AgentCmd::Unshare { folder } => {
            let mut config = safelight_agent::Config::load(&path)?;
            if config.unshare(&folder) {
                config.save(&path)?;
                println!("Stopped sharing {}.", folder.display());
            } else {
                println!("{} wasn't shared.", folder.display());
            }
        }
        AgentCmd::Status => {
            let config = safelight_agent::Config::load(&path)?;
            println!("Paired with {} as {:?}", config.server, config.name);
            if let Some(t) = &config.tailnet {
                println!(
                    "Reaches it through its own tailnet node, {} (keys: {})",
                    t.hostname,
                    t.key_file.display()
                );
            }
            println!("Settings: {}", path.display());
            println!(
                "XMP sidecars: {}",
                if config.write_xmp {
                    "the server may write them"
                } else {
                    "not written here (`safelight agent allow-xmp`)"
                }
            );
            if config.shared.is_empty() {
                println!("Shared folders: none (memory cards and external drives only)");
            } else {
                println!("Shared folders:");
                for f in &config.shared {
                    println!("  {}", f.display());
                }
            }
            println!(
                "Background service: {}",
                service::status(service::Which::Agent).unwrap_or_else(|e| format!("unknown ({e})"))
            );
        }
        AgentCmd::Unpair => {
            if path.exists() {
                std::fs::remove_file(&path)?;
                println!(
                    "Forgot the pairing. Remove this computer under Devices in Safelight too, and `safelight service uninstall --agent` if it runs in the background."
                );
            } else {
                println!("Not paired.");
            }
        }
    }
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    if let Command::Models { action } = cli.command {
        return models(action);
    }
    if let Command::Agent(args) = cli.command {
        return agent(args);
    }
    let catalog_path = match cli.catalog {
        Some(p) => p,
        None => default_catalog()?,
    };
    if let Command::Serve {
        addr,
        web_dir,
        scan,
        secure_cookies,
        proxy_cache_mb,
        no_watch,
        write_xmp,
    } = cli.command
    {
        let web_dir = web_dir.or_else(|| {
            let dev = Path::new(env!("CARGO_MANIFEST_DIR")).join("../safelight-web/dist");
            (!safelight_server::embedded_web() && dev.join("index.html").is_file()).then_some(dev)
        });
        let config = safelight_server::ServerConfig {
            catalog: catalog_path,
            addr,
            web_dir,
            readers: 4,
            scan_on_start: scan,
            secure_cookies,
            proxy_cache_bytes: proxy_cache_mb << 20,
            local_token: None,
            watch: !no_watch,
            write_xmp,
        };
        return tokio::runtime::Runtime::new()?.block_on(safelight_server::serve(config));
    }
    if let Command::Service(action) = &cli.command {
        let which = |agent: bool| {
            if agent {
                service::Which::Agent
            } else {
                service::Which::Server
            }
        };
        let message = match action {
            ServiceCmd::Install {
                addr,
                write_xmp,
                agent,
                at_boot,
                agent_config,
            } => {
                let role = if *agent {
                    let config = match agent_config {
                        Some(p) => std::path::absolute(p)?,
                        None => safelight_agent::default_config_path()?,
                    };
                    // Fail now, not silently in the background.
                    safelight_agent::Config::load(&config)?;
                    service::Role::Agent { config }
                } else {
                    service::Role::Server {
                        catalog: std::path::absolute(&catalog_path)?,
                        addr: *addr,
                        write_xmp: *write_xmp,
                    }
                };
                let spec = service::Spec {
                    exe: safelight_catalog::browse::canonical(&std::env::current_exe()?)?,
                    role,
                };
                if *at_boot {
                    service::install_at_boot(&spec)?
                } else {
                    service::install(&spec)?
                }
            }
            ServiceCmd::Uninstall { agent } => service::uninstall(which(*agent))?,
            ServiceCmd::Status { agent } => service::status(which(*agent))?,
        };
        println!("{message}");
        return Ok(());
    }
    if let Command::Mcp = cli.command {
        return mcp::serve(&catalog_path);
    }
    let mut cat = Catalog::open(&catalog_path)
        .with_context(|| format!("opening {}", catalog_path.display()))?;

    match cli.command {
        Command::Add {
            path,
            no_scan,
            previews,
        } => {
            let root = cat.add_root(&path)?;
            println!("root {}: {}", root.id, root.path.display());
            if !no_scan {
                scan(&mut cat, &root.path, false, previews)?;
            }
        }
        Command::Import {
            source,
            to,
            dng,
            dry_run,
        } => {
            let bar = ProgressBar::new(0);
            bar.set_style(
                ProgressStyle::with_template("{bar:40} {pos}/{len} {per_sec} eta {eta}")
                    .expect("template"),
            );
            let opts = safelight_catalog::ImportOptions {
                destination: to,
                convert_to_dng: dng,
                dry_run,
                scan: ScanOptions::default(),
            };
            let report = cat.import_from(&source, &opts, &mut |step| {
                if let safelight_catalog::ImportStep::Done { done, total } = step {
                    bar.set_length(total);
                    bar.set_position(done);
                }
            })?;
            bar.finish_and_clear();
            if dry_run {
                for (from, to) in &report.planned {
                    println!("{} → {}", from.display(), to.display());
                }
                println!(
                    "would import {} of {} files ({} to convert to DNG); {} already in the library",
                    report.imported, report.found, report.converted, report.already_in_library
                );
            } else {
                println!(
                    "imported {} of {} files ({} converted to DNG, {} written) in {:.1}s; {} already in the library",
                    report.imported,
                    report.found,
                    report.converted,
                    human_bytes(report.bytes_written),
                    report.elapsed_ms as f64 / 1000.0,
                    report.already_in_library
                );
            }
            for (p, e) in &report.failed {
                println!("  FAILED {}: {e}", p.display());
            }
        }
        Command::Previews { targets, source } => {
            let ids = if targets.is_empty() {
                None
            } else {
                Some(resolve_all(&cat, &targets)?)
            };
            let bar = ProgressBar::new(0);
            bar.set_style(
                ProgressStyle::with_template("{bar:40} {pos}/{len} {per_sec} eta {eta}")
                    .expect("template"),
            );
            let opts = ScanOptions {
                raw_previews: source,
                ..Default::default()
            };
            let report = cat.rebuild_previews(ids.as_deref(), &opts, &mut |done, total| {
                bar.set_length(total as u64);
                bar.set_position(done as u64);
            })?;
            bar.finish_and_clear();
            println!(
                "rebuilt {} previews in {:.1}s ({} missing files skipped)",
                report.rebuilt,
                report.elapsed_ms as f64 / 1000.0,
                report.skipped_missing
            );
            for (p, e) in &report.failed {
                println!("  FAILED {}: {e}", p.display());
            }
        }
        Command::Denoise { targets, amount } => {
            for id in resolve_all(&cat, &targets)? {
                let (new, r) = cat.denoise(id, amount, &|done, total| {
                    eprint!("\r  photo {id}: {}%", done * 100 / total.max(1));
                    true
                })?;
                eprint!("\r");
                println!(
                    "Denoised photo {id} in {:.1} s: photo {new}, {}",
                    r.elapsed_ms as f64 / 1000.0,
                    r.path.display()
                );
            }
        }
        Command::Pano { targets } => {
            let ids = resolve_all(&cat, &targets)?;
            let (id, r) = cat.merge_pano(&ids)?;
            println!(
                "Stitched {} photos in {:.1} s ({}): photo {id}, {} ({}×{}, cropped to {}×{})",
                ids.len(),
                r.elapsed_ms as f64 / 1000.0,
                match r.focal {
                    Some(f) => format!("cylindrical, focal {f:.0} px"),
                    None => "flat".to_owned(),
                },
                r.path.display(),
                r.width,
                r.height,
                r.crop.0,
                r.crop.1
            );
        }
        Command::Hdr { targets } => {
            let ids = resolve_all(&cat, &targets)?;
            let (id, r) = cat.merge_hdr(&ids)?;
            let stops: Vec<String> = r
                .exposures
                .iter()
                .map(|e| format!("{:+.1}", e.log2()))
                .collect();
            println!(
                "Merged {} exposures ({} EV, aligned by {:?}) in {:.1} s: photo {id}, {}",
                ids.len(),
                stops.join(" / "),
                r.shifts,
                r.elapsed_ms as f64 / 1000.0,
                r.path.display()
            );
        }
        Command::Export {
            targets,
            to,
            size,
            quality,
            tiff,
            exposure,
        } => {
            let ids = resolve_all(&cat, &targets)?;
            std::fs::create_dir_all(&to)?;
            let opts = ExportOptions {
                format: if tiff {
                    ExportFormat::Tiff16
                } else {
                    ExportFormat::Jpeg
                },
                max_edge: size,
                jpeg_quality: quality,
                develop: None,
            };
            for id in ids {
                let started = std::time::Instant::now();
                let opts = if exposure != 0.0 {
                    let mut d = cat.develop_settings(id)?;
                    d.exposure += exposure;
                    ExportOptions {
                        develop: Some(d),
                        ..opts.clone()
                    }
                } else {
                    opts.clone()
                };
                match cat.export_photo(id, &opts) {
                    Ok(out) => {
                        let path = unique_path(&to, &out.file_name);
                        std::fs::write(&path, &out.bytes)?;
                        println!(
                            "{}  {}×{}  {}  ({:.1}s)",
                            path.display(),
                            out.width,
                            out.height,
                            human_bytes(out.bytes.len() as u64),
                            started.elapsed().as_secs_f64()
                        );
                    }
                    Err(e) => eprintln!("photo {id}: {e}"),
                }
            }
        }
        Command::Scan {
            paths,
            force,
            previews,
        } => {
            let paths = if paths.is_empty() {
                // (Folders on paired computers are scanned by the server, through them.)
                cat.roots()?
                    .into_iter()
                    .filter(|r| r.agent.is_none())
                    .map(|r| r.path)
                    .collect()
            } else {
                paths
            };
            if paths.is_empty() {
                bail!("no roots yet; add one with `safelight add <folder>`");
            }
            for p in paths {
                if let Err(e) = scan(&mut cat, &p, force, previews) {
                    eprintln!("{}: {e:#}", p.display());
                }
            }
        }
        Command::Roots => {
            for r in cat.roots()? {
                println!(
                    "{:>3}  {}  {} photos, {} files{}{}  last scan: {}",
                    r.id,
                    r.path.display(),
                    r.photo_count,
                    r.file_count,
                    if r.missing_count > 0 {
                        format!(", {} missing", r.missing_count)
                    } else {
                        String::new()
                    },
                    match r.agent {
                        Some(_) => "  [on a paired computer]",
                        None if r.available => "",
                        None => "  [OFFLINE]",
                    },
                    r.last_scan_at.as_deref().unwrap_or("never"),
                );
            }
        }
        Command::RemoveRoot { path } => {
            let root = cat
                .roots()?
                .into_iter()
                .find(|r| r.path == path || path.canonicalize().is_ok_and(|p| p == r.path))
                .ok_or_else(|| anyhow!("{} is not a root", path.display()))?;
            let removed = cat.remove_root(root.id)?;
            println!(
                "removed root {} ({removed} photos forgotten)",
                root.path.display()
            );
        }
        Command::Ls(args) => list(&cat, args)?,
        Command::Show { target, json } => {
            let id = resolve(&cat, &target)?;
            let d = cat.photo(id)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&d)?);
            } else {
                print_detail(&cat, &d);
            }
        }
        Command::Preview { target, size, open } => {
            let id = resolve(&cat, &target)?;
            let path = cat
                .best_preview(id, size)
                .ok_or_else(|| anyhow!("photo {id} has no preview"))?;
            println!("{}", path.display());
            if open {
                std::process::Command::new("open").arg(&path).status()?;
            }
        }
        Command::Rate { rating, targets } => {
            let ids = resolve_all(&cat, &targets)?;
            report_changed(cat.set_rating(&ids, rating)?, "rated");
        }
        Command::Flag { flag, targets } => {
            let ids = resolve_all(&cat, &targets)?;
            report_changed(cat.set_flag(&ids, flag)?, "flagged");
        }
        Command::Label { label, targets } => {
            let label = if label.eq_ignore_ascii_case("none") {
                None
            } else {
                Some(label.parse::<ColorLabel>()?)
            };
            let ids = resolve_all(&cat, &targets)?;
            report_changed(cat.set_color_label(&ids, label)?, "labeled");
        }
        Command::Caption { caption, targets } => {
            let ids = resolve_all(&cat, &targets)?;
            let caption = Some(caption.as_str()).filter(|c| !c.is_empty());
            report_changed(cat.set_caption(&ids, caption)?, "captioned");
        }
        Command::Keyword(cmd) => match cmd {
            KeywordCmd::Ls => {
                for k in cat.keywords()? {
                    println!("{:>6}  {}", k.photo_count, k.path);
                }
            }
            KeywordCmd::Add { keyword, targets } => {
                let ids = resolve_all(&cat, &targets)?;
                let k = cat.ensure_keyword(&keyword)?;
                report_changed(cat.tag(&ids, k)?, "tagged");
            }
            KeywordCmd::Rm { keyword, targets } => {
                let ids = resolve_all(&cat, &targets)?;
                let mut n = 0;
                for k in cat.keyword_ids_matching(&keyword)? {
                    n += cat.untag(&ids, k)?;
                }
                report_changed(n, "untagged");
            }
        },
        Command::Collection(cmd) => match cmd {
            CollectionCmd::Ls => {
                for c in cat.collections()? {
                    let depth = c.path.matches('/').count();
                    let count = if c.kind == CollectionKind::Group {
                        String::new()
                    } else {
                        c.photo_count.to_string()
                    };
                    println!(
                        "{:>4} {:>6}  {}{}{}",
                        c.id,
                        count,
                        "  ".repeat(depth),
                        c.name,
                        if c.kind == CollectionKind::Group {
                            "/"
                        } else {
                            ""
                        }
                    );
                }
            }
            CollectionCmd::New { path, group } => {
                let kind = if group {
                    CollectionKind::Group
                } else {
                    CollectionKind::Manual
                };
                let id = cat.ensure_collection(&path, kind)?;
                println!("collection {id}: {}", cat.collection_path(id)?);
            }
            CollectionCmd::Add {
                collection,
                targets,
            } => {
                let ids = resolve_all(&cat, &targets)?;
                let c = match cat.find_collection(&collection)? {
                    Some(c) => c,
                    None => cat.ensure_collection(&collection, CollectionKind::Manual)?,
                };
                report_changed(cat.add_to_collection(c, &ids)?, "added");
            }
            CollectionCmd::Rm {
                collection,
                targets,
            } => {
                let ids = resolve_all(&cat, &targets)?;
                let c = cat
                    .find_collection(&collection)?
                    .ok_or_else(|| anyhow!("no collection {collection:?}"))?;
                report_changed(cat.remove_from_collection(c, &ids)?, "removed");
            }
            CollectionCmd::Delete { collection } => {
                let c = cat
                    .find_collection(&collection)?
                    .ok_or_else(|| anyhow!("no collection {collection:?}"))?;
                let path = cat.collection_path(c)?;
                cat.delete_collection(c)?;
                println!("deleted {path}");
            }
        },
        Command::Dupes => {
            for (id, files) in cat.duplicates()? {
                println!("{id}");
                for f in files {
                    println!(
                        "    {}{}",
                        f.path,
                        if f.missing { "  [missing]" } else { "" }
                    );
                }
            }
        }
        Command::Stats => {
            let s = cat.stats()?;
            println!("catalog   {}", cat.path().display());
            println!(
                "photos    {} ({} files, {}, {} missing)",
                s.photos,
                s.files,
                human_bytes(s.total_bytes),
                s.missing_files
            );
            println!(
                "copies    {} photos exist in more than one place",
                s.photos_with_copies
            );
            println!("picks     {}   rated {}", s.picks, s.rated);
            println!("keywords  {}   collections {}", s.keywords, s.collections);
            if let (Some(a), Some(b)) = (s.earliest_capture, s.latest_capture) {
                println!(
                    "captured  {} → {}",
                    &a[..10.min(a.len())],
                    &b[..10.min(b.len())]
                );
            }
        }
        Command::ImportLightroom {
            lrcat,
            dry_run,
            json,
            no_develop,
            overwrite_develop,
        } => {
            let r = cat.import_lightroom(
                &lrcat,
                &LightroomImportOptions {
                    dry_run,
                    skip_develop: no_develop,
                    overwrite_develop,
                },
            )?;
            // Imported edits change how photos look: rebuild their previews.
            let rebuilt = if !dry_run && !r.edited.is_empty() {
                let opts = ScanOptions::default();
                Some(cat.rebuild_previews(Some(&r.edited), &opts, &mut |_, _| {})?)
            } else {
                None
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                let verb = if dry_run { "would import" } else { "imported" };
                println!(
                    "Lightroom photos  {} ({} virtual copies skipped)",
                    r.lightroom_photos, r.virtual_copies_skipped
                );
                println!(
                    "matched           {} by path, {} by name+time, {} not in Safelight",
                    r.matched_by_path, r.matched_by_name_and_time, r.unmatched
                );
                println!(
                    "{verb}     {} ratings, {} flags, {} labels, {} captions",
                    r.ratings, r.flags, r.color_labels, r.captions
                );
                println!(
                    "{verb}     {} keywords ({} tags), {} collections ({} photos)",
                    r.keywords, r.keyword_links, r.collections, r.collection_links
                );
                if !r.smart_collections_skipped.is_empty() {
                    println!(
                        "skipped smart collections: {}",
                        r.smart_collections_skipped.join(", ")
                    );
                }
                if !r.unknown_color_labels.is_empty() {
                    println!(
                        "unrecognized color labels: {}",
                        r.unknown_color_labels.join(", ")
                    );
                }
                println!(
                    "{verb}     {} edits ({} photos kept their Safelight edit)",
                    r.develop_edits, r.develop_kept
                );
                if let Some(p) = &rebuilt {
                    println!("rebuilt           {} previews", p.rebuilt);
                }
                if !r.develop_unsupported.is_empty() {
                    let list: Vec<String> = r
                        .develop_unsupported
                        .iter()
                        .map(|(k, n)| format!("{k} ({n})"))
                        .collect();
                    println!("not carried over  {}", list.join(", "));
                }
                if !r.unmatched_examples.is_empty() {
                    println!("unmatched, e.g.:");
                    for e in &r.unmatched_examples {
                        println!("    {e}");
                    }
                }
            }
        }
        Command::ImportPresets { paths } => {
            fn collect(path: &Path, out: &mut Vec<PathBuf>) {
                if path.is_dir() {
                    if let Ok(entries) = std::fs::read_dir(path) {
                        let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
                        entries.sort();
                        for e in entries {
                            collect(&e, out);
                        }
                    }
                } else if path
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("xmp"))
                {
                    out.push(path.to_owned());
                }
            }
            let mut files = Vec::new();
            for p in &paths {
                collect(p, &mut files);
            }
            let texts: Vec<(String, String)> = files
                .iter()
                .filter_map(|f| {
                    let name = f.file_name()?.to_string_lossy().into_owned();
                    Some((name, std::fs::read_to_string(f).ok()?))
                })
                .collect();
            let r = cat.import_presets(&texts)?;
            println!(
                "imported {} presets, skipped {}",
                r.imported.len(),
                r.skipped.len()
            );
            for s in r.skipped.iter().take(10) {
                println!("  skipped {s}");
            }
            if !r.unsupported.is_empty() {
                let list: Vec<String> = r
                    .unsupported
                    .iter()
                    .map(|(k, n)| format!("{k} ({n})"))
                    .collect();
                println!("not carried over: {}", list.join(", "));
            }
        }
        Command::Maintain => println!("integrity: {}", cat.maintain()?),
        Command::Exclude { path, yes } => {
            let impact = cat.exclusion_impact(&path)?;
            if !yes {
                println!(
                    "excluding {} would forget {} photos ({} edited); add --yes to do it",
                    path.display(),
                    impact.photos,
                    impact.edited
                );
            } else {
                let n = cat.exclude_folder(&path)?;
                println!("excluded {} ({n} photos forgotten)", path.display());
            }
        }
        Command::Include { path } => {
            if !cat.include_folder(&path)? {
                bail!("{} isn't excluded", path.display());
            }
            if safelight_catalog::parse_agent_root(&path.to_string_lossy()).is_some() {
                println!(
                    "included {}: its photos come back at the server's next scan of that computer",
                    path.display()
                );
                return Ok(());
            }
            let report = cat.scan(&path, &ScanOptions::default(), &mut |_| {})?;
            println!("included {}: {} photos added", path.display(), report.added);
        }
        Command::WriteXmp { targets } => {
            let ids = if targets.is_empty() {
                cat.query(&PhotoFilter::default())?
                    .into_iter()
                    .map(|p| p.id)
                    .collect()
            } else {
                resolve_all(&cat, &targets)?
            };
            let (mut written, mut failed, mut elsewhere) = (0, 0, 0);
            for id in ids {
                // Kept on a paired computer: the server has it written there.
                if !cat.has_local_file(id)? && cat.queue_sidecars(&[id])? > 0 {
                    elsewhere += 1;
                    continue;
                }
                match cat.write_sidecar(id) {
                    Ok(_) => written += 1,
                    Err(e) => {
                        failed += 1;
                        eprintln!("photo {id}: {e}");
                    }
                }
            }
            println!("wrote {written} sidecars ({failed} failed)");
            if elsewhere > 0 {
                println!(
                    "{elsewhere} more are for photos kept on paired computers: the server has them written there once those are connected"
                );
            }
        }
        Command::Excluded => {
            for p in cat.excluded_folders()? {
                println!("{}", p.display());
            }
        }
        Command::Mcp | Command::Service(_) | Command::Agent(_) => unreachable!("handled above"),
        Command::Serve { .. } | Command::Models { .. } => unreachable!("handled above"),
        Command::User(cmd) => match cmd {
            UserCmd::Add {
                username,
                password_stdin,
                viewer,
            } => {
                safelight_catalog::auth::validate_username(&username)?;
                if cat.credentials(&username)?.is_some() {
                    bail!("user {username:?} already exists");
                }
                let hash = new_password_hash(password_stdin)?;
                cat.create_user(&username, &hash)?;
                if viewer {
                    cat.set_viewer(&username, true)?;
                }
                println!(
                    "created {username}{}",
                    if viewer { " (view only)" } else { "" }
                );
            }
            UserCmd::Role { username, role } => {
                let viewer = match role.as_str() {
                    "viewer" => true,
                    "editor" => false,
                    other => bail!("role is `viewer` or `editor`, not {other:?}"),
                };
                if !cat.set_viewer(&username, viewer)? {
                    bail!("no user {username:?}");
                }
                println!(
                    "{username} is now a{} {role}",
                    if viewer { "" } else { "n" }
                );
            }
            UserCmd::Ls => {
                let users = cat.users()?;
                if users.is_empty() {
                    println!("no accounts yet (create one with `safelight user add <name>`)");
                }
                for u in users {
                    let created = chrono::DateTime::from_timestamp(u.created_at, 0)
                        .map(|t| t.format("%Y-%m-%d").to_string())
                        .unwrap_or_default();
                    println!(
                        "{:<24} {:<7} created {created}  {} active session(s)",
                        u.username,
                        if u.viewer { "viewer" } else { "editor" },
                        u.active_sessions
                    );
                }
            }
            UserCmd::Rm { username } => {
                if !cat.delete_user(&username)? {
                    bail!("no user {username:?}");
                }
                println!("deleted {username} (signed out everywhere within a minute)");
            }
            UserCmd::Passwd {
                username,
                password_stdin,
            } => {
                if cat.credentials(&username)?.is_none() {
                    bail!("no user {username:?}");
                }
                let hash = new_password_hash(password_stdin)?;
                cat.set_password(&username, &hash)?;
                println!("password changed for {username} (signed out everywhere within a minute)");
            }
        },
    }
    Ok(())
}

/// `dir/name`, or `dir/stem-2.ext`, `-3`... if taken. Never overwrites.
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    (2..)
        .map(|n| dir.join(format!("{stem}-{n}.{ext}")))
        .find(|p| !p.exists())
        .expect("some suffix is free")
}

fn scan(cat: &mut Catalog, path: &Path, force: bool, previews: RawPreviews) -> Result<()> {
    let bar = ProgressBar::new_spinner();
    bar.set_message(format!("discovering {}", path.display()));
    bar.enable_steady_tick(std::time::Duration::from_millis(100));
    let opts = ScanOptions {
        force,
        raw_previews: previews,
        ..Default::default()
    };
    let report = cat.scan(path, &opts, &mut |event| match event {
        ScanEvent::Discovered { files, to_process } => {
            bar.set_length(to_process);
            bar.set_style(
                ProgressStyle::with_template("{bar:40} {pos}/{len} {per_sec} eta {eta} {wide_msg}")
                    .expect("valid template"),
            );
            bar.set_message(format!("({files} files found)"));
        }
        ScanEvent::Processed { path } => {
            bar.inc(1);
            if let Some(name) = path.file_name() {
                bar.set_message(name.to_string_lossy().into_owned());
            }
        }
    })?;
    bar.finish_and_clear();
    let secs = report.elapsed_ms as f64 / 1000.0;
    println!(
        "{}: {} files in {secs:.1}s, {} read ({}/s)",
        report.root.display(),
        report.files_seen,
        human_bytes(report.bytes_read),
        human_bytes((report.bytes_read as f64 / secs.max(0.001)) as u64),
    );
    println!(
        "  {} new, {} updated, {} moved, {} duplicates, {} unchanged, {} recovered, {} now missing",
        report.added,
        report.updated,
        report.moved,
        report.duplicates,
        report.unchanged,
        report.recovered,
        report.missing
    );
    if !report.warnings.is_empty() {
        println!(
            "  {} warnings (SAFELIGHT_LOG=warn for details)",
            report.warnings.len()
        );
        for (p, w) in &report.warnings {
            tracing::warn!("{}: {w}", p.display());
        }
    }
    for (p, e) in &report.failed {
        println!("  FAILED {}: {e}", p.display());
    }
    Ok(())
}

fn date_bound(s: &str, end_of_day: bool) -> Result<NaiveDateTime> {
    if let Ok(dt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        return Ok(dt);
    }
    let d = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .with_context(|| format!("bad date {s:?} (want YYYY-MM-DD)"))?;
    let t = if end_of_day {
        NaiveTime::from_hms_milli_opt(23, 59, 59, 999)
    } else {
        NaiveTime::from_hms_opt(0, 0, 0)
    };
    Ok(d.and_time(t.expect("valid time")))
}

fn list(cat: &Catalog, a: ListArgs) -> Result<()> {
    let (from, to) = match a.on {
        Some(d) => (
            Some(date_bound(&d.to_string(), false)?),
            Some(date_bound(&d.to_string(), true)?),
        ),
        None => (
            a.from
                .as_deref()
                .map(|s| date_bound(s, false))
                .transpose()?,
            a.to.as_deref().map(|s| date_bound(s, true)).transpose()?,
        ),
    };
    let collection = match &a.collection {
        Some(c) => Some(
            cat.find_collection(c)?
                .ok_or_else(|| anyhow!("no collection {c:?}"))?,
        ),
        None => None,
    };
    let filter = PhotoFilter {
        ids: None,
        captured_from: from,
        captured_to: to,
        rating: a.rating,
        flag: a.flag,
        color_label: a.label,
        camera: a.camera,
        lens: a.lens,
        folder: a.folder.map(|f| f.to_string_lossy().into_owned()),
        keyword: a.keyword,
        collection,
        kind: a.kind,
        text: Some(a.text.join(" ")).filter(|t| !t.trim().is_empty()),
        include_missing: a.missing,
        sort: match a.sort {
            Sort::Time => SortOrder::CaptureTime,
            Sort::TimeDesc => SortOrder::CaptureTimeDesc,
            Sort::Name => SortOrder::FileName,
            Sort::Rating => SortOrder::Rating,
            Sort::Imported => SortOrder::ImportOrder,
        },
        limit: a.limit,
        offset: a.offset,
    };
    let photos = cat.query(&filter)?;
    if a.json {
        println!("{}", serde_json::to_string_pretty(&photos)?);
    } else if a.ids {
        for p in &photos {
            println!("{}", p.id);
        }
    } else {
        for p in &photos {
            println!("{}", summary_line(p));
        }
        let total = cat.count(&PhotoFilter {
            limit: None,
            offset: None,
            ..filter
        })?;
        if total as usize > photos.len() {
            eprintln!("{} of {total} photos", photos.len());
        } else {
            eprintln!("{total} photos");
        }
    }
    Ok(())
}

fn stars(n: u8) -> String {
    format!("{:<5}", "★".repeat(n as usize))
}

fn summary_line(p: &PhotoSummary) -> String {
    let flag = match p.flag {
        Flag::Pick => "P",
        Flag::Reject => "X",
        Flag::None => " ",
    };
    let label = p.color_label.map(|l| &l.as_str()[..1]).unwrap_or(" ");
    let time = p
        .capture_time
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| " ".repeat(19));
    let copies = if p.file_count > 1 {
        format!(" (+{} copies)", p.file_count - 1)
    } else {
        String::new()
    };
    let missing = if p.missing { " [missing]" } else { "" };
    format!(
        "{:>6}  {time}  {} {flag} {label}  {:<16}  {}{copies}{missing}",
        p.id,
        stars(p.rating),
        p.camera_model.as_deref().unwrap_or("-"),
        p.path
    )
}

fn print_detail(cat: &Catalog, d: &safelight_core::PhotoDetail) {
    let m = &d.metadata;
    let s = &d.summary;
    println!("{}  {}", s.id, s.file_name);
    let row = |k: &str, v: Option<String>| {
        if let Some(v) = v {
            println!("  {k:<10} {v}");
        }
    };
    row(
        "captured",
        m.capture_time.map(|t| {
            format!(
                "{}{}",
                t.format("%A, %B %-d %Y, %-I:%M:%S %p"),
                m.capture_offset
                    .as_deref()
                    .map(|o| format!(" ({o})"))
                    .unwrap_or_default()
            )
        }),
    );
    row(
        "camera",
        Some(
            format!(
                "{} {}",
                m.camera_make.as_deref().unwrap_or(""),
                m.camera_model.as_deref().unwrap_or("")
            )
            .trim()
            .to_owned(),
        )
        .filter(|s| !s.is_empty()),
    );
    row("lens", m.lens.clone());
    let exposure = [
        m.focal_length_mm.map(|f| format!("{f:.0}mm")),
        m.aperture.map(|a| format!("f/{a:.1}")),
        m.exposure_time.map(format_exposure_time),
        m.iso.map(|i| format!("ISO {i}")),
        m.exposure_bias
            .filter(|b| b.abs() > 0.01)
            .map(|b| format!("{b:+.1} EV")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("  ");
    row("exposure", Some(exposure).filter(|e| !e.is_empty()));
    row(
        "size",
        s.width.zip(s.height).map(|(w, h)| {
            format!(
                "{w} × {h} ({:.1} MP), {}",
                (w * h) as f64 / 1e6,
                s.kind.as_str()
            )
        }),
    );
    row(
        "gps",
        m.gps_lat
            .zip(m.gps_lon)
            .map(|(a, b)| format!("{a:.5}, {b:.5}")),
    );
    row(
        "rating",
        Some(format!(
            "{}  flag: {}  label: {}",
            stars(s.rating).trim_end(),
            s.flag,
            s.color_label.map(|l| l.as_str()).unwrap_or("none")
        )),
    );
    row("title", d.title.clone());
    row("caption", d.caption.clone());
    row(
        "keywords",
        Some(d.keywords.join(", ")).filter(|k| !k.is_empty()),
    );
    row(
        "in",
        Some(d.collections.join(", ")).filter(|k| !k.is_empty()),
    );
    for f in &d.files {
        row(
            "file",
            Some(format!(
                "{}  ({}){}",
                f.path,
                human_bytes(f.size),
                if f.missing { "  [MISSING]" } else { "" }
            )),
        );
    }
    row(
        "preview",
        cat.best_preview(s.id, 2048)
            .map(|p| p.display().to_string()),
    );
    row("imported", Some(d.imported_at.clone()));
}

/// A photo id, a range `10-20`, a comma list, or a file path.
fn resolve_all(cat: &Catalog, targets: &[String]) -> Result<Vec<PhotoId>> {
    let mut ids = Vec::new();
    for t in targets {
        for part in t.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            if let Some((a, b)) = part
                .split_once('-')
                .filter(|(a, b)| a.parse::<i64>().is_ok() && b.parse::<i64>().is_ok())
            {
                let (a, b): (i64, i64) = (a.parse()?, b.parse()?);
                ids.extend(a.min(b)..=a.max(b));
            } else {
                ids.push(resolve(cat, part)?);
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

fn resolve(cat: &Catalog, target: &str) -> Result<PhotoId> {
    if let Ok(id) = target.parse::<PhotoId>() {
        return Ok(id);
    }
    let path = Path::new(target);
    cat.photo_id_for_path(path)?
        .ok_or_else(|| anyhow!("{target} is not a photo id or a cataloged file"))
}

/// Prompt (twice) or read stdin for a new password, validate it, and hash it.
fn new_password_hash(from_stdin: bool) -> Result<String> {
    let password = if from_stdin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        let first = rpassword::prompt_password("New password: ")?;
        let again = rpassword::prompt_password("Repeat password: ")?;
        if first != again {
            bail!("passwords don't match");
        }
        first
    };
    safelight_server::auth::validate_password(&password).map_err(|e| anyhow!(e))?;
    safelight_server::auth::hash_password(&password).map_err(|e| anyhow!(e))
}

fn report_changed(n: u64, verb: &str) {
    println!("{verb} {n} photo{}", if n == 1 { "" } else { "s" });
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}
