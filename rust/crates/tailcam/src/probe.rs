//! Asking the server on this machine whether it is up.
//!
//! Used by `doctor`, by `start` and `restart` to report that the service
//! came up, and by the installers' startup gate.

use std::future::Future;
use std::time::{Duration, Instant};

/// Run a future to completion on a small runtime of its own. `None` if the
/// runtime cannot be created.
pub fn block_on<F: Future>(future: F) -> Option<F::Output> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
    Some(runtime.block_on(future))
}

/// A client for talking to this machine. It ignores proxy settings from the
/// environment (a loopback request handed to a web proxy is answered by the
/// proxy, not by TailCam) and follows no redirects. `step` bounds connecting
/// and each read.
pub fn loopback_client(step: Duration) -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(step)
        .read_timeout(step)
        .build()
        .ok()
}

/// The HTTP status `GET /api/system` gets on IPv4 loopback, or `None` when
/// nothing answered within `timeout`.
pub async fn system_status(port: u16, timeout: Duration) -> Option<u16> {
    let client = loopback_client(timeout)?;
    let url = format!("http://127.0.0.1:{port}/api/system");
    let response = client.get(url).timeout(timeout).send().await.ok()?;
    Some(response.status().as_u16())
}

/// Poll until the server answers (after `start` or `restart`).
pub fn wait_for_server(port: u16, timeout: Duration) -> bool {
    let poll = async {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if system_status(port, Duration::from_millis(1500)).await == Some(200) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        false
    };
    block_on(poll).unwrap_or(false)
}

/// A one-connection-at-a-time HTTP server answering every request with a
/// fixed response, for tests of the code that probes the local server.
#[cfg(test)]
pub mod testing {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// Serve `body` with `status` ("200 OK") on a free loopback port until
    /// the test process exits. Returns the port.
    pub fn serve(status: &'static str, body: String) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free loopback port");
        let port = listener.local_addr().expect("a bound address").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        port
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_of_the_local_server_is_reported() {
        let up = testing::serve("200 OK", "{}".to_string());
        let broken = testing::serve("503 Service Unavailable", "{}".to_string());
        let status = |port| block_on(system_status(port, Duration::from_secs(2))).flatten();
        assert_eq!(status(up), Some(200));
        assert_eq!(status(broken), Some(503));
        assert!(wait_for_server(up, Duration::from_secs(2)));
    }

    #[test]
    fn nothing_listening_is_none_and_the_wait_gives_up() {
        // Bind and drop to get a port nothing is listening on.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert_eq!(block_on(system_status(port, Duration::from_secs(1))).flatten(), None);
        let started = Instant::now();
        assert!(!wait_for_server(port, Duration::from_millis(600)));
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
