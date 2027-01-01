//! The add-on's Python source, carried inside the binary.
//!
//! The package in `rust/addon/` is embedded at build time and written to
//! disk the first time something needs it. The folder is named after a
//! digest of its contents, so a binary always runs exactly the Python it was
//! built with, and an upgrade never runs a half-replaced copy.

use std::io;
use std::path::{Path, PathBuf};

use rust_embed::RustEmbed;
use sha2::{Digest, Sha256};

#[derive(RustEmbed)]
#[folder = "../../addon"]
struct Source;

/// Written last, so a folder that has it is whole.
const COMPLETE: &str = ".complete";

/// The embedded files in a fixed order. Bytecode a developer's Python left
/// beside the source is not part of the package.
fn files() -> Vec<String> {
    let mut names: Vec<String> = Source::iter()
        .map(|name| name.into_owned())
        .filter(|name| !name.contains("__pycache__") && !name.ends_with(".pyc"))
        .collect();
    names.sort();
    names
}

/// A short name for exactly this set of files.
pub fn digest() -> String {
    let mut hasher = Sha256::new();
    for name in files() {
        if let Some(file) = Source::get(&name) {
            hasher.update(name.as_bytes());
            hasher.update([0]);
            hasher.update((file.data.len() as u64).to_le_bytes());
            hasher.update(&file.data);
        }
    }
    hasher.finalize().iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

/// Make sure the package is on disk under `base`, and say where. Safe to
/// call from several processes at once: each writes its own scratch folder
/// and one rename wins.
pub fn ensure(base: &Path) -> io::Result<PathBuf> {
    let target = base.join(format!("pkg-{}", digest()));
    if target.join(COMPLETE).is_file() {
        return Ok(target);
    }
    std::fs::create_dir_all(base)?;
    let scratch = base.join(format!(".pkg-{:016x}", rand::random::<u64>()));
    let written = write_all(&scratch);
    if let Err(err) = written {
        let _ = std::fs::remove_dir_all(&scratch);
        return Err(err);
    }
    match std::fs::rename(&scratch, &target) {
        Ok(()) => Ok(target),
        Err(err) => {
            // Somebody else finished first, or a broken copy is in the way.
            let _ = std::fs::remove_dir_all(&scratch);
            if target.join(COMPLETE).is_file() {
                Ok(target)
            } else {
                Err(err)
            }
        }
    }
}

fn write_all(dir: &Path) -> io::Result<()> {
    for name in files() {
        let Some(file) = Source::get(&name) else { continue };
        // Embedded names use forward slashes on every platform.
        let path = name.split('/').fold(dir.to_path_buf(), |path, part| path.join(part));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, &file.data)?;
    }
    std::fs::write(dir.join(COMPLETE), digest())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_package_is_embedded_whole_and_written_once() {
        let names = files();
        for needed in [
            "tailcam_addon/__main__.py",
            "tailcam_addon/rpc.py",
            "tailcam_addon/plugins_service.py",
            "tailcam/plugins/sdk.py",
            "tailcam/paths.py",
        ] {
            assert!(names.iter().any(|name| name == needed), "{needed} is not embedded");
        }
        assert!(names.iter().all(|name| !name.contains("__pycache__")), "{names:?}");

        let base = std::env::temp_dir().join(format!("tailcam-addon-{:x}", rand::random::<u64>()));
        let first = ensure(&base).unwrap();
        assert_eq!(first.file_name().unwrap().to_string_lossy(), format!("pkg-{}", digest()));
        assert!(first.join("tailcam_addon").join("__main__.py").is_file());
        assert!(first.join("tailcam").join("plugins").join("sdk.py").is_file());
        // A second call finds it and leaves nothing behind.
        assert_eq!(ensure(&base).unwrap(), first);
        let entries: Vec<_> = std::fs::read_dir(&base).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1);

        // A copy that was cut short is not trusted.
        std::fs::remove_file(first.join(COMPLETE)).unwrap();
        assert!(ensure(&base).is_err() || first.join(COMPLETE).is_file());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
