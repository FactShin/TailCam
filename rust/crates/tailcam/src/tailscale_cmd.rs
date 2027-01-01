//! `tailcam tailscale serve`, `serve-off` and `status`.
//!
//! By default TailCam is served on tailnet port 8443
//! (`https://<host>.ts.net:8443/`) so it does not take over the root URL
//! another app may be using.

use std::io::Write;

use clap::Subcommand;
use tailcam_core::config::AppConfig;
use tailcam_core::paths::Paths;
use tailcam_fleet::TailscaleClient;

use crate::term::{py_bool, say};

#[derive(Subcommand)]
pub enum TailscaleCommand {
    /// Expose the TailCam web UI over HTTPS within your tailnet.
    Serve {
        /// Tailnet HTTPS port (443, 8443, or 10000). Saved to config.
        #[arg(long = "https-port")]
        https_port: Option<u16>,
    },
    /// Remove TailCam's tailnet handler on its HTTPS port (leaves other apps intact).
    ServeOff {
        /// Port to stop serving (defaults to the configured one).
        #[arg(long = "https-port")]
        https_port: Option<u16>,
    },
    /// Show Tailscale status.
    Status,
}

fn load(paths: &Paths) -> Result<AppConfig, String> {
    AppConfig::load(paths.config_file()).map_err(|err| err.to_string())
}

/// The account name for the operator hint, as Python's `getpass.getuser`
/// looks for it. `$USER` is left for the shell when nothing is set.
fn user_name() -> String {
    ["LOGNAME", "USER", "LNAME", "USERNAME"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "$USER".to_string())
}

fn serve(
    paths: &Paths,
    tailscale: &TailscaleClient,
    https_port: Option<u16>,
    out: &mut dyn Write,
) -> Result<u8, String> {
    let mut config = load(paths)?;
    if let Some(port) = https_port {
        config.tailscale.serve_port = port;
        config.save().map_err(|err| err.to_string())?;
    }
    let (local_port, serve_port) = (config.server.port, config.tailscale.serve_port);
    if !tailscale.status().running {
        say!(out, "Tailscale is not running. Run `sudo tailscale up` first.");
        return Ok(1);
    }
    if tailscale.serve(local_port, serve_port) {
        say!(out, "Serving on {}", tailscale.access_url(local_port, true, serve_port));
        return Ok(0);
    }
    say!(out, "Failed to start tailscale serve.");
    if !cfg!(windows) {
        say!(
            out,
            "  If it says 'Access denied', grant operator rights: \
             sudo tailscale set --operator={}",
            user_name()
        );
    }
    Ok(1)
}

fn serve_off(
    paths: &Paths,
    tailscale: &TailscaleClient,
    https_port: Option<u16>,
    out: &mut dyn Write,
) -> Result<u8, String> {
    let port = match https_port {
        Some(port) => port,
        None => load(paths)?.tailscale.serve_port,
    };
    if tailscale.serve_off(port) {
        say!(out, "Stopped serving on tailnet port {port}.");
    } else {
        say!(out, "Could not stop serving on port {port} (was it active?).");
    }
    Ok(0)
}

fn status(tailscale: &TailscaleClient, out: &mut dyn Write) {
    let status = tailscale.status();
    // Written as 1.x wrote it: Python's True/False, and None for "no value".
    say!(
        out,
        "installed={} running={} ip={} magicdns={}",
        py_bool(status.installed),
        py_bool(status.running),
        status.ipv4.as_deref().unwrap_or("None"),
        status.magic_dns.as_deref().unwrap_or("None")
    );
}

/// `tailcam tailscale ...`
pub fn command(command: TailscaleCommand) -> Result<u8, String> {
    let paths = Paths::from_env();
    let tailscale = TailscaleClient::new();
    let out = &mut std::io::stdout();
    match command {
        TailscaleCommand::Serve { https_port } => serve(&paths, &tailscale, https_port, out),
        TailscaleCommand::ServeOff { https_port } => serve_off(&paths, &tailscale, https_port, out),
        TailscaleCommand::Status => {
            status(&tailscale, out);
            Ok(0)
        }
    }
}

/// These tests put a shell script in place of the `tailscale` program, so
/// nothing here touches a real tailnet.
#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::service::testing::scratch_home;

    const RUNNING: &str = r#"{"BackendState": "Running", "Self": {"DNSName": "cam.tail1.ts.net.", "TailscaleIPs": ["fd7a::1", "100.64.0.5"]}}"#;
    const STOPPED: &str = r#"{"BackendState": "Stopped", "Self": {}}"#;

    /// A stand-in `tailscale` that logs its arguments, prints `status` for
    /// `status --json`, and exits with `serve_exit` for `serve` commands.
    fn fake(root: &Path, status: &str, serve_exit: u8) -> TailscaleClient {
        use std::os::unix::fs::PermissionsExt;
        let script = root.join("tailscale");
        let log = root.join("calls.log");
        let text = format!(
            "#!/bin/sh\n[ \"$1\" = --is-it-ready ] && exit 0\necho \"$*\" >> '{}'\ncase \"$1 $2\" in\n\
             'status --json') echo '{status}' ;;\n\
             'serve --help') echo '  --accept-app-caps  app capabilities to forward' ;;\n\
             serve*) echo 'Access denied: serve config denied' >&2; exit {serve_exit} ;;\n\
             esac\n",
            log.display()
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Another test starting a program at this moment holds, for an
        // instant, a copy of the handle the script was written through, and
        // Linux runs no file that is open for writing ("text file busy").
        // The command under test would take that for a failed `tailscale`.
        for _ in 0..200 {
            match std::process::Command::new(&script).arg("--is-it-ready").status() {
                Err(error) if error.raw_os_error() == Some(26) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                _ => break,
            }
        }
        TailscaleClient::at(script)
    }

    fn calls(root: &Path) -> Vec<String> {
        std::fs::read_to_string(root.join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn scratch(name: &str) -> (PathBuf, Paths) {
        let root = scratch_home(name);
        let paths = Paths::at(root.join("config"), root.join("data"));
        (root, paths)
    }

    fn text(out: Vec<u8>) -> String {
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn serve_saves_the_port_and_exposes_the_local_server() {
        let (root, paths) = scratch("ts-serve");
        let tailscale = fake(&root, RUNNING, 0);
        let mut out = Vec::new();
        assert_eq!(serve(&paths, &tailscale, Some(443), &mut out), Ok(0));
        // Port 443 is the root URL, so it is not spelled out.
        assert_eq!(text(out), "Serving on https://cam.tail1.ts.net/\n");
        assert_eq!(AppConfig::load(paths.config_file()).unwrap().tailscale.serve_port, 443);
        assert!(
            calls(&root).contains(
                &"serve --bg --accept-app-caps=factshin.github.io/cap/tailcam --https=443 \
                  localhost:8088"
                    .to_string()
            ),
            "{:?}",
            calls(&root)
        );

        let _ = std::fs::remove_dir_all(root);

        // Without the option the configured port is used and nothing is saved.
        let (root, paths) = scratch("ts-serve-default");
        let tailscale = fake(&root, RUNNING, 0);
        let mut out = Vec::new();
        assert_eq!(serve(&paths, &tailscale, None, &mut out), Ok(0));
        assert_eq!(text(out), "Serving on https://cam.tail1.ts.net:8443/\n");
        assert!(!paths.config_file().exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn serve_needs_tailscale_running() {
        let (root, paths) = scratch("ts-stopped");
        let mut out = Vec::new();
        assert_eq!(serve(&paths, &fake(&root, STOPPED, 0), None, &mut out), Ok(1));
        assert_eq!(text(out), "Tailscale is not running. Run `sudo tailscale up` first.\n");
        assert!(!calls(&root).iter().any(|call| call.starts_with("serve --bg")));

        let mut out = Vec::new();
        assert_eq!(serve(&paths, &TailscaleClient::absent(), None, &mut out), Ok(1));
        assert_eq!(text(out), "Tailscale is not running. Run `sudo tailscale up` first.\n");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_refused_serve_explains_operator_rights() {
        let (root, paths) = scratch("ts-denied");
        let mut out = Vec::new();
        assert_eq!(serve(&paths, &fake(&root, RUNNING, 1), None, &mut out), Ok(1));
        let text = text(out);
        let (first, hint) = text.split_once('\n').unwrap();
        assert_eq!(first, "Failed to start tailscale serve.");
        assert!(
            hint.starts_with(
                "  If it says 'Access denied', grant operator rights: sudo tailscale set \
                 --operator="
            ),
            "{hint}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn serve_off_removes_only_the_port_asked_for() {
        let (root, paths) = scratch("ts-off");
        let mut out = Vec::new();
        assert_eq!(serve_off(&paths, &fake(&root, RUNNING, 0), None, &mut out), Ok(0));
        assert_eq!(text(out), "Stopped serving on tailnet port 8443.\n");
        assert_eq!(calls(&root), ["serve --https 8443 off"]);
        let _ = std::fs::remove_dir_all(root);

        let (root, paths) = scratch("ts-off-failed");
        let mut out = Vec::new();
        assert_eq!(serve_off(&paths, &fake(&root, RUNNING, 1), Some(10000), &mut out), Ok(0));
        assert_eq!(text(out), "Could not stop serving on port 10000 (was it active?).\n");
        assert_eq!(calls(&root), ["serve --https 10000 off"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn status_is_one_line_in_the_form_scripts_know() {
        let (root, _) = scratch("ts-status");
        let mut out = Vec::new();
        status(&fake(&root, RUNNING, 0), &mut out);
        assert_eq!(
            text(out),
            "installed=True running=True ip=100.64.0.5 magicdns=cam.tail1.ts.net\n"
        );
        let mut out = Vec::new();
        status(&fake(&root, STOPPED, 0), &mut out);
        assert_eq!(text(out), "installed=True running=False ip=None magicdns=None\n");
        let mut out = Vec::new();
        status(&TailscaleClient::absent(), &mut out);
        assert_eq!(text(out), "installed=False running=False ip=None magicdns=None\n");
        let _ = std::fs::remove_dir_all(root);
    }
}
