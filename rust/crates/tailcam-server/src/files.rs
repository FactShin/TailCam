//! Serving files from disk: recordings, snapshots, thumbnails, timelapses.
//!
//! One routine sends every file, a plain media file or a stored artifact:
//! `file_response` in `routes::storage_v1`, which answers as the Python
//! server's `FileResponse` does (validators, and `Range` in all its forms,
//! which video players seek with). What is decided here is the content type,
//! and the words of the 404 when the file is not there.

use std::path::Path;

use crate::api::{ApiError, HandlerResult, Req};
use crate::routes::storage_v1::file_response;

fn content_type(path: &Path, forced: Option<&str>) -> String {
    match forced {
        Some(forced) => forced.to_string(),
        None => mime_guess::from_path(path)
            .first()
            .map_or_else(|| "text/plain".to_string(), |mime| mime.to_string()),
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
    let meta = tokio::fs::metadata(path).await.map_err(|_| not_found())?;
    if !meta.is_file() {
        return Err(not_found());
    }
    file_response(path.to_path_buf(), &content_type(path, forced_type), Vec::new(), req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_types_follow_the_extension() {
        assert_eq!(content_type(Path::new("/m/clip.mp4"), None), "video/mp4");
        assert_eq!(content_type(Path::new("/m/shot.jpg"), None), "image/jpeg");
        assert_eq!(content_type(Path::new("/m/unknown.zzz"), None), "text/plain");
        assert_eq!(content_type(Path::new("/m/frame"), Some("image/jpeg")), "image/jpeg");
    }
}
