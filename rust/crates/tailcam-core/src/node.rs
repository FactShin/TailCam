//! Node workload roles, independent of a caller's security permissions.
//!
//! Ported from `src/tailcam/node.py`.

use thiserror::Error;

/// Canonical order. Lists of roles are always stored and returned in it.
pub const ROLE_NAMES: [&str; 4] = ["capture", "storage", "analysis", "training"];

pub const ROLE_PRESETS: [(&str, &[&str]); 5] = [
    ("hub", &[]),
    ("camera", &["capture", "storage"]),
    ("storage", &["storage"]),
    ("compute", &["analysis", "training"]),
    ("all-in-one", &ROLE_NAMES),
];

/// Invalid workload configuration must never enable default workloads.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("{0}")]
pub struct NodeConfigError(pub String);

/// A request asked a node to do work for a role it was not started with.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("The {role} role is disabled on this node; configure roles and restart.")]
pub struct RoleDisabledError {
    pub role: String,
}

impl RoleDisabledError {
    pub fn new(role: &str) -> Self {
        Self { role: role.to_string() }
    }
}

pub fn preset_roles(preset: &str) -> Option<Vec<String>> {
    ROLE_PRESETS
        .iter()
        .find(|(name, _)| *name == preset)
        .map(|(_, roles)| roles.iter().map(|r| r.to_string()).collect())
}

/// Validate a list of role names and return it in canonical order.
pub fn validate_roles<S: AsRef<str>>(value: &[S]) -> Result<Vec<String>, NodeConfigError> {
    if value.iter().any(|role| !ROLE_NAMES.contains(&role.as_ref())) {
        return Err(NodeConfigError(
            "node.roles must be a list containing capture, storage, analysis, or training; \
             use [] for a hub"
                .to_string(),
        ));
    }
    let mut seen: Vec<&str> = Vec::new();
    for role in value {
        if seen.contains(&role.as_ref()) {
            return Err(NodeConfigError("node.roles must not contain duplicate roles".to_string()));
        }
        seen.push(role.as_ref());
    }
    Ok(ROLE_NAMES.iter().filter(|name| seen.contains(name)).map(|name| name.to_string()).collect())
}

/// Validate a node display name and return it trimmed.
pub fn validate_node_name(value: &str) -> Result<String, NodeConfigError> {
    if value.chars().count() > 64 {
        return Err(NodeConfigError(
            "node.name must be a string of at most 64 characters".to_string(),
        ));
    }
    if value.chars().any(|c| (c as u32) < 32 || c as u32 == 127) {
        return Err(NodeConfigError("node.name must not contain control characters".to_string()));
    }
    Ok(value.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_come_back_in_canonical_order() {
        assert_eq!(validate_roles(&["storage", "capture"]).unwrap(), vec!["capture", "storage"]);
        assert_eq!(validate_roles::<&str>(&[]).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn unknown_and_duplicate_roles_are_rejected() {
        assert!(validate_roles(&["capture", "everything"]).is_err());
        assert!(validate_roles(&["capture", "capture"]).is_err());
    }

    #[test]
    fn presets_match_the_python_table() {
        assert_eq!(preset_roles("hub").unwrap(), Vec::<String>::new());
        assert_eq!(preset_roles("camera").unwrap(), vec!["capture", "storage"]);
        assert_eq!(preset_roles("compute").unwrap(), vec!["analysis", "training"]);
        assert_eq!(preset_roles("all-in-one").unwrap().len(), 4);
        assert!(preset_roles("nope").is_none());
    }

    #[test]
    fn node_name_is_trimmed_and_bounded() {
        assert_eq!(validate_node_name("  Workshop  ").unwrap(), "Workshop");
        assert!(validate_node_name(&"x".repeat(65)).is_err());
        assert!(validate_node_name("bad\u{7}name").is_err());
    }

    #[test]
    fn role_disabled_message_is_the_contract_string() {
        assert_eq!(
            RoleDisabledError::new("capture").to_string(),
            "The capture role is disabled on this node; configure roles and restart."
        );
    }
}
