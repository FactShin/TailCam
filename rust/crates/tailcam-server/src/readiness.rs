//! Conservative task diagnostics: observing a node must never start its
//! workloads.
//!
//! Ported from `src/tailcam/management/readiness.py`. Resource totals are
//! observations, not reservations or admission decisions. Nothing here loads
//! weights, runs inference or downloads a model.

use std::path::Path;

use serde::Serialize;
use tailcam_core::{hostinfo, proc};

use crate::context::AppContext;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TaskReadiness {
    pub id: &'static str,
    pub label: &'static str,
    /// `ready`, `unavailable`, `disabled` or `unchecked`.
    pub state: &'static str,
    pub code: &'static str,
    pub detail: String,
    pub checked_at: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ReadinessCapacity {
    pub cpu_count: usize,
    pub total_ram_bytes: u64,
    pub media_free_bytes: Option<u64>,
    pub media_total_bytes: Option<u64>,
    pub media_writable: Option<bool>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ReadinessSnapshot {
    pub checked_at: f64,
    pub capacity: ReadinessCapacity,
    pub tasks: Vec<TaskReadiness>,
    pub probe_supported: bool,
}

/// Cached runtime-probe results. Filled in when the analysis role is ported.
#[derive(Default)]
pub struct ReadinessState {}

#[cfg(windows)]
const KNOWN_FFMPEG: &[&str] =
    &[r"C:\ffmpeg\bin\ffmpeg.exe", r"C:\Program Files\ffmpeg\bin\ffmpeg.exe"];
#[cfg(target_os = "macos")]
const KNOWN_FFMPEG: &[&str] = &["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"];
#[cfg(not(any(windows, target_os = "macos")))]
const KNOWN_FFMPEG: &[&str] = &["/usr/bin/ffmpeg", "/usr/local/bin/ffmpeg"];

/// Whether an FFmpeg executable exists, without running it. Presence does not
/// prove the binary works or supports the codecs a job needs.
pub fn ffmpeg_present() -> bool {
    proc::which("ffmpeg").is_some()
        || KNOWN_FFMPEG.iter().any(|path| proc::is_executable(Path::new(path)))
        || std::env::var("IMAGEIO_FFMPEG_EXE").ok().is_some_and(|path| proc::which(&path).is_some())
}

/// Free and total bytes of the filesystem holding `path`.
#[cfg(unix)]
pub fn disk_usage(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c_path` is a valid NUL-terminated string and `stat` is plain
    // data that statvfs fills in; it is read only after a zero return.
    unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c_path.as_ptr(), &mut stat) != 0 {
            return None;
        }
        let block = stat.f_frsize as u64;
        Some((stat.f_bavail as u64 * block, stat.f_blocks as u64 * block))
    }
}

#[cfg(not(unix))]
pub fn disk_usage(_path: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
fn writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: `c_path` is a valid NUL-terminated string.
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

#[cfg(not(unix))]
fn writable(path: &Path) -> bool {
    std::fs::metadata(path).map(|meta| !meta.permissions().readonly()).unwrap_or(false)
}

pub fn snapshot(ctx: &AppContext, _probe: bool) -> ReadinessSnapshot {
    let now = tailcam_store::now();
    let mut tasks: Vec<TaskReadiness> = Vec::new();
    let mut task = |id, label, state, code, detail: &str| {
        tasks.push(TaskReadiness {
            id,
            label,
            state,
            code,
            detail: detail.to_string(),
            checked_at: now,
        });
    };
    let config = ctx.config.read().clone();

    macro_rules! disabled {
        ($id:expr, $label:expr, $role:expr) => {
            if ctx.has_role($role) {
                false
            } else {
                task(
                    $id,
                    $label,
                    "disabled",
                    "role_disabled",
                    &format!("The {} role is disabled in this process.", $role),
                );
                true
            }
        };
    }

    if !disabled!("capture", "Camera capture", "capture") {
        let online = crate::routes::cameras::online_count(ctx);
        if online > 0 {
            task(
                "capture",
                "Camera capture",
                "ready",
                "camera_online",
                &format!("{online} camera(s) currently online; individual cameras may differ."),
            );
        } else {
            task(
                "capture",
                "Camera capture",
                "unavailable",
                "no_online_cameras",
                "No camera is currently online. Check camera connections and the Cameras page.",
            );
        }
    }

    let (mut free, mut total, mut can_write) = (None, None, None);
    if !disabled!("storage.local", "Local media storage", "storage") {
        let media = ctx.paths.media_dir();
        if !media.is_dir() {
            task(
                "storage.local",
                "Local media storage",
                "unavailable",
                "media_directory_missing",
                "The media directory is missing. Check the configured drive or mount.",
            );
        } else if let Some((free_bytes, total_bytes)) = disk_usage(&media) {
            let is_writable = writable(&media);
            (free, total, can_write) = (Some(free_bytes), Some(total_bytes), Some(is_writable));
            if !is_writable || free_bytes == 0 {
                task(
                    "storage.local",
                    "Local media storage",
                    "unavailable",
                    if is_writable { "media_full" } else { "media_not_writable" },
                    "No write access or free space. Check storage settings.",
                );
            } else {
                task(
                    "storage.local",
                    "Local media storage",
                    "ready",
                    "media_accessible",
                    "Access and free space available. Speed, mount identity, and job space untested.",
                );
            }
        } else {
            task(
                "storage.local",
                "Local media storage",
                "unavailable",
                "media_unreadable",
                "Cannot read storage information. Check the drive and permissions.",
            );
        }
    }

    if !disabled!("detection.builtin", "Built-in object detection", "analysis") {
        if !config.detection.enabled {
            task(
                "detection.builtin",
                "Built-in object detection",
                "disabled",
                "feature_disabled",
                "Object detection is switched off.",
            );
        } else if !config.detection.node.trim().is_empty() {
            task(
                "detection.builtin",
                "Built-in object detection",
                "unchecked",
                "remote_execution",
                "Detection is routed to another node. Check that node's readiness.",
            );
        } else {
            task(
                "detection.builtin",
                "Built-in object detection",
                "unchecked",
                "model_not_loaded",
                "Detector not loaded. This check does not download or load weights.",
            );
        }
    }

    if !disabled!("analysis.ollama", "Ollama model", "analysis") {
        if !config.ai.enabled {
            task(
                "analysis.ollama",
                "Ollama model",
                "disabled",
                "feature_disabled",
                "AI event analysis is switched off.",
            );
        } else if config.ai.provider != "ollama" {
            task(
                "analysis.ollama",
                "Ollama model",
                "unchecked",
                "probe_unsupported",
                "This analyzer provider does not support runtime inventory checks.",
            );
        } else if config.ai.model.trim().is_empty() {
            task(
                "analysis.ollama",
                "Ollama model",
                "unavailable",
                "model_not_configured",
                "Select an Ollama model on the Models page.",
            );
        } else {
            task(
                "analysis.ollama",
                "Ollama model",
                "unchecked",
                "runtime_unchecked",
                "Use Check runtimes to query the configured Ollama model inventory.",
            );
        }
    }

    if !disabled!("processing.ffmpeg", "FFmpeg encoding", "storage") {
        if ffmpeg_present() {
            task(
                "processing.ffmpeg",
                "FFmpeg encoding",
                "unchecked",
                "encoder_untested",
                "An FFmpeg executable is present; codecs and encoding have not been tested.",
            );
        } else {
            task(
                "processing.ffmpeg",
                "FFmpeg encoding",
                "unavailable",
                "encoder_missing",
                "FFmpeg missing. Install FFmpeg or repair TailCam.",
            );
        }
    }

    if !disabled!("training", "Model training", "training") {
        task(
            "training",
            "Model training",
            "unavailable",
            "training_dependencies_missing",
            "Training packages missing. Install the TailCam training extra.",
        );
    }

    let host = hostinfo::profile();
    ReadinessSnapshot {
        checked_at: now,
        capacity: ReadinessCapacity {
            cpu_count: host.cpu_count,
            total_ram_bytes: host.total_ram_bytes,
            media_free_bytes: free,
            media_total_bytes: total,
            media_writable: can_write,
        },
        tasks,
        probe_supported: true,
    }
}
