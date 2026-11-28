//! The `tailcam` command.
//!
//! Command names, options and the JSON that `setup --json` prints are
//! contract: install scripts, service units and users' muscle memory depend
//! on them. `contract/golden/cli.json` is the command tree of the 1.x CLI.

use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

mod run;
mod setup;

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
    Config(ConfigArgs),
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
    /// Show the Apple HomeKit bridge configuration and readiness.
    Homekit,
    /// Tailscale integration commands.
    #[command(subcommand, arg_required_else_help = true)]
    Tailscale(TailscaleCommand),
    /// Model Context Protocol server for agents.
    #[command(subcommand, arg_required_else_help = true)]
    Mcp(McpCommand),
    /// Desktop app: menu-bar/tray icon + dashboard window.
    App(AppArgs),
}

#[derive(Args)]
struct ConfigArgs {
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

#[derive(Subcommand)]
enum TailscaleCommand {
    /// Expose the TailCam web UI over HTTPS within your tailnet.
    Serve {
        #[arg(long = "https-port")]
        https_port: Option<u16>,
    },
    /// Remove TailCam's tailnet handler on its HTTPS port (leaves other apps intact).
    ServeOff {
        #[arg(long = "https-port")]
        https_port: Option<u16>,
    },
    /// Show Tailscale status.
    Status,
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

/// A command that exists in 1.x and is not part of this build yet.
fn unavailable(name: &str) -> ExitCode {
    eprintln!(
        "`tailcam {name}` is not available in this TailCam {} build yet.",
        tailcam_core::VERSION
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.version {
        println!("{}", tailcam_core::VERSION);
        return ExitCode::SUCCESS;
    }
    match cli.command {
        Some(Command::Version) => {
            println!("{}", tailcam_core::VERSION);
            ExitCode::SUCCESS
        }
        Some(Command::Setup(args)) => setup::command(args),
        Some(Command::Run(args)) => run::command(args),
        Some(Command::Status) => unavailable("status"),
        Some(Command::Doctor) => unavailable("doctor"),
        Some(Command::Cameras) => unavailable("cameras"),
        Some(Command::Config(_)) => unavailable("config"),
        Some(Command::Update { .. }) => unavailable("update"),
        Some(Command::InstallService) => unavailable("install-service"),
        Some(Command::UninstallService) => unavailable("uninstall-service"),
        Some(Command::Start) => unavailable("start"),
        Some(Command::Stop) => unavailable("stop"),
        Some(Command::Restart) => unavailable("restart"),
        Some(Command::Migrate) => unavailable("migrate"),
        Some(Command::Plugins) => unavailable("plugins"),
        Some(Command::PluginInstall { .. }) => unavailable("plugin-install"),
        Some(Command::PluginRemove { .. }) => unavailable("plugin-remove"),
        Some(Command::Homekit) => unavailable("homekit"),
        Some(Command::Tailscale(_)) => unavailable("tailscale"),
        Some(Command::Mcp(_)) => unavailable("mcp"),
        Some(Command::App(_)) => unavailable("app"),
        None => ExitCode::from(2),
    }
}
