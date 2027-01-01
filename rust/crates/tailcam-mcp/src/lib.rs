//! TailCam's Model Context Protocol server.
//!
//! Ported from `src/tailcam/mcp/`. Turns a TailCam node and its fleet into an
//! agent-ready control plane for Codex, Claude, and local agent systems such
//! as OpenClaw/Hermes. There is one transport-agnostic server core
//! ([`server`]) and two transports: local stdio ([`stdio`]) and the
//! Streamable HTTP endpoint the web server mounts at `/mcp`.
//!
//! The core speaks the Model Context Protocol (revision `2025-06-18`) over
//! JSON-RPC 2.0 directly, wrapping TailCam's stable REST and v1 management
//! APIs rather than bypassing them. It is **stateless**: no sessions, no
//! `Mcp-Session-Id`, no ordering requirement between messages; every
//! exchange stands on its own.

pub mod client;
pub mod errors;
pub mod prompts;
pub mod protocol;
mod py;
pub mod resources;
pub mod server;
pub mod stdio;
pub mod streamable_http;
pub mod toolctx;
pub mod tools;

pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// Older revisions this server can also speak (the message set we implement
/// is compatible: initialize/tools/resources/prompts with no batching
/// reliance).
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
pub const SERVER_NAME: &str = "tailcam";
/// The server keeps no per-client state: the HTTP transport never issues an
/// `Mcp-Session-Id` and the core remembers nothing between messages. Surfaced
/// on `GET /api/mcp` so the MCP page and connect snippets can say so plainly.
pub const STATELESS: bool = true;
/// The local-stdio invocation agents put in their MCP client config. Single
/// source of truth so the CLI, docs, and the MCP page can't advertise
/// different commands (matches the `tailcam mcp stdio` CLI subcommand).
pub const STDIO_COMMAND: &str = "tailcam mcp stdio";
pub const STDIO_ARGS: [&str; 2] = ["mcp", "stdio"];

/// The safe starter tool set an agent should auto-enable first: read and
/// incident tools, no admin tools and no writes. Single source of truth for
/// the connect snippets the MCP page renders.
pub const RECOMMENDED_TOOLS: [&str; 8] = [
    "get_system_status",
    "list_fleet_nodes",
    "list_cameras",
    "inspect_camera",
    "list_recent_events",
    "summarize_fleet_health",
    "find_offline_cameras",
    "investigate_motion_event",
];

/// A future that can cross an object-safe trait boundary.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
