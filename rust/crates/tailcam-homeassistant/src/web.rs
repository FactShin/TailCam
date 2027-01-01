//! HTTP for the link, which runs on plain threads.
//!
//! The link has a thread of its own and is also called from blocking request
//! handlers; neither is on the async runtime. They borrow the server's
//! runtime for one request at a time, as the analysis code does.

use std::future::Future;
use std::time::Duration;

use tokio::runtime::Handle;

/// The errors of the link, each a sentence ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    /// A problem in plain words.
    Plain(String),
    /// Home Assistant did not answer, or is still starting.
    Unreachable(String),
    /// The approval is missing, was taken back, or is not enough.
    NeedsApproval(String),
    /// Home Assistant refused one websocket command.
    Command(String),
}

impl LinkError {
    pub fn plain(message: impl Into<String>) -> Self {
        Self::Plain(message.into())
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Plain(text)
            | Self::Unreachable(text)
            | Self::NeedsApproval(text)
            | Self::Command(text) => text,
        }
    }
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for LinkError {}

#[derive(Clone)]
pub struct Web {
    handle: Handle,
    /// Answers as they come: a redirect is an answer, not followed.
    pub direct: reqwest::Client,
    /// For asking "is this Home Assistant": a home behind https often
    /// redirects there from http.
    pub following: reqwest::Client,
}

impl Web {
    pub fn new(handle: Handle) -> Self {
        // Never through a proxy: one meant for the internet must not see the
        // home network.
        let builder =
            || reqwest::Client::builder().no_proxy().connect_timeout(Duration::from_secs(10));
        Self {
            handle,
            direct: builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
            following: builder().build().unwrap_or_default(),
        }
    }

    /// Run a request to completion from a plain thread. Never from async code.
    pub fn block<F: Future>(&self, future: F) -> F::Output {
        self.handle.block_on(future)
    }
}

/// Whether a failed request failed over the other end's certificate.
pub fn certificate_trouble(error: &reqwest::Error) -> bool {
    let mut source: Option<&dyn std::error::Error> = Some(error);
    while let Some(current) = source {
        let text = current.to_string().to_lowercase();
        if text.contains("certificate") || text.contains("unknownissuer") {
            return true;
        }
        source = current.source();
    }
    false
}
