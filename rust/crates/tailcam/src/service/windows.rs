//! The Windows Scheduled Task that starts TailCam at logon.

use std::path::{Path, PathBuf};

use super::Runner;

pub const TASK: &str = "TailCam";
pub const LEGACY_TASK: &str = "AnyCam";

/// The windowless launcher shipped beside `tailcam.exe`.
pub const LAUNCHER: &str = "tailcamw.exe";

/// What the task runs: `tailcamw.exe` (no console window), falling back to
/// this executable when the launcher is not there.
///
/// A console program started by a logon task gets a console window on the
/// user's desktop for as long as it runs. 1.x avoided that with
/// `pythonw.exe`; `tailcamw.exe` is the same idea (see `src/bin/tailcamw.rs`).
pub fn launcher(executable: &Path) -> PathBuf {
    let launcher = executable.with_file_name(LAUNCHER);
    if launcher.is_file() {
        launcher
    } else {
        executable.to_path_buf()
    }
}

/// A PowerShell single-quoted string.
fn ps_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn powershell(runner: &mut dyn Runner, script: &str) {
    runner.run(&["powershell", "-NoProfile", "-NonInteractive", "-Command", script]);
}

fn stop_task(runner: &mut dyn Runner, task: &str) {
    powershell(
        runner,
        &format!("Stop-ScheduledTask -TaskName '{task}' -ErrorAction SilentlyContinue"),
    );
}

fn start_task(runner: &mut dyn Runner, task: &str) {
    powershell(
        runner,
        &format!("Start-ScheduledTask -TaskName '{task}' -ErrorAction SilentlyContinue"),
    );
}

fn unregister_task(runner: &mut dyn Runner, task: &str) {
    powershell(
        runner,
        &format!(
            "Unregister-ScheduledTask -TaskName '{task}' -Confirm:$false \
             -ErrorAction SilentlyContinue"
        ),
    );
}

fn remove_legacy(runner: &mut dyn Runner) {
    stop_task(runner, LEGACY_TASK);
    unregister_task(runner, LEGACY_TASK);
}

/// The script that registers the task to run `program run` at logon.
///
/// Register a per-user logon task via PowerShell. Register-ScheduledTask
/// keeps the executable and its arguments separate, so paths with spaces
/// (e.g. `C:\Users\my name\AppData\Local`) work, unlike
/// `schtasks /TR "<quoted> args"`, whose quoting mangles such paths and
/// silently breaks the task.
pub fn register_script(program: &str) -> String {
    let program = ps_quote(program);
    [
        format!("$a = New-ScheduledTaskAction -Execute {program} -Argument 'run'; "),
        // Scoped to THIS user: a bare -AtLogOn fires for every account that
        // logs on, and a Principal keeps the task running as (and visible to)
        // the installing user's interactive session rather than a service.
        "$u = \"$env:USERDOMAIN\\$env:USERNAME\"; ".to_string(),
        "$t = New-ScheduledTaskTrigger -AtLogOn -User $u; ".to_string(),
        "$p = New-ScheduledTaskPrincipal -UserId $u -LogonType Interactive; ".to_string(),
        "$s = New-ScheduledTaskSettingsSet -StartWhenAvailable \
         -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries; "
            .to_string(),
        format!(
            "Register-ScheduledTask -TaskName '{TASK}' -Action $a -Trigger $t \
             -Principal $p -Settings $s -Force | Out-Null"
        ),
    ]
    .concat()
}

pub fn install(program: &str, runner: &mut dyn Runner) -> String {
    remove_legacy(runner);
    // Stop any running instance first so upgrades actually swap in the new
    // code (re-registering does not restart an already-running task).
    stop_task(runner, TASK);
    powershell(runner, &register_script(program));
    powershell(runner, &format!("Start-ScheduledTask -TaskName '{TASK}'"));
    format!("Installed Windows logon task '{TASK}' (restarted)")
}

pub fn uninstall(runner: &mut dyn Runner) -> String {
    remove_legacy(runner);
    stop_task(runner, TASK);
    unregister_task(runner, TASK);
    format!("Removed Windows logon task '{TASK}'")
}

// The control commands address both task names: a node updated in place but
// not yet reinstalled still has the AnyCam task, and a missing task is
// skipped silently.

pub fn start(runner: &mut dyn Runner) -> String {
    start_task(runner, TASK);
    start_task(runner, LEGACY_TASK);
    format!("Started Windows task '{TASK}'")
}

pub fn stop(runner: &mut dyn Runner) -> String {
    stop_task(runner, TASK);
    stop_task(runner, LEGACY_TASK);
    format!("Stopped Windows task '{TASK}'")
}

pub fn restart(runner: &mut dyn Runner) -> String {
    stop_task(runner, TASK);
    stop_task(runner, LEGACY_TASK);
    start_task(runner, TASK);
    start_task(runner, LEGACY_TASK);
    format!("Restarted Windows task '{TASK}'")
}

#[cfg(test)]
mod tests {
    use super::super::testing::{scratch_home, Recorder};
    use super::*;

    const PS: &str = "powershell -NoProfile -NonInteractive -Command ";

    /// The script 1.10's `_install_windows` builds, with its
    /// `-Execute '...\pythonw.exe' -Argument '-m tailcam run'` replaced by
    /// the launcher and `run`.
    const PYTHON_SCRIPT: &str = "$a = New-ScheduledTaskAction -Execute \
        'C:\\Users\\my name\\AppData\\Local\\TailCam\\tailcamw.exe' -Argument 'run'; \
        $u = \"$env:USERDOMAIN\\$env:USERNAME\"; \
        $t = New-ScheduledTaskTrigger -AtLogOn -User $u; \
        $p = New-ScheduledTaskPrincipal -UserId $u -LogonType Interactive; \
        $s = New-ScheduledTaskSettingsSet -StartWhenAvailable \
        -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries; \
        Register-ScheduledTask -TaskName 'TailCam' -Action $a -Trigger $t \
        -Principal $p -Settings $s -Force | Out-Null";

    #[test]
    fn the_task_is_registered_as_python_registered_it() {
        let program = r"C:\Users\my name\AppData\Local\TailCam\tailcamw.exe";
        assert_eq!(register_script(program), PYTHON_SCRIPT);
        // A quote in the path cannot end the PowerShell string.
        assert!(register_script(r"C:\Users\O'Brien\tailcamw.exe").starts_with(
            r"$a = New-ScheduledTaskAction -Execute 'C:\Users\O''Brien\tailcamw.exe' "
        ));
    }

    #[test]
    fn install_removes_the_anycam_task_stops_registers_and_starts() {
        let mut runner = Recorder::default();
        let message = install(r"C:\TailCam\tailcamw.exe", &mut runner);
        assert_eq!(message, "Installed Windows logon task 'TailCam' (restarted)");
        let silent = "-ErrorAction SilentlyContinue";
        assert_eq!(
            runner.calls,
            [
                format!("{PS}Stop-ScheduledTask -TaskName 'AnyCam' {silent}"),
                format!("{PS}Unregister-ScheduledTask -TaskName 'AnyCam' -Confirm:$false {silent}"),
                format!("{PS}Stop-ScheduledTask -TaskName 'TailCam' {silent}"),
                format!("{PS}{}", register_script(r"C:\TailCam\tailcamw.exe")),
                format!("{PS}Start-ScheduledTask -TaskName 'TailCam'"),
            ]
        );
    }

    #[test]
    fn uninstall_and_the_control_commands_cover_both_task_names() {
        let silent = "-ErrorAction SilentlyContinue";
        let mut runner = Recorder::default();
        assert_eq!(uninstall(&mut runner), "Removed Windows logon task 'TailCam'");
        assert_eq!(
            runner.calls[2..],
            [
                format!("{PS}Stop-ScheduledTask -TaskName 'TailCam' {silent}"),
                format!(
                    "{PS}Unregister-ScheduledTask -TaskName 'TailCam' -Confirm:$false {silent}"
                ),
            ]
        );
        let mut runner = Recorder::default();
        assert_eq!(start(&mut runner), "Started Windows task 'TailCam'");
        assert_eq!(stop(&mut runner), "Stopped Windows task 'TailCam'");
        assert_eq!(runner.calls.len(), 4);
        let mut runner = Recorder::default();
        assert_eq!(restart(&mut runner), "Restarted Windows task 'TailCam'");
        assert_eq!(
            runner.calls,
            [
                format!("{PS}Stop-ScheduledTask -TaskName 'TailCam' {silent}"),
                format!("{PS}Stop-ScheduledTask -TaskName 'AnyCam' {silent}"),
                format!("{PS}Start-ScheduledTask -TaskName 'TailCam' {silent}"),
                format!("{PS}Start-ScheduledTask -TaskName 'AnyCam' {silent}"),
            ]
        );
    }

    #[test]
    fn the_task_runs_the_windowless_launcher_when_it_is_installed() {
        let dir = scratch_home("launcher");
        let executable = dir.join("tailcam.exe");
        assert_eq!(launcher(&executable), executable);
        std::fs::write(dir.join(LAUNCHER), "").unwrap();
        assert_eq!(launcher(&executable), dir.join(LAUNCHER));
        let _ = std::fs::remove_dir_all(dir);
    }
}
