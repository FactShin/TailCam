//! How this node talks to a storage peer.
//!
//! The storage service is blocking code on worker threads, as it is in
//! Python, so the transport is a blocking call too. It is a trait so the
//! protocol logic can be exercised against another in-process service.
//!
//! The rules every request follows are the Python client's:
//!
//! * never through a proxy from the environment (peers are on the tailnet);
//! * never following a redirect (a peer must not be able to point a request
//!   made on its behalf at another host);
//! * never accepting a compressed answer (`Accept-Encoding: identity` is sent
//!   by callers, and they refuse anything else), so "at most N bytes" means
//!   N bytes on the wire and after decoding alike.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;

use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
        }
    }
}

/// One request to a peer.
#[derive(Debug, Clone)]
pub struct PeerRequest<'a> {
    pub method: Method,
    /// The peer's base URL plus the path, without a query string.
    pub url: String,
    pub query: Vec<(&'static str, String)>,
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<&'a [u8]>,
    /// How long the peer may make no progress before the request is given
    /// up: connecting and answering, taking the next part of an upload, or
    /// sending the next part of its answer. Not a limit on the whole
    /// exchange, which for a large chunk on a slow link has no fixed length.
    pub timeout: Duration,
}

impl<'a> PeerRequest<'a> {
    pub fn new(method: Method, url: String, timeout: Duration) -> Self {
        Self { method, url, query: Vec::new(), headers: Vec::new(), body: None, timeout }
    }

    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    pub fn query(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.query.push((name, value.into()));
        self
    }

    pub fn body(mut self, body: &'a [u8]) -> Self {
        self.body = Some(body);
        self
    }
}

/// The status line and headers of an answer.
#[derive(Debug, Clone, Default)]
pub struct PeerHead {
    pub status: u16,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
}

impl PeerHead {
    pub fn new(status: u16) -> Self {
        Self { status, headers: Vec::new() }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_ascii_lowercase(), value.to_string()));
        self
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    /// The content encoding, `identity` when the header is absent.
    pub fn content_encoding(&self) -> &str {
        self.header("content-encoding").unwrap_or("identity")
    }
}

pub trait PeerTransport: Send + Sync {
    /// Send `request`. `on_head` sees the status and headers before any of
    /// the body is read; an error from it ends the exchange there, body
    /// unread. `on_body` then receives the body in the pieces it arrives in.
    ///
    /// A failure to reach the peer or a stalled peer is [`Error::Http`];
    /// errors returned by the callbacks are passed through unchanged.
    fn send(
        &self,
        request: PeerRequest<'_>,
        on_head: &mut dyn FnMut(&PeerHead) -> Result<()>,
        on_body: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()>;

    /// Release connections. The transport may be used again afterwards.
    fn close(&self) {}
}

/// Read an answer's body into memory, refusing more than `limit` bytes.
/// `too_large` is the error for a body over the limit.
pub fn collect_body<'a>(
    body: &'a mut Vec<u8>,
    limit: usize,
    too_large: impl Fn() -> Error + 'a,
) -> impl FnMut(&[u8]) -> Result<()> + 'a {
    move |part: &[u8]| {
        if body.len() + part.len() > limit {
            return Err(too_large());
        }
        body.extend_from_slice(part);
        Ok(())
    }
}

/// Upload bodies are handed to the connection in pieces of this size, and
/// each piece taken counts as progress.
const UPLOAD_PIECE: usize = 16 * 1024;

struct Engine {
    /// `None` only while being dropped.
    runtime: Option<tokio::runtime::Runtime>,
    client: reqwest::Client,
}

/// The real transport: HTTP(S) over a small private I/O runtime.
///
/// The runtime is private so that blocking storage code never needs to know
/// whether, or which, async runtime the rest of the process runs. Callers
/// must not be async tasks themselves; storage work always runs on blocking
/// threads.
#[derive(Default)]
pub struct HttpTransport {
    /// Built on first use: a node that never talks to a storage peer never
    /// starts the runtime.
    engine: Mutex<Option<Arc<Engine>>>,
}

impl HttpTransport {
    pub fn new() -> Self {
        Self::default()
    }

    fn engine(&self) -> Result<Arc<Engine>> {
        let mut slot = self.engine.lock();
        if let Some(engine) = slot.as_ref() {
            return Ok(engine.clone());
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("storage-http")
            .enable_all()
            .build()?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|err| Error::Http(err.to_string()))?;
        let engine = Arc::new(Engine { runtime: Some(runtime), client });
        *slot = Some(engine.clone());
        Ok(engine)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Dropping a runtime waits for its threads, which is not allowed
        // inside an async context, and this may run in one when the
        // application shuts down. Let it wind down on its own instead.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

fn unreachable(err: reqwest::Error) -> Error {
    // The text can contain the peer's address: it goes to the debug log at
    // most, never into a response or a stored record.
    Error::Http(err.without_url().to_string())
}

impl PeerTransport for HttpTransport {
    fn send(
        &self,
        request: PeerRequest<'_>,
        on_head: &mut dyn FnMut(&PeerHead) -> Result<()>,
        on_body: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let engine = self.engine()?;
        let Some(runtime) = engine.runtime.as_ref() else {
            return Err(Error::Http("the transport is closed".to_string()));
        };
        let timeout = request.timeout;
        let method = match request.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Put => reqwest::Method::PUT,
        };
        let mut builder = engine.client.request(method, &request.url);
        if !request.query.is_empty() {
            builder = builder.query(&request.query);
        }
        for (name, value) in &request.headers {
            builder = builder.header(*name, value);
        }
        // When the peer last took part of the upload. A large chunk on a slow
        // link is not a stalled peer as long as it keeps taking bytes.
        let progress = Arc::new(Mutex::new(Instant::now()));
        if let Some(body) = request.body {
            let all = Bytes::copy_from_slice(body);
            let length = all.len();
            let taken = progress.clone();
            let pieces = (0..length).step_by(UPLOAD_PIECE).map(move |start| {
                *taken.lock() = Instant::now();
                Ok::<Bytes, std::io::Error>(all.slice(start..length.min(start + UPLOAD_PIECE)))
            });
            // The length is known; say so rather than chunking the upload.
            builder = builder
                .header(reqwest::header::CONTENT_LENGTH, length)
                .body(reqwest::Body::wrap_stream(futures_util::stream::iter(pieces)));
        }
        runtime.block_on(async {
            let pending = builder.send();
            tokio::pin!(pending);
            let mut response = loop {
                let deadline = tokio::time::Instant::from_std(*progress.lock() + timeout);
                tokio::select! {
                    result = &mut pending => break result.map_err(unreachable)?,
                    () = tokio::time::sleep_until(deadline) => {
                        if progress.lock().elapsed() >= timeout {
                            return Err(Error::Http("the peer stopped responding".to_string()));
                        }
                    }
                }
            };
            let head = PeerHead {
                status: response.status().as_u16(),
                headers: response
                    .headers()
                    .iter()
                    .map(|(name, value)| {
                        (
                            name.as_str().to_string(),
                            String::from_utf8_lossy(value.as_bytes()).into_owned(),
                        )
                    })
                    .collect(),
            };
            on_head(&head)?;
            loop {
                match tokio::time::timeout(timeout, response.chunk()).await {
                    Err(_) => return Err(Error::Http("the peer stopped sending".to_string())),
                    Ok(Err(err)) => return Err(unreachable(err)),
                    Ok(Ok(None)) => return Ok(()),
                    Ok(Ok(Some(part))) => on_body(&part)?,
                }
            }
        })
    }

    fn close(&self) {
        self.engine.lock().take();
    }
}

/// Whether `base` is an address a storage request may be sent to: plain
/// `http(s)://host[:port][/path]`, with no credentials, query or fragment.
/// A base with any of those is not a node address; it is something else that
/// found its way into the peer list.
pub fn is_peer_base(base: &str) -> bool {
    // The pieces `urllib.parse.urlsplit` would report.
    let Some((scheme, rest)) = base.split_once(':') else { return false };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return false;
    }
    let Some(rest) = rest.strip_prefix("//") else { return false };
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let authority = rest.split('/').next().unwrap_or("");
    let (credentials, host_port) = authority.rsplit_once('@').unwrap_or(("", authority));
    let (username, password) = credentials.split_once(':').unwrap_or((credentials, ""));
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        // Brackets hold an IPv6 literal and nothing else.
        match bracketed.split_once(']') {
            Some((host, _)) if host.starts_with('v') => host,
            Some((host, _))
                if host
                    .split('%')
                    .next()
                    .is_some_and(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok()) =>
            {
                host
            }
            _ => return false,
        }
    } else if host_port.contains(['[', ']']) {
        return false;
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    !host.is_empty()
        && username.is_empty()
        && password.is_empty()
        && query.is_empty()
        && fragment.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_bases_are_plain_node_addresses() {
        for good in [
            "http://owner.test",
            "https://cam.tail1234.ts.net:8443",
            "http://127.0.0.1:8088",
            "HTTP://Owner.test/prefix",
            "http://[::1]:8088",
            "http://@owner.test",
            "http://owner.test/?",
        ] {
            assert!(is_peer_base(good), "{good}");
        }
        for bad in [
            "",
            "owner.test",
            "file:///tmp/media",
            "ftp://owner.test",
            "http://user:password@owner.test",
            "http://user@owner.test",
            "http://owner.test?token=private",
            "http://owner.test/#frag",
            "http://",
            "http:///path",
            "http://[::1",
            "http:owner.test",
        ] {
            assert!(!is_peer_base(bad), "{bad}");
        }
    }

    #[test]
    fn a_collected_body_is_bounded() {
        let mut body = Vec::new();
        let mut collect = collect_body(&mut body, 4, || Error::value("too large"));
        collect(b"ab").unwrap();
        collect(b"cd").unwrap();
        assert!(collect(b"e").is_err());
        drop(collect);
        assert_eq!(body, b"abcd");
    }

    fn serve(answer: &'static [u8], delay: Duration) -> (String, std::thread::JoinHandle<Vec<u8>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
            let mut seen = Vec::new();
            let mut buffer = [0u8; 65536];
            // Read until the request (headers and any declared body) is in.
            loop {
                match socket.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => seen.extend_from_slice(&buffer[..read]),
                }
            }
            std::thread::sleep(delay);
            let _ = socket.write_all(answer);
            seen
        });
        (url, handle)
    }

    #[test]
    fn requests_carry_the_declared_length_and_headers() {
        let (url, server) =
            serve(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-Seen: yes\r\n\r\nok", Duration::ZERO);
        let transport = HttpTransport::new();
        let payload = vec![7u8; 40_000];
        let request =
            PeerRequest::new(Method::Put, format!("{url}/chunks"), Duration::from_secs(5))
                .query("offset", "12")
                .header("X-Chunk-SHA256", "abc")
                .body(&payload);
        let (mut status, mut seen_header, mut body) = (0, None, Vec::new());
        transport
            .send(
                request,
                &mut |head| {
                    status = head.status;
                    seen_header = head.header("x-seen").map(str::to_string);
                    Ok(())
                },
                &mut |part| {
                    body.extend_from_slice(part);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(
            (status, seen_header.as_deref(), body.as_slice()),
            (200, Some("yes"), &b"ok"[..])
        );
        let raw = server.join().unwrap();
        let text = String::from_utf8_lossy(&raw).to_lowercase();
        assert!(text.starts_with("put /chunks?offset=12 http/1.1\r\n"), "{}", &text[..60]);
        assert!(text.contains("content-length: 40000\r\n"));
        assert!(text.contains("x-chunk-sha256: abc\r\n"));
        assert!(!text.contains("transfer-encoding"));
        assert!(raw.ends_with(&payload));
        transport.close();
    }

    #[test]
    fn a_silent_peer_is_given_up_on_and_a_refusing_one_fails_at_once() {
        // The peer stays silent ten times longer than the request waits, so
        // a slow test machine cannot blur which of the two ended it.
        let (url, server) = serve(b"", Duration::from_millis(2000));
        let transport = HttpTransport::new();
        let started = Instant::now();
        let outcome = transport.send(
            PeerRequest::new(Method::Get, url, Duration::from_millis(200)),
            &mut |_| Ok(()),
            &mut |_| Ok(()),
        );
        assert!(matches!(outcome, Err(Error::Http(_))));
        assert!(started.elapsed() < Duration::from_millis(1800));
        server.join().unwrap();
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let outcome = transport.send(
            PeerRequest::new(Method::Get, format!("http://{closed}/"), Duration::from_secs(5)),
            &mut |_| Ok(()),
            &mut |_| Ok(()),
        );
        assert!(matches!(outcome, Err(Error::Http(_))));
    }

    #[test]
    fn an_error_from_the_head_callback_stops_before_the_body() {
        let (url, server) = serve(
            b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 3\r\n\r\nabc",
            Duration::ZERO,
        );
        let transport = HttpTransport::new();
        let mut body_parts = 0;
        let outcome = transport.send(
            PeerRequest::new(Method::Get, url, Duration::from_secs(5)),
            &mut |head| {
                assert_eq!(head.content_encoding(), "gzip");
                Err(Error::value("encoded"))
            },
            &mut |_| {
                body_parts += 1;
                Ok(())
            },
        );
        assert!(matches!(outcome, Err(Error::Value(_))));
        assert_eq!(body_parts, 0);
        server.join().unwrap();
    }
}
