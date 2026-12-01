//! `tailcam config`: show or change this node's configuration file.
//!
//! Ported from the `config` command in `src/tailcam/cli.py`. The command
//! writes the file directly. A running server keeps its own copy in memory
//! and overwrites the file on its next save, so changes made here take
//! effect (and survive) only after a restart; that is how 1.x behaves too.

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use clap::Args;
use tailcam_core::config::{AppConfig, NodeConfig};
use tailcam_core::node::{self, NodeConfigError};
use tailcam_core::paths::Paths;

use crate::setup;
use crate::term::{py_bool, py_list, say, usage_error};

#[derive(Args, Default)]
pub struct ConfigArgs {
    /// Write a default config file if none exists.
    #[arg(long)]
    init: bool,
    /// Set the local port.
    #[arg(long)]
    port: Option<u16>,
    /// Set the tailnet HTTPS port.
    #[arg(long = "serve-port")]
    serve_port: Option<u16>,
    /// Set the bind address.
    #[arg(long)]
    host: Option<String>,
    /// Comma-separated roles; empty means hub.
    #[arg(long)]
    roles: Option<String>,
    /// hub, camera, storage, compute, all-in-one
    #[arg(long)]
    preset: Option<String>,
    /// Display name for this node.
    #[arg(long = "node-name")]
    node_name: Option<String>,
    /// Reset the configuration to defaults.
    #[arg(long)]
    reset: bool,
    /// Open the config file in your editor.
    #[arg(long)]
    edit: bool,
}

#[derive(Debug, PartialEq)]
enum Failure {
    /// An option value the command refuses: exit status 2.
    Usage(String),
    /// Anything else: exit status 1.
    Error(String),
}

fn error(err: impl ToString) -> Failure {
    Failure::Error(err.to_string())
}

/// Open the file in `$EDITOR` and wait for the editor to exit. Started the
/// ordinary way, with the terminal attached: this is the one child process
/// that is meant to be seen.
fn open_in_editor(path: &Path) -> Result<(), String> {
    let fallback = if cfg!(windows) { "notepad" } else { "nano" };
    let editor = std::env::var("EDITOR")
        .ok()
        .filter(|editor| !editor.is_empty())
        .unwrap_or_else(|| fallback.to_string());
    std::process::Command::new(&editor)
        .arg(path)
        .status()
        .map(|_| ())
        .map_err(|err| format!("Could not start the editor `{editor}`: {err}"))
}

fn run(
    paths: &Paths,
    args: &ConfigArgs,
    editor: &mut dyn FnMut(&Path) -> Result<(), String>,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    if args.roles.is_some() && args.preset.is_some() {
        return Err(Failure::Usage("Use either --roles or --preset, not both".to_string()));
    }
    let selected_roles = setup::selected_roles(args.preset.as_deref(), args.roles.as_deref())
        .map_err(Failure::Usage)?;
    let node_name = args
        .node_name
        .as_deref()
        .map(node::validate_node_name)
        .transpose()
        .map_err(|NodeConfigError(message)| Failure::Usage(message))?;
    paths.ensure_dirs().map_err(error)?;
    let path = paths.config_file();
    let existed = path.exists();
    let has_values = args.port.is_some()
        || args.host.is_some()
        || args.serve_port.is_some()
        || selected_roles.is_some()
        || node_name.is_some();

    let apply_values = |config: &mut AppConfig| {
        if let Some(port) = args.port {
            config.server.port = port;
        }
        if let Some(host) = &args.host {
            config.server.host = host.clone();
        }
        if let Some(serve_port) = args.serve_port {
            config.tailscale.serve_port = serve_port;
        }
        if selected_roles.is_some() || node_name.is_some() {
            config.node = NodeConfig {
                name: node_name.clone().unwrap_or_else(|| config.node.name.clone()),
                roles: selected_roles.clone().unwrap_or_else(|| config.node.roles.clone()),
            };
        }
    };

    // A fresh/editable file must contain the requested roles on its FIRST
    // write. Publishing defaults first could enable all workloads if startup
    // races initialization or the final write fails.
    let prepared_for_editor = args.edit && (args.reset || !existed);
    if prepared_for_editor {
        let mut draft = if args.reset {
            AppConfig::defaults(path)
        } else {
            AppConfig::load(path).map_err(error)?
        };
        apply_values(&mut draft);
        draft.save().map_err(error)?;
    }
    if args.edit {
        // Existing malformed files can be repaired without loading them first.
        editor(path).map_err(Failure::Error)?;
    }
    let mut config = if args.reset && !args.edit {
        AppConfig::defaults(path)
    } else {
        AppConfig::load(path).map_err(error)?
    };
    apply_values(&mut config);
    if has_values || (!prepared_for_editor && (args.reset || (args.init && !existed))) {
        config.save().map_err(error)?;
        say!(out, "Saved config. Restart TailCam to apply changes.");
    }

    say!(out, "Config file: {}  (exists={})", path.display(), py_bool(path.exists()));
    say!(out, "  node.name            = {}", config.node.name);
    say!(out, "  node.roles           = {}  # [] = hub", py_list(&config.node.roles));
    say!(out, "  server.host          = {}", config.server.host);
    say!(out, "  server.port          = {}        # local web UI port", config.server.port);
    say!(out, "  tailscale.auto_serve = {}", py_bool(config.tailscale.auto_serve));
    say!(out, "  tailscale.serve_port = {}     # tailnet HTTPS port", config.tailscale.serve_port);
    say!(
        out,
        "  peers.auto_discover  = {}     # find other TailCam nodes",
        py_bool(config.peers.auto_discover)
    );
    say!(out, "  peers.static         = {}", py_list(&config.peers.static_peers));
    Ok(())
}

/// `tailcam config`
pub fn command(args: ConfigArgs) -> ExitCode {
    match run(&Paths::from_env(), &args, &mut open_in_editor, &mut std::io::stdout()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage(message)) => usage_error("config", &message),
        Err(Failure::Error(message)) => {
            say!(std::io::stderr(), "{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::testing::scratch_home;

    fn scratch(name: &str) -> (std::path::PathBuf, Paths) {
        let root = scratch_home(name);
        let paths = Paths::at(root.join("config"), root.join("data"));
        (root, paths)
    }

    fn no_editor(_: &Path) -> Result<(), String> {
        Err("the editor must not be opened".to_string())
    }

    fn show(paths: &Paths, args: &ConfigArgs) -> Result<String, Failure> {
        let mut out = Vec::new();
        run(paths, args, &mut no_editor, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    fn saved(paths: &Paths) -> AppConfig {
        AppConfig::load(paths.config_file()).unwrap()
    }

    #[test]
    fn showing_the_config_prints_what_one_x_printed_and_writes_nothing() {
        let (root, paths) = scratch("config-show");
        let text = show(&paths, &ConfigArgs::default()).unwrap();
        let path = paths.config_file().display().to_string();
        // TAILCAM_LOW_POWER is not set in tests, and the values shown here do
        // not depend on the host profile.
        assert_eq!(
            text,
            format!(
                "Config file: {path}  (exists=False)\n\
                 \x20 node.name            = \n\
                 \x20 node.roles           = ['capture', 'storage', 'analysis', 'training']  # [] = hub\n\
                 \x20 server.host          = 127.0.0.1\n\
                 \x20 server.port          = 8088        # local web UI port\n\
                 \x20 tailscale.auto_serve = True\n\
                 \x20 tailscale.serve_port = 8443     # tailnet HTTPS port\n\
                 \x20 peers.auto_discover  = True     # find other TailCam nodes\n\
                 \x20 peers.static         = []\n"
            )
        );
        assert!(!paths.config_file().exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn values_are_saved_and_a_later_change_keeps_the_others() {
        let (root, paths) = scratch("config-set");
        let args = ConfigArgs {
            port: Some(9000),
            serve_port: Some(443),
            host: Some("0.0.0.0".to_string()),
            preset: Some("camera".to_string()),
            node_name: Some("  Garage ".to_string()),
            ..Default::default()
        };
        let text = show(&paths, &args).unwrap();
        assert!(text.starts_with("Saved config. Restart TailCam to apply changes.\nConfig file: "));
        assert!(text.contains("(exists=True)"));
        assert!(text.contains("  node.name            = Garage\n"));
        assert!(text.contains("  node.roles           = ['capture', 'storage']  # [] = hub\n"));
        let config = saved(&paths);
        assert_eq!((config.server.port, config.server.host.as_str()), (9000, "0.0.0.0"));
        assert_eq!(config.tailscale.serve_port, 443);

        // Roles alone: the name and ports stay.
        show(&paths, &ConfigArgs { roles: Some(String::new()), ..Default::default() }).unwrap();
        let config = saved(&paths);
        assert!(config.node.roles.is_empty());
        assert_eq!((config.node.name.as_str(), config.server.port), ("Garage", 9000));
        show(&paths, &ConfigArgs { roles: Some("storage, capture".into()), ..Default::default() })
            .unwrap();
        assert_eq!(saved(&paths).node.roles, ["capture", "storage"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn bad_options_are_usage_errors_and_change_nothing() {
        let (root, paths) = scratch("config-bad");
        let usage = |args: ConfigArgs| match show(&paths, &args) {
            Err(Failure::Usage(message)) => message,
            other => panic!("expected a usage error, got {other:?}"),
        };
        assert_eq!(
            usage(ConfigArgs {
                roles: Some("capture".into()),
                preset: Some("hub".into()),
                ..Default::default()
            }),
            "Use either --roles or --preset, not both"
        );
        assert_eq!(
            usage(ConfigArgs { preset: Some("mainframe".into()), ..Default::default() }),
            "Unknown preset; choose hub, camera, storage, compute, all-in-one"
        );
        assert_eq!(
            usage(ConfigArgs { roles: Some("capture,everything".into()), ..Default::default() }),
            "node.roles must be a list containing capture, storage, analysis, or training; \
             use [] for a hub"
        );
        assert_eq!(
            usage(ConfigArgs { roles: Some("capture,capture".into()), ..Default::default() }),
            "node.roles must not contain duplicate roles"
        );
        assert_eq!(
            usage(ConfigArgs { node_name: Some("bad\u{7}name".into()), ..Default::default() }),
            "node.name must not contain control characters"
        );
        // Refused before the directories are even created.
        assert!(!paths.config_dir().exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn init_writes_defaults_once_and_reset_overwrites() {
        let (root, paths) = scratch("config-init");
        let init = ConfigArgs { init: true, ..Default::default() };
        assert!(show(&paths, &init).unwrap().starts_with("Saved config."));
        show(&paths, &ConfigArgs { port: Some(9000), ..Default::default() }).unwrap();
        // --init never touches an existing file.
        assert!(show(&paths, &init).unwrap().starts_with("Config file: "));
        assert_eq!(saved(&paths).server.port, 9000);

        // --reset with a value: defaults plus that value, in one write.
        let reset =
            ConfigArgs { reset: true, preset: Some("hub".to_string()), ..Default::default() };
        assert!(show(&paths, &reset).unwrap().starts_with("Saved config."));
        let config = saved(&paths);
        assert_eq!(config.server.port, 8088);
        assert!(config.node.roles.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_broken_file_is_reported_and_left_alone() {
        let (root, paths) = scratch("config-broken");
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file(), "[node\nroles = [").unwrap();
        let args = ConfigArgs { port: Some(9000), ..Default::default() };
        match show(&paths, &args) {
            Err(Failure::Error(message)) => {
                assert!(message.contains("Invalid configuration"), "{message}")
            }
            other => panic!("expected an error, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(paths.config_file()).unwrap(), "[node\nroles = [");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn edit_prepares_a_new_file_with_the_requested_roles_before_the_editor_opens() {
        let (root, paths) = scratch("config-edit-new");
        let args = ConfigArgs { edit: true, preset: Some("hub".to_string()), ..Default::default() };
        let mut seen = None;
        let mut editor = |path: &Path| {
            // The file the user sees already has the roles asked for: at no
            // point does a default, all-workloads file exist.
            seen = Some(AppConfig::load(path).unwrap().node.roles.clone());
            let text = std::fs::read_to_string(path).unwrap();
            std::fs::write(path, text.replace("port = 8088", "port = 9100")).unwrap();
            Ok(())
        };
        let mut out = Vec::new();
        run(&paths, &args, &mut editor, &mut out).unwrap();
        assert_eq!(seen, Some(Vec::new()));
        let config = saved(&paths);
        // The edit is kept, and the option given on the command line with it.
        assert_eq!(config.server.port, 9100);
        assert!(config.node.roles.is_empty());
        assert!(String::from_utf8(out).unwrap().starts_with("Saved config."));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn edit_can_repair_a_file_that_does_not_load() {
        let (root, paths) = scratch("config-edit-repair");
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file(), "[node\nroles = [").unwrap();
        let args = ConfigArgs { edit: true, ..Default::default() };
        let mut repair = |path: &Path| {
            std::fs::write(path, "config_version = 3\n[node]\nroles = [\"storage\"]\n")
                .map_err(|err| err.to_string())
        };
        let mut out = Vec::new();
        run(&paths, &args, &mut repair, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        // Nothing was asked to change, so the command itself saves nothing.
        assert!(text.starts_with("Config file: "), "{text}");
        assert!(text.contains("  node.roles           = ['storage']  # [] = hub\n"), "{text}");

        // An editor that leaves it broken is an error, not a reset.
        std::fs::write(paths.config_file(), "[node\nroles = [").unwrap();
        let mut nothing = |_: &Path| Ok(());
        assert!(matches!(
            run(&paths, &args, &mut nothing, &mut Vec::new()),
            Err(Failure::Error(_))
        ));
        assert_eq!(std::fs::read_to_string(paths.config_file()).unwrap(), "[node\nroles = [");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_editor_that_cannot_start_is_an_error() {
        let (root, paths) = scratch("config-edit-missing");
        let args = ConfigArgs { edit: true, ..Default::default() };
        let result = run(&paths, &args, &mut no_editor, &mut Vec::new());
        assert_eq!(result, Err(Failure::Error("the editor must not be opened".to_string())));
        let _ = std::fs::remove_dir_all(root);
    }
}
