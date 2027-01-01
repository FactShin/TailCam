//! `tailcamw`: run `tailcam` without a console window (Windows).
//!
//! A console program started by a logon task gets a console window on the
//! user's desktop for as long as it runs, and closing that window kills the
//! server. 1.x avoided this by running the service under `pythonw.exe`. This
//! is the equivalent for a native build: a program for the Windows GUI
//! subsystem that starts the `tailcam` beside it with the arguments it was
//! given, hidden, and exits with its status. The Scheduled Task runs
//! `tailcamw.exe run`.
//!
//! A windowless process has no standard output or error, which would lose
//! the server log and hide a crash. Both are sent to `<data>/tailcam.log`,
//! where 1.x wrote them for the same reason.
//!
//! On other systems this builds to a program nobody needs; it is not shipped.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::process::{ExitCode, Stdio};

use tailcam_core::paths::Paths;
use tailcam_core::proc;

fn open_log(paths: &Paths) -> std::io::Result<File> {
    std::fs::create_dir_all(paths.data_dir())?;
    OpenOptions::new().create(true).append(true).open(paths.log_file())
}

fn main() -> ExitCode {
    let name = format!("tailcam{}", std::env::consts::EXE_SUFFIX);
    let Some(target) = std::env::current_exe().ok().map(|me| me.with_file_name(name)) else {
        return ExitCode::FAILURE;
    };
    // No log is better than no server: without the file, output is dropped.
    let log = open_log(&Paths::from_env()).ok();
    let stream = || {
        log.as_ref().and_then(|file| file.try_clone().ok()).map_or_else(Stdio::null, Stdio::from)
    };
    // `hidden`: without it the child would open the very console window this
    // launcher exists to avoid.
    let mut command = proc::hidden(&target);
    command.args(std::env::args_os().skip(1)).stdin(Stdio::null());
    command.stdout(stream()).stderr(stream());
    match command.status() {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(err) => {
            if let Some(mut log) = log {
                let _ = writeln!(log, "tailcamw: could not start {}: {err}", target.display());
            }
            ExitCode::FAILURE
        }
    }
}
