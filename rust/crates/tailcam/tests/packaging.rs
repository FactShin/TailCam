//! The version is written down in three places outside Cargo, each read by
//! something that cannot ask the program: the Python that rides in the PyPI
//! wheel, and the file the updater of every 1.x node fetches from the main
//! branch. They have to move with the workspace version.

use std::path::Path;

fn version_line(path: &Path) -> String {
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let line = text
        .lines()
        .find(|line| line.starts_with("__version__"))
        .unwrap_or_else(|| panic!("{} has no __version__ line", path.display()));
    line.to_owned()
}

#[test]
fn the_python_side_names_the_same_version() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    // 1.x reads this line with the pattern `__version__\s*=\s*"([^"]+)"`.
    let expected = format!("__version__ = \"{}\"", env!("CARGO_PKG_VERSION"));
    for file in [
        crate_dir.join("python/tailcam/__init__.py"),
        crate_dir.join("../../bridge/cutover/src/tailcam/__init__.py"),
    ] {
        assert_eq!(version_line(&file), expected, "{}", file.display());
    }
}
