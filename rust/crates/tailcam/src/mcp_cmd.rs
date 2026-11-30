//! `tailcam mcp stdio`: the MCP server on standard input and output.
//!
//! Connects to a running TailCam node at `$TAILCAM_URL` (default
//! `http://127.0.0.1:8088`) and speaks MCP on stdin/stdout. Add this to your
//! MCP client config as command "tailcam", args ["mcp", "stdio"].

use tailcam_core::config::AppConfig;
use tailcam_core::paths::Paths;
use tailcam_mcp::client::DEFAULT_URL;

use crate::logging::{self, Verbosity};

/// The node to talk to: `TAILCAM_URL`, unless it is unset or empty.
fn node_url(configured: Option<String>) -> String {
    configured.filter(|url| !url.is_empty()).unwrap_or_else(|| DEFAULT_URL.to_string())
}

/// `tailcam mcp stdio`
pub fn stdio_command() -> Result<u8, String> {
    // Standard output carries the protocol and nothing else; log messages go
    // to standard error.
    logging::setup(Verbosity::FromEnv);
    let config = AppConfig::load(Paths::from_env().config_file()).map_err(|err| err.to_string())?;
    if !config.mcp.enabled {
        return Err("MCP is disabled in config ([mcp] enabled = false).".to_string());
    }
    let base_url = node_url(std::env::var("TAILCAM_URL").ok());
    tailcam_mcp::stdio::run(config.mcp, &base_url)
        .map_err(|err| format!("The MCP stdio transport stopped: {err}"))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_node_is_tailcam_url_or_the_local_default() {
        assert_eq!(node_url(None), "http://127.0.0.1:8088");
        assert_eq!(node_url(Some(String::new())), "http://127.0.0.1:8088");
        assert_eq!(
            node_url(Some("https://cam.tail1.ts.net:8443".to_string())),
            "https://cam.tail1.ts.net:8443"
        );
    }
}
