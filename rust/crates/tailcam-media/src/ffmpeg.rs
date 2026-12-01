//! Finding the ffmpeg executable.
//!
//! 1.x carried ffmpeg inside a Python package. This build uses, in order:
//! `TAILCAM_FFMPEG`, an `ffmpeg` beside the `tailcam` executable (how
//! release archives ship it), `PATH`, then the usual install locations.

use std::path::PathBuf;
use std::time::Duration;

use tailcam_core::proc;

#[cfg(windows)]
const KNOWN: &[&str] = &[r"C:\ffmpeg\bin\ffmpeg.exe", r"C:\Program Files\ffmpeg\bin\ffmpeg.exe"];
#[cfg(target_os = "macos")]
const KNOWN: &[&str] = &["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"];
#[cfg(not(any(windows, target_os = "macos")))]
const KNOWN: &[&str] = &["/usr/bin/ffmpeg", "/usr/local/bin/ffmpeg"];

fn beside_executable() -> Option<PathBuf> {
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let candidate = std::env::current_exe().ok()?.parent()?.join(name);
    proc::is_executable(&candidate).then_some(candidate)
}

/// The ffmpeg to use, or `None` if there is none.
pub fn path() -> Option<PathBuf> {
    if let Some(configured) = std::env::var_os("TAILCAM_FFMPEG").filter(|value| !value.is_empty()) {
        return proc::which(&configured.to_string_lossy());
    }
    beside_executable()
        .or_else(|| proc::which("ffmpeg"))
        .or_else(|| KNOWN.iter().map(PathBuf::from).find(|path| proc::is_executable(path)))
}

pub fn available() -> bool {
    path().is_some()
}

/// `system`, `bundled` or `missing`, for the dashboard's status panel.
pub fn source() -> &'static str {
    match path() {
        None => "missing",
        Some(found) if beside_executable().as_deref() == Some(found.as_path()) => "bundled",
        Some(_) => "system",
    }
}

/// The version string from `ffmpeg -version` ("7.0.2-static").
pub fn version() -> Option<String> {
    let out = proc::run(path()?, &["-version"], Duration::from_secs(5))?;
    // "ffmpeg version 7.0.2-static Copyright ..."
    out.stdout.lines().next()?.split_whitespace().nth(2).map(str::to_string)
}
