//! Config, data and media locations on Linux, macOS and Windows.
//!
//! Ported from `src/tailcam/paths.py`. Every location can be overridden with
//! `TAILCAM_CONFIG_DIR`, `TAILCAM_CONFIG` and `TAILCAM_DATA_DIR`, which is how
//! the service units and the test suites point a node at an isolated directory.

use std::env;
use std::io;
use std::path::{Path, PathBuf};

use parking_lot::RwLock;

const APP_NAME: &str = "tailcam";
const APP_NAME_DESKTOP: &str = "TailCam";
const LEGACY_APP_NAME: &str = "anycam";
const LEGACY_APP_NAME_DESKTOP: &str = "AnyCam";

#[derive(Debug)]
pub struct Paths {
    config_dir: PathBuf,
    config_file: PathBuf,
    data_dir: PathBuf,
    /// Set from `[storage] media_dir` so recordings can live on another drive
    /// without moving the database or the config.
    media_override: RwLock<Option<PathBuf>>,
}

fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env::var_os(var).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var(name).ok().filter(|v| !v.is_empty()).map(|v| expand_user(&v))
}

/// `~` and `~/...` expand to the home directory, as Python's `expanduser`.
pub fn expand_user(value: &str) -> PathBuf {
    if value == "~" {
        home()
    } else if let Some(rest) = value.strip_prefix("~/").or_else(|| value.strip_prefix("~\\")) {
        home().join(rest)
    } else {
        PathBuf::from(value)
    }
}

fn app_dir_name() -> &'static str {
    if cfg!(any(windows, target_os = "macos")) {
        APP_NAME_DESKTOP
    } else {
        APP_NAME
    }
}

fn config_base() -> PathBuf {
    if cfg!(windows) {
        env_path("APPDATA").unwrap_or_else(|| home().join("AppData").join("Roaming"))
    } else if cfg!(target_os = "macos") {
        home().join("Library").join("Application Support")
    } else {
        env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config"))
    }
}

fn data_base() -> PathBuf {
    if cfg!(windows) {
        env_path("LOCALAPPDATA").unwrap_or_else(|| home().join("AppData").join("Local"))
    } else if cfg!(target_os = "macos") {
        home().join("Library").join("Application Support")
    } else {
        env_path("XDG_DATA_HOME").unwrap_or_else(|| home().join(".local").join("share"))
    }
}

fn legacy_app_dir_name() -> &'static str {
    if cfg!(any(windows, target_os = "macos")) {
        LEGACY_APP_NAME_DESKTOP
    } else {
        LEGACY_APP_NAME
    }
}

/// Where an install from before the rename (AnyCam) kept its config. Only
/// the one-time migration looks here: every other function returns the
/// TailCam location, and the `TAILCAM_*` overrides do not move this one.
pub fn legacy_config_dir() -> PathBuf {
    config_base().join(legacy_app_dir_name())
}

/// Where an install from before the rename kept its database and media.
pub fn legacy_data_dir() -> PathBuf {
    data_base().join(legacy_app_dir_name())
}

impl Paths {
    /// Resolve every location from the environment.
    pub fn from_env() -> Self {
        let config_dir =
            env_path("TAILCAM_CONFIG_DIR").unwrap_or_else(|| config_base().join(app_dir_name()));
        let config_file =
            env_path("TAILCAM_CONFIG").unwrap_or_else(|| config_dir.join("config.toml"));
        let data_dir =
            env_path("TAILCAM_DATA_DIR").unwrap_or_else(|| data_base().join(app_dir_name()));
        Self { config_dir, config_file, data_dir, media_override: RwLock::new(None) }
    }

    /// Explicit locations, for tests.
    pub fn at(config_dir: impl Into<PathBuf>, data_dir: impl Into<PathBuf>) -> Self {
        let config_dir = config_dir.into();
        Self {
            config_file: config_dir.join("config.toml"),
            config_dir,
            data_dir: data_dir.into(),
            media_override: RwLock::new(None),
        }
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn config_file(&self) -> &Path {
        &self.config_file
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn database_file(&self) -> PathBuf {
        self.data_dir.join("tailcam.db")
    }

    pub fn log_file(&self) -> PathBuf {
        self.data_dir.join("tailcam.log")
    }

    pub fn plugins_dir(&self) -> PathBuf {
        self.config_dir.join("plugins")
    }

    pub fn set_media_override(&self, path: &str) {
        let trimmed = path.trim();
        *self.media_override.write() =
            if trimmed.is_empty() { None } else { Some(expand_user(trimmed)) };
    }

    pub fn media_override(&self) -> Option<PathBuf> {
        self.media_override.read().clone()
    }

    pub fn default_media_dir(&self) -> PathBuf {
        self.data_dir.join("media")
    }

    pub fn media_dir(&self) -> PathBuf {
        self.media_override().unwrap_or_else(|| self.default_media_dir())
    }

    pub fn thumbnails_dir(&self) -> PathBuf {
        self.media_dir().join("thumbnails")
    }

    /// Each timelapse gets `<timelapse_dir>/<id>/` under the media location, so
    /// a custom save folder applies to timelapses too.
    pub fn timelapse_dir(&self) -> PathBuf {
        self.media_dir().join("timelapse")
    }

    pub fn training_dir(&self) -> PathBuf {
        self.data_dir.join("training")
    }

    pub fn datasets_dir(&self) -> PathBuf {
        self.training_dir().join("datasets")
    }

    pub fn models_dir(&self) -> PathBuf {
        self.training_dir().join("models")
    }

    /// Refuse writes when an explicitly configured mount has disappeared.
    pub fn require_media_root(&self) -> io::Result<()> {
        match self.media_override() {
            Some(path) if !path.is_dir() => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Configured media directory is unavailable; reconnect its storage",
            )),
            _ => Ok(()),
        }
    }

    /// Create owned directories without recreating a missing external media
    /// root: a missing configured root can mean an unplugged disk, and
    /// recreating it would silently redirect writes onto the system disk.
    pub fn ensure_dirs(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.config_dir)?;
        std::fs::create_dir_all(&self.data_dir)?;
        if let Some(path) = self.media_override() {
            if !path.is_dir() {
                return Ok(());
            }
        }
        std::fs::create_dir_all(self.media_dir())?;
        std::fs::create_dir_all(self.thumbnails_dir())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_follows_the_override() {
        let paths = Paths::at("/tmp/tc-config", "/tmp/tc-data");
        assert_eq!(paths.media_dir(), PathBuf::from("/tmp/tc-data/media"));
        assert_eq!(paths.database_file(), PathBuf::from("/tmp/tc-data/tailcam.db"));
        paths.set_media_override("  /mnt/nas/cams  ");
        assert_eq!(paths.media_dir(), PathBuf::from("/mnt/nas/cams"));
        assert_eq!(paths.timelapse_dir(), PathBuf::from("/mnt/nas/cams/timelapse"));
        paths.set_media_override("");
        assert_eq!(paths.media_dir(), PathBuf::from("/tmp/tc-data/media"));
    }

    #[test]
    fn a_missing_configured_root_is_an_error_not_a_new_directory() {
        let paths = Paths::at("/tmp/tc-config", "/tmp/tc-data");
        paths.set_media_override("/definitely/not/mounted/here");
        assert!(paths.require_media_root().is_err());
    }
}
