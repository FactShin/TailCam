//! Register, remove and control the TailCam background service.
//!
//! Ported from `src/tailcam/service/installer.py`. A *user* service on every
//! platform, so no root is required:
//!
//! - Linux: systemd user unit at `~/.config/systemd/user/tailcam.service`
//! - macOS: launchd agent at `~/Library/LaunchAgents/com.tailcam.plist`
//! - Windows: a Scheduled Task named `TailCam` that runs at logon
//!
//! The names are the ones 1.x registered, so installing over a 1.x service
//! rewrites it to launch this executable instead of adding a second service
//! that fights the first for the port.
//!
//! Rename migration: installs made under the AnyCam name registered
//! `anycam.service` / `com.anycam` / task `AnyCam`. Installing removes those,
//! and the control commands (start, stop, restart) operate on whichever unit
//! is present.
//!
//! All three back ends are compiled on every platform and reach the service
//! manager only through [`Runner`], so their generated files and command
//! lines are tested wherever the tests run.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use tailcam_core::config::AppConfig;
use tailcam_core::paths::{self, Paths};
use tailcam_core::proc;

use crate::probe;
use crate::term::{say, Paint, Style};

pub mod linux;
pub mod macos;
pub mod readiness;
pub mod windows;

const NOT_INSTALLED: &str = "Service not installed — run `tailcam install-service` first.";

/// How the back ends run `systemctl`, `launchctl` and `powershell`.
pub trait Runner {
    /// Run with output captured. `Err` carries what the command printed on
    /// standard error, or its exit status when it printed nothing.
    fn checked(&mut self, argv: &[&str]) -> Result<(), String>;
    /// Run with output going to the user's terminal, for steps that are
    /// allowed to fail. Returns whether the command succeeded.
    fn run(&mut self, argv: &[&str]) -> bool;
}

/// The real service manager. Commands are not given a time limit: stopping
/// the service waits for every recording to be finalized.
pub struct System;

impl Runner for System {
    fn checked(&mut self, argv: &[&str]) -> Result<(), String> {
        let Some((program, args)) = argv.split_first() else { return Ok(()) };
        let output = proc::hidden(program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|err| format!("could not run {program}: {err}"))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let reason = match (stderr.is_empty(), output.status.code()) {
            (false, _) => stderr,
            (true, Some(code)) => format!("exit code {code}"),
            (true, None) => "stopped by a signal".to_string(),
        };
        tracing::warn!("{} failed: {reason}", argv.join(" "));
        Err(reason)
    }

    fn run(&mut self, argv: &[&str]) -> bool {
        let Some((program, args)) = argv.split_first() else { return true };
        proc::hidden(program).args(args).status().is_ok_and(|status| status.success())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    Systemd,
    Launchd,
    ScheduledTask,
}

impl Platform {
    fn current() -> Self {
        if cfg!(windows) {
            Self::ScheduledTask
        } else if cfg!(target_os = "macos") {
            Self::Launchd
        } else {
            Self::Systemd
        }
    }
}

fn home() -> PathBuf {
    paths::expand_user("~")
}

/// The program the service starts: this executable, by its real path, so the
/// service does not depend on `PATH` or on a symlink that may be removed.
fn service_executable() -> Result<PathBuf, String> {
    let current = std::env::current_exe()
        .map_err(|err| format!("cannot tell where this executable is: {err}"))?;
    // `resolve` follows symlinks like `canonicalize` and returns the usual
    // `C:\...` form on Windows rather than `\\?\C:\...`.
    Ok(tailcam_core::disk::resolve(&current))
}

/// A path as text for a unit file or a command line. Refused when it is not
/// valid Unicode: a lossy copy would name a different file.
fn text(path: &Path) -> Result<&str, String> {
    path.to_str().ok_or_else(|| format!("the path {} is not valid Unicode", path.display()))
}

/// Write the service definition for this executable and (re)start it.
/// Returns what to tell the user; a message starting `FAILED` is an error.
pub fn install() -> String {
    let executable = match service_executable() {
        Ok(executable) => executable,
        Err(reason) => return format!("FAILED: {reason}"),
    };
    let runner = &mut System;
    let installed = match Platform::current() {
        Platform::ScheduledTask => {
            text(&windows::launcher(&executable)).map(|program| windows::install(program, runner))
        }
        Platform::Launchd => text(&executable).map(|exe| macos::install(&home(), exe, runner)),
        Platform::Systemd => text(&executable).map(|exe| linux::install(&home(), exe, runner)),
    };
    installed.unwrap_or_else(|reason| format!("FAILED: {reason}"))
}

pub fn uninstall() -> String {
    let runner = &mut System;
    match Platform::current() {
        Platform::ScheduledTask => windows::uninstall(runner),
        Platform::Launchd => macos::uninstall(&home(), runner),
        Platform::Systemd => linux::uninstall(&home(), runner),
    }
}

/// Whether a TailCam (or legacy AnyCam) service is registered.
pub fn is_installed() -> bool {
    match Platform::current() {
        // Whether the task exists is checked by the scheduler itself.
        Platform::ScheduledTask => true,
        Platform::Launchd => macos::is_installed(&home()),
        Platform::Systemd => linux::is_installed(&home()),
    }
}

/// Start the background service.
pub fn start() -> String {
    if !is_installed() {
        return NOT_INSTALLED.to_string();
    }
    let runner = &mut System;
    match Platform::current() {
        Platform::ScheduledTask => windows::start(runner),
        Platform::Launchd => macos::start(&home(), runner),
        Platform::Systemd => linux::start(&home(), runner),
    }
}

/// Stop the background service (it starts again at the next login or boot).
pub fn stop() -> String {
    if !is_installed() {
        return NOT_INSTALLED.to_string();
    }
    let runner = &mut System;
    match Platform::current() {
        Platform::ScheduledTask => windows::stop(runner),
        Platform::Launchd => macos::stop(&home(), runner),
        Platform::Systemd => linux::stop(&home(), runner),
    }
}

/// Restart the background service (after changing the config, say).
pub fn restart() -> String {
    if !is_installed() {
        return NOT_INSTALLED.to_string();
    }
    let runner = &mut System;
    match Platform::current() {
        Platform::ScheduledTask => windows::restart(runner),
        Platform::Launchd => macos::restart(&home(), runner),
        Platform::Systemd => linux::restart(&home(), runner),
    }
}

/// Write `content` to `path`, creating the directory it lives in.
fn write_definition(path: &Path, content: &str) -> Result<(), String> {
    let failed = |err: std::io::Error| format!("could not write {}: {err}", path.display());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    std::fs::write(path, content).map_err(failed)
}

// -- the commands -----------------------------------------------------------

/// `tailcam install-service`
pub fn install_command() -> ExitCode {
    let message = install();
    say!(std::io::stdout(), "{message}");
    if message.starts_with("FAILED") {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// `tailcam uninstall-service`
pub fn uninstall_command() -> ExitCode {
    say!(std::io::stdout(), "{}", uninstall());
    ExitCode::SUCCESS
}

/// Say whether the server came up on its configured port.
fn report_server() -> ExitCode {
    let port = match AppConfig::load(Paths::from_env().config_file()) {
        Ok(config) => config.server.port,
        Err(err) => {
            say!(std::io::stderr(), "{err}");
            return ExitCode::FAILURE;
        }
    };
    let style = Style::for_stdout();
    let mut out = std::io::stdout();
    if probe::wait_for_server(port, Duration::from_secs(8)) {
        let url = style.paint(Paint::Cyan, &format!("http://localhost:{port}/"));
        say!(out, "{} Serving on {url}", style.paint(Paint::Green, "✓"));
    } else {
        say!(
            out,
            "{} Server not answering on :{port} yet — check `tailcam doctor`.",
            style.paint(Paint::Yellow, "!")
        );
    }
    ExitCode::SUCCESS
}

fn control(action: fn() -> String, reports: bool) -> ExitCode {
    let message = action();
    say!(std::io::stdout(), "{message}");
    if reports && !message.contains("install-service") {
        return report_server();
    }
    ExitCode::SUCCESS
}

/// `tailcam start`
pub fn start_command() -> ExitCode {
    control(start, true)
}

/// `tailcam stop`
pub fn stop_command() -> ExitCode {
    control(stop, false)
}

/// `tailcam restart`
pub fn restart_command() -> ExitCode {
    control(restart, true)
}

/// A [`Runner`] that records what it was asked to run and fails on request.
#[cfg(test)]
pub mod testing {
    use super::Runner;

    #[derive(Default)]
    pub struct Recorder {
        pub calls: Vec<String>,
        /// Any command line containing one of these fails.
        pub failing: Vec<&'static str>,
    }

    impl Recorder {
        fn record(&mut self, argv: &[&str]) -> bool {
            let line = argv.join(" ");
            let fails = self.failing.iter().any(|needle| line.contains(needle));
            self.calls.push(line);
            !fails
        }
    }

    impl Runner for Recorder {
        fn checked(&mut self, argv: &[&str]) -> Result<(), String> {
            if self.record(argv) {
                Ok(())
            } else {
                Err("Failed to connect to bus: No medium found".to_string())
            }
        }

        fn run(&mut self, argv: &[&str]) -> bool {
            self.record(argv)
        }
    }

    /// A fresh directory standing in for the user's home.
    pub fn scratch_home(name: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tailcam-cli-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_runner_reports_why_a_command_failed() {
        let mut system = System;
        assert_eq!(
            system.checked(&["definitely-not-a-program-xyz"]).unwrap_err().split(':').next(),
            Some("could not run definitely-not-a-program-xyz")
        );
        assert!(!system.run(&["definitely-not-a-program-xyz"]));
        #[cfg(unix)]
        {
            assert_eq!(system.checked(&["sh", "-c", "exit 0"]), Ok(()));
            assert_eq!(
                system.checked(&["sh", "-c", "echo ' no bus ' >&2; exit 1"]),
                Err("no bus".to_string())
            );
            assert_eq!(system.checked(&["sh", "-c", "exit 3"]), Err("exit code 3".to_string()));
            assert!(system.run(&["sh", "-c", "exit 0"]) && !system.run(&["sh", "-c", "exit 1"]));
        }
    }

    #[test]
    fn the_service_starts_this_executable_by_its_real_path() {
        let executable = service_executable().unwrap();
        assert!(executable.is_absolute());
        assert!(executable.is_file());
    }
}
