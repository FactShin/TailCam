//! TailCam's optional Python add-on.
//!
//! TailCam is one native program. A few things it offers are built on Python
//! libraries and cannot be anything else: running plugins other people wrote
//! for 1.x, training and running `.pt` models, the HomeKit bridge. Those live
//! in a small Python package carried inside this binary ([`package`]) and
//! run as child processes ([`service`]) with whatever Python the machine has
//! ([`python`]). Nothing here starts unless one of those features is used.

pub mod homekit;
pub mod ml;
pub mod package;
pub mod plugins;
mod progress;
pub mod python;
pub mod review;
pub mod service;
pub mod vlm;

pub use homekit::HomeKit;
pub use ml::Ml;
pub use plugins::{HostInputs, PluginHost, Summary};
pub use python::Python;
pub use review::LabelStudioClient;
pub use service::{AddonError, Launch, Launcher, Service};
pub use vlm::AddonVisionModels;

use std::path::Path;
use std::sync::Arc;

use tailcam_core::paths::Paths;

/// Where the embedded package is written.
pub fn package_dir(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("addon")
}

/// The locations a plugin may ask the `tailcam.paths` module for, as the one
/// environment variable that module reads.
pub fn paths_env(paths: &Paths) -> (String, String) {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let known = serde_json::json!({
        "config_dir": text(paths.config_dir()),
        "config_file": text(paths.config_file()),
        "data_dir": text(paths.data_dir()),
        "media_dir": text(&paths.media_dir()),
        "thumbnails_dir": text(&paths.thumbnails_dir()),
        "timelapse_dir": text(&paths.timelapse_dir()),
        "training_dir": text(&paths.training_dir()),
        "datasets_dir": text(&paths.datasets_dir()),
        "models_dir": text(&paths.models_dir()),
        "database_file": text(&paths.database_file()),
    });
    ("TAILCAM_ADDON_PATHS".to_string(), known.to_string())
}

/// How to start a service: find a Python, write the package out, and pass
/// the server's locations along. `needs` are the modules the service cannot
/// work without; the first Python that has them is used.
pub fn launcher(paths: Arc<Paths>, needs: &'static [&'static str]) -> Launcher {
    Arc::new(move || {
        let python = python::find_with(paths.data_dir(), true, needs)?;
        let package = package::ensure(&package_dir(paths.data_dir()))
            .map_err(|err| format!("could not write the add-on's files: {err}"))?;
        Ok(Launch {
            python: python.path,
            package,
            cwd: package_dir(paths.data_dir()).join("work"),
            env: vec![
                paths_env(&paths),
                ("TAILCAM_VERSION".to_string(), tailcam_core::VERSION.to_string()),
            ],
        })
    })
}
