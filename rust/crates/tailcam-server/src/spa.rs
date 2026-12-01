//! The dashboard, embedded in the binary.
//!
//! The React build (`web-ui/dist`, committed as `src/tailcam/web/spa`) is a
//! single-page app: hashed files live under `/assets`, a few files sit at the
//! root (manifest, service worker, icons), and every other path is a
//! client-side route that must load `index.html`.
//!
//! Requests can only ever name an embedded file, so there is no filesystem to
//! escape from. Paths are still normalised the way the Python server resolved
//! them, so `..` segments get the same 404 they always did.

use http::header::{HeaderValue, CACHE_CONTROL, ETAG, IF_NONE_MATCH};
use http::{Method, StatusCode};
use rust_embed::RustEmbed;

use crate::api::{bytes, ApiError, HandlerResult, Req};
use crate::context::AppContext;

#[derive(RustEmbed)]
#[folder = "../../../src/tailcam/web/spa"]
struct Spa;

/// Stylesheets and scripts of the server-rendered fallback pages. Nothing in
/// the dashboard uses them; they stay reachable for anything that linked them.
#[derive(RustEmbed)]
#[folder = "../../../src/tailcam/web/static"]
struct Static;

/// Prefixes that must never be answered with the dashboard: a client that
/// expects JSON or video must get an error, not HTML.
const API_PREFIXES: [&str; 7] =
    ["/api", "/stream", "/media", "/proxy", "/static", "/assets", "/mcp"];

/// Collapse `.`, `..` and empty segments. `None` if the path climbs above the
/// directory it is relative to, or is absolute.
fn normalize(path: &str) -> Option<String> {
    if path.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn content_type(path: &str) -> String {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    if mime.type_() == mime_guess::mime::TEXT {
        format!("{mime}; charset=utf-8")
    } else {
        mime.to_string()
    }
}

fn file(req: &Req, path: &str, data: rust_embed::EmbeddedFile, immutable: bool) -> HandlerResult {
    let etag = format!(
        "\"{}\"",
        data.metadata.sha256_hash().iter().take(16).map(|b| format!("{b:02x}")).collect::<String>()
    );
    let unchanged =
        req.headers.get(IF_NONE_MATCH).and_then(|value| value.to_str().ok()) == Some(etag.as_str());
    let mut response = if unchanged {
        bytes(StatusCode::NOT_MODIFIED, &content_type(path), Vec::new())
    } else {
        bytes(StatusCode::OK, &content_type(path), data.data.into_owned())
    };
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&etag) {
        headers.insert(ETAG, value);
    }
    if immutable {
        // File names under /assets contain a content hash, so a changed file
        // is a different URL. Not sent by 1.x; saves a round trip per asset
        // on every dashboard load over the tailnet.
        headers
            .insert(CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable"));
    } else {
        // index.html and the service worker must be revalidated, or an
        // upgraded node keeps serving the previous dashboard from cache.
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    Ok(response)
}

fn mounted<E: RustEmbed>(req: &Req, prefix: &str, immutable: bool) -> HandlerResult {
    if req.method != Method::GET && req.method != Method::HEAD {
        return Err(ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed"));
    }
    let relative = normalize(req.param("path")).filter(|path| !path.is_empty());
    let found =
        relative.and_then(|path| E::get(&format!("{prefix}{path}")).map(|data| (path, data)));
    match found {
        Some((path, data)) => file(req, &path, data, immutable),
        None => Err(ApiError::not_found("Not Found")),
    }
}

/// `/assets/...`: hashed dashboard files.
pub fn assets(_ctx: &AppContext, req: &Req) -> HandlerResult {
    mounted::<Spa>(req, "assets/", true)
}

/// `/static/...`
pub fn statics(_ctx: &AppContext, req: &Req) -> HandlerResult {
    mounted::<Static>(req, "", false)
}

/// Everything no other route claimed.
pub fn fallback(_ctx: &AppContext, req: &Req) -> HandlerResult {
    let full_path = req.param("full_path");
    let rooted = format!("/{full_path}");
    if API_PREFIXES.iter().any(|prefix| rooted.starts_with(prefix)) {
        return Err(ApiError::not_found("not found"));
    }
    let Some(path) = normalize(full_path) else {
        return Err(ApiError::not_found("not found"));
    };
    if !path.is_empty() {
        if let Some(data) = Spa::get(&path) {
            return file(req, &path, data, false); // manifest, icons, sw.js, favicon
        }
    }
    match Spa::get("index.html") {
        Some(index) => file(req, "index.html", index, false),
        None => Err(ApiError::not_found("not found")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dashboard_is_embedded() {
        let index = Spa::get("index.html").expect("index.html");
        let text = String::from_utf8_lossy(&index.data).to_lowercase();
        assert!(text.trim_start().starts_with("<!doctype html>"));
        assert!(Spa::get("manifest.webmanifest").is_some());
        assert!(Spa::iter().any(|name| name.starts_with("assets/") && name.ends_with(".js")));
    }

    #[test]
    fn paths_cannot_climb_out() {
        assert_eq!(normalize("a/./b//c").as_deref(), Some("a/b/c"));
        assert_eq!(normalize("a/../b").as_deref(), Some("b"));
        assert_eq!(normalize("../etc/passwd"), None);
        assert_eq!(normalize("a/../../etc/passwd"), None);
        assert_eq!(normalize("/etc/passwd"), None);
        assert_eq!(normalize("").as_deref(), Some(""));
    }

    #[test]
    fn content_types() {
        assert_eq!(content_type("index.html"), "text/html; charset=utf-8");
        assert!(content_type("sw.js").contains("javascript"));
        assert!(content_type("manifest.webmanifest").contains("json"));
        assert_eq!(content_type("favicon.svg"), "image/svg+xml");
        assert_eq!(content_type("icon-192.png"), "image/png");
    }
}
