//! The agent as a Windows service (`safelight service install --agent --at-boot`):
//! starts with the computer, before anyone logs in, and is restarted if it crashes.
//!
//! It runs as LocalSystem, so nothing an ordinary program can change may decide what it
//! runs or shares: the program is copied to `%ProgramFiles%\Safelight` and its settings
//! move to `%ProgramData%\Safelight`, which only administrators can open. `safelight
//! agent ...` uses those settings while they're there (from an administrator terminal).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

const NAME: &str = "SafelightAgent";
const NEEDS_ADMIN: &str = "this needs an administrator terminal (right-click Terminal or \
                           PowerShell, Run as administrator)";

/// `ERROR_SERVICE_DOES_NOT_EXIST`.
const NO_SUCH_SERVICE: i32 = 1060;

fn os_code(e: &windows_service::Error) -> Option<i32> {
    match e {
        windows_service::Error::Winapi(e) => e.raw_os_error(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------
// Running

static CONFIG: OnceLock<PathBuf> = OnceLock::new();

windows_service::define_windows_service!(ffi_main, service_main);

/// Run as the service (`safelight agent run --service`): only Windows can start this.
pub fn run(config: PathBuf) -> Result<()> {
    let _ = CONFIG.set(config);
    windows_service::service_dispatcher::start(NAME, ffi_main)
        .context("only Windows' service manager can start this; use `safelight agent run`")
}

fn service_main(_args: Vec<OsString>) {
    if let Err(e) = serve() {
        tracing::error!("the agent service stopped: {e:#}");
    }
}

fn serve() -> Result<()> {
    let config = CONFIG.get().context("no settings given")?;
    let (stop, mut stopped) = tokio::sync::mpsc::unbounded_channel::<()>();
    let status = service_control_handler::register(NAME, move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    let report = |state, exit_code| {
        status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            },
            exit_code,
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        })
    };
    report(ServiceState::Running, ServiceExitCode::NO_ERROR)?;
    let ended = tokio::runtime::Runtime::new()
        .context("starting the async runtime")
        .and_then(|rt| {
            let ended = rt.block_on(async {
                tokio::select! {
                    ended = safelight_agent::run(config) => ended,
                    _ = stopped.recv() => Ok(()),
                }
            });
            // (Not waiting for a folder listing or upload in progress.)
            rt.shutdown_timeout(Duration::from_secs(2));
            ended
        });
    // Refused by the server (removed there...): a stop with an error, which Windows
    // doesn't restart the way it does a crash.
    let code = match &ended {
        Ok(()) => ServiceExitCode::NO_ERROR,
        Err(_) => ServiceExitCode::ServiceSpecific(1),
    };
    report(ServiceState::Stopped, code)?;
    ended
}

// ---------------------------------------------------------------------------------------
// Installing

fn program_dir() -> Result<PathBuf> {
    let base = std::env::var_os("ProgramFiles").context("no Program Files folder")?;
    Ok(PathBuf::from(base).join("Safelight"))
}

fn icacls(args: &[&str], path: &Path) -> Result<()> {
    let out = Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .context("running icacls")?;
    if !out.status.success() {
        bail!(
            "restricting {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    Ok(())
}

/// Create `dir` for administrators and the system only (whatever was there before).
fn lock_down(dir: &Path) -> Result<()> {
    if dir
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        bail!("{} is a link; remove it first", dir.display());
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // Well-known SIDs, so this works in any language: S-1-5-32-544 Administrators,
    // S-1-5-18 SYSTEM. Owner first (an owner can always change permissions), then drop
    // everything granted, then grant just these two.
    icacls(&["/setowner", "*S-1-5-32-544", "/T", "/Q"], dir)?;
    icacls(&["/reset", "/T", "/Q"], dir)?;
    icacls(
        &[
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-32-544:(OI)(CI)F",
            "*S-1-5-18:(OI)(CI)F",
            "/Q",
        ],
        dir,
    )
}

fn manager(access: ServiceManagerAccess) -> Result<ServiceManager> {
    ServiceManager::local_computer(None::<&str>, access).map_err(|e| {
        if os_code(&e) == Some(5) {
            anyhow::anyhow!(NEEDS_ADMIN)
        } else {
            anyhow::Error::new(e).context("reaching Windows' service manager")
        }
    })
}

/// Stop and delete the service, waiting until it's gone. Whether there was one.
fn remove(manager: &ServiceManager) -> Result<bool> {
    let service = match manager.open_service(
        NAME,
        ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
    ) {
        Ok(s) => s,
        Err(e) if os_code(&e) == Some(NO_SUCH_SERVICE) => return Ok(false),
        Err(e) if os_code(&e) == Some(5) => bail!(NEEDS_ADMIN),
        Err(e) => return Err(e).context("opening the service"),
    };
    if service.query_status()?.current_state != ServiceState::Stopped {
        let _ = service.stop();
        let since = Instant::now();
        while service.query_status()?.current_state != ServiceState::Stopped {
            if since.elapsed() > Duration::from_secs(30) {
                bail!("the running service didn't stop");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    service.delete().context("removing the service")?;
    drop(service);
    let since = Instant::now();
    while manager
        .open_service(NAME, ServiceAccess::QUERY_STATUS)
        .is_ok()
    {
        if since.elapsed() > Duration::from_secs(10) {
            bail!(
                "the old service is still being removed (close Services if it's open) and try again"
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(true)
}

/// Copy with a few tries: a program that just ended can stay locked for a moment.
fn copy_program(from: &Path, to: &Path) -> Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::copy(from, to) {
            Ok(_) => return Ok(()),
            Err(_) if tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => return Err(e).with_context(|| format!("copying to {}", to.display())),
        }
    }
}

/// Move the agent settings at `from` (and its tailnet keys) into folder `to`. The old
/// ones stay until [`forget`], so a failed install leaves things as they were.
fn move_settings(from: &Path, to: &Path) -> Result<PathBuf> {
    let target = to.join("agent.json");
    let mut config = safelight_agent::Config::load(from)?;
    if from == target {
        return Ok(target);
    }
    if let Some(t) = &mut config.tailnet {
        let keys = to.join("tailnet-keys.json");
        std::fs::copy(&t.key_file, &keys)
            .with_context(|| format!("copying {}", t.key_file.display()))?;
        t.key_file = keys;
    }
    config.save(&target)?;
    Ok(target)
}

fn forget(settings: &Path) {
    if let Ok(config) = safelight_agent::Config::load(settings)
        && let Some(t) = config.tailnet
    {
        let _ = std::fs::remove_file(t.key_file);
    }
    let _ = std::fs::remove_file(settings);
}

/// The last lines of the service's log, for saying why it didn't start.
fn log_tail(log: &Path) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(5)..].join("\n")
}

/// Install (or update) and start the service, running `exe`'s program with the agent
/// settings at `config`. If that fails the first time, things are left as they were.
pub fn install(exe: &Path, config: &Path) -> Result<String> {
    let manager = manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    let settings_dir = safelight_agent::service_config_dir().context("no ProgramData folder")?;
    // (Fail on unreadable settings before touching anything.)
    safelight_agent::Config::load(config)?;
    let updating = remove(&manager)? || config.starts_with(&settings_dir);
    let message = install_in(&manager, exe, config, &settings_dir);
    match &message {
        Ok(_) => {
            // One agent at a time: this replaces the logon entry.
            crate::service::remove_logon_entry();
            if !config.starts_with(&settings_dir) {
                forget(config);
            }
        }
        // (An update's settings are only there: keep them.)
        Err(_) if !updating => {
            let _ = remove(&manager);
            let _ = std::fs::remove_dir_all(&settings_dir);
        }
        Err(_) => {}
    }
    message
}

fn install_in(
    manager: &ServiceManager,
    exe: &Path,
    config: &Path,
    settings_dir: &Path,
) -> Result<String> {
    let program = program_dir()?.join("safelight.exe");
    if exe != program {
        std::fs::create_dir_all(program_dir()?)?;
        copy_program(exe, &program)?;
    }
    lock_down(settings_dir)?;
    let settings = move_settings(config, settings_dir)?;
    let log = settings_dir.join("agent.log");
    let service = manager
        .create_service(
            &ServiceInfo {
                name: NAME.into(),
                display_name: "Safelight Agent".into(),
                service_type: ServiceType::OWN_PROCESS,
                start_type: ServiceStartType::AutoStart,
                error_control: ServiceErrorControl::Normal,
                executable_path: program.clone(),
                launch_arguments: vec![
                    "agent".into(),
                    "--config".into(),
                    settings.clone().into(),
                    "run".into(),
                    "--service".into(),
                    "--log-file".into(),
                    log.clone().into(),
                ],
                dependencies: vec![],
                account_name: None,
                account_password: None,
            },
            ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_STATUS,
        )
        .context("creating the service")?;
    // Niceties: the service works without them.
    let _ = service.set_description(
        "Connects this computer to a Safelight photo library, so its memory cards, drives and shared folders can be browsed and imported from it.",
    );
    let restart = |s| ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: Duration::from_secs(s),
    };
    if let Err(e) = service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 3600)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart(5), restart(30), restart(60)]),
    }) {
        tracing::warn!("the service won't be restarted if it crashes: {e}");
    }
    service.start::<&str>(&[]).context("starting the service")?;
    let since = Instant::now();
    loop {
        match service.query_status()?.current_state {
            ServiceState::Running => break,
            ServiceState::Stopped => bail!("the service stopped right away:\n{}", log_tail(&log)),
            _ if since.elapsed() > Duration::from_secs(20) => {
                bail!("the service didn't start in time:\n{}", log_tail(&log))
            }
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    }
    Ok(format!(
        "installed the {NAME} service: starts with Windows (log: {})\nIts settings are now in {}: run `safelight agent share` and the like from an administrator terminal.",
        log.display(),
        settings.display()
    ))
}

/// Remove the service, giving its settings back to this user. `None`: there's none.
pub fn uninstall() -> Result<Option<String>> {
    if state()?.is_none() {
        return Ok(None);
    }
    remove(&manager(ServiceManagerAccess::CONNECT)?)?;
    let mut message = "removed the Safelight agent service".to_owned();
    if let Some(dir) = safelight_agent::service_config_dir() {
        let settings = dir.join("agent.json");
        if settings.is_file() {
            let user = safelight_agent::user_config_path()?;
            let user_dir = user.parent().context("no settings folder")?;
            std::fs::create_dir_all(user_dir)?;
            move_settings(&settings, user_dir)?;
            message += &format!("; still paired (settings: {})", user.display());
        }
        std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
    }
    // (Fails when this is that very program; it does no harm there.)
    let _ = std::fs::remove_dir_all(program_dir()?);
    Ok(Some(message))
}

/// The service's state (`None`: not installed).
pub fn state() -> Result<Option<ServiceState>> {
    match manager(ServiceManagerAccess::CONNECT)?.open_service(NAME, ServiceAccess::QUERY_STATUS) {
        Ok(s) => Ok(Some(s.query_status()?.current_state)),
        Err(e) if os_code(&e) == Some(NO_SUCH_SERVICE) => Ok(None),
        Err(e) => Err(e).context("opening the service"),
    }
}
