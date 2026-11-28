//! `tailcam run`: start the web server.

use std::process::ExitCode;
use std::sync::Arc;

use clap::Args;
use tailcam_core::config::AppConfig;
use tailcam_core::paths::Paths;
use tailcam_server::context::AppContext;
use tailcam_server::App;

#[derive(Args)]
pub struct RunArgs {
    /// Bind address (default from config).
    #[arg(long)]
    host: Option<String>,
    /// Bind port (default from config / $TAILCAM_PORT).
    #[arg(long)]
    port: Option<u16>,
    /// Do not run tailscale serve.
    #[arg(long = "no-tailscale")]
    no_tailscale: bool,
}

/// Workload roles this build can actually run. A node configured with any
/// other role refuses to start rather than quietly doing less than its
/// configuration says: a camera node that does not record must say so.
const PORTED_ROLES: [&str; 0] = [];

fn setup_logging() {
    let level =
        std::env::var("TAILCAM_LOG_LEVEL").unwrap_or_else(|_| "info".to_string()).to_lowercase();
    let filter = tracing_subscriber::EnvFilter::try_new(&level)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

async fn shutdown_signal() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = interrupt => {}
        _ = terminate => {}
    }
}

pub fn command(args: RunArgs) -> ExitCode {
    setup_logging();
    let paths = Paths::from_env();
    if let Err(err) = paths.ensure_dirs() {
        eprintln!("Could not create TailCam's directories: {err}");
        return ExitCode::FAILURE;
    }
    if !paths.config_file().exists() {
        // Write an editable default config on first run.
        if let Err(err) = AppConfig::defaults(paths.config_file()).save() {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    }
    let mut config = match AppConfig::load(paths.config_file()) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(host) = args.host.filter(|host| !host.is_empty()) {
        config.server.host = host;
    }
    let env_port = std::env::var("TAILCAM_PORT").ok().and_then(|raw| raw.parse::<u16>().ok());
    if let Some(port) = args.port.filter(|port| *port != 0).or(env_port) {
        config.server.port = port;
    }
    if args.no_tailscale {
        config.tailscale.auto_serve = false;
    }

    let unported: Vec<&str> = config
        .node
        .roles
        .iter()
        .map(String::as_str)
        .filter(|role| !PORTED_ROLES.contains(role))
        .collect();
    if !unported.is_empty() && std::env::var("TAILCAM_UNFINISHED").as_deref() != Ok("1") {
        eprintln!(
            "This TailCam {} build cannot run the {} role(s) yet, and will not start with less \
             than this node is configured to do. Run a 1.x release on this node, or set its roles \
             with `tailcam setup --preset hub`.",
            tailcam_core::VERSION,
            unported.join(", "),
        );
        return ExitCode::FAILURE;
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("Could not start the async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async move {
        let (host, port) = (config.server.host.clone(), config.server.port);
        let listener = match tokio::net::TcpListener::bind((host.as_str(), port)).await {
            Ok(listener) => listener,
            Err(_) => {
                // Usually the background service is already running; say so
                // instead of printing a bind error.
                println!(
                    "Port {port} is already in use — TailCam is likely already running (the \
                     background service). Check it with `tailcam doctor`, or use a different \
                     port: `tailcam run --port <N>`."
                );
                return ExitCode::FAILURE;
            }
        };
        let ctx = match tokio::task::spawn_blocking(move || AppContext::new(config, paths)).await {
            Ok(Ok(ctx)) => Arc::new(ctx),
            Ok(Err(err)) => {
                eprintln!("TailCam could not start: {err}");
                return ExitCode::FAILURE;
            }
            Err(err) => {
                eprintln!("TailCam could not start: {err}");
                return ExitCode::FAILURE;
            }
        };
        let starting = ctx.clone();
        let _ = tokio::task::spawn_blocking(move || starting.startup()).await;
        tracing::info!("TailCam {} listening on http://{host}:{port}/", tailcam_core::VERSION);
        let result =
            tailcam_server::serve(App::new(ctx.clone()), listener, shutdown_signal()).await;
        let stopping = ctx.clone();
        let _ = tokio::task::spawn_blocking(move || stopping.shutdown()).await;
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("Server error: {err}");
                ExitCode::FAILURE
            }
        }
    })
}
