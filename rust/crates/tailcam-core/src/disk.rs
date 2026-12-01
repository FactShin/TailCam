//! Disk space and access checks that never change anything on disk.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiskUsage {
    pub total: u64,
    /// Space available to this user (not counting blocks reserved for root).
    pub free: u64,
    pub used: u64,
}

/// Usage of the filesystem holding `path`, or `None` if it cannot be read.
#[cfg(unix)]
pub fn usage(path: &Path) -> Option<DiskUsage> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c_path` is a valid NUL-terminated string and `stat` is plain
    // data that statvfs fills in; it is read only after a zero return.
    let stat = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c_path.as_ptr(), &mut stat) != 0 {
            return None;
        }
        stat
    };
    let block = stat.f_frsize as u64;
    Some(DiskUsage {
        total: stat.f_blocks as u64 * block,
        free: stat.f_bavail as u64 * block,
        used: (stat.f_blocks as u64).saturating_sub(stat.f_bfree as u64) * block,
    })
}

#[cfg(windows)]
pub fn usage(path: &Path) -> Option<DiskUsage> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated and the three outputs are valid u64s.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
    (ok != 0).then(|| DiskUsage { total, free: available, used: total.saturating_sub(free) })
}

#[cfg(not(any(unix, windows)))]
pub fn usage(_path: &Path) -> Option<DiskUsage> {
    None
}

/// Whether this process may create entries in `path`. A question only:
/// nothing is created, so asking about an unmounted mount point does not
/// materialize it on the root filesystem.
#[cfg(unix)]
pub fn writable(path: &Path) -> bool {
    access(path, libc::W_OK)
}

/// Whether this process may create entries in and enter `path`.
#[cfg(unix)]
pub fn writable_dir(path: &Path) -> bool {
    access(path, libc::W_OK | libc::X_OK)
}

#[cfg(unix)]
fn access(path: &Path, mode: libc::c_int) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: `c_path` is a valid NUL-terminated string.
    unsafe { libc::access(c_path.as_ptr(), mode) == 0 }
}

#[cfg(not(unix))]
pub fn writable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| !meta.permissions().readonly())
}

#[cfg(not(unix))]
pub fn writable_dir(path: &Path) -> bool {
    writable(path)
}

/// The path itself if it exists, else its nearest ancestor that does.
pub fn nearest_existing(path: &Path) -> PathBuf {
    let mut probe = path;
    while !probe.exists() {
        match probe.parent() {
            Some(parent) if parent != probe => probe = parent,
            _ => break,
        }
    }
    probe.to_path_buf()
}

/// Prove a directory can be written by creating it and a file in it.
pub fn prove_writable(path: &Path) -> bool {
    let probe = path.join(".tailcam_write_test");
    let result = std::fs::create_dir_all(path).and_then(|()| std::fs::write(&probe, "ok"));
    let _ = std::fs::remove_file(&probe);
    result.is_ok()
}

/// An absolute path with `.` and `..` removed and symlinks followed as far
/// as the path exists, like Python's `Path.resolve()`. Unlike
/// `std::fs::canonicalize` it does not fail for a path that does not exist.
pub fn resolve(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            other => resolved.push(other),
        }
        if let Ok(real) = std::fs::canonicalize(&resolved) {
            resolved = real;
        }
    }
    strip_verbatim(resolved)
}

/// Windows canonical paths come back as `\\?\C:\...`; show the usual form.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        Some(plain) if !plain.starts_with("UNC") => PathBuf::from(plain),
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_of_the_temp_dir_is_plausible() {
        let usage = usage(&std::env::temp_dir()).expect("temp dir has a filesystem");
        assert!(usage.total > 0);
        assert!(usage.free <= usage.total && usage.used <= usage.total);
        assert!(super::usage(Path::new("/definitely/not/here")).is_none());
    }

    #[test]
    fn nearest_existing_walks_up() {
        let temp = std::env::temp_dir();
        assert_eq!(nearest_existing(&temp.join("no/such/dir")), temp);
        assert_eq!(nearest_existing(&temp), temp);
    }

    #[test]
    fn writability_is_asked_without_creating_anything() {
        let temp = std::env::temp_dir();
        assert!(writable(&temp) && writable_dir(&temp));
        let missing = temp.join(format!("tailcam-disk-{}", std::process::id()));
        assert!(!writable(&missing));
        assert!(!missing.exists());
        assert!(prove_writable(&missing));
        assert!(missing.is_dir());
        assert!(std::fs::read_dir(&missing).unwrap().next().is_none(), "the probe file is removed");
        let _ = std::fs::remove_dir(&missing);
    }

    #[test]
    fn resolve_handles_missing_paths_and_dot_segments() {
        let temp = resolve(&std::env::temp_dir());
        assert_eq!(resolve(&temp.join("a/../b/./c")), temp.join("b/c"));
        assert!(resolve(Path::new("relative")).is_absolute());
    }
}
