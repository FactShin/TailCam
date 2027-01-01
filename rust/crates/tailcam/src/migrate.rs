//! One-time migration of a pre-rename *AnyCam* install into the TailCam layout.
//!
//! Ported from `src/tailcam/migrate.py`. When a machine that previously ran
//! AnyCam installs TailCam, this moves the old config, media and SQLite
//! database into the TailCam directories so cameras, settings, recordings
//! and motion-event history all carry over. It is idempotent and safe: it
//! only moves data into a TailCam location that does not already hold its
//! own, and it never touches a live TailCam install.
//!
//! It runs automatically (once) before any command except `setup`, and can be
//! invoked explicitly with `tailcam migrate`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use tailcam_core::paths::{self, Paths};

use crate::term::say;

/// When the user explicitly points TailCam at a directory, that location is
/// authoritative: data must not be dragged into it from the default AnyCam
/// locations. This also keeps test suites (which isolate with these
/// variables) away from a developer's real install.
const OVERRIDE_VARS: [&str; 3] = ["TAILCAM_CONFIG_DIR", "TAILCAM_CONFIG", "TAILCAM_DATA_DIR"];

/// Markers that prove a directory actually holds AnyCam data and is not,
/// say, the bare `~/.local/share/tailcam/` an installer created.
const CONFIG_MARKERS: &[&str] = &["config.toml", "config.toml.bad"];
const DATA_MARKERS: &[&str] = &["anycam.db", "tailcam.db", "media"];

/// Never carried across: the old virtualenv lived under the Linux data dir.
const SKIP_NAMES: &[&str] = &["venv"];
/// Pid files are stale the moment the old process exits.
const SKIP_EXTENSIONS: &[&str] = &["pid"];

/// The four directories a migration is between.
#[derive(Debug, Clone)]
pub struct Layout {
    pub legacy_config: PathBuf,
    pub config: PathBuf,
    pub legacy_data: PathBuf,
    pub data: PathBuf,
    /// An override variable is set: nothing is ever migrated.
    pub overridden: bool,
}

fn has_data(directory: &Path, markers: &[&str]) -> bool {
    directory.is_dir() && markers.iter().any(|marker| directory.join(marker).exists())
}

fn skipped(name: &std::ffi::OsStr) -> bool {
    let path = Path::new(name);
    SKIP_NAMES.iter().any(|skip| name == *skip)
        || path.extension().is_some_and(|ext| SKIP_EXTENSIONS.iter().any(|skip| ext == *skip))
}

/// Move a file or directory, as Python's `shutil.move`: a rename where that
/// works, a copy and delete where it does not (another filesystem).
fn move_entry(from: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    if std::fs::symlink_metadata(from)?.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            move_entry(&entry.path(), &to.join(entry.file_name()))?;
        }
        std::fs::remove_dir(from)
    } else {
        std::fs::copy(from, to)?;
        std::fs::remove_file(from)
    }
}

impl Layout {
    pub fn from_env(paths: &Paths) -> Self {
        Self {
            legacy_config: paths::legacy_config_dir(),
            config: paths.config_dir().to_path_buf(),
            legacy_data: paths::legacy_data_dir(),
            data: paths.data_dir().to_path_buf(),
            overridden: OVERRIDE_VARS
                .iter()
                .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty())),
        }
    }

    /// `(legacy, new, markers)` pairs, de-duplicated. On macOS the config
    /// and data dirs are the same path, so the pair would otherwise appear
    /// twice.
    fn targets(&self) -> Vec<(&Path, &Path, &'static [&'static str])> {
        let resolve = tailcam_core::disk::resolve;
        let mut pairs: Vec<(&Path, &Path, &'static [&'static str])> =
            vec![(&self.legacy_config, &self.config, CONFIG_MARKERS)];
        let same = resolve(&self.legacy_data) == resolve(&self.legacy_config)
            && resolve(&self.data) == resolve(&self.config);
        if !same {
            pairs.push((&self.legacy_data, &self.data, DATA_MARKERS));
        }
        pairs
    }

    /// True if a populated AnyCam dir exists and its TailCam counterpart is
    /// empty.
    pub fn needs_migration(&self) -> bool {
        !self.overridden
            && self
                .targets()
                .into_iter()
                .any(|(legacy, new, markers)| has_data(legacy, markers) && !has_data(new, markers))
    }

    /// Whether an AnyCam directory exists at all, migrated or not.
    pub fn legacy_install_exists(&self) -> bool {
        self.legacy_config.exists() || self.legacy_data.exists()
    }

    /// Move AnyCam data into the TailCam layout. Returns a readable log of
    /// what was done.
    pub fn migrate(&self) -> std::io::Result<Vec<String>> {
        let mut actions = Vec::new();
        for (legacy, new, markers) in self.targets() {
            if !has_data(legacy, markers) {
                continue;
            }
            if has_data(new, markers) {
                actions.push(format!("Skipped {} (already has TailCam data).", new.display()));
                continue;
            }
            std::fs::create_dir_all(new)?;
            let mut names: Vec<_> = std::fs::read_dir(legacy)?
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .map(|entry| entry.file_name())
                .collect();
            names.sort();
            for name in names {
                let destination = new.join(&name);
                if skipped(&name) || destination.exists() {
                    continue;
                }
                move_entry(&legacy.join(&name), &destination)?;
                actions.push(format!("Moved {} → {}", name.to_string_lossy(), new.display()));
            }
            // Tidy up the now-empty legacy dir (ignore if anything is left behind).
            let _ = std::fs::remove_dir(legacy);
        }
        actions.extend(self.rename_database()?);
        if !actions.is_empty() {
            tracing::info!("Migrated AnyCam data to TailCam: {}", actions.join("; "));
        }
        Ok(actions)
    }

    /// `anycam.db` → `tailcam.db` (plus its `-wal`/`-shm` sidecars), in the
    /// data dir.
    fn rename_database(&self) -> std::io::Result<Vec<String>> {
        let mut actions = Vec::new();
        for suffix in ["", "-wal", "-shm"] {
            let (old, new) = (format!("anycam.db{suffix}"), format!("tailcam.db{suffix}"));
            if self.data.join(&old).exists() && !self.data.join(&new).exists() {
                std::fs::rename(self.data.join(&old), self.data.join(&new))?;
                actions.push(format!("Renamed {old} → {new}"));
            }
        }
        Ok(actions)
    }
}

/// The first run after a clean reinstall from the old AnyCam build: pull the
/// old config, media and database across. A cheap marker check, then a
/// one-time move. `Err` is a move that failed part-way; the command must not
/// go on to start on half of the old data.
pub fn run_automatically(paths: &Paths, quiet: bool) -> Result<(), String> {
    let layout = Layout::from_env(paths);
    if !layout.needs_migration() {
        return Ok(());
    }
    let actions = layout
        .migrate()
        .map_err(|err| format!("Could not move the AnyCam data into the TailCam folders: {err}"))?;
    if !quiet {
        let mut err = std::io::stderr();
        for line in actions {
            say!(err, "· {line}");
        }
    }
    Ok(())
}

fn report(layout: &Layout, out: &mut dyn Write) -> std::io::Result<()> {
    if !layout.needs_migration() {
        if layout.legacy_install_exists() {
            say!(out, "Nothing to migrate (TailCam already has its data).");
        } else {
            say!(out, "No pre-rename AnyCam install found.");
        }
        return Ok(());
    }
    let actions = layout.migrate()?;
    for line in &actions {
        say!(out, "{line}");
    }
    say!(out, "Migrated {} item(s) from AnyCam to TailCam.", actions.len());
    Ok(())
}

/// `tailcam migrate`
pub fn command() -> ExitCode {
    match report(&Layout::from_env(&Paths::from_env()), &mut std::io::stdout()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            say!(std::io::stderr(), "Migration stopped: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::testing::scratch_home;

    /// A Linux-shaped install: separate config and data directories.
    fn layout(root: &Path) -> Layout {
        Layout {
            legacy_config: root.join("config/anycam"),
            config: root.join("config/tailcam"),
            legacy_data: root.join("share/anycam"),
            data: root.join("share/tailcam"),
            overridden: false,
        }
    }

    fn write(path: PathBuf, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn anycam_install(layout: &Layout) {
        write(layout.legacy_config.join("config.toml"), "[server]\nport = 9000\n");
        write(layout.legacy_data.join("anycam.db"), "db");
        write(layout.legacy_data.join("anycam.db-wal"), "wal");
        write(layout.legacy_data.join("media/clip.mp4"), "video");
        write(layout.legacy_data.join("venv/bin/python"), "old interpreter");
        write(layout.legacy_data.join("anycam.pid"), "123");
    }

    fn report_text(layout: &Layout) -> String {
        let mut out = Vec::new();
        report(layout, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn an_anycam_install_moves_into_empty_tailcam_directories() {
        let root = scratch_home("migrate-full");
        let layout = layout(&root);
        anycam_install(&layout);
        // The installer made the data dir for its own files; it holds no data.
        std::fs::create_dir_all(&layout.data).unwrap();
        assert!(layout.needs_migration());

        let actions = layout.migrate().unwrap();
        assert_eq!(
            actions,
            [
                format!("Moved config.toml → {}", layout.config.display()),
                format!("Moved anycam.db → {}", layout.data.display()),
                format!("Moved anycam.db-wal → {}", layout.data.display()),
                format!("Moved media → {}", layout.data.display()),
                "Renamed anycam.db → tailcam.db".to_string(),
                "Renamed anycam.db-wal → tailcam.db-wal".to_string(),
            ]
        );
        let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();
        assert_eq!(read(layout.config.join("config.toml")), "[server]\nport = 9000\n");
        assert_eq!(read(layout.data.join("tailcam.db")), "db");
        assert_eq!(read(layout.data.join("tailcam.db-wal")), "wal");
        assert_eq!(read(layout.data.join("media/clip.mp4")), "video");
        // The emptied config dir is removed; the data dir keeps what was skipped.
        assert!(!layout.legacy_config.exists());
        assert!(layout.legacy_data.join("venv/bin/python").exists());
        assert!(layout.legacy_data.join("anycam.pid").exists());
        assert!(!layout.data.join("venv").exists() && !layout.data.join("anycam.pid").exists());

        // Running again changes nothing.
        assert!(!layout.needs_migration());
        assert_eq!(report_text(&layout), "Nothing to migrate (TailCam already has its data).\n");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_tailcam_directory_with_its_own_data_is_never_overwritten() {
        let root = scratch_home("migrate-live");
        let layout = layout(&root);
        anycam_install(&layout);
        write(layout.config.join("config.toml"), "[server]\nport = 8088\n");
        write(layout.data.join("tailcam.db"), "live");
        assert!(!layout.needs_migration());
        // Asked for explicitly, it still moves nothing and says why.
        assert_eq!(
            layout.migrate().unwrap(),
            [
                format!("Skipped {} (already has TailCam data).", layout.config.display()),
                format!("Skipped {} (already has TailCam data).", layout.data.display()),
            ]
        );
        assert_eq!(
            std::fs::read_to_string(layout.config.join("config.toml")).unwrap(),
            "[server]\nport = 8088\n"
        );
        assert_eq!(std::fs::read_to_string(layout.data.join("tailcam.db")).unwrap(), "live");
        assert!(layout.legacy_data.join("anycam.db").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn each_directory_pair_is_decided_on_its_own() {
        // TailCam already has a config, but its data directory is empty:
        // media and the database still come across, the config does not.
        let root = scratch_home("migrate-partial");
        let layout = layout(&root);
        anycam_install(&layout);
        write(layout.config.join("config.toml.bad"), "kept for repair");
        assert!(layout.needs_migration());
        let actions = layout.migrate().unwrap();
        assert_eq!(
            actions[0],
            format!("Skipped {} (already has TailCam data).", layout.config.display())
        );
        assert!(layout.legacy_config.join("config.toml").exists());
        assert!(layout.data.join("tailcam.db").exists());
        // A file already at the destination is left alone, without a word.
        let root2 = scratch_home("migrate-collision");
        let other = self::layout(&root2);
        anycam_install(&other);
        write(other.data.join("notes.txt"), "mine");
        write(other.legacy_data.join("notes.txt"), "theirs");
        let actions = other.migrate().unwrap();
        assert!(!actions.iter().any(|line| line.contains("notes.txt")));
        assert_eq!(std::fs::read_to_string(other.data.join("notes.txt")).unwrap(), "mine");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(root2);
    }

    #[test]
    fn a_directory_without_markers_is_not_an_install() {
        let root = scratch_home("migrate-empty");
        let layout = layout(&root);
        assert_eq!(report_text(&layout), "No pre-rename AnyCam install found.\n");
        // An old virtualenv alone proves nothing.
        write(layout.legacy_data.join("venv/pyvenv.cfg"), "");
        assert!(!layout.needs_migration());
        assert_eq!(report_text(&layout), "Nothing to migrate (TailCam already has its data).\n");
        assert!(layout.migrate().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_overridden_location_is_authoritative() {
        let root = scratch_home("migrate-override");
        let layout = Layout { overridden: true, ..layout(&root) };
        anycam_install(&layout);
        assert!(!layout.needs_migration());
        assert_eq!(report_text(&layout), "Nothing to migrate (TailCam already has its data).\n");
        assert!(layout.legacy_data.join("anycam.db").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn one_shared_directory_is_migrated_once() {
        // macOS: config and data are the same folder.
        let root = scratch_home("migrate-shared");
        let layout = Layout {
            legacy_config: root.join("AnyCam"),
            config: root.join("TailCam"),
            legacy_data: root.join("AnyCam"),
            data: root.join("TailCam"),
            overridden: false,
        };
        write(layout.legacy_config.join("config.toml"), "c");
        write(layout.legacy_data.join("anycam.db"), "db");
        assert_eq!(layout.targets().len(), 1);
        assert_eq!(
            report_text(&layout),
            format!(
                "Moved anycam.db → {0}\nMoved config.toml → {0}\nRenamed anycam.db → tailcam.db\n\
                 Migrated 3 item(s) from AnyCam to TailCam.\n",
                layout.config.display()
            )
        );
        assert!(!layout.legacy_install_exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_directory_is_moved_even_where_rename_cannot_do_it() {
        let root = scratch_home("migrate-move");
        write(root.join("from/a/b.txt"), "deep");
        write(root.join("from/c.txt"), "top");
        // A destination that already exists as a directory defeats rename.
        std::fs::create_dir_all(root.join("to")).unwrap();
        write(root.join("to/keep.txt"), "keep");
        move_entry(&root.join("from"), &root.join("to")).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("to/a/b.txt")).unwrap(), "deep");
        assert_eq!(std::fs::read_to_string(root.join("to/c.txt")).unwrap(), "top");
        assert!(!root.join("from").exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
