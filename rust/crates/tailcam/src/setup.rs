//! `tailcam setup`: hardware-free configuration for installers and containers.
//!
//! Ported from `src/tailcam/setup.py` and the `setup` command in `cli.py`.
//! Installers run this before the service first starts and read its JSON.

use std::io::{IsTerminal, Write};
use std::process::ExitCode;

use clap::Args;
use serde::Serialize;
use tailcam_core::config::{AppConfig, NodeConfig};
use tailcam_core::node::{self, NodeConfigError, ROLE_PRESETS};
use tailcam_core::paths::Paths;

#[derive(Args)]
pub struct SetupArgs {
    /// hub, camera, storage, compute, all-in-one
    #[arg(long)]
    preset: Option<String>,
    /// Comma-separated roles; empty means hub.
    #[arg(long)]
    roles: Option<String>,
    /// Display name for this node.
    #[arg(long = "node-name")]
    node_name: Option<String>,
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    port: Option<u16>,
    /// Choose this node's purpose.
    #[arg(long)]
    interactive: bool,
    /// Preserve existing setup.
    #[arg(long = "if-missing")]
    if_missing: bool,
    /// Validate without saving.
    #[arg(long = "dry-run")]
    dry_run: bool,
    /// Print a machine-readable summary.
    #[arg(long = "json")]
    json: bool,
    /// Only print errors.
    #[arg(long)]
    quiet: bool,
    /// Show the cameras in Apple Home.
    #[arg(long, overrides_with = "no_homekit")]
    homekit: bool,
    #[arg(long = "no-homekit", hide = true)]
    no_homekit: bool,
    /// Look for Home Assistant.
    #[arg(long, overrides_with = "no_homeassistant")]
    homeassistant: bool,
    #[arg(long = "no-homeassistant", hide = true)]
    no_homeassistant: bool,
}

/// A pair of `--x` / `--no-x` flags: the one given, or neither.
fn switch(on: bool, off: bool) -> Option<bool> {
    match (on, off) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    }
}

/// What `setup --json` prints. Field order is the order 1.x printed.
#[derive(Debug, Serialize, PartialEq)]
pub struct Summary {
    pub version: &'static str,
    pub name: String,
    pub roles: Vec<String>,
    pub config: String,
    pub port: u16,
    pub url: String,
    pub changed: bool,
}

#[derive(Default)]
pub struct Options<'a> {
    pub preset: Option<&'a str>,
    pub roles: Option<&'a str>,
    pub node_name: Option<&'a str>,
    pub port: Option<u16>,
    pub if_missing: bool,
    pub dry_run: bool,
    /// Show the cameras in Apple Home; `None` leaves the setting alone.
    pub homekit: Option<bool>,
    /// Look for Home Assistant; `None` leaves the setting alone.
    pub homeassistant: Option<bool>,
}

/// The roles a `--preset` or a comma-separated `--roles` value selects, in
/// canonical order; `None` when neither was given. A preset wins if both
/// are passed, so callers that forbid the combination check it first.
/// `tailcam config` reads its options through this too.
pub fn selected_roles(
    preset: Option<&str>,
    roles: Option<&str>,
) -> Result<Option<Vec<String>>, String> {
    Ok(match (preset, roles) {
        (Some(preset), _) => Some(node::preset_roles(preset).ok_or_else(|| {
            let names: Vec<&str> = ROLE_PRESETS.iter().map(|(name, _)| *name).collect();
            format!("Unknown preset; choose {}", names.join(", "))
        })?),
        (None, Some("")) => Some(Vec::new()),
        (None, Some(roles)) => {
            let names: Vec<&str> = roles.split(',').map(str::trim).collect();
            Some(node::validate_roles(&names).map_err(|NodeConfigError(message)| message)?)
        }
        (None, None) => None,
    })
}

pub fn configure(paths: &Paths, options: &Options<'_>) -> Result<Summary, String> {
    let invalid = |NodeConfigError(message)| message;
    if options.preset.is_some() && options.roles.is_some() {
        return Err("Use either a preset or roles, not both".to_string());
    }
    let selected = selected_roles(options.preset, options.roles)?;
    let node_name = options.node_name.map(node::validate_node_name).transpose().map_err(invalid)?;

    // Even --if-missing validates an existing file: never start defaults on a
    // hub whose configuration is corrupt. Loading discovers no cameras.
    let config_path = paths.config_file();
    let existing = config_path.exists();
    let mut config = AppConfig::load(config_path).map_err(|err| err.to_string())?;
    let mut changed = false;
    if !(existing && options.if_missing) {
        let node = NodeConfig {
            name: node_name.unwrap_or_else(|| config.node.name.clone()),
            roles: selected.unwrap_or_else(|| config.node.roles.clone()),
        };
        changed =
            node != config.node || options.port.is_some_and(|port| port != config.server.port);
        config.node = node;
        if let Some(homekit) = options.homekit.filter(|on| *on != config.homekit.enabled) {
            config.homekit.enabled = homekit;
            changed = true;
        }
        let discover = options.homeassistant.filter(|on| *on != config.homeassistant.discover);
        if let Some(discover) = discover {
            config.homeassistant.discover = discover;
            changed = true;
        }
        if let Some(port) = options.port {
            config.server.port = port;
        }
    }
    // Validate the effective value even when preserving an existing config.
    if config.server.port == 0 {
        return Err("Port must be an integer between 1 and 65535".to_string());
    }
    if !options.dry_run && (!existing || changed) {
        config.save().map_err(|err| err.to_string())?;
    }
    let host = match config.server.host.as_str() {
        "0.0.0.0" | "::" => "localhost".to_string(),
        host if host.contains(':') => format!("[{host}]"),
        host => host.to_string(),
    };
    Ok(Summary {
        version: tailcam_core::VERSION,
        name: config.node.name.clone(),
        roles: config.node.roles.clone(),
        config: config_path.display().to_string(),
        port: config.server.port,
        url: format!("http://{host}:{}/", config.server.port),
        changed: (!existing || changed) && !options.dry_run,
    })
}

fn usage_error(message: &str) -> ExitCode {
    crate::term::usage_error("setup", message)
}

pub fn command(args: SetupArgs) -> ExitCode {
    let mut preset = args.preset.clone();
    if args.interactive {
        if preset.is_some() || args.roles.is_some() || args.json || args.quiet {
            return usage_error("Interactive setup cannot be combined with roles or quiet/JSON");
        }
        if !std::io::stdin().is_terminal() {
            return usage_error("Interactive setup requires a terminal; use --preset instead");
        }
        println!("TAILCAM  /  What runs on this machine?");
        println!("hub: fleet view | camera: capture + storage | storage: save media");
        println!("compute: analysis + training | all-in-one: all four workloads");
        print!("Preset (leave blank to keep existing settings): ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        preset = Some(answer.trim().to_string()).filter(|answer| !answer.is_empty());
    }
    let paths = Paths::from_env();
    let mut options = Options {
        preset: preset.as_deref(),
        roles: args.roles.as_deref(),
        node_name: args.node_name.as_deref(),
        port: args.port,
        if_missing: args.if_missing,
        dry_run: true,
        homekit: switch(args.homekit, args.no_homekit),
        homeassistant: switch(args.homeassistant, args.no_homeassistant),
    };
    // Validate the options and the existing config before writing anything.
    let mut result = match configure(&paths, &options) {
        Ok(preview) => preview,
        Err(message) => return usage_error(&message),
    };
    if !args.dry_run {
        options.dry_run = false;
        result = match configure(&paths, &options) {
            Ok(applied) => applied,
            Err(message) => return usage_error(&message),
        };
    }
    if args.json {
        println!("{}", tailcam_core::pyjson::dumps(&result));
    } else if !args.quiet {
        let workloads = if result.roles.is_empty() {
            "hub (fleet view only)".to_string()
        } else {
            result.roles.join(", ")
        };
        println!(
            "TAILCAM {}  /  Setup {}",
            result.version,
            if args.dry_run { "preview" } else { "ready" }
        );
        println!("Workloads: {workloads}");
        println!("Config: {}", result.config);
        println!("Dashboard when running: {}", result.url);
        println!("Start or restart TailCam to apply this setup.");
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> (std::path::PathBuf, Paths) {
        let root = std::env::temp_dir().join(format!("tailcam-setup-{:016x}", rand_id()));
        (root.clone(), Paths::at(root.join("config"), root.join("data")))
    }

    fn rand_id() -> u64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        nanos as u64
            ^ (std::process::id() as u64) << 32
            ^ std::thread::current().id().as_u64_fallback()
    }

    trait ThreadIdExt {
        fn as_u64_fallback(&self) -> u64;
    }
    impl ThreadIdExt for std::thread::ThreadId {
        fn as_u64_fallback(&self) -> u64 {
            let text = format!("{self:?}");
            text.bytes().filter(u8::is_ascii_digit).fold(0, |acc, b| acc * 10 + u64::from(b - b'0'))
        }
    }

    #[test]
    fn a_dry_run_validates_without_writing() {
        let (root, paths) = scratch();
        let preview = configure(
            &paths,
            &Options { preset: Some("hub"), port: Some(9100), dry_run: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!(preview.roles, Vec::<String>::new());
        assert_eq!(
            (preview.port, preview.url.as_str(), preview.changed),
            (9100, "http://127.0.0.1:9100/", false)
        );
        assert!(!paths.config_file().exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn setup_is_repeatable_and_if_missing_preserves() {
        let (root, paths) = scratch();
        let first = configure(
            &paths,
            &Options {
                roles: Some("storage, capture"),
                node_name: Some(" Garage "),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((first.name.as_str(), first.changed), ("Garage", true));
        assert_eq!(first.roles, ["capture", "storage"]);
        // Nothing asked for: nothing changes.
        let again = configure(&paths, &Options::default()).unwrap();
        assert_eq!((again.name.as_str(), again.changed), ("Garage", false));
        assert_eq!(again.roles, ["capture", "storage"]);
        let kept = configure(
            &paths,
            &Options { preset: Some("hub"), if_missing: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!(kept.roles, ["capture", "storage"]);
        // An empty role list is a hub.
        let hub = configure(&paths, &Options { roles: Some(""), ..Default::default() }).unwrap();
        assert!(hub.roles.is_empty() && hub.changed);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn bad_input_is_refused_before_anything_is_saved() {
        let (root, paths) = scratch();
        for options in [
            Options { roles: Some("capture,everything"), ..Default::default() },
            Options { preset: Some("hub"), roles: Some("capture"), ..Default::default() },
            Options { preset: Some("mainframe"), ..Default::default() },
            Options { node_name: Some("bad\u{7}name"), ..Default::default() },
        ] {
            assert!(configure(&paths, &options).is_err());
        }
        assert!(!paths.config_file().exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_summary_serializes_in_the_documented_order() {
        let summary = Summary {
            version: "2.0.0",
            name: "Garage".into(),
            roles: vec!["capture".into()],
            config: "/c/config.toml".into(),
            port: 8088,
            url: "http://127.0.0.1:8088/".into(),
            changed: true,
        };
        assert_eq!(
            tailcam_core::pyjson::dumps(&summary),
            r#"{"version": "2.0.0", "name": "Garage", "roles": ["capture"], "config": "/c/config.toml", "port": 8088, "url": "http://127.0.0.1:8088/", "changed": true}"#
        );
    }
}
