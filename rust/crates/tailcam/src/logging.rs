//! Log output for the one-shot commands.
//!
//! In 1.x each command chose how much of the library logging reached the
//! terminal: `install-service` showed progress, `status` only warnings,
//! `doctor` only errors, and a command that set nothing up still showed
//! warnings (Python's handler of last resort). The messages matter: when
//! `tailscale serve` fails, the reason is a logged warning.

use tracing::Level;

/// What a command asks for.
#[derive(Clone, Copy)]
pub enum Verbosity {
    /// `TAILCAM_LOG_LEVEL`, or informational messages.
    FromEnv,
    Warnings,
    Errors,
}

fn level(verbosity: Verbosity) -> Level {
    match verbosity {
        Verbosity::Warnings => Level::WARN,
        Verbosity::Errors => Level::ERROR,
        Verbosity::FromEnv => {
            // Python's level names, since that is what existing service
            // environments set.
            match std::env::var("TAILCAM_LOG_LEVEL").unwrap_or_default().to_uppercase().as_str() {
                "DEBUG" | "TRACE" => Level::DEBUG,
                "WARNING" | "WARN" => Level::WARN,
                "ERROR" | "CRITICAL" => Level::ERROR,
                _ => Level::INFO,
            }
        }
    }
}

/// Send log messages at or above the chosen level to standard error. Only
/// the first call in a process has any effect.
pub fn setup(verbosity: Verbosity) {
    let _ = tracing_subscriber::fmt()
        .with_max_level(level(verbosity))
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}
