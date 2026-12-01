//! HTTP for code that runs on plain threads.
//!
//! Analysis runs on worker threads (a motion worker, a blocking request
//! handler, a provisioning thread), never on the async runtime. Those threads
//! borrow the server's runtime for the duration of one request instead of
//! each keeping a client thread of its own.

use std::future::Future;
use std::time::Duration;

use tokio::runtime::Handle;

#[derive(Clone)]
pub struct Http {
    handle: Handle,
    /// For API calls. Redirects are not followed: a peer or an Ollama server
    /// answers directly or not at all.
    pub api: reqwest::Client,
    /// For model downloads, which release hosts serve through redirects.
    pub downloads: reqwest::Client,
}

impl Http {
    pub fn new(handle: Handle) -> Self {
        let builder = || reqwest::Client::builder().connect_timeout(Duration::from_secs(10));
        let api = builder().redirect(reqwest::redirect::Policy::none()).build().unwrap_or_default();
        let downloads = builder().build().unwrap_or_default();
        Self { handle, api, downloads }
    }

    /// Run a request to completion from a plain thread.
    ///
    /// Must not be called from async code; every caller in this crate is
    /// documented as blocking.
    pub fn block<F: Future>(&self, future: F) -> F::Output {
        self.handle.block_on(future)
    }
}
