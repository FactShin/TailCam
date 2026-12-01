//! Defence in depth around "the network is the boundary".
//!
//! Ported from `src/tailcam/web/security.py`. TailCam binds to localhost and
//! is reached over Tailscale, with no per-request login on the older routes.
//! Two checks protect that model from a web page the user happens to visit:
//!
//! 1. The `Host` header must be localhost, a tailnet name or an IP literal,
//!    for reads as well as writes. A DNS-rebinding attack needs a hostname the
//!    attacker points at 127.0.0.1; responses include private footage, so a
//!    rebound name must not read them as same-origin either.
//! 2. A state-changing request with a foreign `Origin` is refused. Tools that
//!    send no `Origin` (curl, the CLI) are unaffected.
//!
//! The two refusal strings are contract: the browser extension classifies a
//! 403 by matching `cross-origin` in `detail`.

use std::net::IpAddr;

use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method};

const CSP: &str = "default-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; \
    style-src 'self' 'unsafe-inline'; script-src 'self'; connect-src 'self'; \
    worker-src 'self'; manifest-src 'self'; base-uri 'self'; frame-ancestors 'self'; \
    object-src 'none'";

const HEADERS: [(&str, &str); 5] = [
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "SAMEORIGIN"),
    ("referrer-policy", "same-origin"),
    ("permissions-policy", "geolocation=(), microphone=(), payment=(), usb=()"),
    ("content-security-policy", CSP),
];

pub const UNTRUSTED_HOST: &str = "untrusted host blocked";
pub const CROSS_ORIGIN: &str = "cross-origin request blocked";

/// The bare host from a `Host` header or an origin's authority: lower-cased,
/// port dropped, a bracketed IPv6 literal unwrapped.
pub fn hostname(value: &str) -> String {
    let host = value.trim().to_lowercase();
    if host.starts_with('[') {
        return match host.find(']') {
            Some(end) => host[1..end].to_string(),
            None => host.trim_matches(|c| c == '[' || c == ']').to_string(),
        };
    }
    host.split(':').next().unwrap_or("").to_string()
}

fn is_ip_literal(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok()
}

/// Whether a `Host` value is legitimate for any request.
///
/// Bare IP literals cannot be rebinding targets (the user typed the address),
/// so loopback, tailnet and LAN IPs all pass. Hostnames pass only if they are
/// localhost or under `.ts.net`.
pub fn host_allowed(value: &str) -> bool {
    let host = hostname(value);
    !host.is_empty() && (host == "localhost" || host.ends_with(".ts.net") || is_ip_literal(&host))
}

/// The authority of an origin, as Python's `urlsplit(...).netloc`.
fn authority(origin: &str) -> &str {
    let scheme_end = origin.find(':').filter(|&end| {
        let scheme = &origin[..end];
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    let rest = scheme_end.map_or(origin, |end| &origin[end + 1..]);
    match rest.strip_prefix("//") {
        Some(rest) => rest.split(['/', '?', '#']).next().unwrap_or(""),
        None => "",
    }
}

/// Whether a mutating request's `Origin` is trusted.
///
/// An IP-literal origin is trusted only when it is the address the request is
/// served as; otherwise a drive-by page hosted at a bare public IP would pass.
pub fn origin_allowed(origin: &str, host_header: &str) -> bool {
    let host = hostname(authority(origin));
    if host.is_empty() {
        return false;
    }
    if host == "localhost" || host.ends_with(".ts.net") {
        return true;
    }
    is_ip_literal(&host) && host == hostname(host_header)
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|value| value.to_str().ok()).unwrap_or("")
}

/// The refusal for this request, if any.
pub fn check(method: &Method, headers: &HeaderMap) -> Option<&'static str> {
    let host = header(headers, "host");
    if !host_allowed(host) {
        return Some(UNTRUSTED_HOST);
    }
    let mutating = matches!(*method, Method::POST | Method::PUT | Method::PATCH | Method::DELETE);
    let origin = header(headers, "origin");
    if mutating && !origin.is_empty() && !origin_allowed(origin, host) {
        return Some(CROSS_ORIGIN);
    }
    None
}

/// Add the security headers a response does not already carry.
pub fn apply_headers(headers: &mut HeaderMap) {
    for (name, value) in HEADERS {
        let name = HeaderName::from_static(name);
        if !headers.contains_key(&name) {
            headers.insert(name, HeaderValue::from_static(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: Method, host: &str, origin: Option<&str>) -> Option<&'static str> {
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_str(host).unwrap());
        if let Some(origin) = origin {
            headers.insert("origin", HeaderValue::from_str(origin).unwrap());
        }
        check(&method, &headers)
    }

    #[test]
    fn supported_hosts() {
        for host in [
            "localhost:8088",
            "127.0.0.1:8088",
            "[::1]:8088",
            "cam.tail1.ts.net:8443",
            "192.168.1.10:8088",
            "LOCALHOST",
        ] {
            assert!(host_allowed(host), "{host}");
        }
        for host in
            ["", "evil.example", "localhost.evil.example", "ts.net.evil.example", "foo.ts.net.evil"]
        {
            assert!(!host_allowed(host), "{host}");
        }
    }

    #[test]
    fn untrusted_hosts_cannot_even_read() {
        assert_eq!(request(Method::GET, "evil.example", None), Some(UNTRUSTED_HOST));
        assert_eq!(request(Method::GET, "localhost:8088", Some("https://evil.example")), None);
    }

    #[test]
    fn foreign_origins_cannot_mutate() {
        for origin in
            ["https://evil.example", "null", "chrome-extension://abcdefgh", "http://10.0.0.9:8088"]
        {
            assert_eq!(
                request(Method::POST, "127.0.0.1:8088", Some(origin)),
                Some(CROSS_ORIGIN),
                "{origin}"
            );
        }
        for origin in [
            "http://localhost:3000",
            "https://cam.tail1.ts.net",
            "https://cam.tail1.ts.net:8443",
            "http://127.0.0.1:8088",
        ] {
            assert_eq!(request(Method::POST, "127.0.0.1:8088", Some(origin)), None, "{origin}");
        }
        assert_eq!(request(Method::DELETE, "127.0.0.1:8088", None), None);
    }

    #[test]
    fn authority_matches_urlsplit() {
        assert_eq!(authority("https://cam.ts.net:8443/path?q"), "cam.ts.net:8443");
        assert_eq!(authority("null"), "");
        assert_eq!(authority("localhost:3000"), "");
        assert_eq!(authority("//evil"), "evil");
    }

    #[test]
    fn headers_are_added_only_when_absent() {
        let mut headers = HeaderMap::new();
        headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
        apply_headers(&mut headers);
        assert_eq!(headers["x-frame-options"], "DENY");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert!(headers["content-security-policy"]
            .to_str()
            .unwrap()
            .ends_with("object-src 'none'"));
    }
}
