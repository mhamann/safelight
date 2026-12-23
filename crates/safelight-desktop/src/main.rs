//! Safelight as a desktop app: the server runs inside the app, on a private port of
//! this machine, and the web app opens in a native window, signed in to the library's
//! first account with a secret made at each launch (no password on your own
//! computer). Everything else is the same app as in the browser; the browser can
//! still be used alongside (`safelight serve` is not needed while the app runs, but
//! the app's server only listens on 127.0.0.1).
//!
//! The library is `$SAFELIGHT_CATALOG`, else the same default as the CLI's.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tauri::Manager;
use tauri::webview::{DownloadEvent, WebviewWindowBuilder};

fn default_catalog() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("SAFELIGHT_CATALOG") {
        return Ok(p.into());
    }
    let dirs = directories::ProjectDirs::from("", "", "Safelight").context("no home directory")?;
    std::fs::create_dir_all(dirs.data_dir())?;
    Ok(dirs.data_dir().join("catalog.sqlite"))
}

/// The built web app: bundled with the app, or (running from the source tree) the
/// web crate's `trunk build` output.
fn web_dir(resources: Option<PathBuf>) -> Option<PathBuf> {
    let bundled = resources.map(|r| r.join("web"));
    let dev = Path::new(env!("CARGO_MANIFEST_DIR")).join("../safelight-web/dist");
    [bundled, Some(dev)]
        .into_iter()
        .flatten()
        .find(|d| d.join("index.html").is_file())
}

fn secret() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS random number generator");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Start the server on a free local port, in the background; returns the port.
fn start_server(catalog: PathBuf, web_dir: Option<PathBuf>, token: String) -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let config = safelight_server::ServerConfig {
        catalog,
        addr: listener.local_addr()?,
        web_dir,
        readers: 4,
        scan_on_start: false,
        secure_cookies: false,
        proxy_cache_bytes: 4 << 30,
        local_token: Some(token),
        watch: true,
        write_xmp: false,
    };
    std::thread::Builder::new()
        .name("safelight-server".into())
        .spawn(move || {
            let run = || -> Result<()> {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(async {
                    let listener = tokio::net::TcpListener::from_std(listener)?;
                    // Runs until the app quits (and takes the thread with it).
                    safelight_server::serve_on(config, listener, std::future::pending()).await
                })
            };
            if let Err(e) = run() {
                tracing::error!("server stopped: {e:#}");
            }
        })?;
    Ok(port)
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("SAFELIGHT_LOG").unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("warn,rawler=error,safelight_server=info")
            }),
        )
        .with_writer(std::io::stderr)
        .init();
    let app = tauri::Builder::default()
        .setup(|app| {
            let catalog = default_catalog()?;
            let web = web_dir(app.path().resource_dir().ok());
            if web.is_none() {
                tracing::error!(
                    "the web app isn't built: run `trunk build` in crates/safelight-web"
                );
            }
            let token = secret();
            let port = start_server(catalog, web, token.clone())?;
            let url = format!("http://127.0.0.1:{port}/auth/local?token={token}");
            let downloads = app.path().download_dir().ok();
            WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::External(url.parse()?))
                .title("Safelight")
                .inner_size(1440.0, 900.0)
                .min_inner_size(720.0, 480.0)
                // Exports download into Downloads, under a free name.
                .on_download(move |_, event| {
                    if let DownloadEvent::Requested { url, destination } = event
                        && let Some(dir) = &downloads
                    {
                        let name = destination
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .filter(|n| !n.is_empty())
                            .or_else(|| {
                                url.path_segments()
                                    .and_then(|mut s| s.next_back().map(str::to_owned))
                            })
                            .unwrap_or_else(|| "Safelight export".into());
                        *destination = free_name(dir, &name);
                    }
                    true
                })
                .build()?;
            Ok(())
        })
        .build(tauri::generate_context!());
    match app {
        Ok(app) => app.run(|_, _| {}),
        Err(e) => {
            eprintln!("Safelight couldn't start: {e}");
            std::process::exit(1);
        }
    }
}

/// `dir/name`, or `dir/stem-2.ext`... if that's taken.
fn free_name(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    if !path.exists() {
        return path;
    }
    let p = Path::new(name);
    let stem = p.file_stem().map_or(name.into(), |s| s.to_string_lossy());
    let ext = p
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (2..)
        .map(|n| dir.join(format!("{stem}-{n}{ext}")))
        .find(|p| !p.exists())
        .expect("some name is free")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("sl-desktop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(free_name(&dir, "a.jpg"), dir.join("a.jpg"));
        std::fs::write(dir.join("a.jpg"), b"x").unwrap();
        assert_eq!(free_name(&dir, "a.jpg"), dir.join("a-2.jpg"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn secrets_are_long_and_fresh() {
        let (a, b) = (secret(), secret());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
