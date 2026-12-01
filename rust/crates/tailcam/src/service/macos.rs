//! The launchd agent.

use std::path::{Path, PathBuf};

use super::Runner;

pub const LABEL: &str = "com.tailcam";
pub const LEGACY_LABEL: &str = "com.anycam";

// The agent 1.x wrote, with this executable in place of `python -m tailcam`.
// launchd starts agents with a minimal PATH that excludes Homebrew, where
// ffmpeg and the tailscale CLI usually live; hence the explicit PATH.
const PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{executable}</string>
        <string>run</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
    </dict>
</dict>
</plist>
"#;

/// The agent definition that starts `executable run`.
pub fn plist(executable: &str) -> String {
    // The path is XML text: a home directory named "R&D" must not end the file.
    let escaped = executable.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    PLIST.replace("{label}", LABEL).replace("{executable}", &escaped)
}

pub fn plist_path(home: &Path, label: &str) -> PathBuf {
    home.join("Library").join("LaunchAgents").join(format!("{label}.plist"))
}

fn remove_legacy(home: &Path, runner: &mut dyn Runner) {
    let legacy = plist_path(home, LEGACY_LABEL);
    if !legacy.exists() {
        return;
    }
    runner.run(&["launchctl", "unload", &legacy.to_string_lossy()]);
    let _ = std::fs::remove_file(&legacy);
    tracing::info!("Removed legacy {LEGACY_LABEL} (renamed to {LABEL})");
}

pub fn install(home: &Path, executable: &str, runner: &mut dyn Runner) -> String {
    remove_legacy(home, runner);
    let path = plist_path(home, LABEL);
    if let Err(reason) = super::write_definition(&path, &plist(executable)) {
        return format!("FAILED: {reason}");
    }
    let shown = path.to_string_lossy();
    runner.run(&["launchctl", "unload", &shown]); // may not be loaded
    if let Err(reason) = runner.checked(&["launchctl", "load", &shown]) {
        return format!(
            "FAILED: `launchctl load {shown}` — {reason}\n\
             Check the plist with: plutil -lint {shown}"
        );
    }
    format!("Installed launchd agent at {shown}")
}

pub fn uninstall(home: &Path, runner: &mut dyn Runner) -> String {
    remove_legacy(home, runner);
    let path = plist_path(home, LABEL);
    runner.run(&["launchctl", "unload", &path.to_string_lossy()]);
    let _ = std::fs::remove_file(&path);
    "Removed launchd agent".to_string()
}

/// The agent to control: ours, or the legacy one if that is what is still
/// registered.
fn active_plist(home: &Path) -> PathBuf {
    let current = plist_path(home, LABEL);
    let legacy = plist_path(home, LEGACY_LABEL);
    if !current.exists() && legacy.exists() {
        legacy
    } else {
        current
    }
}

pub fn is_installed(home: &Path) -> bool {
    active_plist(home).exists()
}

pub fn start(home: &Path, runner: &mut dyn Runner) -> String {
    runner.run(&["launchctl", "load", &active_plist(home).to_string_lossy()]);
    "Started launchd agent".to_string()
}

pub fn stop(home: &Path, runner: &mut dyn Runner) -> String {
    // The agent has KeepAlive=true, so `launchctl stop` would respawn it;
    // unload is the real stop (it loads again at next login).
    runner.run(&["launchctl", "unload", &active_plist(home).to_string_lossy()]);
    "Stopped launchd agent (will start again at next login)".to_string()
}

pub fn restart(home: &Path, runner: &mut dyn Runner) -> String {
    let path = active_plist(home);
    let shown = path.to_string_lossy();
    runner.run(&["launchctl", "unload", &shown]);
    runner.run(&["launchctl", "load", &shown]);
    "Restarted launchd agent".to_string()
}

#[cfg(test)]
mod tests {
    use super::super::testing::{scratch_home, Recorder};
    use super::*;

    /// `_LAUNCHD_PLIST.format(label="com.tailcam", python=...)` from 1.10's
    /// `service/installer.py`, with its three `python -m tailcam` argument
    /// lines replaced by the executable.
    const PYTHON_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.tailcam</string>
    <key>ProgramArguments</key>
    <array>
        <string>/opt/tailcam/bin/tailcam</string>
        <string>run</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
    </dict>
</dict>
</plist>
"#;

    #[test]
    fn the_agent_is_the_one_python_wrote_with_this_executable() {
        assert_eq!(plist("/opt/tailcam/bin/tailcam"), PYTHON_PLIST);
        assert!(plist("/Users/R&D <x>/tailcam")
            .contains("<string>/Users/R&amp;D &lt;x&gt;/tailcam</string>"));
    }

    #[test]
    fn install_writes_the_agent_and_reloads_it() {
        let home = scratch_home("launchd-install");
        let mut runner = Recorder::default();
        // Joined piece by piece, as the installer does (see the systemd test).
        let path = home.join("Library").join("LaunchAgents").join("com.tailcam.plist");
        let message = install(&home, "/opt/tailcam/bin/tailcam", &mut runner);
        assert_eq!(message, format!("Installed launchd agent at {}", path.display()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), PYTHON_PLIST);
        assert_eq!(
            runner.calls,
            [
                format!("launchctl unload {}", path.display()),
                format!("launchctl load {}", path.display())
            ]
        );
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_failed_load_is_reported_with_how_to_check_the_plist() {
        let home = scratch_home("launchd-failed");
        let mut runner = Recorder { failing: vec!["launchctl load"], ..Default::default() };
        let path = plist_path(&home, LABEL);
        assert_eq!(
            install(&home, "/opt/tailcam/bin/tailcam", &mut runner),
            format!(
                "FAILED: `launchctl load {0}` — Failed to connect to bus: No medium found\n\
                 Check the plist with: plutil -lint {0}",
                path.display()
            )
        );
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn the_anycam_agent_is_controlled_until_install_replaces_it() {
        let home = scratch_home("launchd-legacy");
        assert!(!is_installed(&home));
        let legacy = plist_path(&home, LEGACY_LABEL);
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "old").unwrap();
        assert!(is_installed(&home));
        let mut runner = Recorder::default();
        assert_eq!(start(&home, &mut runner), "Started launchd agent");
        assert_eq!(
            stop(&home, &mut runner),
            "Stopped launchd agent (will start again at next login)"
        );
        assert_eq!(restart(&home, &mut runner), "Restarted launchd agent");
        let (load, unload) = (
            format!("launchctl load {}", legacy.display()),
            format!("launchctl unload {}", legacy.display()),
        );
        assert_eq!(runner.calls, [load.clone(), unload.clone(), unload.clone(), load]);

        let mut runner = Recorder::default();
        install(&home, "/opt/tailcam/bin/tailcam", &mut runner);
        assert!(!legacy.exists());
        assert_eq!(runner.calls[0], unload);

        let mut runner = Recorder::default();
        assert_eq!(uninstall(&home, &mut runner), "Removed launchd agent");
        assert!(!plist_path(&home, LABEL).exists());
        assert_eq!(
            runner.calls,
            [format!("launchctl unload {}", plist_path(&home, LABEL).display())]
        );
        let _ = std::fs::remove_dir_all(home);
    }
}
