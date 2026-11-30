//! `tailcam addon`: the optional Python side of TailCam.
//!
//! TailCam itself needs no Python. A few features are built on Python
//! libraries and run in a child process when they are used: plugins other
//! people wrote, training and running `.pt` models, and the HomeKit bridge.
//! This command shows what that process would run with, and installs the
//! libraries a feature needs into a private environment under the data
//! directory, where they cannot disturb (or be disturbed by) anything else
//! on the machine.

use std::io::Write;
use std::path::Path;
use std::process::Stdio;

use clap::Subcommand;
use tailcam_addon::python::{self, Origin, Python};
use tailcam_core::paths::Paths;

use crate::term::{say, Paint, Style, Table};

#[derive(Subcommand)]
pub enum AddonCommand {
    /// Show which Python the add-on would use and what is installed for it.
    Status,
    /// Install what a feature needs: plugins, training, activelearning,
    /// florence2, qwen-vl, homekit, or all.
    Install {
        #[arg(required = true)]
        parts: Vec<String>,
    },
    /// Delete the add-on's private Python environment.
    Remove,
}

/// One installable piece: its name (the 1.x extra of the same name), what it
/// is for, the packages it needs, and a module whose presence shows it is
/// installed.
struct Part {
    name: &'static str,
    purpose: &'static str,
    packages: &'static [&'static str],
    proves: &'static [&'static str],
}

/// The same pins the 1.x extras carried.
const PARTS: [Part; 6] = [
    Part {
        name: "plugins",
        purpose: "Python plugins (the libraries most of them use)",
        packages: &["httpx~=0.28", "numpy~=2.1", "opencv-python-headless~=4.10", "pluggy~=1.5"],
        proves: &["httpx", "numpy", "cv2"],
    },
    Part {
        name: "training",
        purpose: "training and running your own models",
        packages: &["ultralytics>=8.3"],
        proves: &["ultralytics", "torch"],
    },
    Part {
        name: "activelearning",
        purpose: "Label Studio review",
        packages: &["label-studio-sdk>=1.0"],
        proves: &["label_studio_sdk"],
    },
    Part {
        name: "florence2",
        purpose: "Florence-2 labelling and fine-tuning",
        packages: &["torch>=2.2", "transformers>=4.44", "timm>=1.0", "einops>=0.8", "pillow>=10"],
        proves: &["transformers", "timm", "einops"],
    },
    Part {
        name: "qwen-vl",
        purpose: "Qwen2.5-VL labelling",
        packages: &[
            "torch>=2.2",
            "transformers>=4.49",
            "qwen-vl-utils>=0.0.8",
            "accelerate>=1.0",
            "pillow>=10",
        ],
        proves: &["transformers", "qwen_vl_utils", "accelerate"],
    },
    Part {
        name: "homekit",
        purpose: "the Apple HomeKit bridge",
        packages: &["HAP-python[QRCode]>=4.9,<6"],
        proves: &["pyhap"],
    },
];

fn part(name: &str) -> Option<&'static Part> {
    PARTS.iter().find(|part| part.name == name)
}

/// The parts named on the command line, in table order and without repeats.
fn chosen(names: &[String]) -> Result<Vec<&'static Part>, String> {
    if names.iter().any(|name| name == "all") {
        return Ok(PARTS.iter().collect());
    }
    for name in names {
        if part(name).is_none() {
            let known: Vec<&str> = PARTS.iter().map(|part| part.name).collect();
            return Err(format!(
                "\"{name}\" is not something the add-on has. Choose from: {}, all.",
                known.join(", ")
            ));
        }
    }
    Ok(PARTS.iter().filter(|part| names.iter().any(|name| name == part.name)).collect())
}

/// The packages for `parts`, each once, in the order first asked for.
fn packages(parts: &[&Part]) -> Vec<&'static str> {
    let mut wanted: Vec<&'static str> = Vec::new();
    for package in parts.iter().flat_map(|part| part.packages.iter()) {
        if !wanted.contains(package) {
            wanted.push(package);
        }
    }
    wanted
}

/// Which of `modules` this Python can import, asked without importing them
/// (torch alone takes seconds to import).
fn importable(python: &Path, modules: &[&str]) -> Vec<String> {
    let script = "import importlib.util, sys\n\
                  for name in sys.argv[1:]:\n\
                  \x20   try:\n\
                  \x20       found = importlib.util.find_spec(name) is not None\n\
                  \x20   except Exception:\n\
                  \x20       found = False\n\
                  \x20   if found:\n\
                  \x20       print(name)\n";
    let mut command = std::process::Command::new(python);
    command.arg("-c").arg(script).args(modules).stdin(Stdio::null()).stderr(Stdio::null());
    match python::quiet(&mut command).output() {
        Ok(output) => String::from_utf8_lossy(&output.stdout).lines().map(str::to_string).collect(),
        Err(_) => Vec::new(),
    }
}

fn origin(python: &Python) -> &'static str {
    match python.origin {
        Origin::Chosen => "named in TAILCAM_PYTHON",
        Origin::Environment => "the add-on's own environment",
        Origin::System => "found on this machine",
    }
}

fn status(paths: &Paths, style: Style) -> String {
    let mut table = Table::new("Python add-on", &["Part", "Status", "For"]);
    let found = python::find(paths.data_dir(), true);
    match &found {
        Ok(python) => table.row(vec![
            "Python".into(),
            format!("{}.{}", python.version.0, python.version.1).into(),
            format!("{} ({})", python.path.display(), origin(python)).into(),
        ]),
        Err(reason) => {
            table.row(vec!["Python".into(), "not found".into(), reason.as_str().into()]);
        }
    }
    let environment = python::environment_dir(paths.data_dir());
    let created = python::environment_python(&environment).is_file();
    table.row(vec![
        "Environment".into(),
        if created { "created" } else { "not created" }.into(),
        environment.display().to_string().into(),
    ]);
    let every: Vec<&str> = PARTS.iter().flat_map(|part| part.proves.iter().copied()).collect();
    let present = match &found {
        Ok(python) => importable(&python.path, &every),
        Err(_) => Vec::new(),
    };
    for part in &PARTS {
        let ready = found.is_ok()
            && part.proves.iter().all(|module| present.iter().any(|have| have == module));
        let state = if ready {
            style.paint(Paint::Green, "installed")
        } else {
            "not installed".to_string()
        };
        table.row(vec![part.name.into(), state.into(), part.purpose.into()]);
    }
    let mut text = table.render(style);
    text.push_str(
        "\nInstall a part with: tailcam addon install <part>\nPlugins that use only Python's \
         standard library run with any Python and need nothing installed.",
    );
    text
}

/// Run a command with its output going to the terminal. `Err` says what
/// failed in words.
fn run(program: &Path, args: &[&str], what: &str) -> Result<(), String> {
    let mut command = std::process::Command::new(program);
    command.args(args).stdin(Stdio::null());
    match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{what} failed ({status}).")),
        Err(err) => Err(format!("{what} failed: could not run {}: {err}", program.display())),
    }
}

fn install(
    paths: &Paths,
    names: &[String],
    out: &mut impl Write,
    style: Style,
) -> Result<(), String> {
    let parts = chosen(names)?;
    let environment = python::environment_dir(paths.data_dir());
    let own = python::environment_python(&environment);
    if !own.is_file() {
        // Whatever Python the machine has makes the environment; from then
        // on the environment's own copy is used.
        let base = python::find(paths.data_dir(), true)?;
        say!(
            out,
            "Creating the add-on's Python environment in {} (Python {}.{})",
            environment.display(),
            base.version.0,
            base.version.1
        );
        if let Some(parent) = environment.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("could not create {}: {err}", parent.display()))?;
        }
        let target = environment.to_string_lossy().into_owned();
        run(&base.path, &["-m", "venv", &target], "Creating the environment").map_err(
            |reason| {
                format!(
                    "{reason} On Debian and Ubuntu the venv module is a separate package: \
                 apt install python3-venv."
                )
            },
        )?;
    }
    let wanted = packages(&parts);
    say!(out, "Installing {}", wanted.join(", "));
    let mut args = vec!["-m", "pip", "install", "--upgrade", "--disable-pip-version-check"];
    args.extend(wanted.iter().copied());
    run(&own, &args, "Installing the packages")?;
    let names: Vec<&str> = parts.iter().map(|part| part.name).collect();
    say!(
        out,
        "{} {}. Restart TailCam (or press Reload on the Plugins page) to use it.",
        style.paint(Paint::Green, "Installed"),
        names.join(", ")
    );
    Ok(())
}

fn remove(paths: &Paths, out: &mut impl Write) -> Result<(), String> {
    let environment = python::environment_dir(paths.data_dir());
    if !environment.exists() {
        say!(out, "There is no add-on environment to remove.");
        return Ok(());
    }
    std::fs::remove_dir_all(&environment)
        .map_err(|err| format!("could not remove {}: {err}", environment.display()))?;
    say!(out, "Removed {}", environment.display());
    Ok(())
}

pub fn command(command: AddonCommand) -> Result<u8, String> {
    let paths = Paths::from_env();
    let style = Style::for_stdout();
    let mut out = std::io::stdout();
    match command {
        AddonCommand::Status => say!(out, "{}", status(&paths, style)),
        AddonCommand::Install { parts } => {
            if let Err(reason) = install(&paths, &parts, &mut out, style) {
                say!(out, "{} {reason}", style.paint(Paint::Red, "error:"));
                return Ok(1);
            }
        }
        AddonCommand::Remove => remove(&paths, &mut out)?,
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn parts_are_chosen_by_name_and_all_means_all() {
        let picked = chosen(&names(&["homekit", "plugins", "homekit"])).unwrap();
        let picked: Vec<&str> = picked.iter().map(|part| part.name).collect();
        assert_eq!(picked, ["plugins", "homekit"]);
        assert_eq!(chosen(&names(&["all"])).unwrap().len(), PARTS.len());
        let refused = chosen(&names(&["plugins", "tensorflow"])).err().unwrap();
        assert_eq!(
            refused,
            "\"tensorflow\" is not something the add-on has. Choose from: plugins, training, \
             activelearning, florence2, qwen-vl, homekit, all."
        );
    }

    #[test]
    fn shared_packages_are_asked_for_once() {
        let both = chosen(&names(&["florence2", "qwen-vl"])).unwrap();
        let wanted = packages(&both);
        assert_eq!(wanted.iter().filter(|package| package.starts_with("torch")).count(), 1);
        assert_eq!(wanted.iter().filter(|package| package.starts_with("pillow")).count(), 1);
        // Both pins on transformers go to pip, which takes the stricter one.
        assert!(wanted.contains(&"transformers>=4.44") && wanted.contains(&"transformers>=4.49"));
    }

    #[test]
    fn the_status_names_every_part_and_how_to_get_it() {
        let root = std::env::temp_dir().join(format!("tailcam-addon-cli-{}", std::process::id()));
        let paths = Paths::at(root.join("config"), root.join("data"));
        let text = status(&paths, Style::PLAIN);
        assert!(text.contains("Python add-on"), "{text}");
        assert!(text.contains("│ Environment"), "{text}");
        assert!(text.contains("not created"), "{text}");
        for part in &PARTS {
            assert!(text.contains(part.purpose), "{text}");
        }
        // Nothing on a test machine has HomeKit's library lying around.
        let homekit = text.lines().find(|line| line.contains("│ homekit")).unwrap();
        assert!(homekit.contains("not installed"), "{text}");
        assert!(text.contains("Install a part with: tailcam addon install <part>"), "{text}");
        assert!(text.ends_with("need nothing installed."), "{text}");
    }

    #[test]
    fn nothing_to_remove_is_not_an_error() {
        let root = std::env::temp_dir().join(format!("tailcam-addon-rm-{}", std::process::id()));
        let paths = Paths::at(root.join("config"), root.join("data"));
        let mut out = Vec::new();
        remove(&paths, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap().trim(),
            "There is no add-on environment to remove."
        );
        let environment = python::environment_dir(paths.data_dir());
        std::fs::create_dir_all(environment.join("bin")).unwrap();
        let mut out = Vec::new();
        remove(&paths, &mut out).unwrap();
        assert!(!environment.exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
