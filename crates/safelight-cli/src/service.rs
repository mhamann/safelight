//! `safelight service`: run the server, or the agent that connects this computer to a
//! server (`--agent`), in the background whenever you're logged in, restarted if it
//! stops: a launchd agent on macOS, a systemd user service on Linux, and (agent only) a
//! logon entry on Windows.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

/// What runs in the background.
pub enum Role {
    /// `safelight serve`: this catalog on `addr`.
    Server {
        catalog: PathBuf,
        addr: SocketAddr,
        write_xmp: bool,
    },
    /// `safelight agent run` with this agent configuration.
    Agent { config: PathBuf },
}

/// What the service runs: this executable, in some role.
pub struct Spec {
    pub exe: PathBuf,
    pub role: Role,
}

/// Which service (`--agent` or not), for uninstall/status.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Which {
    Server,
    Agent,
}

impl Which {
    fn label(self) -> &'static str {
        match self {
            Which::Server => "app.safelight.server",
            Which::Agent => "app.safelight.agent",
        }
    }

    fn unit(self) -> &'static str {
        match self {
            Which::Server => "safelight.service",
            Which::Agent => "safelight-agent.service",
        }
    }

    fn log_name(self) -> &'static str {
        match self {
            Which::Server => "server.log",
            Which::Agent => "agent.log",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Which::Server => "Safelight photo library server",
            Which::Agent => "Safelight agent (connects this computer to a Safelight server)",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Which::Server => "the Safelight service",
            Which::Agent => "the Safelight agent service",
        }
    }

    fn install_hint(self) -> &'static str {
        match self {
            Which::Server => "`safelight service install`",
            Which::Agent => "`safelight service install --agent`",
        }
    }
}

impl Spec {
    pub fn which(&self) -> Which {
        match self.role {
            Role::Server { .. } => Which::Server,
            Role::Agent { .. } => Which::Agent,
        }
    }

    fn args(&self) -> Vec<String> {
        let mut args = vec![self.exe.display().to_string()];
        match &self.role {
            Role::Server {
                catalog,
                addr,
                write_xmp,
            } => {
                args.extend([
                    "--catalog".into(),
                    catalog.display().to_string(),
                    "serve".into(),
                    "--addr".into(),
                    addr.to_string(),
                ]);
                if *write_xmp {
                    args.push("--write-xmp".into());
                }
            }
            Role::Agent { config } => args.extend([
                "agent".into(),
                "--config".into(),
                config.display().to_string(),
                "run".into(),
            ]),
        }
        args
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
    let label = spec.which().label();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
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
        "[Unit]\nDescription={}\nAfter=network-online.target\nWants=network-online.target\n\n\
         [Service]\nExecStart={}\nRestart=always\nRestartSec=3\n\n\
         [Install]\nWantedBy=default.target\n",
        spec.which().description(),
        exec.join(" ")
    )
}

fn uid() -> Result<String> {
    Ok(run(Command::new("id").arg("-u"))?.trim().to_owned())
}

fn plist_path(which: Which) -> Result<PathBuf> {
    Ok(home()?
        .join("Library/LaunchAgents")
        .join(format!("{}.plist", which.label())))
}

fn unit_path(which: Which) -> Result<PathBuf> {
    Ok(home()?.join(".config/systemd/user").join(which.unit()))
}

/// Windows: where the agent logs, and the per-user logon entry that starts it (no
/// administrator rights needed). `conhost --headless` runs it without a console window.
#[cfg_attr(not(windows), allow(dead_code))]
mod windows {
    use super::*;

    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE: &str = "Safelight Agent";

    pub fn log_path() -> Result<PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA").context("no LOCALAPPDATA folder")?;
        Ok(PathBuf::from(base).join("Safelight").join("agent.log"))
    }

    /// The logon command line: quoted arguments, logging to a file.
    pub fn command_line(spec: &Spec, log: &Path) -> String {
        let quote = |a: &str| {
            if a.contains([' ', '"']) || a.is_empty() {
                format!("\"{}\"", a.replace('"', "\\\""))
            } else {
                a.to_owned()
            }
        };
        let mut args = spec.args();
        args.extend(["--log-file".into(), log.display().to_string()]);
        let args: Vec<String> = args.iter().map(|a| quote(a)).collect();
        format!("conhost.exe --headless {}", args.join(" "))
    }

    #[cfg(not(windows))]
    pub fn install(_: &Spec) -> Result<String> {
        bail!("not Windows")
    }

    #[cfg(windows)]
    pub fn install(spec: &Spec) -> Result<String> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        if crate::win_service::state()?.is_some() {
            bail!(
                "the agent is installed as a Windows service; update it with `safelight service install --agent --at-boot`, or remove it first with `safelight service uninstall --agent`"
            );
        }
        let log = log_path()?;
        std::fs::create_dir_all(log.parent().expect("has a parent"))?;
        let line = command_line(spec, &log);
        run(Command::new("reg").args([
            "add", RUN_KEY, "/v", VALUE, "/t", "REG_SZ", "/d", &line, "/f",
        ]))?;
        // Stop a running one, then start the new one now rather than at next logon.
        stop();
        let args = spec.args();
        Command::new(&args[0])
            .args(&args[1..])
            .arg("--log-file")
            .arg(&log)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("starting the agent")?;
        Ok(format!(
            "installed: starts when you log in (log: {})",
            log.display()
        ))
    }

    /// End running agents (`safelight.exe agent ... run`), leaving the Windows service
    /// and other safelight processes alone.
    fn stop() {
        let _ = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "Get-CimInstance Win32_Process -Filter \"Name='safelight.exe'\" | \
                 Where-Object { $_.CommandLine -match ' agent ' -and $_.CommandLine -match ' run' -and $_.CommandLine -notmatch ' --service' } | \
                 ForEach-Object { Stop-Process -Id $_.ProcessId -Force }",
            ])
            .output();
    }

    /// Remove the logon entry and end the agent it started.
    pub fn remove() {
        let _ = run(Command::new("reg").args(["delete", RUN_KEY, "/v", VALUE, "/f"]));
        stop();
    }

    pub fn uninstall() -> Result<String> {
        #[cfg(windows)]
        if let Some(message) = crate::win_service::uninstall()? {
            return Ok(message);
        }
        remove();
        Ok("removed the Safelight agent's logon entry".into())
    }

    pub fn status() -> Result<String> {
        #[cfg(windows)]
        if let Some(state) = crate::win_service::state()? {
            return Ok(format!(
                "installed as a Windows service; {}",
                format!("{state:?}").to_lowercase()
            ));
        }
        match run(Command::new("reg").args(["query", RUN_KEY, "/v", VALUE])) {
            Ok(_) => Ok(format!(
                "installed: starts when you log in (log: {})",
                log_path()?.display()
            )),
            Err(_) => Ok("not installed (`safelight service install --agent`)".into()),
        }
    }
}

/// Remove the agent's logon entry (its Windows service replaces it).
#[cfg(windows)]
pub fn remove_logon_entry() {
    windows::remove();
}

/// Install the agent as a Windows service, which starts with the computer.
pub fn install_at_boot(spec: &Spec) -> Result<String> {
    #[cfg(windows)]
    if let Role::Agent { config } = &spec.role {
        return crate::win_service::install(&spec.exe, config);
    }
    let _ = spec;
    bail!("--at-boot is for the agent on Windows (elsewhere it starts when you log in)")
}

pub fn install(spec: &Spec) -> Result<String> {
    let which = spec.which();
    let label = which.label();
    if cfg!(windows) && which == Which::Agent {
        windows::install(spec)
    } else if cfg!(target_os = "macos") {
        let log_dir = home()?.join("Library/Logs/Safelight");
        std::fs::create_dir_all(&log_dir)?;
        let plist = plist_path(which)?;
        std::fs::create_dir_all(plist.parent().expect("has a parent"))?;
        let target = format!("gui/{}", uid()?);
        // Replace a running one, waiting until it's gone (bootstrapping while it's
        // still unloading fails with an I/O error).
        let service = format!("{target}/{label}");
        if run(Command::new("launchctl").args(["bootout", &service])).is_ok() {
            for _ in 0..50 {
                if run(Command::new("launchctl").args(["print", &service])).is_err() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        let log = log_dir.join(which.log_name());
        std::fs::write(&plist, launchd_plist(spec, &log))?;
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
            log.display()
        ))
    } else if cfg!(target_os = "linux") {
        let unit = unit_path(which)?;
        std::fs::create_dir_all(unit.parent().expect("has a parent"))?;
        std::fs::write(&unit, systemd_unit(spec))?;
        run(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
        run(Command::new("systemctl").args(["--user", "enable", "--now", which.unit()]))?;
        run(Command::new("systemctl").args(["--user", "restart", which.unit()]))?;
        Ok(format!(
            "installed {} (log: journalctl --user -u {})",
            unit.display(),
            which.unit()
        ))
    } else {
        bail!(
            "the Safelight server runs as a service on macOS and Linux; on Windows, run `safelight serve` from Task Scheduler"
        )
    }
}

pub fn uninstall(which: Which) -> Result<String> {
    if cfg!(windows) && which == Which::Agent {
        windows::uninstall()
    } else if cfg!(target_os = "macos") {
        let _ = run(Command::new("launchctl")
            .args(["bootout", &format!("gui/{}/{}", uid()?, which.label())]));
        let plist = plist_path(which)?;
        if plist.exists() {
            std::fs::remove_file(&plist)?;
        }
        Ok(format!("removed {}", which.noun()))
    } else if cfg!(target_os = "linux") {
        let _ = run(Command::new("systemctl").args(["--user", "disable", "--now", which.unit()]));
        let unit = unit_path(which)?;
        if unit.exists() {
            std::fs::remove_file(&unit)?;
        }
        let _ = run(Command::new("systemctl").args(["--user", "daemon-reload"]));
        Ok(format!("removed {}", which.noun()))
    } else {
        bail!("the Safelight server runs as a service on macOS and Linux")
    }
}

pub fn status(which: Which) -> Result<String> {
    if cfg!(windows) && which == Which::Agent {
        windows::status()
    } else if cfg!(target_os = "macos") {
        let service = format!("gui/{}/{}", uid()?, which.label());
        match run(Command::new("launchctl").args(["print", &service])) {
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
                    plist_path(which)?.display(),
                    field("state"),
                    field("pid")
                ))
            }
            Err(_) => Ok(format!("not installed ({})", which.install_hint())),
        }
    } else if cfg!(target_os = "linux") {
        let out = Command::new("systemctl")
            .args(["--user", "is-active", which.unit()])
            .output()?;
        Ok(format!(
            "{}: {}",
            which.unit(),
            String::from_utf8_lossy(&out.stdout).trim()
        ))
    } else {
        bail!("the Safelight server runs as a service on macOS and Linux")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Spec {
        Spec {
            exe: "/Users/me/.cargo/bin/safelight".into(),
            role: Role::Server {
                catalog: "/Users/me/Library/Application Support/Safelight/catalog.sqlite".into(),
                addr: "127.0.0.1:7420".parse().unwrap(),
                write_xmp: false,
            },
        }
    }

    fn agent() -> Spec {
        Spec {
            exe: r"C:\Program Files\Safelight\safelight.exe".into(),
            role: Role::Agent {
                config: r"C:\Users\Ana\AppData\Roaming\safelight\Safelight\config\agent.json"
                    .into(),
            },
        }
    }

    #[test]
    fn agent_service_runs_the_agent_under_its_own_name() {
        let p = launchd_plist(&agent(), Path::new("/tmp/agent.log"));
        assert!(p.contains("<string>app.safelight.agent</string>"));
        assert!(p.contains("<string>agent</string>\n    <string>--config</string>"));
        assert!(p.ends_with("</plist>\n"));
        let u = systemd_unit(&agent());
        assert!(u.contains("Description=Safelight agent"), "{u}");
        assert!(u.contains(" agent --config "), "{u}");
        let line = windows::command_line(
            &agent(),
            Path::new(r"C:\Users\Ana\AppData\Local\Safelight\agent.log"),
        );
        assert_eq!(
            line,
            r#"conhost.exe --headless "C:\Program Files\Safelight\safelight.exe" agent --config C:\Users\Ana\AppData\Roaming\safelight\Safelight\config\agent.json run --log-file C:\Users\Ana\AppData\Local\Safelight\agent.log"#
        );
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
