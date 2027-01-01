//! `tailcam app`: the dashboard as a desktop app.
//!
//! In 1.x this was a tray icon and an embedded window, built on two Python
//! GUI libraries, and when the window library was missing it opened the
//! dashboard in the default browser instead. This build does that second
//! thing only: `tailcam app` opens the dashboard in the browser, and
//! `tailcam app install` puts a launcher for it where the system keeps its
//! apps. There is no tray icon; the background service already starts at
//! login without one.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tailcam_core::config::AppConfig;
use tailcam_core::paths::Paths;
use tailcam_core::proc;

use crate::probe;
use crate::term::say;

const ICON: &[u8] = include_bytes!("../../../../src/tailcam/desktop/assets/app-icon-512.png");

/// What `tailcam app` was asked to do.
pub struct Request {
    pub url: Option<String>,
    pub no_window: bool,
    pub check: bool,
    pub smoke: bool,
}

/// The dashboard this machine's server would answer on.
fn local_url() -> String {
    let port = AppConfig::load(Paths::from_env().config_file())
        .map(|config| config.server.port)
        .unwrap_or(8088);
    format!("http://localhost:{port}/")
}

/// The program that opens an address in the default browser, with the
/// arguments that go before the address.
fn opener() -> Option<(PathBuf, Vec<&'static str>)> {
    if cfg!(target_os = "macos") {
        proc::which("open").map(|path| (path, Vec::new()))
    } else if cfg!(windows) {
        // Not `cmd /c start`: that re-reads the address as a command line.
        proc::which("rundll32").map(|path| (path, vec!["url.dll,FileProtocolHandler"]))
    } else {
        ["xdg-open", "gio"].into_iter().find_map(|name| {
            proc::which(name)
                .map(|path| (path, if name == "gio" { vec!["open"] } else { Vec::new() }))
        })
    }
}

pub fn open_in_browser(url: &str) -> Result<(), String> {
    let (program, before) = opener()
        .ok_or_else(|| format!("No way to open a browser was found. Open {url} yourself."))?;
    let mut command = proc::hidden(&program);
    command.args(before).arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    command.spawn().map(|_| ()).map_err(|err| format!("could not run {}: {err}", program.display()))
}

/// Whether a TailCam server answers at `url`. This machine's own server is
/// asked directly; a proxy set in the environment would answer for it, and
/// wrongly. An address given with `--url` goes the way the browser will.
fn answers(url: &str, local: bool) -> bool {
    let address = format!("{}/api/system", url.trim_end_matches('/'));
    let step = Duration::from_secs(4);
    let asked = async {
        let client = if local {
            probe::loopback_client(step)?
        } else {
            reqwest::Client::builder().timeout(step).build().ok()?
        };
        let reply = client.get(&address).timeout(step).send().await.ok()?;
        reply.status().is_success().then_some(())
    };
    probe::block_on(asked).flatten().is_some()
}

/// `tailcam app`
pub fn command(request: &Request) -> Result<u8, String> {
    let mut out = std::io::stdout();
    let url = request.url.clone().unwrap_or_else(local_url);
    if request.check {
        let browser = match opener() {
            Some((program, _)) => format!("opens in your browser ({})", program.display()),
            None => "no way to open a browser was found".to_string(),
        };
        say!(out, "Dashboard window: {browser}");
        say!(out, "Tray icon: not part of this build");
        return Ok(0);
    }
    if request.smoke {
        // For installers: is there a dashboard to open?
        return Ok(u8::from(!answers(&url, request.url.is_none())));
    }
    if request.no_window {
        say!(out, "This build has no tray icon, so there is nothing to start without a window.");
        say!(out, "The background service runs on its own: tailcam status");
        return Ok(0);
    }
    if request.url.is_none() && !answers(&url, true) {
        say!(out, "TailCam is not running on this machine. Start it with: tailcam start");
        say!(out, "(or `tailcam install-service` the first time, or `tailcam run` in a terminal).");
        return Ok(1);
    }
    open_in_browser(&url)?;
    say!(out, "Opened {url}");
    Ok(0)
}

// -- the launcher -----------------------------------------------------------------

/// What `tailcam app install` writes, and where.
#[derive(Debug, PartialEq, Eq)]
struct Launcher {
    files: Vec<(PathBuf, Vec<u8>)>,
    /// Marked executable after writing (the macOS bundle's script).
    executable: Option<PathBuf>,
    /// What to show the user as "the launcher".
    shown: PathBuf,
}

fn desktop_entry(exe: &str, icon: &Path) -> String {
    // Quoted the way the Desktop Entry specification asks for an Exec key.
    let quoted = format!(
        "\"{}\"",
        exe.replace('\\', "\\\\").replace('"', "\\\"").replace('`', "\\`").replace('$', "\\$")
    );
    format!(
        "[Desktop Entry]\nType=Application\nName=TailCam\nComment=View your webcams from anywhere \
         over Tailscale\nExec={quoted} app\nIcon={}\nTerminal=false\n\
         Categories=AudioVideo;Video;Network;\nKeywords=camera;webcam;tailscale;monitoring;\n",
        icon.display()
    )
}

fn info_plist(version: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST \
         1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n\
         <dict>\n\t<key>CFBundleExecutable</key>\n\t<string>TailCam</string>\n\
         \t<key>CFBundleIdentifier</key>\n\t<string>com.tailcam.app</string>\n\
         \t<key>CFBundleName</key>\n\t<string>TailCam</string>\n\
         \t<key>CFBundleDisplayName</key>\n\t<string>TailCam</string>\n\
         \t<key>CFBundlePackageType</key>\n\t<string>APPL</string>\n\
         \t<key>CFBundleShortVersionString</key>\n\t<string>{version}</string>\n\
         \t<key>LSUIElement</key>\n\t<true/>\n</dict>\n</plist>\n"
    )
}

/// A single-quoted word for `/bin/sh`.
fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn launcher(home: &Path, exe: &str, url: &str) -> Launcher {
    if cfg!(target_os = "macos") {
        let bundle = home.join("Applications").join("TailCam.app");
        let script = bundle.join("Contents").join("MacOS").join("TailCam");
        Launcher {
            files: vec![
                (
                    bundle.join("Contents").join("Info.plist"),
                    info_plist(tailcam_core::VERSION).into_bytes(),
                ),
                (script.clone(), format!("#!/bin/sh\nexec {} app\n", sh_quote(exe)).into_bytes()),
            ],
            executable: Some(script),
            shown: bundle,
        }
    } else if cfg!(windows) {
        // An Internet shortcut: it opens the dashboard directly, with the
        // program's own icon.
        let programs = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Roaming"))
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs");
        let shortcut = programs.join("TailCam.url");
        let text = format!("[InternetShortcut]\r\nURL={url}\r\nIconFile={exe}\r\nIconIndex=0\r\n");
        Launcher {
            files: vec![(shortcut.clone(), text.into_bytes())],
            executable: None,
            shown: shortcut,
        }
    } else {
        let share = home.join(".local").join("share");
        let icon =
            share.join("icons").join("hicolor").join("512x512").join("apps").join("tailcam.png");
        let entry = share.join("applications").join("tailcam.desktop");
        Launcher {
            files: vec![
                (icon.clone(), ICON.to_vec()),
                (entry.clone(), desktop_entry(exe, &icon).into_bytes()),
            ],
            executable: None,
            shown: entry,
        }
    }
}

fn home() -> Result<PathBuf, String> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| format!("{variable} is not set, so there is nowhere to put a launcher"))
}

fn write(launcher: &Launcher) -> Result<(), String> {
    for (path, content) in &launcher.files {
        let failed = |err: std::io::Error| format!("could not write {}: {err}", path.display());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(failed)?;
        }
        std::fs::write(path, content).map_err(failed)?;
    }
    #[cfg(unix)]
    if let Some(script) = &launcher.executable {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755))
            .map_err(|err| format!("could not make {} executable: {err}", script.display()))?;
    }
    Ok(())
}

/// `tailcam app install`
pub fn install(autostart: bool) -> Result<u8, String> {
    let mut out = std::io::stdout();
    let exe = std::env::current_exe().map_err(|err| format!("cannot find this program: {err}"))?;
    let launcher = launcher(&home()?, &exe.to_string_lossy(), &local_url());
    write(&launcher)?;
    say!(out, "Installed the TailCam launcher: {}", launcher.shown.display());
    if autostart {
        say!(
            out,
            "Nothing was set to start at login: this build has no tray icon, and the background \
             service (tailcam install-service) already starts on its own."
        );
    }
    Ok(0)
}

/// `tailcam app uninstall`
pub fn uninstall() -> Result<u8, String> {
    let mut out = std::io::stdout();
    let launcher = launcher(&home()?, "", "");
    let mut removed = false;
    if cfg!(target_os = "macos") {
        removed = std::fs::remove_dir_all(&launcher.shown).is_ok();
    } else {
        for (path, _) in &launcher.files {
            removed |= std::fs::remove_file(path).is_ok();
        }
    }
    if removed {
        say!(out, "Removed the TailCam launcher.");
    } else {
        say!(out, "There was no TailCam launcher to remove.");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_launcher_is_what_the_system_expects() {
        let home = std::env::temp_dir().join(format!("tailcam-app-{}", std::process::id()));
        let made = launcher(&home, "/opt/tail cam/tailcam", "http://localhost:8088/");
        assert!(made.shown.starts_with(&home) || cfg!(windows));
        if cfg!(target_os = "macos") {
            assert!(made.shown.ends_with("Applications/TailCam.app"));
            let script = String::from_utf8(made.files[1].1.clone()).unwrap();
            assert_eq!(script, "#!/bin/sh\nexec '/opt/tail cam/tailcam' app\n");
            assert_eq!(made.executable.as_ref(), Some(&made.files[1].0));
        } else if cfg!(windows) {
            let text = String::from_utf8(made.files[0].1.clone()).unwrap();
            assert!(
                text.starts_with("[InternetShortcut]\r\nURL=http://localhost:8088/\r\n"),
                "{text}"
            );
        } else {
            assert!(made.shown.ends_with(".local/share/applications/tailcam.desktop"));
            let entry = String::from_utf8(made.files[1].1.clone()).unwrap();
            assert!(
                entry.starts_with("[Desktop Entry]\nType=Application\nName=TailCam\n"),
                "{entry}"
            );
            assert!(entry.contains("\nExec=\"/opt/tail cam/tailcam\" app\n"), "{entry}");
            assert!(entry.contains(&format!("\nIcon={}\n", made.files[0].0.display())), "{entry}");
            // The icon is a real PNG.
            assert_eq!(&made.files[0].1[..8], b"\x89PNG\r\n\x1a\n");
        }

        // Written, then removed again, leaving nothing behind.
        write(&made).unwrap();
        assert!(made.files.iter().all(|(path, _)| path.is_file()));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn awkward_program_paths_are_quoted_for_each_launcher() {
        let icon = Path::new("/icons/tailcam.png");
        let entry = desktop_entry("/home/a \"b\" $c/tailcam", icon);
        assert!(entry.contains("Exec=\"/home/a \\\"b\\\" \\$c/tailcam\" app\n"), "{entry}");
        assert_eq!(sh_quote("/Users/o'neil/tailcam"), "'/Users/o'\\''neil/tailcam'");
        let plist = info_plist("2.0.0");
        assert!(plist.contains("<key>CFBundleShortVersionString</key>\n\t<string>2.0.0</string>"));
        assert!(plist.ends_with("</plist>\n"));
    }

    #[test]
    fn a_server_that_is_not_there_does_not_answer() {
        // Port 1 on loopback: nothing listens there.
        assert!(!answers("http://127.0.0.1:1/", true));
    }
}
