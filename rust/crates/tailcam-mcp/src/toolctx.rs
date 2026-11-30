//! Per-call context handed to every MCP tool, resource, and prompt handler.
//!
//! Bundles the TailCam client, the resolved request principal, transport
//! metadata, and an audit helper. Keeping this in one object means handlers
//! stay small and the audit trail is uniform: every state-changing tool
//! records who did what, over which transport, with which client.
//!
//! The context is built fresh per exchange (the server core keeps no
//! session), so it is also where the per-request facts a stateless transport
//! resolves (the client name and the negotiated protocol revision) reach the
//! audit trail.

use std::sync::Arc;

use serde_json::{json, Map, Value};
use tailcam_core::config::McpConfig;

use crate::client::TailcamClient;
use crate::BoxFuture;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Viewer,
    Operator,
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Operator => "operator",
            Role::Admin => "admin",
        }
    }

    /// Roles are ranked here, unlike on the HTTP routes: a higher role may
    /// use every tool a lower one may.
    pub fn rank(self) -> u8 {
        match self {
            Role::Viewer => 1,
            Role::Operator => 2,
            Role::Admin => 3,
        }
    }
}

/// Who an exchange is for, as the transport resolved it.
#[derive(Debug, Clone, PartialEq)]
pub struct Principal {
    pub actor: String,
    pub display_name: Option<String>,
    /// `local`, `tailscale-user`, `tailscale-node` or `unverified`.
    pub source: String,
    pub verified: bool,
    pub roles: Vec<Role>,
}

impl Principal {
    /// The identity of `tailcam mcp stdio`: whoever can launch the process
    /// acts as the local admin (TailCam's personal-computer trust model).
    pub fn local_stdio() -> Self {
        Self {
            actor: "local".to_string(),
            display_name: Some("Local TailCam (stdio)".to_string()),
            source: "local".to_string(),
            verified: true,
            roles: vec![Role::Viewer, Role::Operator, Role::Admin],
        }
    }
}

/// Highest role rank a principal holds (0 if none/unverified).
pub fn principal_rank(principal: &Principal) -> u8 {
    if !principal.verified {
        return 0;
    }
    principal.roles.iter().map(|role| role.rank()).max().unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Stdio,
    StreamableHttp,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Stdio => "stdio",
            Transport::StreamableHttp => "streamable_http",
        }
    }
}

/// One line for the node's audit log.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditEntry {
    pub actor: String,
    pub source: String,
    pub action: String,
    pub target: String,
    pub result: String,
    pub detail: Option<String>,
    pub metadata: Value,
}

/// Where audit entries go. The web server writes them to its store; the
/// future lets it do that off the async runtime.
pub trait AuditSink: Send + Sync {
    fn record(&self, entry: AuditEntry) -> BoxFuture<'_, ()>;
}

#[derive(Clone)]
pub struct ToolContext {
    pub client: TailcamClient,
    pub principal: Principal,
    pub config: McpConfig,
    pub transport: Transport,
    pub client_name: Option<String>,
    pub protocol_version: String,
    pub audit: Option<Arc<dyn AuditSink>>,
}

impl ToolContext {
    /// Best-effort audit of a state-changing tool.
    ///
    /// No-ops when the server has no local store (stdio against a remote
    /// node): in that case the node's own v1 endpoints still record
    /// privileged actions.
    pub async fn record_action(
        &self,
        action: &str,
        target: &str,
        result: &str,
        detail: Option<&str>,
        metadata: Option<Value>,
    ) {
        let Some(audit) = &self.audit else { return };
        let mut meta = Map::new();
        meta.insert("mcp_transport".to_string(), json!(self.transport.as_str()));
        meta.insert("mcp_tool".to_string(), json!(action));
        meta.insert("mcp_protocol".to_string(), json!(self.protocol_version));
        if let Some(name) = self.client_name.as_deref().filter(|name| !name.is_empty()) {
            meta.insert("mcp_client".to_string(), json!(name));
        }
        if let Some(Value::Object(extra)) = metadata {
            meta.extend(extra);
        }
        audit
            .record(AuditEntry {
                actor: self.principal.actor.clone(),
                source: self.principal.source.clone(),
                action: format!("mcp.{action}"),
                target: target.to_string(),
                result: result.to_string(),
                detail: detail.map(str::to_string),
                metadata: Value::Object(meta),
            })
            .await;
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Mutex;

    use super::*;

    /// An audit sink that keeps what it was given.
    #[derive(Default)]
    pub(crate) struct Recorded(pub Mutex<Vec<AuditEntry>>);

    impl AuditSink for Recorded {
        fn record(&self, entry: AuditEntry) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                if let Ok(mut entries) = self.0.lock() {
                    entries.push(entry);
                }
            })
        }
    }

    pub(crate) fn principal(verified: bool, roles: &[Role]) -> Principal {
        Principal {
            actor: "agent@example.com".to_string(),
            display_name: None,
            source: if verified { "tailscale-user" } else { "unverified" }.to_string(),
            verified,
            roles: roles.to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::principal;
    use super::*;

    #[test]
    fn rank_is_the_highest_role_held() {
        assert_eq!(principal_rank(&principal(true, &[])), 0);
        assert_eq!(principal_rank(&principal(true, &[Role::Viewer])), 1);
        assert_eq!(principal_rank(&principal(true, &[Role::Viewer, Role::Operator])), 2);
        assert_eq!(principal_rank(&principal(true, &[Role::Operator, Role::Viewer])), 2);
        // An admin-only grant outranks everything: roles are ranked here, not
        // tested for membership as the HTTP routes do.
        assert_eq!(principal_rank(&principal(true, &[Role::Admin])), 3);
        assert_eq!(principal_rank(&Principal::local_stdio()), 3);
    }

    #[test]
    fn an_unverified_principal_ranks_zero_whatever_roles_it_claims() {
        assert_eq!(principal_rank(&principal(false, &[Role::Admin, Role::Viewer])), 0);
        assert_eq!(principal_rank(&principal(false, &[])), 0);
    }
}
