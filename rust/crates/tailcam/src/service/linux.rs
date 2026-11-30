//! The systemd user unit.

use std::path::{Path, PathBuf};

use super::Runner;

pub const LABEL: &str = "tailcam.service";
pub const LEGACY_LABEL: &str = "anycam.service";

// No After=/Wants=network-online.target: that target only exists in the
// *system* manager. In a --user manager it is an unknown unit, so the
// dependency was silently ignored (and logged as a warning). TailCam binds
// 0.0.0.0/loopback and retries Tailscale itself, so it needs no network gate.
//
// The text is the unit 1.x wrote, apart from ExecStart. The thread-pool
// variables no longer matter to the server itself; they are kept because
// processes it starts inherit them.
const UNIT: &str = "[Unit]
Description=TailCam webcam server

[Service]
Type=simple
ExecStart={exec_start}
Restart=on-failure
RestartSec=3
# Stopping finalizes every active recording (encoder flush); give it room so
# a restart never SIGKILLs ffmpeg mid-file.
TimeoutStopSec=180
# glibc creates a malloc arena per thread; TailCam runs a thread per camera,
# stream, and job, which on a 1 GB Pi quietly ate 100+ MB. Two arenas is plenty.
Environment=MALLOC_ARENA_MAX=2
# Keep OpenCV/BLAS from spawning a thread pool per core for tiny operations.
Environment=OMP_NUM_THREADS=2
Environment=OPENBLAS_NUM_THREADS=1

[Install]
WantedBy=default.target
";

/// Quoted: systemd splits ExecStart on whitespace, so an unquoted home path
/// with a space ("/home/my user/...") never starts. Inside the quotes a
/// backslash and a quote need escaping, and `%` would start a specifier.
fn exec_start(executable: &str) -> String {
    let escaped = executable.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%");
    format!("\"{escaped}\" run")
}

/// The unit file that starts `executable run`.
pub fn unit(executable: &str) -> String {
    UNIT.replace("{exec_start}", &exec_start(executable))
}

pub fn unit_path(home: &Path, label: &str) -> PathBuf {
    home.join(".config").join("systemd").join("user").join(label)
}

fn remove_legacy(home: &Path, runner: &mut dyn Runner) {
    let legacy = unit_path(home, LEGACY_LABEL);
    if !legacy.exists() {
        return;
    }
    runner.run(&["systemctl", "--user", "disable", "--now", LEGACY_LABEL]);
    let _ = std::fs::remove_file(&legacy);
    tracing::info!("Removed legacy {LEGACY_LABEL} (renamed to {LABEL})");
}

pub fn install(home: &Path, executable: &str, runner: &mut dyn Runner) -> String {
    remove_legacy(home, runner);
    let path = unit_path(home, LABEL);
    if let Err(reason) = super::write_definition(&path, &unit(executable)) {
        return format!("FAILED: {reason}");
    }
    // `restart`, not `enable --now`: --now is a no-op when the service is
    // already active, which left upgrades running the OLD code until reboot.
    let steps: [&[&str]; 3] = [
        &["systemctl", "--user", "daemon-reload"],
        &["systemctl", "--user", "enable", LABEL],
        &["systemctl", "--user", "restart", LABEL],
    ];
    for step in steps {
        if let Err(reason) = runner.checked(step) {
            return format!(
                "FAILED: `{}` — {reason}\n\
                 Unit written to {}. Is the user systemd instance running \
                 (loginctl enable-linger, or log in via a session)? Check: \
                 systemctl --user status {LABEL}",
                step.join(" "),
                path.display()
            );
        }
    }
    format!("Installed systemd user service at {} (restarted)", path.display())
}

pub fn uninstall(home: &Path, runner: &mut dyn Runner) -> String {
    remove_legacy(home, runner);
    runner.run(&["systemctl", "--user", "disable", "--now", LABEL]);
    let _ = std::fs::remove_file(unit_path(home, LABEL));
    runner.run(&["systemctl", "--user", "daemon-reload"]);
    "Removed systemd user service".to_string()
}

/// The unit to control: `tailcam.service`, or the legacy unit if that is
/// what is still registered (a node updated in place but not yet migrated).
fn active_label(home: &Path) -> &'static str {
    if !unit_path(home, LABEL).exists() && unit_path(home, LEGACY_LABEL).exists() {
        LEGACY_LABEL
    } else {
        LABEL
    }
}

pub fn is_installed(home: &Path) -> bool {
    unit_path(home, active_label(home)).exists()
}

pub fn start(home: &Path, runner: &mut dyn Runner) -> String {
    if runner.run(&["systemctl", "--user", "start", active_label(home)]) {
        "Started systemd service".to_string()
    } else {
        "Failed to start systemd service".to_string()
    }
}

pub fn stop(home: &Path, runner: &mut dyn Runner) -> String {
    if runner.run(&["systemctl", "--user", "stop", active_label(home)]) {
        "Stopped systemd service".to_string()
    } else {
        "Failed to stop systemd service".to_string()
    }
}

pub fn restart(home: &Path, runner: &mut dyn Runner) -> String {
    if runner.run(&["systemctl", "--user", "restart", active_label(home)]) {
        "Restarted systemd service".to_string()
    } else {
        "Failed to restart systemd service".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{scratch_home, Recorder};
    use super::*;

    /// `_SYSTEMD_UNIT.format(exec_start='"/opt/tailcam/bin/tailcam" run')`
    /// from 1.10's `service/installer.py`.
    const PYTHON_UNIT: &str = r#"[Unit]
Description=TailCam webcam server

[Service]
Type=simple
ExecStart="/opt/tailcam/bin/tailcam" run
Restart=on-failure
RestartSec=3
# Stopping finalizes every active recording (encoder flush); give it room so
# a restart never SIGKILLs ffmpeg mid-file.
TimeoutStopSec=180
# glibc creates a malloc arena per thread; TailCam runs a thread per camera,
# stream, and job, which on a 1 GB Pi quietly ate 100+ MB. Two arenas is plenty.
Environment=MALLOC_ARENA_MAX=2
# Keep OpenCV/BLAS from spawning a thread pool per core for tiny operations.
Environment=OMP_NUM_THREADS=2
Environment=OPENBLAS_NUM_THREADS=1

[Install]
WantedBy=default.target
"#;

    #[test]
    fn the_unit_is_the_one_python_wrote_with_this_executable() {
        assert_eq!(unit("/opt/tailcam/bin/tailcam"), PYTHON_UNIT);
    }

    #[test]
    fn the_executable_path_survives_systemd_quoting() {
        assert_eq!(exec_start("/home/my user/tailcam"), "\"/home/my user/tailcam\" run");
        assert_eq!(exec_start("/odd/50%\"x\\y"), "\"/odd/50%%\\\"x\\\\y\" run");
    }

    #[test]
    fn install_writes_the_unit_then_reloads_enables_and_restarts() {
        let home = scratch_home("systemd-install");
        let mut runner = Recorder::default();
        let message = install(&home, "/opt/tailcam/bin/tailcam", &mut runner);
        // Joined piece by piece, as the installer does: this test also runs
        // on Windows, where one join of "a/b" keeps the forward slash.
        let path = home.join(".config").join("systemd").join("user").join("tailcam.service");
        assert_eq!(
            message,
            format!("Installed systemd user service at {} (restarted)", path.display())
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), PYTHON_UNIT);
        assert_eq!(
            runner.calls,
            [
                "systemctl --user daemon-reload",
                "systemctl --user enable tailcam.service",
                "systemctl --user restart tailcam.service",
            ]
        );
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn installing_over_a_python_install_replaces_its_unit() {
        let home = scratch_home("systemd-upgrade");
        let path = unit_path(&home, LABEL);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[Service]\nExecStart=\"/venv/bin/python\" -m tailcam run\n")
            .unwrap();
        install(&home, "/opt/tailcam/bin/tailcam", &mut Recorder::default());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), PYTHON_UNIT);
        let units: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert_eq!(units.len(), 1, "one service, not two");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_failing_step_is_reported_with_the_unit_left_in_place() {
        let home = scratch_home("systemd-failed");
        let mut runner = Recorder { failing: vec!["enable"], ..Default::default() };
        let message = install(&home, "/opt/tailcam/bin/tailcam", &mut runner);
        let path = unit_path(&home, LABEL);
        assert_eq!(
            message,
            format!(
                "FAILED: `systemctl --user enable tailcam.service` — Failed to connect to bus: \
                 No medium found\nUnit written to {}. Is the user systemd instance running \
                 (loginctl enable-linger, or log in via a session)? Check: systemctl --user \
                 status tailcam.service",
                path.display()
            )
        );
        assert!(path.exists());
        // Nothing after the failing step runs.
        assert_eq!(runner.calls.len(), 2);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_unit_that_cannot_be_written_is_a_failure_not_a_crash() {
        let home = scratch_home("systemd-unwritable");
        // A file where the directory should be.
        std::fs::write(home.join(".config"), "").unwrap();
        let mut runner = Recorder::default();
        let message = install(&home, "/opt/tailcam/bin/tailcam", &mut runner);
        assert!(message.starts_with("FAILED: could not write "), "{message}");
        assert!(runner.calls.is_empty());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn install_and_uninstall_remove_the_anycam_unit() {
        let home = scratch_home("systemd-legacy");
        let legacy = unit_path(&home, LEGACY_LABEL);
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "old").unwrap();
        // Until it is migrated, the control commands drive the legacy unit.
        assert!(is_installed(&home));
        let mut runner = Recorder::default();
        assert_eq!(restart(&home, &mut runner), "Restarted systemd service");
        assert_eq!(runner.calls, ["systemctl --user restart anycam.service"]);

        let mut runner = Recorder::default();
        install(&home, "/opt/tailcam/bin/tailcam", &mut runner);
        assert!(!legacy.exists());
        assert_eq!(runner.calls[0], "systemctl --user disable --now anycam.service");
        assert_eq!(runner.calls.len(), 4);

        std::fs::write(&legacy, "old").unwrap();
        let mut runner = Recorder::default();
        assert_eq!(uninstall(&home, &mut runner), "Removed systemd user service");
        assert!(!legacy.exists() && !unit_path(&home, LABEL).exists());
        assert_eq!(
            runner.calls,
            [
                "systemctl --user disable --now anycam.service",
                "systemctl --user disable --now tailcam.service",
                "systemctl --user daemon-reload",
            ]
        );
        assert!(!is_installed(&home));
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn control_commands_say_whether_systemctl_succeeded() {
        let home = scratch_home("systemd-control");
        let mut runner = Recorder::default();
        assert_eq!(start(&home, &mut runner), "Started systemd service");
        assert_eq!(stop(&home, &mut runner), "Stopped systemd service");
        assert_eq!(
            runner.calls,
            ["systemctl --user start tailcam.service", "systemctl --user stop tailcam.service"]
        );
        let mut runner = Recorder { failing: vec!["systemctl"], ..Default::default() };
        assert_eq!(start(&home, &mut runner), "Failed to start systemd service");
        assert_eq!(stop(&home, &mut runner), "Failed to stop systemd service");
        assert_eq!(restart(&home, &mut runner), "Failed to restart systemd service");
        let _ = std::fs::remove_dir_all(home);
    }
}
