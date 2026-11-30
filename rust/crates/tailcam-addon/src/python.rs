//! Finding a Python to run the add-on with.
//!
//! The Python named in `TAILCAM_PYTHON` is used and no other. Otherwise
//! these are looked at, in order:
//!
//! 1. the add-on's own environment under the data directory (made by
//!    `tailcam addon install`);
//! 2. a Python beside this program, which is where pip puts the libraries
//!    when TailCam was installed with `pip install 'tailcam[homekit]'`;
//! 3. the environment a TailCam 1.x install on this machine ran in, if it
//!    is still there, which is what makes an upgrade from 1.x painless: it
//!    already holds HAP-python, Ultralytics, or whatever that install used;
//! 4. where the caller allows it, `python3` or `python` on the path.
//!
//! A feature takes the first of these that has the libraries it needs, so
//! HomeKit can come from a 1.x environment while plugins use the add-on's
//! own. If none has them, the first working one is used, and its answer is
//! "not installed".

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The oldest Python the add-on's code runs on.
pub const MINIMUM: (u32, u32) = (3, 9);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Named in `TAILCAM_PYTHON`.
    Chosen,
    /// The add-on's own environment.
    Environment,
    /// A Python in the same folder as this program (a pip install).
    Beside,
    /// The environment a TailCam 1.x install ran in.
    Previous,
    /// Found on the path.
    System,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Python {
    pub path: PathBuf,
    pub version: (u32, u32),
    pub origin: Origin,
}

/// Where the add-on's own environment lives.
pub fn environment_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("addon").join("venv")
}

/// Where a TailCam 1.x install kept its Python environment: inside the data
/// directory on Linux and Windows, and under `~/.local/share/tailcam` on
/// macOS and Linux whatever the data directory was.
pub fn previous_environments(data_dir: &Path) -> Vec<PathBuf> {
    let mut places = vec![data_dir.join("venv")];
    if cfg!(unix) {
        if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
            let classic =
                PathBuf::from(home).join(".local").join("share").join("tailcam").join("venv");
            if !places.contains(&classic) {
                places.push(classic);
            }
        }
    }
    places
}

/// The interpreter inside an environment, wherever the platform puts it.
pub fn environment_python(environment: &Path) -> PathBuf {
    if cfg!(windows) {
        environment.join("Scripts").join("python.exe")
    } else {
        environment.join("bin").join("python")
    }
}

/// A child that must not open a console window on Windows, where the server
/// may be running with none.
pub fn quiet(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Ask `path` for its version. `None` when it is not a working Python (the
/// Windows store placeholder, for one), or does not answer in time.
pub fn probe(path: &Path) -> Option<(u32, u32)> {
    let mut command = Command::new(path);
    command
        .args(["-c", "import sys; print(sys.version_info[0], sys.version_info[1])"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = quiet(&mut command).spawn().ok()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut parts = text.split_whitespace().map(str::parse::<u32>);
    Some((parts.next()?.ok()?, parts.next()?.ok()?))
}

/// Which of `modules` this Python could import, asked without importing
/// them (torch alone takes seconds to import).
pub fn importable(python: &Path, modules: &[&str]) -> Vec<String> {
    let script = "import importlib.util, sys\n\
                  for name in sys.argv[1:]:\n\
                  \x20   try:\n\
                  \x20       found = importlib.util.find_spec(name) is not None\n\
                  \x20   except Exception:\n\
                  \x20       found = False\n\
                  \x20   if found:\n\
                  \x20       print(name)\n";
    let mut command = Command::new(python);
    command.arg("-c").arg(script).args(modules).stdin(Stdio::null()).stderr(Stdio::null());
    match quiet(&mut command).output() {
        Ok(output) => String::from_utf8_lossy(&output.stdout).lines().map(str::to_string).collect(),
        Err(_) => Vec::new(),
    }
}

fn usable(path: PathBuf, origin: Origin) -> Result<Python, String> {
    match probe(&path) {
        Some(version) if version >= MINIMUM => Ok(Python { path, version, origin }),
        Some((major, minor)) => Err(format!(
            "{} is Python {major}.{minor}; the add-on needs {}.{} or newer",
            path.display(),
            MINIMUM.0,
            MINIMUM.1
        )),
        None => Err(format!("{} is not a working Python", path.display())),
    }
}

/// A Python in the folder this program is in. pip installs a wheel's program
/// into the environment's own `bin` (or `Scripts`), next to its interpreter.
fn beside() -> Option<PathBuf> {
    let folder = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let names: &[&str] = if cfg!(windows) { &["python.exe"] } else { &["python", "python3"] };
    names.iter().map(|name| folder.join(name)).find(|path| path.is_file())
}

/// Every place a Python might be, in the order they are preferred. Nothing
/// is run to make the list.
fn places(data_dir: &Path, system: bool) -> Vec<(PathBuf, Origin)> {
    let mut places = Vec::new();
    let own = environment_python(&environment_dir(data_dir));
    if own.is_file() {
        places.push((own, Origin::Environment));
    }
    if let Some(python) = beside() {
        places.push((python, Origin::Beside));
    }
    for previous in previous_environments(data_dir) {
        let python = environment_python(&previous);
        if python.is_file() {
            places.push((python, Origin::Previous));
        }
    }
    if system {
        places.push((PathBuf::from("python3"), Origin::System));
        places.push((PathBuf::from("python"), Origin::System));
    }
    places
}

fn none_found(system: bool) -> String {
    if system {
        "No Python 3.9 or newer was found. Install Python, or run `tailcam addon install`."
            .to_string()
    } else {
        "The Python add-on is not installed. Run `tailcam addon install`.".to_string()
    }
}

/// The Python to use. `system` allows falling back to one on the path.
pub fn find(data_dir: &Path, system: bool) -> Result<Python, String> {
    find_with(data_dir, system, &[])
}

/// The first Python that can import every module in `needs`. If none can,
/// the first one that works at all: asked for the feature, it will say the
/// library is not installed, which is the truth.
pub fn find_with(data_dir: &Path, system: bool, needs: &[&str]) -> Result<Python, String> {
    if let Some(chosen) = std::env::var_os("TAILCAM_PYTHON").filter(|value| !value.is_empty()) {
        // Named on purpose: if it does not work, say so instead of quietly
        // using a different one.
        return usable(PathBuf::from(chosen), Origin::Chosen);
    }
    let mut first = None;
    for (path, origin) in places(data_dir, system) {
        let Ok(python) = usable(path, origin) else { continue };
        if needs.is_empty() || importable(&python.path, needs).len() == needs.len() {
            return Ok(python);
        }
        first.get_or_insert(python);
    }
    first.ok_or_else(|| none_found(system))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn something_that_is_not_python_is_refused() {
        let missing = std::env::temp_dir().join("tailcam-no-such-python");
        assert_eq!(probe(&missing), None);
        let refused = usable(missing, Origin::Chosen).unwrap_err();
        assert!(refused.ends_with("is not a working Python"), "{refused}");
    }

    #[test]
    fn the_environment_interpreter_is_where_the_platform_puts_it() {
        let environment = environment_dir(Path::new("data"));
        assert_eq!(environment, Path::new("data").join("addon").join("venv"));
        let python = environment_python(&environment);
        assert!(python.starts_with(&environment));
        let name = python.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(name, if cfg!(windows) { "python.exe" } else { "python" });
    }

    #[test]
    fn a_1x_install_s_environment_is_looked_for_where_1x_put_it() {
        let data = Path::new("data");
        let places = previous_environments(data);
        assert_eq!(places[0], data.join("venv"));
        if cfg!(unix) && std::env::var_os("HOME").is_some() {
            assert!(places[1].ends_with(Path::new(".local/share/tailcam/venv")), "{places:?}");
        }
    }

    #[test]
    fn a_feature_takes_the_first_python_that_has_its_libraries() {
        if std::env::var_os("TAILCAM_PYTHON").is_some() {
            return; // a named Python is used whatever it has
        }
        let empty = std::env::temp_dir().join("tailcam-addon-nothing-here");
        let Ok(any) = find(&empty, true) else { return };
        // The standard library is in every Python, so the answer is the same.
        assert_eq!(find_with(&empty, true, &["json"]).unwrap(), any);
        // Nobody has this; the first working Python is still offered, so the
        // feature can say for itself that its library is missing.
        assert_eq!(find_with(&empty, true, &["tailcam_no_such_module"]).unwrap(), any);
    }

    #[test]
    fn a_python_on_the_path_is_found_and_described() {
        // Every machine these tests run on has one; a machine without is
        // told so by `find`, which is the other thing checked here.
        let empty = std::env::temp_dir().join("tailcam-addon-nothing-here");
        match find(&empty, true) {
            Ok(python) => {
                assert!(python.version >= MINIMUM);
                assert_eq!(probe(&python.path), Some(python.version));
            }
            Err(reason) => assert!(reason.starts_with("No Python 3.9 or newer"), "{reason}"),
        }
        if let Ok(python) = find(&empty, true) {
            // The standard library is there; a made-up module is not.
            let found = importable(&python.path, &["json", "tailcam_no_such_module", "os.path"]);
            assert_eq!(found, ["json", "os.path"]);
        }
        let upgraded = previous_environments(&empty)
            .iter()
            .any(|environment| environment_python(environment).is_file());
        if std::env::var_os("TAILCAM_PYTHON").is_none() && !upgraded {
            let reason = find(&empty, false).unwrap_err();
            assert_eq!(reason, "The Python add-on is not installed. Run `tailcam addon install`.");
        }
    }
}
