//! `safelight service`: run the server in the background whenever you're logged in,
//! restarted if it stops: a launchd agent on macOS, a systemd user service on Linux.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

const LABEL: &str = "app.safelight.server";

/// What the service runs: this executable, serving `catalog` on `addr`.
pub struct Spec {
    pub exe: PathBuf,
    pub catalog: PathBuf,
    pub addr: SocketAddr,
}

impl Spec {
    fn args(&self) -> Vec<String> {
        vec![
            self.exe.display().to_string(),
            "--catalog".into(),
            self.catalog.display().to_string(),
            "serve".into(),
            "--addr".into(),
            self.addr.to_string(),
        ]
    }
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("no home directory")
}

fn run(cmd: &mut Command) -> Result<String> {
    let out = cmd
        .output()
        .with_context(|| format!("running {:?}", cmd.get_program()))?;
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        bail!("{:?} failed: {}", cmd.get_program(), text.trim());
    }
    Ok(text)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The launchd agent's property list.
pub fn launchd_plist(spec: &Spec, log: &Path) -> String {
    let args: String = spec
        .args()
        .iter()
        .map(|a| format!("    <string>{}</string>\n", xml_escape(a)))
        .collect();
    let log = xml_escape(&log.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
{args}  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

/// The systemd user unit.
pub fn systemd_unit(spec: &Spec) -> String {
    let quote = |a: &String| {
        if a.contains([' ', '"', '\\']) {
            format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
        } else {
            a.clone()
        }
    };
    let exec: Vec<String> = spec.args().iter().map(quote).collect();
    format!(
        "[Unit]\nDescription=Safelight photo library server\nAfter=network.target\n\n\
         [Service]\nExecStart={}\nRestart=always\nRestartSec=3\n\n\
         [Install]\nWantedBy=default.target\n",
        exec.join(" ")
    )
}

fn uid() -> Result<String> {
    Ok(run(Command::new("id").arg("-u"))?.trim().to_owned())
}

fn plist_path() -> Result<PathBuf> {
    Ok(home()?
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist")))
}

fn unit_path() -> Result<PathBuf> {
    Ok(home()?.join(".config/systemd/user/safelight.service"))
}

pub fn install(spec: &Spec) -> Result<String> {
    if cfg!(target_os = "macos") {
        let log_dir = home()?.join("Library/Logs/Safelight");
        std::fs::create_dir_all(&log_dir)?;
        let plist = plist_path()?;
        std::fs::create_dir_all(plist.parent().expect("has a parent"))?;
        let target = format!("gui/{}", uid()?);
        // Replace a running one, waiting until it's gone (bootstrapping while it's
        // still unloading fails with an I/O error).
        let service = format!("{target}/{LABEL}");
        if run(Command::new("launchctl").args(["bootout", &service])).is_ok() {
            for _ in 0..50 {
                if run(Command::new("launchctl").args(["print", &service])).is_err() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        std::fs::write(&plist, launchd_plist(spec, &log_dir.join("server.log")))?;
        // (Retried once: launchd can still be settling.)
        let bootstrap = || {
            run(Command::new("launchctl")
                .args(["bootstrap", &target])
                .arg(&plist))
        };
        if bootstrap().is_err() {
            std::thread::sleep(std::time::Duration::from_secs(1));
            bootstrap()?;
        }
        Ok(format!(
            "installed {} (log: {})",
            plist.display(),
            log_dir.join("server.log").display()
        ))
    } else if cfg!(target_os = "linux") {
        let unit = unit_path()?;
        std::fs::create_dir_all(unit.parent().expect("has a parent"))?;
        std::fs::write(&unit, systemd_unit(spec))?;
        run(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
        run(Command::new("systemctl").args(["--user", "enable", "--now", "safelight.service"]))?;
        run(Command::new("systemctl").args(["--user", "restart", "safelight.service"]))?;
        Ok(format!(
            "installed {} (log: journalctl --user -u safelight)",
            unit.display()
        ))
    } else {
        bail!(
            "`safelight service` supports macOS and Linux; on Windows, run `safelight serve` from Task Scheduler"
        )
    }
}

pub fn uninstall() -> Result<String> {
    if cfg!(target_os = "macos") {
        let _ =
            run(Command::new("launchctl").args(["bootout", &format!("gui/{}/{LABEL}", uid()?)]));
        let plist = plist_path()?;
        if plist.exists() {
            std::fs::remove_file(&plist)?;
        }
        Ok("removed the Safelight service".into())
    } else if cfg!(target_os = "linux") {
        let _ = run(Command::new("systemctl").args([
            "--user",
            "disable",
            "--now",
            "safelight.service",
        ]));
        let unit = unit_path()?;
        if unit.exists() {
            std::fs::remove_file(&unit)?;
        }
        let _ = run(Command::new("systemctl").args(["--user", "daemon-reload"]));
        Ok("removed the Safelight service".into())
    } else {
        bail!("`safelight service` supports macOS and Linux")
    }
}

pub fn status() -> Result<String> {
    if cfg!(target_os = "macos") {
        match run(Command::new("launchctl").args(["print", &format!("gui/{}/{LABEL}", uid()?)])) {
            Ok(text) => {
                let field = |name: &str| {
                    text.lines()
                        .map(str::trim)
                        .find_map(|l| l.strip_prefix(&format!("{name} = ")))
                        .unwrap_or("?")
                        .to_owned()
                };
                Ok(format!(
                    "installed ({}); state {}, pid {}",
                    plist_path()?.display(),
                    field("state"),
                    field("pid")
                ))
            }
            Err(_) => Ok("not installed (`safelight service install`)".into()),
        }
    } else if cfg!(target_os = "linux") {
        let out = Command::new("systemctl")
            .args(["--user", "is-active", "safelight.service"])
            .output()?;
        Ok(format!(
            "safelight.service: {}",
            String::from_utf8_lossy(&out.stdout).trim()
        ))
    } else {
        bail!("`safelight service` supports macOS and Linux")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Spec {
        Spec {
            exe: "/Users/me/.cargo/bin/safelight".into(),
            catalog: "/Users/me/Library/Application Support/Safelight/catalog.sqlite".into(),
            addr: "127.0.0.1:7420".parse().unwrap(),
        }
    }

    #[test]
    fn launchd_agent_runs_the_server_and_keeps_it_alive() {
        let p = launchd_plist(&spec(), Path::new("/tmp/log & more.log"));
        assert!(p.contains("<string>app.safelight.server</string>"));
        assert!(p.contains(
            "<string>/Users/me/Library/Application Support/Safelight/catalog.sqlite</string>"
        ));
        assert!(p.contains("<string>serve</string>\n    <string>--addr</string>\n    <string>127.0.0.1:7420</string>"));
        assert!(p.contains("<key>KeepAlive</key>\n  <true/>"));
        assert!(p.contains("/tmp/log &amp; more.log"), "escaped");
    }

    #[test]
    fn systemd_unit_quotes_paths_with_spaces() {
        let u = systemd_unit(&spec());
        assert!(u.contains(
            "ExecStart=/Users/me/.cargo/bin/safelight --catalog \"/Users/me/Library/Application Support/Safelight/catalog.sqlite\" serve --addr 127.0.0.1:7420"
        ), "{u}");
        assert!(u.contains("Restart=always"));
    }
}
