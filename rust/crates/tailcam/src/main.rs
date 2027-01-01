//! The `tailcam` command.
//!
//! Command names, options and the JSON that `setup --json` prints are
//! contract: install scripts, service units and users' muscle memory depend
//! on them. `contract/golden/cli.json` is the command tree of the 1.x CLI.
//!
//! This file is the dispatch table. Each command lives in its own module.

use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use tailcam_core::paths::Paths;

use crate::logging::Verbosity;
use crate::term::finish;

mod addon_cmd;
mod app_cmd;
mod config_cmd;
mod doctor;
mod fleet;
mod home_cmd;
mod logging;
mod mcp_cmd;
mod migrate;
mod netsetup;
mod plugins_cmd;
mod probe;
mod run;
mod service;
mod setup;
mod status;
mod tailscale_cmd;
mod term;
mod update_cmd;

#[derive(Parser)]
#[command(
    name = "tailcam",
    about = "TailCam — view any webcam from anywhere over Tailscale.",
    long_about = "TailCam — view any webcam from anywhere over Tailscale.\n\n\
        Run `tailcam run` to start the server, or `tailcam status` to see your cameras and tailnet nodes.",
    arg_required_else_help = true,
    disable_version_flag = true
)]
struct Cli {
    /// Show the TailCam version and exit.
    #[arg(short = 'V', long = "version")]
    version: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Configure before service startup; preserve existing media, identity and settings.
    Setup(setup::SetupArgs),
    /// Start the TailCam web server.
    Run(run::RunArgs),
    /// Show cameras, tailnet nodes, and the access URL.
    Status,
    /// Run diagnostic checks (cameras, Tailscale, fleet).
    Doctor,
    /// List detected cameras when this node has the capture role.
    Cameras,
    /// Show or configure this node. Workload role changes take effect after restart.
    Config(config_cmd::ConfigArgs),
    /// Print the TailCam version.
    Version,
    /// Update TailCam to the latest version and restart the service.
    Update {
        /// Only check whether a newer version exists.
        #[arg(long)]
        check: bool,
    },
    /// Install and start the TailCam background service (uses the configured port).
    InstallService,
    /// Stop and remove the TailCam background service.
    UninstallService,
    /// Start the TailCam background service.
    Start,
    /// Stop the TailCam background service (it starts again at next login/boot).
    Stop,
    /// Restart the TailCam background service (e.g. after changing config).
    Restart,
    /// Move data from a pre-rename AnyCam install into the TailCam locations.
    Migrate,
    /// List installed TailCam plugins (AI providers, channels, event hooks).
    Plugins,
    /// Install a plugin from the marketplace registry (sha256-verified).
    PluginInstall { plugin_id: String },
    /// Uninstall a drop-in plugin by id (file stem).
    PluginRemove { plugin_id: String },
    /// Let Apple Home and Home Assistant on your home network reach TailCam.
    NetworkSetup(home_cmd::NetworkSetupArgs),
    /// Apple HomeKit: setup code, state, on and off.
    Homekit(home_cmd::HomekitArgs),
    /// Home Assistant: find it, connect it, see its status.
    Homeassistant(home_cmd::HomeAssistantArgs),
    /// Tailscale integration commands.
    #[command(subcommand, arg_required_else_help = true)]
    Tailscale(tailscale_cmd::TailscaleCommand),
    /// Model Context Protocol server for agents.
    #[command(subcommand, arg_required_else_help = true)]
    Mcp(McpCommand),
    /// The optional Python add-on: third-party plugins, model training, HomeKit.
    #[command(subcommand, arg_required_else_help = true)]
    Addon(addon_cmd::AddonCommand),
    /// Desktop app: menu-bar/tray icon + dashboard window.
    App(AppArgs),
    /// Verify on loopback that the running server is this install.
    ///
    /// For installers, which ran `python -m tailcam.service.readiness` in 1.x.
    /// Not part of the 1.x command tree, so it is left out of `--help`.
    #[command(hide = true)]
    ServiceReadiness(service::readiness::ReadinessArgs),
}

#[derive(Subcommand)]
enum McpCommand {
    /// Run the TailCam MCP server over stdio (for Codex, Claude Desktop, Hermes).
    Stdio,
}

#[derive(Args)]
struct AppArgs {
    /// Dashboard URL to open instead of the local server.
    #[arg(long)]
    url: Option<String>,
    /// Tray icon only; do not open the window.
    #[arg(long = "no-window")]
    no_window: bool,
    /// Report whether the desktop backends are available.
    #[arg(long)]
    check: bool,
    /// Start, verify and exit (used by installers).
    #[arg(long)]
    smoke: bool,
    #[command(subcommand)]
    command: Option<AppCommand>,
}

#[derive(Subcommand)]
enum AppCommand {
    /// Create the OS launcher: TailCam.app (macOS) / .desktop entry (Linux) / Start Menu shortcut (Windows).
    Install {
        /// Also start the desktop app at login.
        #[arg(long)]
        autostart: bool,
    },
    /// Remove the desktop launcher.
    Uninstall,
}

/// How much library logging a one-shot command lets through to the
/// terminal, as 1.x chose per command. `None`: the command sets up its own.
fn verbosity(command: &Command) -> Option<Verbosity> {
    match command {
        Command::Setup(_)
        | Command::Run(_)
        | Command::Version
        | Command::Update { .. }
        | Command::Mcp(_)
        | Command::App(_) => None,
        Command::InstallService | Command::UninstallService => Some(Verbosity::FromEnv),
        Command::Doctor | Command::NetworkSetup(_) => Some(Verbosity::Errors),
        _ => Some(Verbosity::Warnings),
    }
}

/// Whether the one-time AnyCam migration may run before this command.
///
/// Setup owns its preflight and migration ordering: its dry-run must never
/// move legacy configuration, media, or the database. `migrate` does the move
/// itself so that it can report it, and the installers' startup check only
/// reads.
fn migrates_first(command: &Command) -> bool {
    !matches!(command, Command::Setup(_) | Command::Migrate | Command::ServiceReadiness(_))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.version {
        println!("{}", tailcam_core::VERSION);
        return ExitCode::SUCCESS;
    }
    if let Some(command) = &cli.command {
        if let Some(verbosity) = verbosity(command) {
            logging::setup(verbosity);
        }
        if migrates_first(command) {
            if let Err(message) = migrate::run_automatically(&Paths::from_env(), false) {
                eprintln!("{message}");
                return ExitCode::FAILURE;
            }
        }
    }
    match cli.command {
        Some(Command::Version) => {
            println!("{}", tailcam_core::VERSION);
            ExitCode::SUCCESS
        }
        Some(Command::Setup(args)) => setup::command(args),
        Some(Command::Run(args)) => run::command(args),
        Some(Command::Status) => finish(status::command()),
        Some(Command::Doctor) => finish(doctor::command()),
        Some(Command::Cameras) => finish(status::cameras_command()),
        Some(Command::Config(args)) => config_cmd::command(args),
        Some(Command::Update { check }) => finish(update_cmd::command(check)),
        Some(Command::InstallService) => service::install_command(),
        Some(Command::UninstallService) => service::uninstall_command(),
        Some(Command::Start) => service::start_command(),
        Some(Command::Stop) => service::stop_command(),
        Some(Command::Restart) => service::restart_command(),
        Some(Command::Migrate) => migrate::command(),
        Some(Command::Plugins) => finish(plugins_cmd::list_command()),
        Some(Command::PluginInstall { plugin_id }) => {
            finish(plugins_cmd::install_command(&plugin_id))
        }
        Some(Command::PluginRemove { plugin_id }) => {
            finish(plugins_cmd::remove_command(&plugin_id))
        }
        Some(Command::NetworkSetup(args)) => home_cmd::network_setup(&args),
        Some(Command::Homekit(args)) => finish(home_cmd::homekit(&args)),
        Some(Command::Homeassistant(args)) => finish(home_cmd::home_assistant(args)),
        Some(Command::Tailscale(command)) => finish(tailscale_cmd::command(command)),
        Some(Command::Mcp(McpCommand::Stdio)) => finish(mcp_cmd::stdio_command()),
        Some(Command::Addon(command)) => finish(addon_cmd::command(command)),
        Some(Command::App(args)) => finish(match args.command {
            Some(AppCommand::Install { autostart }) => app_cmd::install(autostart),
            Some(AppCommand::Uninstall) => app_cmd::uninstall(),
            None => app_cmd::command(&app_cmd::Request {
                url: args.url,
                no_window: args.no_window,
                check: args.check,
                smoke: args.smoke,
            }),
        }),
        Some(Command::ServiceReadiness(args)) => service::readiness::command(args),
        None => ExitCode::from(2),
    }
}
