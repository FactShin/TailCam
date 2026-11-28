//! Bounded, local startup verification for native and container installers.
//!
//! Ported from `src/tailcam/service/readiness.py`. An installer runs this
//! after it (re)starts the service and rolls the upgrade back when it fails,
//! so "something answers on the port" is not enough: the answer must come
//! from this version, this node's database and the roles this node is saved
//! with. 1.x ran it as `python -m tailcam.service.readiness`; here it is
//! `tailcam service-readiness`, with the same options, messages and exit
//! status.

use std::io::Write;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::Args;
use serde_json::Value;
use tailcam_core::config::AppConfig;
use tailcam_core::node;
use tailcam_core::paths::Paths;
use tailcam_store::Store;

use crate::probe;
use crate::term::say;

/// A real answer is a few hundred bytes. Anything larger is not TailCam.
const MAX_RESPONSE: usize = 65536;
const POLL_INTERVAL: f64 = 0.25;

#[derive(Args)]
pub struct ReadinessArgs {
    /// Seconds to wait for the server, at most 300.
    #[arg(long, default_value_t = 30.0)]
    timeout: f64,
    /// Loopback address to ask (default: the one the configured bind address covers).
    #[arg(long, value_parser = ["127.0.0.1", "::1"])]
    host: Option<String>,
}

/// What `/api/system` must report for the running server to be this install.
#[derive(Debug, Clone, PartialEq)]
pub struct Expected {
    pub version: String,
    pub node_id: String,
    /// In canonical order.
    pub roles: Vec<String>,
}

impl Expected {
    /// Whether a `/api/system` body is from this install. The server lists
    /// its roles alphabetically, so they are compared in canonical order.
    pub fn matches(&self, data: &Value) -> bool {
        let Some(data) = data.as_object() else { return false };
        let roles = data.get("node_roles").and_then(Value::as_array).and_then(|roles| {
            let names: Option<Vec<&str>> = roles.iter().map(Value::as_str).collect();
            node::validate_roles(&names?).ok()
        });
        data.get("version").and_then(Value::as_str) == Some(self.version.as_str())
            && data.get("node_id").and_then(Value::as_str) == Some(self.node_id.as_str())
            && roles.as_ref() == Some(&self.roles)
    }
}

async fn probe_once(client: &reqwest::Client, url: &str, expected: &Expected) -> bool {
    let Ok(mut response) = client.get(url).send().await else { return false };
    if response.status() != reqwest::StatusCode::OK {
        return false;
    }
    let mut payload = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                payload.extend_from_slice(&chunk);
                if payload.len() > MAX_RESPONSE {
                    return false;
                }
            }
            Ok(None) => break,
            Err(_) => return false,
        }
    }
    serde_json::from_slice::<Value>(&payload).is_ok_and(|data| expected.matches(&data))
}

async fn poll(url: String, expected: Expected, deadline: Instant, interval: Duration) -> bool {
    // Connecting and each read get two seconds, as in 1.x.
    let Some(client) = probe::loopback_client(Duration::from_secs(2)) else { return false };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        // A peer can trickle a response to stay inside the per-read timeout.
        // This wall-clock limit bounds the caller even in that case.
        match tokio::time::timeout(remaining, probe_once(&client, &url, &expected)).await {
            Ok(true) => return true,
            Ok(false) => {}
            Err(_) => return false,
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        tokio::time::sleep(interval.min(remaining)).await;
    }
}

/// Verify the installed version, node UUID and active saved roles on loopback.
///
/// No environment proxy, redirect, camera discovery or model health probe is
/// used. A service bound exclusively to a non-loopback interface cannot pass.
/// `Err` means the check could not be made at all (bad arguments, unreadable
/// config or database).
pub fn wait_ready(
    paths: &Paths,
    timeout_seconds: f64,
    poll_interval: f64,
    host: Option<&str>,
) -> Result<bool, String> {
    if !timeout_seconds.is_finite() || timeout_seconds <= 0.0 || timeout_seconds > 300.0 {
        return Err("Startup timeout must be greater than 0 and at most 300 seconds".to_string());
    }
    if !poll_interval.is_finite() || poll_interval <= 0.0 {
        return Err("Poll interval must be positive".to_string());
    }
    if host.is_some_and(|host| host != "127.0.0.1" && host != "::1") {
        return Err("Startup host must be a loopback literal".to_string());
    }
    let config = AppConfig::load(paths.config_file()).map_err(|err| err.to_string())?;
    let expected = Expected {
        version: tailcam_core::VERSION.to_string(),
        node_id: Store::open(paths.database_file())
            .and_then(|store| store.node_id())
            .map_err(|err| err.to_string())?,
        roles: node::validate_roles(&config.node.roles).map_err(|err| err.to_string())?,
    };
    let host = host.unwrap_or(match config.server.host.as_str() {
        "::" | "::1" => "::1",
        _ => "127.0.0.1",
    });
    let host = if host == "::1" { "[::1]" } else { host };
    let url = format!("http://{host}:{}/api/system", config.server.port);
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_seconds);
    probe::block_on(poll(url, expected, deadline, Duration::from_secs_f64(poll_interval)))
        .ok_or_else(|| "could not start the probe".to_string())
}

/// `tailcam service-readiness`
pub fn command(args: ReadinessArgs) -> ExitCode {
    let mut err = std::io::stderr();
    match wait_ready(&Paths::from_env(), args.timeout, POLL_INTERVAL, args.host.as_deref()) {
        Err(reason) => {
            tracing::debug!("startup check not possible: {reason}");
            say!(err, "Cannot verify startup: check the saved configuration and node database.");
            ExitCode::FAILURE
        }
        Ok(false) => {
            say!(
                err,
                "TailCam startup was not verified on loopback. The running version, node \
                 identity and active roles must match this installation. Check service logs \
                 and the bind port."
            );
            ExitCode::FAILURE
        }
        Ok(true) => {
            say!(
                std::io::stdout(),
                "TailCam {} startup verified on loopback.",
                tailcam_core::VERSION
            );
            ExitCode::SUCCESS
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::service::testing::scratch_home;

    fn expected() -> Expected {
        Expected {
            version: "2.0.0".to_string(),
            node_id: "0f7c1b9e-52a4-4d1b-9c3e-7a6f2e8d4b10".to_string(),
            roles: vec!["capture".to_string(), "storage".to_string()],
        }
    }

    #[test]
    fn only_this_version_node_and_roles_pass() {
        let expected = expected();
        let good = json!({"version": "2.0.0", "node_id": expected.node_id,
                          "node_roles": ["capture", "storage"], "host": "cam"});
        assert!(expected.matches(&good));
        // /api/system lists roles alphabetically; order is not a difference.
        let mut reordered = good.clone();
        reordered["node_roles"] = json!(["storage", "capture"]);
        assert!(expected.matches(&reordered));

        let change = |key: &str, value: Value| {
            let mut other = good.clone();
            other[key] = value;
            other
        };
        for (what, other) in [
            ("the old version still running", change("version", json!("1.10.0"))),
            ("another node's database", change("node_id", json!(uuid_like("1")))),
            ("a role missing", change("node_roles", json!(["capture"]))),
            ("a role too many", change("node_roles", json!(["capture", "storage", "analysis"]))),
            ("an unknown role", change("node_roles", json!(["capture", "root"]))),
            ("a duplicated role", change("node_roles", json!(["capture", "capture", "storage"]))),
            ("roles that are not a list", change("node_roles", json!("capture,storage"))),
            ("roles absent", change("node_roles", Value::Null)),
            ("a version that is not text", change("version", json!(2))),
            ("no node id", change("node_id", Value::Null)),
        ] {
            assert!(!expected.matches(&other), "{what}");
        }
        assert!(!expected.matches(&json!([good])), "a list is not a TailCam answer");
        assert!(!expected.matches(&json!("2.0.0")));
    }

    fn uuid_like(digit: &str) -> String {
        format!("{0}{0}{0}{0}{0}{0}{0}{0}-0000-4000-8000-000000000000", digit)
    }

    #[test]
    fn a_hub_expects_an_empty_role_list() {
        let hub = Expected { roles: Vec::new(), ..expected() };
        let id = hub.node_id.clone();
        assert!(hub.matches(&json!({"version": "2.0.0", "node_id": id, "node_roles": []})));
        assert!(!hub.matches(&json!({"version": "2.0.0", "node_id": id})));
    }

    #[test]
    fn arguments_are_checked_before_anything_is_read() {
        let root = scratch_home("readiness-args");
        let paths = Paths::at(root.join("config"), root.join("data"));
        for timeout in [0.0, -1.0, 300.5, f64::NAN, f64::INFINITY] {
            assert_eq!(
                wait_ready(&paths, timeout, 0.25, None).unwrap_err(),
                "Startup timeout must be greater than 0 and at most 300 seconds"
            );
        }
        assert_eq!(
            wait_ready(&paths, 1.0, 0.0, None).unwrap_err(),
            "Poll interval must be positive"
        );
        assert_eq!(
            wait_ready(&paths, 1.0, 0.25, Some("192.168.1.5")).unwrap_err(),
            "Startup host must be a loopback literal"
        );
        assert!(!paths.database_file().exists(), "no database was created");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A node directory whose config names `port`, and the node id its
    /// database holds.
    fn node(name: &str, port: u16, roles: &[&str]) -> (std::path::PathBuf, Paths, String) {
        let root = scratch_home(name);
        let paths = Paths::at(root.join("config"), root.join("data"));
        let mut config = AppConfig::defaults(paths.config_file());
        config.server.port = port;
        config.node.roles = roles.iter().map(|role| role.to_string()).collect();
        config.save().unwrap();
        let node_id = Store::open(paths.database_file()).unwrap().node_id().unwrap();
        (root, paths, node_id)
    }

    fn system(version: &str, node_id: &str, roles: &[&str]) -> String {
        json!({"version": version, "node_id": node_id, "node_roles": roles}).to_string()
    }

    #[test]
    fn a_matching_server_is_verified() {
        // The port is only known once the server is bound, and the node id
        // once the database exists: serve first with a placeholder config.
        let (root, paths, node_id) = node("readiness-ok", 1, &["capture", "storage"]);
        let body = system(tailcam_core::VERSION, &node_id, &["capture", "storage"]);
        let port = probe::testing::serve("200 OK", body);
        let mut config = AppConfig::load(paths.config_file()).unwrap();
        config.server.port = port;
        config.save().unwrap();
        assert_eq!(wait_ready(&paths, 10.0, 0.05, None), Ok(true));
        assert_eq!(wait_ready(&paths, 10.0, 0.05, Some("127.0.0.1")), Ok(true));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_wrong_server_is_not_verified_and_the_wait_is_bounded() {
        let (root, paths, node_id) = node("readiness-wrong", 1, &["capture"]);
        let mut config = AppConfig::load(paths.config_file()).unwrap();
        let started = Instant::now();
        for (status, body) in [
            // The previous version still holds the port.
            ("200 OK", system("1.10.0", &node_id, &["capture"])),
            // This version, started on someone else's data directory.
            ("200 OK", system(tailcam_core::VERSION, &uuid_like("2"), &["capture"])),
            // Running with roles other than the saved ones.
            ("200 OK", system(tailcam_core::VERSION, &node_id, &["capture", "storage"])),
            ("503 Service Unavailable", system(tailcam_core::VERSION, &node_id, &["capture"])),
            ("200 OK", "not json".to_string()),
            ("200 OK", format!("[\"{}\"]", "x".repeat(MAX_RESPONSE))),
        ] {
            config.server.port = probe::testing::serve(status, body.clone());
            config.save().unwrap();
            assert_eq!(wait_ready(&paths, 0.4, 0.05, None), Ok(false), "{status} {body:.60}");
        }
        assert!(started.elapsed() < Duration::from_secs(20));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn nothing_listening_and_a_broken_config_are_different_failures() {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let (root, paths, _) = node("readiness-down", free, &[]);
        assert_eq!(wait_ready(&paths, 0.3, 0.05, None), Ok(false));
        std::fs::write(paths.config_file(), "[node\nroles = [").unwrap();
        assert!(wait_ready(&paths, 0.3, 0.05, None).is_err());
        let _ = std::fs::remove_dir_all(root);
    }
}
