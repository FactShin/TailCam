//! Who is making a request to the versioned management API.
//!
//! Ported from `src/tailcam/security/principal.py`. Tailscale Serve terminates
//! TLS and forwards to loopback with identity headers, so those headers are
//! trusted only when the socket peer is loopback. Nothing here reads
//! `X-Forwarded-For`: honouring it would let a caller choose the address that
//! identity trust is anchored to.

use std::net::IpAddr;

use serde_json::Value;
use tailcam_fleet::TAILCAM_APP_CAPABILITY;

use crate::api::{ApiError, Req};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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

    fn parse(name: &str) -> Option<Self> {
        match name {
            "viewer" => Some(Role::Viewer),
            "operator" => Some(Role::Operator),
            "admin" => Some(Role::Admin),
            _ => None,
        }
    }
}

const ALL_ROLES: [Role; 3] = [Role::Viewer, Role::Operator, Role::Admin];

#[derive(Debug, Clone, PartialEq)]
pub struct Principal {
    pub actor: String,
    pub display_name: Option<String>,
    /// `local`, `tailscale-user`, `tailscale-node` or `unverified`.
    pub source: &'static str,
    pub verified: bool,
    pub roles: Vec<Role>,
}

impl Principal {
    fn unverified() -> Self {
        Self {
            actor: "unverified".to_string(),
            display_name: None,
            source: "unverified",
            verified: false,
            roles: Vec::new(),
        }
    }

    pub fn has(&self, role: Role) -> bool {
        self.roles.contains(&role)
    }

    /// Role names in alphabetical order, as the API reports them.
    pub fn role_names(&self) -> Vec<&'static str> {
        let mut names: Vec<&'static str> = self.roles.iter().map(|role| role.as_str()).collect();
        names.sort_unstable();
        names
    }

    /// The HTTP routes test for the exact role (set membership): an
    /// admin-only grant does not pass a viewer check. Grants in practice list
    /// every role they include. The MCP layer ranks roles instead; both are
    /// preserved as they are in 1.x.
    pub fn require(self, role: Role) -> Result<Self, ApiError> {
        if self.verified && self.has(role) {
            Ok(self)
        } else {
            Err(ApiError::forbidden(&format!("{} role required", role.as_str())))
        }
    }
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        // A dual-stack listener reports an IPv4 loopback peer in mapped form.
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn request_host(raw: &str) -> String {
    let host = raw.trim().to_lowercase();
    let host = host.trim_end_matches('.');
    if host.starts_with('[') {
        return match host.find(']') {
            Some(end) => host[1..end].to_string(),
            None => host.trim_matches(|c| c == '[' || c == ']').to_string(),
        };
    }
    host.split(':').next().unwrap_or("").to_string()
}

fn is_local_host(host: &str) -> bool {
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(is_loopback)
}

/// The TailCam entries of the capability header, if the header carries any.
/// `Some` even for an empty or restricted grant: that distinguishes "an admin
/// configured a grant" from "personal mode, no grant", so a restricted grant
/// is never upgraded to admin.
fn capability(raw: Option<&str>) -> Option<Value> {
    let data: Value = serde_json::from_str(raw?).ok()?;
    data.as_object()?.get(TAILCAM_APP_CAPABILITY).cloned()
}

fn roles_from(entries: &Value) -> Vec<Role> {
    let single;
    let entries: &[Value] = match entries {
        Value::Array(list) => list,
        Value::Object(_) => {
            single = [entries.clone()];
            &single
        }
        _ => return Vec::new(),
    };
    let mut roles = Vec::new();
    for entry in entries {
        let Some(list) = entry.get("roles").and_then(|value| value.as_array()) else { continue };
        for name in list {
            // Python compares `str(role)`, so only strings can name a role.
            if let Some(role) = name.as_str().and_then(Role::parse) {
                if !roles.contains(&role) {
                    roles.push(role);
                }
            }
        }
    }
    roles
}

/// Decode an RFC 2047 header value such as `=?utf-8?q?Wayne_S?=`.
/// Anything that does not decode cleanly is returned as it arrived.
fn decode_header(value: Option<String>) -> Option<String> {
    let value = value.filter(|v| !v.is_empty())?;
    let mut out = String::new();
    let mut rest = value.as_str();
    let mut last_was_encoded = false;
    while !rest.is_empty() {
        let Some(start) = rest.find("=?") else {
            out.push_str(rest);
            break;
        };
        let word = &rest[start + 2..];
        let mut parts = word.splitn(3, '?');
        let (charset, encoding, tail) = (parts.next(), parts.next(), parts.next());
        let decoded = match (charset, encoding, tail.and_then(|t| t.find("?=").map(|end| (t, end))))
        {
            (Some(charset), Some(encoding), Some((tail, end))) => {
                decode_word(charset, encoding, &tail[..end]).map(|text| (text, &tail[end + 2..]))
            }
            _ => None,
        };
        let Some((text, after)) = decoded else { return Some(value) };
        let gap = &rest[..start];
        // Whitespace between two encoded words is not part of the text.
        if !(last_was_encoded && gap.trim().is_empty()) {
            out.push_str(gap);
        }
        out.push_str(&text);
        rest = after;
        last_was_encoded = true;
    }
    (!out.is_empty()).then_some(out)
}

fn decode_word(charset: &str, encoding: &str, text: &str) -> Option<String> {
    let bytes = match encoding.to_ascii_lowercase().as_str() {
        "q" => {
            let raw = text.as_bytes();
            let mut out = Vec::with_capacity(raw.len());
            let mut i = 0;
            while i < raw.len() {
                match raw[i] {
                    b'_' => out.push(b' '),
                    b'=' => {
                        let hex = std::str::from_utf8(raw.get(i + 1..i + 3)?).ok()?;
                        out.push(u8::from_str_radix(hex, 16).ok()?);
                        i += 2;
                    }
                    other => out.push(other),
                }
                i += 1;
            }
            out
        }
        "b" => base64_decode(text)?,
        _ => return None,
    };
    match charset.to_ascii_lowercase().as_str() {
        "utf-8" | "utf8" | "us-ascii" | "ascii" => String::from_utf8(bytes).ok(),
        "iso-8859-1" | "latin-1" | "latin1" => Some(bytes.into_iter().map(|b| b as char).collect()),
        _ => None,
    }
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0;
    for byte in text.bytes().filter(|b| *b != b'=') {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// The verified TailCam principal a request represents.
pub fn from_request(req: &Req) -> Principal {
    if !req.peer.is_some_and(is_loopback) {
        return Principal::unverified();
    }
    let grant = capability(req.header("tailscale-app-capabilities").as_deref());
    let granted = grant.as_ref().map(roles_from).unwrap_or_default();

    let login = req.header("tailscale-user-login").unwrap_or_default().trim().to_string();
    if !login.is_empty() {
        // Honour an explicit grant for this identity, including a restricted
        // one and one that omits admin. Only when no TailCam capability is
        // present at all is a verified user treated as the node's admin
        // ("personal mode": one person, no grants set up, it just works).
        // Granting admin unconditionally here silently nullified every
        // restricted grant: a privilege escalation.
        return Principal {
            actor: login,
            display_name: decode_header(req.header("tailscale-user-name")),
            source: "tailscale-user",
            verified: true,
            roles: if grant.is_some() { granted } else { ALL_ROLES.to_vec() },
        };
    }
    if !granted.is_empty() {
        return Principal {
            actor: "tailscale-node".to_string(),
            display_name: None,
            source: "tailscale-node",
            verified: true,
            roles: granted,
        };
    }
    if is_local_host(&request_host(&req.header("host").unwrap_or_default())) {
        return Principal {
            actor: "local".to_string(),
            display_name: Some("Local TailCam".to_string()),
            source: "local",
            verified: true,
            roles: ALL_ROLES.to_vec(),
        };
    }
    Principal::unverified()
}

pub fn require(req: &Req, role: Role) -> Result<Principal, ApiError> {
    from_request(req).require(role)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http::{HeaderMap, HeaderValue, Method};

    fn req(peer: &str, headers: &[(&'static str, &str)]) -> Req {
        let mut map = HeaderMap::new();
        map.insert("host", HeaderValue::from_static("127.0.0.1:8088"));
        for (name, value) in headers {
            map.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        Req {
            method: Method::GET,
            path: "/".into(),
            params: vec![],
            query: vec![],
            raw_query: String::new(),
            headers: map,
            peer: Some(peer.parse().unwrap()),
            body: Bytes::new(),
        }
    }

    fn grant(roles: &str) -> String {
        format!(r#"{{"{TAILCAM_APP_CAPABILITY}":[{{"roles":{roles}}}]}}"#)
    }

    #[test]
    fn a_non_loopback_peer_is_never_verified() {
        let who = from_request(&req(
            "100.64.0.9",
            &[
                ("tailscale-user-login", "wayne@example.com"),
                ("tailscale-app-capabilities", &grant(r#"["admin"]"#)),
            ],
        ));
        assert_eq!(who, Principal::unverified());
        // Forwarding headers never move the anchor.
        let who = from_request(&req("100.64.0.9", &[("x-forwarded-for", "127.0.0.1")]));
        assert!(!who.verified);
    }

    #[test]
    fn loopback_without_identity_is_the_local_admin() {
        let who = from_request(&req("127.0.0.1", &[("x-forwarded-for", "8.8.8.8")]));
        assert_eq!((who.actor.as_str(), who.source), ("local", "local"));
        assert_eq!(who.role_names(), ["admin", "operator", "viewer"]);
        assert!(from_request(&req("::ffff:127.0.0.1", &[])).verified);
    }

    #[test]
    fn a_user_without_a_grant_is_admin_but_a_grant_is_never_widened() {
        let personal =
            from_request(&req("127.0.0.1", &[("tailscale-user-login", " w@example.com ")]));
        assert_eq!(personal.actor, "w@example.com");
        assert_eq!(personal.roles.len(), 3);
        for (roles, expected) in
            [(r#"["viewer"]"#, vec!["viewer"]), ("[]", vec![]), (r#"["admin"]"#, vec!["admin"])]
        {
            let who = from_request(&req(
                "127.0.0.1",
                &[
                    ("tailscale-user-login", "w@example.com"),
                    ("tailscale-app-capabilities", &grant(roles)),
                ],
            ));
            assert!(who.verified);
            assert_eq!(who.role_names(), expected, "{roles}");
        }
    }

    #[test]
    fn a_grant_may_be_one_object_and_unknown_roles_are_ignored() {
        let header = format!(r#"{{"{TAILCAM_APP_CAPABILITY}":{{"roles":["viewer","root",7]}}}}"#);
        let who = from_request(&req(
            "127.0.0.1",
            &[("tailscale-user-login", "w@example.com"), ("tailscale-app-capabilities", &header)],
        ));
        assert_eq!(who.role_names(), ["viewer"]);
    }

    #[test]
    fn a_tagged_node_needs_a_non_empty_grant() {
        let node = from_request(&req(
            "127.0.0.1",
            &[("tailscale-app-capabilities", &grant(r#"["operator","viewer"]"#))],
        ));
        assert_eq!((node.actor.as_str(), node.source), ("tailscale-node", "tailscale-node"));
        // An empty grant and no login falls through to the host check.
        let empty = from_request(&req(
            "127.0.0.1",
            &[("tailscale-app-capabilities", &grant("[]")), ("host", "cam.tail1.ts.net")],
        ));
        assert!(!empty.verified);
    }

    #[test]
    fn a_tailnet_host_without_identity_is_unverified() {
        assert_eq!(
            from_request(&req("127.0.0.1", &[("host", "cam.tail1234.ts.net")])),
            Principal::unverified()
        );
        assert!(from_request(&req("127.0.0.1", &[("host", "LOCALHOST:8088")])).verified);
        assert!(from_request(&req("127.0.0.1", &[("host", "localhost.")])).verified);
        assert!(from_request(&req("127.0.0.1", &[("host", "[::1]:8088")])).verified);
    }

    #[test]
    fn role_checks_are_set_membership() {
        let admin_only = Principal {
            actor: "a".into(),
            display_name: None,
            source: "tailscale-user",
            verified: true,
            roles: vec![Role::Admin],
        };
        assert!(admin_only.clone().require(Role::Admin).is_ok());
        assert!(admin_only.require(Role::Viewer).is_err());
    }

    #[test]
    fn display_names_are_decoded() {
        assert_eq!(decode_header(Some("=?utf-8?q?Wayne_S?=".into())).as_deref(), Some("Wayne S"));
        assert_eq!(
            decode_header(Some("=?UTF-8?B?SsO8cmdlbg==?=".into())).as_deref(),
            Some("Jürgen")
        );
        assert_eq!(
            decode_header(Some("=?utf-8?q?A?= =?utf-8?q?B?=".into())).as_deref(),
            Some("AB")
        );
        assert_eq!(decode_header(Some("Plain Name".into())).as_deref(), Some("Plain Name"));
        assert_eq!(decode_header(Some("=?broken".into())).as_deref(), Some("=?broken"));
        assert_eq!(decode_header(None), None);
    }
}
