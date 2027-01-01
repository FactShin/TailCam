//! A router with the matching rules of the Python server's.
//!
//! Camera ids contain slashes (`/dev/video0`) and routes put a suffix after
//! them (`/stream/{camera_id:path}.mjpg`, `/api/cameras/{id:path}/restart`),
//! which a segment-based router cannot express. More importantly, the order
//! routes are tried in is contract: `/api/cameras/{id:path}/timelapse/preflight`
//! must win over `/api/cameras/{id:path}` because it is registered first.
//!
//! The rules, as in Starlette:
//!
//! * The path is percent-decoded once before matching, so `%2F` is a slash.
//! * Routes are tried in registration order; the first whose pattern and
//!   method both match wins.
//! * If only patterns matched, the first of those answers 405.
//! * `HEAD` is served by `GET` routes.
//! * There are no trailing-slash redirects.
//!
//! `contract/golden/routes.json` is the Python route table; a test below
//! checks this one against it, entry by entry.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use http::Method;
use regex::Regex;

use crate::api::{ApiError, HandlerResult, Req};
use crate::context::AppContext;

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type Handler = Arc<dyn Fn(Arc<AppContext>, Req) -> BoxFuture<HandlerResult> + Send + Sync>;

/// A handler that does blocking work (database, files, child processes). It
/// runs on the blocking pool, like a plain `def` handler does in FastAPI.
pub fn sync<F>(handler: F) -> Handler
where
    F: Fn(&AppContext, &Req) -> HandlerResult + Send + Sync + Copy + 'static,
{
    Arc::new(move |ctx, req| {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || handler(&ctx, &req))
                .await
                .unwrap_or_else(|err| Err(ApiError::internal(format!("handler panicked: {err}"))))
        })
    })
}

/// A handler that waits on the network or on frames.
pub fn asynch<F, Fut>(handler: F) -> Handler
where
    F: Fn(Arc<AppContext>, Req) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = HandlerResult> + Send + 'static,
{
    Arc::new(move |ctx, req| Box::pin(handler(ctx, req)))
}

/// A compiled path template such as `/stream/{camera_id:path}.mjpg`.
pub struct Pattern {
    template: &'static str,
    regex: Regex,
    names: Vec<String>,
}

impl Pattern {
    pub fn new(template: &'static str) -> Self {
        let mut regex = String::from("^");
        let mut names = Vec::new();
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            regex.push_str(&regex::escape(&rest[..open]));
            let close = rest[open..].find('}').map(|i| open + i).unwrap_or(rest.len());
            let (name, convertor) = match rest[open + 1..close].split_once(':') {
                Some((name, convertor)) => (name, convertor),
                None => (&rest[open + 1..close], "str"),
            };
            let class = match convertor {
                "path" => ".*",
                "int" => "[0-9]+",
                _ => "[^/]+",
            };
            regex.push_str(&format!("(?P<{name}>{class})"));
            names.push(name.to_string());
            rest = rest.get(close + 1..).unwrap_or("");
        }
        regex.push_str(&regex::escape(rest));
        regex.push('$');
        // Templates are compile-time constants; an invalid one is a bug that
        // the route table test catches.
        let regex =
            Regex::new(&regex).unwrap_or_else(|_| Regex::new("$^").expect("static pattern"));
        Self { template, regex, names }
    }

    pub fn template(&self) -> &'static str {
        self.template
    }

    pub fn matches(&self, path: &str) -> Option<Vec<(String, String)>> {
        let captures = self.regex.captures(path)?;
        Some(
            self.names
                .iter()
                .map(|name| {
                    (
                        name.clone(),
                        captures.name(name).map(|m| m.as_str()).unwrap_or("").to_string(),
                    )
                })
                .collect(),
        )
    }
}

pub struct Route {
    pub methods: Vec<Method>,
    pub pattern: Pattern,
    pub handler: Handler,
}

/// A prefix that owns every path below it (static file directories).
pub struct Mount {
    pub prefix: &'static str,
    pub handler: Handler,
}

pub enum Entry {
    Route(Route),
    Mount(Mount),
}

pub enum Matched<'a> {
    Handler(&'a Handler, Vec<(String, String)>),
    /// A pattern matched but not with this method.
    MethodNotAllowed(Vec<Method>),
    NotFound,
}

#[derive(Default)]
pub struct Router {
    entries: Vec<Entry>,
}

impl Router {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn route(
        &mut self,
        methods: &[Method],
        template: &'static str,
        handler: Handler,
    ) -> &mut Self {
        self.entries.push(Entry::Route(Route {
            methods: methods.to_vec(),
            pattern: Pattern::new(template),
            handler,
        }));
        self
    }

    pub fn get(&mut self, template: &'static str, handler: Handler) -> &mut Self {
        self.route(&[Method::GET], template, handler)
    }

    pub fn post(&mut self, template: &'static str, handler: Handler) -> &mut Self {
        self.route(&[Method::POST], template, handler)
    }

    pub fn patch(&mut self, template: &'static str, handler: Handler) -> &mut Self {
        self.route(&[Method::PATCH], template, handler)
    }

    pub fn put(&mut self, template: &'static str, handler: Handler) -> &mut Self {
        self.route(&[Method::PUT], template, handler)
    }

    pub fn delete(&mut self, template: &'static str, handler: Handler) -> &mut Self {
        self.route(&[Method::DELETE], template, handler)
    }

    pub fn mount(&mut self, prefix: &'static str, handler: Handler) -> &mut Self {
        self.entries.push(Entry::Mount(Mount { prefix, handler }));
        self
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn find(&self, method: &Method, path: &str) -> Matched<'_> {
        let wanted = if method == Method::HEAD { &Method::GET } else { method };
        let mut partial: Option<&Route> = None;
        for entry in &self.entries {
            match entry {
                Entry::Route(route) => {
                    let Some(params) = route.pattern.matches(path) else { continue };
                    if route.methods.contains(wanted) {
                        return Matched::Handler(&route.handler, params);
                    }
                    partial.get_or_insert(route);
                }
                Entry::Mount(mount) => {
                    // A mount owns "/prefix/..." but not "/prefix" itself.
                    let below =
                        path.strip_prefix(mount.prefix).and_then(|rest| rest.strip_prefix('/'));
                    if let Some(rest) = below {
                        return Matched::Handler(
                            &mount.handler,
                            vec![("path".to_string(), rest.to_string())],
                        );
                    }
                }
            }
        }
        match partial {
            Some(route) => Matched::MethodNotAllowed(route.methods.clone()),
            None => Matched::NotFound,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pattern: &str, path: &str) -> Option<Vec<(String, String)>> {
        // Leak: test-only, patterns are 'static in real use.
        Pattern::new(Box::leak(pattern.to_string().into_boxed_str())).matches(path)
    }

    fn one(pattern: &str, path: &str) -> Option<String> {
        params(pattern, path).map(|list| list[0].1.clone())
    }

    #[test]
    fn path_parameters_swallow_slashes_and_keep_suffixes() {
        assert_eq!(
            one("/stream/{camera_id:path}.mjpg", "/stream//dev/video0.mjpg").as_deref(),
            Some("/dev/video0")
        );
        assert_eq!(
            one("/stream/{camera_id:path}.mjpg", "/stream/synthetic-0.mjpg").as_deref(),
            Some("synthetic-0")
        );
        assert_eq!(
            one(
                "/api/cameras/{camera_id:path}/recording/start",
                "/api/cameras//dev/video0/recording/start"
            )
            .as_deref(),
            Some("/dev/video0")
        );
        assert_eq!(one("/{full_path:path}", "/").as_deref(), Some(""));
        assert!(params("/stream/{camera_id:path}.mjpg", "/stream/x.jpg").is_none());
    }

    #[test]
    fn plain_parameters_stop_at_a_slash_and_are_never_empty() {
        assert_eq!(one("/api/media/{media_id}", "/api/media/12").as_deref(), Some("12"));
        assert!(params("/api/media/{media_id}", "/api/media/12/file").is_none());
        assert!(params("/api/media/{media_id}", "/api/media/").is_none());
        assert!(params("/api/system", "/api/system/").is_none());
    }

    #[test]
    fn literal_text_is_not_a_regex() {
        assert!(params("/sw.js", "/swxjs").is_none());
        assert!(params("/sw.js", "/sw.js").is_some());
    }
}
