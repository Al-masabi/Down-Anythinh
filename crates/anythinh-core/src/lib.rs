//! Platform-independent download engine for Anythinh.
//!
//! The first milestone intentionally supports direct HTTP(S) file URLs. Website
//! extraction, Android UI/SAF integration, and media conversion are separate
//! milestones; this crate never pretends a page URL is a direct media URL.

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::{path::{Path, PathBuf}, sync::{Arc, atomic::{AtomicU64, Ordering}}};
use thiserror::Error;
use tokio::{fs::OpenOptions, io::AsyncWriteExt};
use url::Url;

pub mod extract;
pub mod hls;
pub mod playlist;
pub mod queue;
pub use playlist::{discover_playlist, parse_link_playlist, PlaylistError};
pub use extract::{discover_media, ExtractError, MediaCandidate};
pub use hls::{download_hls, HlsError};
pub use queue::{DownloadQueue, Preferences, QueueEntry, QueueError, TransferLimiter};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum JobState { Queued, Downloading, Completed, Failed }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadJob {
    pub url: String,
    pub filename: String,
    pub state: JobState,
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
}

impl DownloadJob {
    pub fn progress(&self) -> Option<f32> {
        self.total_bytes.filter(|n| *n > 0).map(|n| (self.received_bytes as f64 / n as f64).min(1.0) as f32)
    }
}

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("Only valid HTTP or HTTPS URLs are supported")]
    InvalidUrl,
    #[error("Server returned an invalid Content-Range for a resumed download")]
    InvalidRange,
    #[error("Request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("File operation failed: {0}")]
    Io(#[from] std::io::Error),
}

/// Resolve a safe, human-readable filename from a URL. Query parameters are never
/// treated as a path and path traversal components are removed.
pub fn filename_from_url(raw: &str) -> Result<String, DownloadError> {
    let parsed = Url::parse(raw).map_err(|_| DownloadError::InvalidUrl)?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(DownloadError::InvalidUrl);
    }
    let candidate = parsed.path_segments().and_then(|mut s| s.next_back()).unwrap_or("");
    Ok(sanitize_filename(candidate))
}

fn sanitize_filename(candidate: &str) -> String {
    let cleaned: String = candidate.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' '))
        .collect();
    let cleaned = cleaned.trim_matches(&[' ', '.'][..]);
    if cleaned.is_empty() { "download.bin".into() } else { cleaned.chars().take(180).collect() }
}

fn filename_from_content_disposition(value: &str) -> Option<String> {
    let params: Vec<&str> = value.split(';').skip(1).map(str::trim).collect();
    // RFC 5987 extended filename has priority over the legacy quoted parameter.
    let extended = params.iter().find_map(|param| {
        let (key, value) = param.split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("filename*") { return None; }
        let value = value.trim().trim_matches('"');
        let encoded = value.strip_prefix("UTF-8''").or_else(|| value.strip_prefix("utf-8''"))?;
        let decoded = percent_encoding::percent_decode_str(encoded).decode_utf8().ok()?;
        Some(sanitize_filename(decoded.as_ref()))
    });
    extended.or_else(|| params.iter().find_map(|param| {
        let (key, value) = param.split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("filename") { return None; }
        Some(sanitize_filename(value.trim().trim_matches('"')))
    }))
}

/// Fetch a direct HTTP(S) resource to `destination`. Writes to a `.part` file first
/// so an interrupted transfer is not exposed as a completed download. `progress`
/// is updated atomically for UI polling from any thread.
pub async fn download_direct(
    raw_url: &str,
    destination: impl AsRef<Path>,
    progress: Arc<AtomicU64>,
) -> Result<DownloadJob, DownloadError> {
    let parsed = Url::parse(raw_url).map_err(|_| DownloadError::InvalidUrl)?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(DownloadError::InvalidUrl);
    }
    let destination = destination.as_ref().to_path_buf();
    let mut filename = destination.file_name().and_then(|s| s.to_str()).map(str::to_owned)
        .unwrap_or(filename_from_url(raw_url)?);
    let partial = partial_path(&destination);
    let client = reqwest::Client::builder()
        .user_agent(concat!("Anythinh/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()?;
    let existing = tokio::fs::metadata(&partial).await.map(|m| m.len()).unwrap_or(0);
    let mut request = client.get(parsed.clone());
    if existing > 0 { request = request.header(reqwest::header::RANGE, format!("bytes={existing}-")); }
    let mut response = request.send().await?;
    if existing > 0 && response.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        // The remote object may have changed since the partial file was created.
        // Discard the stale prefix and retry once without a Range request.
        let _ = tokio::fs::remove_file(&partial).await;
        response = client.get(parsed.clone()).send().await?;
    }
    let response = response.error_for_status()?;
    if let Some(disposition) = response.headers().get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .and_then(filename_from_content_disposition)
    {
        // The caller-selected destination path is authoritative; this name is
        // descriptive metadata only and is safe to expose in the queue/UI.
        filename = disposition;
    }
    let is_partial = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    if existing > 0 && is_partial {
        let valid_range = response.headers().get(reqwest::header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("bytes "))
            .and_then(|value| value.split_once('-'))
            .and_then(|(start, _)| start.parse::<u64>().ok()) == Some(existing);
        if !valid_range { return Err(DownloadError::InvalidRange); }
    }
    let resumed = existing > 0 && is_partial;
    // If the server ignores Range and returns 200, safely restart from byte zero.
    let offset = if resumed { existing } else { 0 };
    let total_bytes = response.content_length().map(|length| length.saturating_add(offset));
    let mut stream = response.bytes_stream();
    let mut file = OpenOptions::new().create(true).write(true).append(resumed).truncate(!resumed).open(&partial).await?;
    let mut received = offset;
    progress.store(received, Ordering::Relaxed);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        file.write_all(&chunk).await?;
        received = received.saturating_add(chunk.len() as u64);
        progress.store(received, Ordering::Relaxed);
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    tokio::fs::rename(&partial, &destination).await?;
    Ok(DownloadJob { url: raw_url.to_owned(), filename, state: JobState::Completed, received_bytes: received, total_bytes })
}

fn partial_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extracts_filename_without_query() {
        assert_eq!(filename_from_url("https://example.test/path/video.mp4?token=x").unwrap(), "video.mp4");
    }
    #[test]
    fn rejects_non_http_schemes() {
        assert!(matches!(filename_from_url("file:///etc/passwd"), Err(DownloadError::InvalidUrl)));
    }
    #[test]
    fn handles_url_without_filename() {
        assert_eq!(filename_from_url("https://example.test/").unwrap(), "download.bin");
    }
    #[test]
    fn prefers_safe_extended_content_disposition_filename() {
        assert_eq!(filename_from_content_disposition("attachment; filename=old.mp4; filename*=UTF-8''new%20clip.mp4").as_deref(), Some("new clip.mp4"));
    }
    #[test]
    fn strips_path_from_content_disposition_filename() {
        assert_eq!(filename_from_content_disposition("attachment; filename=../secret.mp4").as_deref(), Some("secret.mp4"));
    }
}
