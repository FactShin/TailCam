//! The file-system operations the storage layer is built on, per platform.
//!
//! Everything that differs between POSIX and Windows is in this one file, so
//! the catalog, transfer and migration code reads the same on both. The
//! Python reference draws the line in the same place: on POSIX it works
//! relative to an open directory handle and refuses to follow symbolic links
//! (`dir_fd`, `O_NOFOLLOW`); on Windows, which has neither, it works by path
//! and re-checks the location's identity instead.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// What `os.stat` reports, as far as the storage layer reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stat {
    /// `st_dev`: the device on POSIX, the volume serial number on Windows.
    pub dev: u64,
    /// `st_ino`: the inode on POSIX, the file id on Windows (128 bits on ReFS).
    pub ino: u128,
    /// The identity a Python older than 3.12 reported on Windows: the 32-bit
    /// volume serial and the 64-bit file index.
    #[cfg(windows)]
    pub legacy: (u64, u128),
    pub is_file: bool,
    pub is_dir: bool,
    pub nlink: u64,
    pub size: u64,
    pub mtime_ns: i128,
    /// Inode change time on POSIX, creation time on Windows, as in Python.
    pub ctime_ns: i128,
}

impl Stat {
    /// Whether this is the directory a location was registered on.
    ///
    /// On Windows the stored pair may have been written by a Python 3.10 or
    /// 3.11 node, which could only see the short volume serial and the file
    /// index. Both spellings name the same directory, so either matches;
    /// otherwise every location of such a node would read as changed after
    /// the upgrade.
    #[cfg(not(windows))]
    pub(crate) fn is_identity(&self, device: u64, inode: u128) -> bool {
        (self.dev, self.ino) == (device, inode)
    }

    /// See above: either the current or the older spelling of the identity.
    #[cfg(windows)]
    pub(crate) fn is_identity(&self, device: u64, inode: u128) -> bool {
        (self.dev, self.ino) == (device, inode) || self.legacy == (device, inode)
    }

    /// The fields that change if a file is replaced or rewritten.
    pub(crate) fn change_key(&self) -> (u64, u128, u64, i128, i128) {
        (self.dev, self.ino, self.size, self.mtime_ns, self.ctime_ns)
    }

    /// Whether this is still the file a plan recorded by inode and, where
    /// the plan has one, device. (Plans written before the device was
    /// recorded have none.)
    #[cfg(not(windows))]
    pub(crate) fn is_recorded_file(&self, inode: u128, device: Option<u64>) -> bool {
        self.ino == inode && device.is_none_or(|device| device == self.dev)
    }

    #[cfg(windows)]
    pub(crate) fn is_recorded_file(&self, inode: u128, device: Option<u64>) -> bool {
        (self.ino == inode && device.is_none_or(|device| device == self.dev))
            || (self.legacy.1 == inode && device.is_none_or(|device| device == self.legacy.0))
    }
}

/// How a transfer file is opened. Always for reading and writing: Windows
/// can only flush a handle it may write to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenMode {
    /// `O_RDWR`: the file must exist.
    Existing,
    /// `O_RDWR | O_CREAT`.
    Create,
    /// `O_RDWR | O_CREAT | O_EXCL`: the file must not exist.
    CreateNew,
}

/// `Path.is_symlink()`: false when the path cannot be examined.
pub(crate) fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// `Path.resolve(strict=True)`: the real path of something that exists.
pub(crate) fn resolve_strict(path: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(path).map(platform::plain)
}

/// `Path.resolve()`: symbolic links resolved as far as the path exists, the
/// rest appended as written.
pub(crate) fn resolve(path: &Path) -> PathBuf {
    platform::resolve(path)
}

/// `a == b` for two paths, as Python compares them on this platform.
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    platform::same_path(a, b)
}

/// `path.is_relative_to(root)`.
pub(crate) fn is_within(path: &Path, root: &Path) -> bool {
    platform::is_within(path, root)
}

/// `path.relative_to(root)`: the part of `path` below `root`, by name only
/// (nothing is resolved).
pub(crate) fn relative_to(path: &Path, root: &Path) -> Option<PathBuf> {
    if !is_within(path, root) {
        return None;
    }
    Some(path.components().skip(root.components().count()).collect())
}

/// `os.stat(path)`: follows symbolic links.
pub(crate) fn stat(path: &Path) -> io::Result<Stat> {
    platform::stat(path)
}

/// `os.fstat(fd)`.
pub(crate) fn fstat(file: &File) -> io::Result<Stat> {
    platform::fstat(file)
}

/// `shutil.disk_usage(path).free`: bytes available to this process.
pub(crate) fn disk_free(path: &Path) -> io::Result<u64> {
    platform::disk_free(path)
}

/// `os.access(path, os.W_OK | os.X_OK)`.
pub(crate) fn writable_dir(path: &Path) -> bool {
    platform::writable_dir(path)
}

/// `os.fsync(fd)`: the file's bytes are on the device when this returns.
pub(crate) fn sync(file: &File) -> io::Result<()> {
    platform::sync(file)
}

/// A verified storage root that later operations are anchored to.
///
/// On POSIX this holds the directory open. Files are then opened, renamed and
/// removed relative to that handle, so if the drive is unmounted and something
/// else appears at the same path between the identity check and the write,
/// the write still lands in (or fails on) the directory that was checked,
/// never on the boot disk underneath the mount point.
pub(crate) struct Root {
    path: PathBuf,
    #[cfg(unix)]
    dir: File,
}

impl Root {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// A file found by walking down from a [`Root`] without following any link.
pub(crate) struct Located {
    pub file: File,
    /// `os.stat(name, follow_symlinks=False)` of the same name, taken after
    /// the file was opened.
    named: NamedStat,
}

impl Located {
    /// The name's current metadata: a different file under the same name
    /// shows up as a different change key.
    pub(crate) fn named_stat(&self) -> io::Result<Stat> {
        platform::named_stat(&self.named)
    }
}

#[cfg(unix)]
struct NamedStat {
    dir: File,
    name: std::ffi::OsString,
}

#[cfg(not(unix))]
struct NamedStat {
    path: PathBuf,
}

#[cfg(unix)]
mod platform {
    use std::ffi::OsStr;
    use std::os::unix::fs::MetadataExt;

    use rustix::fs::{AtFlags, Mode, OFlags};

    use super::*;

    pub(super) fn plain(path: PathBuf) -> PathBuf {
        path
    }

    pub(super) fn same_path(a: &Path, b: &Path) -> bool {
        a == b
    }

    pub(super) fn is_within(path: &Path, root: &Path) -> bool {
        path.starts_with(root)
    }

    /// `os.path.realpath(path)` without `strict`.
    pub(super) fn resolve(path: &Path) -> PathBuf {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path)
        };
        // Components still to walk, last one first.
        let mut pending: Vec<std::ffi::OsString> =
            absolute.iter().rev().map(OsStr::to_os_string).collect();
        let mut resolved = PathBuf::from("/");
        // A loop of links stops being followed, as the kernel would stop.
        let mut links_left = 40;
        while let Some(name) = pending.pop() {
            if name == "/" || name == "." || name.is_empty() {
                continue;
            }
            if name == ".." {
                resolved.pop();
                continue;
            }
            let candidate = resolved.join(&name);
            let target = if links_left > 0 && is_symlink(&candidate) {
                std::fs::read_link(&candidate).ok()
            } else {
                None
            };
            match target {
                Some(target) => {
                    links_left -= 1;
                    if target.is_absolute() {
                        resolved = PathBuf::from("/");
                    }
                    pending.extend(target.iter().rev().map(OsStr::to_os_string));
                }
                None => resolved = candidate,
            }
        }
        resolved
    }

    fn from_metadata(meta: &std::fs::Metadata) -> Stat {
        Stat {
            dev: meta.dev(),
            ino: u128::from(meta.ino()),
            is_file: meta.is_file(),
            is_dir: meta.is_dir(),
            nlink: meta.nlink(),
            size: meta.size(),
            mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
            ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
        }
    }

    pub(super) fn stat(path: &Path) -> io::Result<Stat> {
        std::fs::metadata(path).map(|meta| from_metadata(&meta))
    }

    pub(super) fn fstat(file: &File) -> io::Result<Stat> {
        file.metadata().map(|meta| from_metadata(&meta))
    }

    pub(super) fn named_stat(named: &NamedStat) -> io::Result<Stat> {
        let stat =
            rustix::fs::statat(&named.dir, named.name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = rustix::fs::FileType::from_raw_mode(stat.st_mode);
        // The field types differ between architectures; the values do not.
        #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
        Ok(Stat {
            dev: stat.st_dev as u64,
            ino: stat.st_ino as u128,
            is_file: kind == rustix::fs::FileType::RegularFile,
            is_dir: kind == rustix::fs::FileType::Directory,
            nlink: stat.st_nlink as u64,
            size: stat.st_size as u64,
            mtime_ns: stat.st_mtime as i128 * 1_000_000_000 + stat.st_mtime_nsec as i128,
            ctime_ns: stat.st_ctime as i128 * 1_000_000_000 + stat.st_ctime_nsec as i128,
        })
    }

    pub(super) fn disk_free(path: &Path) -> io::Result<u64> {
        let stat = rustix::fs::statvfs(path)?;
        Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
    }

    pub(super) fn writable_dir(path: &Path) -> bool {
        use rustix::fs::Access;
        rustix::fs::access(path, Access::WRITE_OK | Access::EXEC_OK).is_ok()
    }

    pub(super) fn sync(file: &File) -> io::Result<()> {
        // Plain fsync, as `os.fsync` is. (`File::sync_all` asks macOS for a
        // full device flush, which is far slower per chunk.)
        Ok(rustix::fs::fsync(file)?)
    }

    impl Root {
        /// Open the directory itself, refusing a symbolic link in its place.
        pub(crate) fn open(path: &Path) -> io::Result<Self> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let dir = rustix::fs::open(path, flags, Mode::empty())?;
            Ok(Self { path: path.to_path_buf(), dir: File::from(dir) })
        }

        /// Whether operations are tied to an open directory handle. Where they
        /// are not, callers must check the location's identity again before
        /// an operation that publishes a file.
        pub(crate) fn anchored(&self) -> bool {
            true
        }

        /// The directory that is actually open.
        pub(crate) fn stat(&self) -> io::Result<Stat> {
            fstat(&self.dir)
        }

        /// Open `name` directly inside the root, never through a symbolic
        /// link: `O_NOFOLLOW` makes the open fail if the last component is
        /// one. A link there would redirect acknowledged bytes to a file of
        /// someone else's choosing.
        pub(crate) fn open_file(&self, name: &str, mode: OpenMode) -> io::Result<File> {
            let flags = OFlags::RDWR
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC
                | match mode {
                    OpenMode::Existing => OFlags::empty(),
                    OpenMode::Create => OFlags::CREATE,
                    OpenMode::CreateNew => OFlags::CREATE | OFlags::EXCL,
                };
            let fd = rustix::fs::openat(&self.dir, name, flags, Mode::from_raw_mode(0o600))?;
            Ok(File::from(fd))
        }

        /// Remove `name` from the root. A file that is already gone is fine.
        pub(crate) fn unlink(&self, name: &str) -> io::Result<()> {
            match rustix::fs::unlinkat(&self.dir, name, AtFlags::empty()) {
                Err(rustix::io::Errno::NOENT) => Ok(()),
                other => Ok(other?),
            }
        }

        /// `os.replace` within the root: atomic, and replaces `to` if present.
        pub(crate) fn rename(&self, from: &str, to: &str) -> io::Result<()> {
            Ok(rustix::fs::renameat(&self.dir, from, &self.dir, to)?)
        }

        /// Flush the directory, so a rename or a new name survives power loss.
        /// Without it the file's bytes can be durable under a name the
        /// directory does not durably hold.
        pub(crate) fn sync(&self) -> io::Result<()> {
            Ok(rustix::fs::fsync(&self.dir)?)
        }

        pub(crate) fn mkdir(&self, name: &str) -> io::Result<()> {
            Ok(rustix::fs::mkdirat(&self.dir, name, Mode::from_raw_mode(0o777))?)
        }

        /// Open the regular file at `relative` for reading, descending one
        /// directory at a time and refusing a symbolic link at every step.
        /// `O_NONBLOCK` keeps a FIFO planted under the name from hanging the
        /// open; the caller checks that what it got is a regular file.
        pub(crate) fn locate(&self, relative: &Path) -> io::Result<Located> {
            let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "not a file path");
            let name = relative.file_name().ok_or_else(invalid)?.to_os_string();
            let mut dir = self.dir.try_clone()?;
            if let Some(parent) = relative.parent() {
                for component in parent.iter() {
                    let flags =
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
                    dir = File::from(rustix::fs::openat(&dir, component, flags, Mode::empty())?);
                }
            }
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let file =
                File::from(rustix::fs::openat(&dir, name.as_os_str(), flags, Mode::empty())?);
            Ok(Located { file, named: NamedStat { dir, name } })
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetDiskFreeSpaceExW, GetFileInformationByHandle, GetFileInformationByHandleEx,
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_ID_INFO,
    };

    use super::*;

    /// 100 ns ticks between 1601-01-01 and 1970-01-01.
    const EPOCH_DIFFERENCE: i128 = 116_444_736_000_000_000;

    /// `C:\dir` for `\\?\C:\dir`, and `\\server\share` for `\\?\UNC\server\share`.
    /// Python stores and compares the plain form.
    pub(super) fn plain(path: PathBuf) -> PathBuf {
        let Some(text) = path.to_str() else { return path };
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        match text.strip_prefix(r"\\?\") {
            Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
            _ => path,
        }
    }

    /// Case-folded with one kind of separator: Windows paths compare without
    /// regard to case in Python.
    fn folded(path: &Path) -> String {
        path.to_string_lossy().to_lowercase().replace('/', "\\").trim_end_matches('\\').to_string()
    }

    pub(super) fn same_path(a: &Path, b: &Path) -> bool {
        folded(a) == folded(b)
    }

    pub(super) fn is_within(path: &Path, root: &Path) -> bool {
        let (path, root) = (folded(path), folded(root));
        path == root || path.strip_prefix(&root).is_some_and(|rest| rest.starts_with('\\'))
    }

    /// The real path of the longest part that exists, then the rest as written.
    pub(super) fn resolve(path: &Path) -> PathBuf {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let mut tail = Vec::new();
        let mut current = absolute.clone();
        loop {
            if let Ok(real) = std::fs::canonicalize(&current) {
                let mut out = plain(real);
                out.extend(tail.iter().rev());
                return out;
            }
            match (current.parent(), current.file_name()) {
                (Some(parent), Some(name)) => {
                    tail.push(name.to_os_string());
                    current = parent.to_path_buf();
                }
                _ => return absolute,
            }
        }
    }

    fn filetime_ns(ticks: u64) -> i128 {
        (i128::from(ticks) - EPOCH_DIFFERENCE) * 100
    }

    /// A volume serial number and a file id on that volume.
    type Identity = (u64, u128);

    /// Volume and file identity of an open handle, in the current form and in
    /// the one a Python older than 3.12 reported, and its link count.
    fn handle_identity(file: &File) -> io::Result<(Identity, Identity, u64)> {
        let handle = file.as_raw_handle() as HANDLE;
        // SAFETY: `handle` is a live handle owned by `file` for the duration
        // of both calls. Each call writes only into the plain-data struct it
        // is given, whose size is the one passed, and the struct is read only
        // after the call reports success.
        unsafe {
            let mut basic: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if GetFileInformationByHandle(handle, &mut basic) == 0 {
                return Err(io::Error::last_os_error());
            }
            let legacy = (
                u64::from(basic.dwVolumeSerialNumber),
                (u128::from(basic.nFileIndexHigh) << 32) | u128::from(basic.nFileIndexLow),
            );
            let mut id: FILE_ID_INFO = std::mem::zeroed();
            let has_id = GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                std::ptr::from_mut(&mut id).cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            ) != 0;
            // Python 3.12 and later report the 64-bit serial and the 128-bit
            // id where the file system provides them, and fall back to the
            // short forms where it does not (FAT, some network shares).
            let modern = if has_id {
                (id.VolumeSerialNumber, u128::from_le_bytes(id.FileId.Identifier))
            } else {
                legacy
            };
            Ok((modern, legacy, u64::from(basic.nNumberOfLinks)))
        }
    }

    fn from_handle(file: &File) -> io::Result<Stat> {
        let meta = file.metadata()?;
        let (modern, legacy, nlink) = handle_identity(file)?;
        Ok(Stat {
            dev: modern.0,
            ino: modern.1,
            legacy,
            is_file: meta.is_file(),
            is_dir: meta.is_dir(),
            nlink,
            size: meta.file_size(),
            mtime_ns: filetime_ns(meta.last_write_time()),
            ctime_ns: filetime_ns(meta.creation_time()),
        })
    }

    /// A handle that only reads attributes. Directories need
    /// `FILE_FLAG_BACKUP_SEMANTICS` to be opened at all.
    fn attributes_handle(path: &Path, follow: bool) -> io::Result<File> {
        let flags = if follow {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
        };
        std::fs::OpenOptions::new().access_mode(0).custom_flags(flags).open(path)
    }

    pub(super) fn stat(path: &Path) -> io::Result<Stat> {
        from_handle(&attributes_handle(path, true)?)
    }

    pub(super) fn fstat(file: &File) -> io::Result<Stat> {
        from_handle(file)
    }

    pub(super) fn named_stat(named: &NamedStat) -> io::Result<Stat> {
        from_handle(&attributes_handle(&named.path, false)?)
    }

    pub(super) fn disk_free(path: &Path) -> io::Result<u64> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let mut free: u64 = 0;
        // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the
        // call, and `free` is a valid `u64` for the one out-parameter used.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(free)
    }

    /// Python's `os.access` on Windows only looks at the read-only attribute,
    /// and a directory is always considered writable.
    pub(super) fn writable_dir(path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|meta| {
            let attributes = meta.file_attributes();
            attributes & FILE_ATTRIBUTE_DIRECTORY != 0 || attributes & FILE_ATTRIBUTE_READONLY == 0
        })
    }

    pub(super) fn sync(file: &File) -> io::Result<()> {
        // FlushFileBuffers, which needs a handle opened for writing.
        file.sync_all()
    }

    impl Root {
        /// Windows has no directory handles to anchor to: operations go by
        /// path, and the caller re-checks the location's identity instead.
        pub(crate) fn open(path: &Path) -> io::Result<Self> {
            Ok(Self { path: path.to_path_buf() })
        }

        pub(crate) fn anchored(&self) -> bool {
            false
        }

        pub(crate) fn stat(&self) -> io::Result<Stat> {
            stat(&self.path)
        }

        /// Open `name` inside the root without following a link. Python has
        /// no `O_NOFOLLOW` here and would follow one; this opens the reparse
        /// point itself and refuses it, which is what the POSIX path does.
        pub(crate) fn open_file(&self, name: &str, mode: OpenMode) -> io::Result<File> {
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            match mode {
                OpenMode::Existing => {}
                OpenMode::Create => {
                    options.create(true);
                }
                OpenMode::CreateNew => {
                    options.create_new(true);
                }
            }
            let file = options.open(self.path.join(name))?;
            if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::other("transfer target is a link"));
            }
            Ok(file)
        }

        pub(crate) fn unlink(&self, name: &str) -> io::Result<()> {
            match std::fs::remove_file(self.path.join(name)) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                other => other,
            }
        }

        pub(crate) fn rename(&self, from: &str, to: &str) -> io::Result<()> {
            std::fs::rename(self.path.join(from), self.path.join(to))
        }

        /// Nothing to flush: a directory cannot be opened for writing here,
        /// and NTFS journals the rename itself.
        pub(crate) fn sync(&self) -> io::Result<()> {
            Ok(())
        }

        pub(crate) fn mkdir(&self, name: &str) -> io::Result<()> {
            std::fs::create_dir(self.path.join(name))
        }

        pub(crate) fn locate(&self, relative: &Path) -> io::Result<Located> {
            let path = self.path.join(relative);
            let file = File::open(&path)?;
            Ok(Located { file, named: NamedStat { path } })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tailcam-fsx-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        resolve_strict(&dir).unwrap()
    }

    #[test]
    fn a_directory_is_recognised_by_identity_not_by_path() {
        let base = scratch("identity");
        let root = base.join("root");
        std::fs::create_dir(&root).unwrap();
        let original = stat(&root).unwrap();
        assert!(original.is_dir && !original.is_file);
        assert!(original.is_identity(original.dev, original.ino));
        // Something else at the same path is a different directory.
        std::fs::rename(&root, base.join("moved")).unwrap();
        std::fs::create_dir(&root).unwrap();
        let replacement = stat(&root).unwrap();
        assert!(!replacement.is_identity(original.dev, original.ino));
        assert!(stat(&base.join("moved")).unwrap().is_identity(original.dev, original.ino));
        assert!(stat(&base.join("missing")).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn root_operations_stay_inside_the_root() {
        let base = scratch("root");
        let root = Root::open(&base).unwrap();
        assert!(root
            .stat()
            .unwrap()
            .is_identity(stat(&base).unwrap().dev, stat(&base).unwrap().ino));
        assert!(root.open_file("a", OpenMode::Existing).is_err());
        {
            use std::io::Write;
            let mut file = root.open_file("a", OpenMode::Create).unwrap();
            file.write_all(b"bytes").unwrap();
            sync(&file).unwrap();
            let info = fstat(&file).unwrap();
            assert!(info.is_file && info.nlink == 1 && info.size == 5);
        }
        assert!(root.open_file("a", OpenMode::CreateNew).is_err());
        root.rename("a", "b").unwrap();
        root.sync().unwrap();
        assert_eq!(std::fs::read(base.join("b")).unwrap(), b"bytes");
        root.mkdir("work").unwrap();
        assert!(base.join("work").is_dir());
        root.unlink("b").unwrap();
        root.unlink("b").unwrap(); // already gone
        assert!(!base.join("b").exists());
        assert!(disk_free(&base).unwrap() > 0);
        assert!(writable_dir(&base));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn links_are_refused_not_followed() {
        let base = scratch("links");
        let outside = scratch("outside");
        std::fs::write(outside.join("secret"), b"private").unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), base.join("incoming")).unwrap();
        let root = Root::open(&base).unwrap();
        for mode in [OpenMode::Existing, OpenMode::Create] {
            assert!(root.open_file("incoming", mode).is_err());
        }
        assert_eq!(std::fs::read(outside.join("secret")).unwrap(), b"private");
        // A hard link opens, and reports that it is not the only name.
        std::fs::hard_link(outside.join("secret"), base.join("linked")).unwrap();
        let linked = root.open_file("linked", OpenMode::Existing).unwrap();
        assert_eq!(fstat(&linked).unwrap().nlink, 2);
        // A root that is itself a link is not opened.
        std::os::unix::fs::symlink(&outside, base.join("alias")).unwrap();
        assert!(Root::open(&base.join("alias")).is_err());
        // Nor is a link anywhere on the way down to a file.
        std::fs::create_dir(base.join("sub")).unwrap();
        std::fs::write(base.join("sub").join("real"), b"x").unwrap();
        let located = root.locate(Path::new("sub/real")).unwrap();
        assert_eq!(
            located.named_stat().unwrap().change_key(),
            fstat(&located.file).unwrap().change_key()
        );
        assert!(root.locate(Path::new("alias/secret")).is_err());
        assert!(root.locate(Path::new("incoming")).is_err());
        std::fs::remove_dir_all(&base).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_open_root_follows_the_directory_not_the_path() {
        let base = scratch("anchor");
        let mount = base.join("mount");
        std::fs::create_dir(&mount).unwrap();
        let root = Root::open(&mount).unwrap();
        // The drive goes away and an empty directory takes its place.
        std::fs::rename(&mount, base.join("detached")).unwrap();
        std::fs::create_dir(&mount).unwrap();
        drop(root.open_file("incoming", OpenMode::Create).unwrap());
        assert!(base.join("detached").join("incoming").exists());
        assert_eq!(std::fs::read_dir(&mount).unwrap().count(), 0);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn resolve_follows_links_and_keeps_a_missing_tail() {
        let base = scratch("resolve");
        std::fs::create_dir_all(base.join("real").join("deep")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        assert_eq!(resolve(&base.join("link").join("deep")), base.join("real").join("deep"));
        assert_eq!(
            resolve(&base.join("link").join("missing").join("file")),
            base.join("real").join("missing").join("file")
        );
        assert_eq!(resolve(&base.join("link").join("deep").join("..")), base.join("real"));
        assert_eq!(
            resolve(&base.join("real").join(".").join("deep")),
            base.join("real").join("deep")
        );
        assert!(resolve_strict(&base.join("missing")).is_err());
        assert!(is_symlink(&base.join("link")) && !is_symlink(&base.join("real")));
        assert!(is_within(&base.join("real").join("deep"), &base.join("real")));
        assert!(!is_within(&base.join("really"), &base.join("real")));
        // A loop ends instead of spinning.
        std::os::unix::fs::symlink(base.join("b"), base.join("a")).unwrap();
        std::os::unix::fs::symlink(base.join("a"), base.join("b")).unwrap();
        let _ = resolve(&base.join("a"));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
