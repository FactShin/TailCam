//! Child processes that never flash a console window and never hang.
//!
//! Ported from `src/tailcam/proc.py`. A windowless Windows service that starts
//! `tailscale` or `ffmpeg` the default way pops a console window for each
//! call; these helpers suppress it. Every call is bounded by a timeout so a
//! stuck CLI cannot stall a request or the monitor loop.

use std::ffi::OsStr;
use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// `CREATE_NO_WINDOW`: do not allocate a console for the child.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn success(&self) -> bool {
        self.status.success()
    }
}

/// A command that will not open a console window on Windows.
pub fn hidden<S: AsRef<OsStr>>(program: S) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Run to completion, capturing output. `None` when the program cannot be
/// started or does not finish within `timeout` (it is killed).
pub fn run<S: AsRef<OsStr>>(program: S, args: &[&str], timeout: Duration) -> Option<Output> {
    let mut command = hidden(program);
    command.args(args).stdin(Stdio::null());
    run_command(command, timeout)
}

/// [`run`] for a command built by the caller (a working directory, say).
/// Build it with [`hidden`] so it opens no console window.
pub fn run_command(mut command: Command, timeout: Duration) -> Option<Output> {
    let mut child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    // Drain both pipes on their own threads: a child that fills one pipe while
    // we wait on the other would otherwise block forever.
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let out = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout.read_to_end(&mut buffer);
        buffer
    });
    let err = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stderr.read_to_end(&mut buffer);
        buffer
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break None,
        }
    };
    // After a kill, do not wait for the pipes: a grandchild that inherited
    // them (`sh -c "sleep 30"`) keeps them open until it exits on its own.
    let status = status?;
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    Some(Output {
        status,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// Find an executable on `PATH`, as Python's `shutil.which`.
pub fn which(name: &str) -> Option<std::path::PathBuf> {
    let candidate = std::path::Path::new(name);
    if candidate.components().count() > 1 {
        return is_executable(candidate).then(|| candidate.to_path_buf());
    }
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .map(str::to_string)
            .collect()
    } else {
        vec![String::new()]
    };
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for extension in &extensions {
            let full = dir.join(format!("{name}{extension}"));
            if is_executable(&full) {
                return Some(full);
            }
        }
    }
    None
}

#[cfg(unix)]
pub fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Windows has no execute bit: any existing file with the right name runs.
#[cfg(not(unix))]
pub fn is_executable(path: &std::path::Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn captures_output_and_status() {
        let out = run("sh", &["-c", "echo hello; echo oops >&2; exit 3"], Duration::from_secs(5))
            .unwrap();
        assert_eq!(out.stdout.trim(), "hello");
        assert_eq!(out.stderr.trim(), "oops");
        assert_eq!(out.status.code(), Some(3));
    }

    #[test]
    fn a_stuck_child_is_killed() {
        let started = Instant::now();
        assert!(run("sh", &["-c", "sleep 30"], Duration::from_millis(200)).is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_missing_program_is_none() {
        assert!(run("definitely-not-a-program-xyz", &[], Duration::from_secs(1)).is_none());
        assert!(which("definitely-not-a-program-xyz").is_none());
        assert!(which("sh").is_some());
    }
}
