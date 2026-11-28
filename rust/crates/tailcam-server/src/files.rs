//! Serving files from disk: recordings, snapshots, thumbnails, timelapses.
//!
//! Video players seek with `Range` requests, so those are honoured; the body
//! is streamed from the file rather than read into memory.

use std::io::SeekFrom;
use std::path::Path;
use std::time::UNIX_EPOCH;

use axum::body::Body;
use bytes::Bytes;
use http::header::{
    HeaderValue, ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, LAST_MODIFIED,
    RANGE,
};
use http::StatusCode;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::api::{ApiError, HandlerResult, Req, Response};

const CHUNK: usize = 64 * 1024;

/// A `Range` header that names bytes the file does not have.
#[derive(Debug, PartialEq, Eq)]
pub struct Unsatisfiable;

/// The byte range a `Range` header asks for, as an inclusive pair.
/// `Ok(None)` when there is no usable single range (serve the whole file).
pub fn parse_range(header: &str, length: u64) -> Result<Option<(u64, u64)>, Unsatisfiable> {
    let Some(spec) = header.trim().strip_prefix("bytes=") else { return Ok(None) };
    if spec.contains(',') {
        return Ok(None); // several ranges: answer with the whole file
    }
    let Some((start, end)) = spec.trim().split_once('-') else { return Ok(None) };
    let (start, end) = (start.trim(), end.trim());
    let range = if start.is_empty() {
        // "-N": the last N bytes.
        let suffix: u64 = end.parse().map_err(|_| Unsatisfiable)?;
        if suffix == 0 {
            return Err(Unsatisfiable);
        }
        (length.saturating_sub(suffix), length.saturating_sub(1))
    } else {
        let first: u64 = start.parse().map_err(|_| Unsatisfiable)?;
        let last = if end.is_empty() {
            length.saturating_sub(1)
        } else {
            end.parse::<u64>().map_err(|_| Unsatisfiable)?
        };
        (first, last.min(length.saturating_sub(1)))
    };
    if length == 0 || range.0 >= length || range.0 > range.1 {
        return Err(Unsatisfiable);
    }
    Ok(Some(range))
}

fn content_type(path: &Path, forced: Option<&str>) -> String {
    match forced {
        Some(forced) => forced.to_string(),
        None => mime_guess::from_path(path)
            .first()
            .map_or_else(|| "text/plain".to_string(), |mime| mime.to_string()),
    }
}

fn header(response: &mut Response, name: http::HeaderName, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        response.headers_mut().insert(name, value);
    }
}

/// Serve a file. `missing` is the 404 detail when it is not there.
pub async fn serve(
    req: &Req,
    path: &Path,
    forced_type: Option<&str>,
    missing: &str,
) -> HandlerResult {
    let not_found = || ApiError::not_found(missing);
    let mut file = tokio::fs::File::open(path).await.map_err(|_| not_found())?;
    let meta = file.metadata().await.map_err(|_| not_found())?;
    if !meta.is_file() {
        return Err(not_found());
    }
    let length = meta.len();
    let modified = meta.modified().ok();
    let range = match req.headers.get(RANGE).and_then(|value| value.to_str().ok()) {
        Some(value) => match parse_range(value, length) {
            Ok(range) => range,
            Err(Unsatisfiable) => {
                let mut response =
                    ApiError::new(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable")
                        .into_response();
                header(&mut response, CONTENT_RANGE, &format!("bytes */{length}"));
                return Ok(response);
            }
        },
        None => None,
    };
    let (start, end) = range.unwrap_or((0, length.saturating_sub(1)));
    let count = if length == 0 { 0 } else { end - start + 1 };
    if start > 0 {
        file.seek(SeekFrom::Start(start)).await.map_err(ApiError::internal)?;
    }
    let body = futures_util::stream::unfold((file, count), |(mut file, remaining)| async move {
        if remaining == 0 {
            return None;
        }
        let mut buffer = vec![0u8; CHUNK.min(remaining as usize)];
        match file.read(&mut buffer).await {
            Ok(0) => None,
            Ok(read) => {
                buffer.truncate(read);
                Some((Ok(Bytes::from(buffer)), (file, remaining - read as u64)))
            }
            Err(error) => Some((Err(error), (file, 0))),
        }
    });
    let mut response = Response::new(Body::from_stream(body));
    *response.status_mut() =
        if range.is_some() { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK };
    header(&mut response, CONTENT_TYPE, &content_type(path, forced_type));
    header(&mut response, CONTENT_LENGTH, &count.to_string());
    header(&mut response, ACCEPT_RANGES, "bytes");
    if range.is_some() {
        header(&mut response, CONTENT_RANGE, &format!("bytes {start}-{end}/{length}"));
    }
    if let Some(seconds) =
        modified.and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs())
    {
        header(&mut response, ETAG, &format!("\"{seconds:x}-{length:x}\""));
        if let Some(when) = modified {
            header(&mut response, LAST_MODIFIED, &httpdate::fmt_http_date(when));
        }
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-15", 100), Ok(Some((0, 15))));
        assert_eq!(parse_range("bytes=90-", 100), Ok(Some((90, 99))));
        assert_eq!(parse_range("bytes=-10", 100), Ok(Some((90, 99))));
        assert_eq!(parse_range("bytes=-500", 100), Ok(Some((0, 99))));
        // The end is clamped to the file.
        assert_eq!(parse_range("bytes=50-5000", 100), Ok(Some((50, 99))));
        // Not a byte range, or several: the whole file.
        assert_eq!(parse_range("items=0-5", 100), Ok(None));
        assert_eq!(parse_range("bytes=0-1,5-6", 100), Ok(None));
        // Unsatisfiable.
        assert_eq!(parse_range("bytes=100-", 100), Err(Unsatisfiable));
        assert_eq!(parse_range("bytes=5-2", 100), Err(Unsatisfiable));
        assert_eq!(parse_range("bytes=-0", 100), Err(Unsatisfiable));
        assert_eq!(parse_range("bytes=a-b", 100), Err(Unsatisfiable));
        assert_eq!(parse_range("bytes=0-", 0), Err(Unsatisfiable));
    }

    #[test]
    fn content_types_follow_the_extension() {
        assert_eq!(content_type(Path::new("/m/clip.mp4"), None), "video/mp4");
        assert_eq!(content_type(Path::new("/m/shot.jpg"), None), "image/jpeg");
        assert_eq!(content_type(Path::new("/m/unknown.zzz"), None), "text/plain");
        assert_eq!(content_type(Path::new("/m/frame"), Some("image/jpeg")), "image/jpeg");
    }
}
