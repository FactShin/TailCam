//! Model files that download themselves, checked against a pinned SHA-256.
//!
//! A model is never loaded unless it is byte for byte the file this build
//! names. A file already on disk is kept if it passes; anything else is
//! fetched again, from each source in turn, into a `.part` file that only
//! takes the real name once it has passed.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::http::Http;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

/// A file to have on disk: where to get it and how to know it is the one.
#[derive(Debug, Clone)]
pub struct PinnedFile {
    /// Sources for the same file, tried in order. Every one must pass the
    /// checksum.
    pub urls: Vec<String>,
    /// Lower-case hex SHA-256 of the file.
    pub sha256: String,
    /// What the dashboard calls the download.
    pub label: String,
}

/// What a download is doing, for whoever shows its progress.
pub enum Step {
    /// A source is about to be tried.
    Starting,
    /// This much of the file has arrived, 0 to 100.
    Percent(f64),
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; 1 << 16];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

/// Stream one source to `part`; the SHA-256 of what was written.
async fn fetch(
    http: &Http,
    url: &str,
    part: &Path,
    progress: &(dyn Fn(Step) + Sync),
) -> Result<String, String> {
    let text = |error: reqwest::Error| error.to_string();
    let request = http.downloads.get(url).timeout(DOWNLOAD_TIMEOUT);
    let mut response = request.send().await.map_err(text)?.error_for_status().map_err(text)?;
    let total = response.content_length().unwrap_or(0);
    let mut file = fs::File::create(part).map_err(|error| error.to_string())?;
    let mut hasher = Sha256::new();
    let mut done = 0u64;
    while let Some(chunk) = response.chunk().await.map_err(text)? {
        file.write_all(&chunk).map_err(|error| error.to_string())?;
        hasher.update(&chunk);
        done += chunk.len() as u64;
        if total > 0 {
            progress(Step::Percent((1000.0 * done as f64 / total as f64).round() / 10.0));
        }
    }
    file.sync_all().map_err(|error| error.to_string())?;
    Ok(hex(&hasher.finalize()))
}

/// Have the file at `dest`: keep a verified copy, else fetch it. Blocking;
/// call from a plain thread.
pub fn ensure(
    http: &Http,
    wanted: &PinnedFile,
    dest: &Path,
    progress: &(dyn Fn(Step) + Sync),
) -> Result<(), String> {
    if dest.is_file() {
        if sha256_file(dest).is_ok_and(|sum| sum == wanted.sha256) {
            return Ok(());
        }
        // Left by an interrupted download, or not the file we pinned.
        tracing::info!("{} failed its checksum; downloading it again", dest.display());
        let _ = fs::remove_file(dest);
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let mut last_error = String::from("no download source");
    for url in &wanted.urls {
        progress(Step::Starting);
        let fetched = http.block(fetch(http, url, &part, progress)).and_then(|sum| {
            if sum != wanted.sha256 {
                return Err("the file does not match its published checksum".to_string());
            }
            fs::rename(&part, dest).map_err(|error| error.to_string())
        });
        match fetched {
            Ok(()) => return Ok(()),
            Err(error) => {
                tracing::info!(
                    "download of {} from {url} failed ({error}); trying next source",
                    wanted.label
                );
                let _ = fs::remove_file(&part);
                last_error = error;
            }
        }
    }
    Err(format!("could not download {}: {last_error}", wanted.label))
}
