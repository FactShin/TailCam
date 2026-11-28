//! Deciding where a camera's recordings and timelapses are produced.
//!
//! Ported from `src/tailcam/media/capture_router.py`. `[storage] node` names
//! a peer (its key, its hostname or its base URL). When set and reachable,
//! this node hands recording and timelapse jobs for its cameras to that peer,
//! which pulls the camera's stream and writes the files on its own disk. The
//! API, the motion worker and the dashboard all go through this router, so
//! "Record" on a Raspberry Pi camera lands on the NAS without anyone caring.

use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::context::AppContext;

/// After a connection failure or a 5xx, how long the storage node is treated
/// as down before it is tried again.
pub const DOWN_BACKOFF: Duration = Duration::from_secs(20);

#[derive(Default)]
struct State {
    down_until: Option<Instant>,
    last_error: String,
}

#[derive(Default)]
pub struct CaptureRouter {
    state: Mutex<State>,
}

/// Where captures go, for the storage settings page.
pub struct RouteStatus {
    pub node: String,
    pub node_online: bool,
    pub error: String,
}

impl CaptureRouter {
    /// The storage node as configured, trimmed. Empty means "this node".
    pub fn configured_node(&self, ctx: &AppContext) -> String {
        ctx.config.read().storage.node.trim().to_string()
    }

    /// `(peer key, base URL)` of the storage node, or `None` to capture here.
    pub fn target(&self, ctx: &AppContext) -> Option<(String, String)> {
        // Delegation as 1.x knew it cannot carry a unified-storage plan:
        // with unified storage on, producers place their own output.
        if ctx.config.read().storage.unified_enabled {
            return None;
        }
        let node = self.configured_node(ctx);
        if node.is_empty() {
            return None;
        }
        if self.state.lock().down_until.is_some_and(|until| Instant::now() < until) {
            return None;
        }
        let Some(base) = ctx.resolve_node_base(&node) else {
            self.state.lock().last_error =
                format!("storage node '{node}' is not visible on the tailnet");
            return None;
        };
        let key = ctx
            .cluster
            .cached_peers()
            .into_iter()
            .find(|peer| peer.base_url == base)
            .map(|peer| peer.key);
        Some((key.unwrap_or(node), base))
    }

    pub fn status(&self, ctx: &AppContext) -> RouteStatus {
        let node = self.configured_node(ctx);
        let online = !node.is_empty() && self.target(ctx).is_some();
        let error = if node.is_empty() || online {
            String::new()
        } else {
            let last = self.state.lock().last_error.clone();
            if last.is_empty() {
                "unreachable".to_string()
            } else {
                last
            }
        };
        RouteStatus { node, node_online: online, error }
    }

    pub fn mark_down(&self, error: String) {
        let mut state = self.state.lock();
        state.last_error = error;
        state.down_until = Some(Instant::now() + DOWN_BACKOFF);
    }

    pub fn set_error(&self, error: String) {
        self.state.lock().last_error = error;
    }

    pub fn last_error(&self) -> String {
        self.state.lock().last_error.clone()
    }
}
