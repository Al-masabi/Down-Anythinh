//! Minimal, defensive HLS VOD downloader. It handles ordinary master/media
//! playlists and initialization maps; it deliberately rejects live, byte-range,
//! and encrypted playlists instead of producing corrupted or incomplete files.
use crate::{DownloadError, DownloadJob, JobState};
use futures_util::StreamExt;
use std::{path::{Path, PathBuf}, sync::{atomic::{AtomicU64, Ordering}, Arc}};
use tokio::{fs::OpenOptions, io::AsyncWriteExt};
use url::Url;

const MAX_PLAYLIST_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum HlsError {
    #[error(transparent)] Download(#[from] DownloadError),
    #[error("Network request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("Invalid HLS playlist")]
    InvalidPlaylist,
    #[error("Only completed VOD playlists are supported")]
    LivePlaylist,
    #[error("Encrypted HLS streams are not supported")]
    Encrypted,
    #[error("HLS byte-range segments are not supported")]
    ByteRange,
    #[error("Playlist is too large")]
    PlaylistTooLarge,
    #[error("File operation failed: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Default)]
struct ParsedPlaylist {
    variants: Vec<(u64, String)>,
    segments: Vec<String>,
    map: Option<String>,
    ended: bool,
    encrypted: bool,
    byte_range: bool,
}

fn parse_playlist(text: &str) -> Result<ParsedPlaylist, HlsError> {
    let mut parsed = ParsedPlaylist::default();
    let mut pending_bandwidth: Option<u64> = None;
    let mut header = false;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if line == "#EXTM3U" { header = true; continue; }
        if let Some(value) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending_bandwidth = value.split(',').find_map(|field| {
                let (key, value) = field.trim().split_once('=')?;
                key.eq_ignore_ascii_case("BANDWIDTH").then(|| value.parse::<u64>().ok()).flatten()
            });
        } else if let Some(value) = line.strip_prefix("#EXT-X-MAP:") {
            parsed.map = attribute(value, "URI");
            if parsed.map.is_none() { return Err(HlsError::InvalidPlaylist); }
        } else if let Some(value) = line.strip_prefix("#EXT-X-KEY:") {
            let method = attribute(value, "METHOD").unwrap_or_default();
            if !method.eq_ignore_ascii_case("NONE") { parsed.encrypted = true; }
        } else if line.starts_with("#EXT-X-BYTERANGE:") {
            parsed.byte_range = true;
        } else if line == "#EXT-X-ENDLIST" {
            parsed.ended = true;
        } else if !line.starts_with('#') {
            if let Some(bandwidth) = pending_bandwidth.take() {
                parsed.variants.push((bandwidth, line.to_owned()));
            } else {
                parsed.segments.push(line.to_owned());
            }
        }
    }
    if !header { return Err(HlsError::InvalidPlaylist); }
    Ok(parsed)
}

fn attribute(input: &str, wanted: &str) -> Option<String> {
    input.split(',').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        if !key.trim().eq_ignore_ascii_case(wanted) { return None; }
        Some(value.trim().trim_matches('"').to_owned())
    })
}

async fn fetch_playlist(client: &reqwest::Client, url: &Url) -> Result<String, HlsError> {
    let response = client.get(url.clone()).send().await?.error_for_status()?;
    if response.content_length().is_some_and(|length| length > MAX_PLAYLIST_BYTES) {
        return Err(HlsError::PlaylistTooLarge);
    }
    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) as u64 > MAX_PLAYLIST_BYTES {
            return Err(HlsError::PlaylistTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| HlsError::InvalidPlaylist)
}

async fn resolve_media_playlist(client: &reqwest::Client, mut url: Url) -> Result<(Url, ParsedPlaylist), HlsError> {
    for _ in 0..4 {
        let text = fetch_playlist(client, &url).await?;
        let parsed = parse_playlist(&text)?;
        if parsed.encrypted { return Err(HlsError::Encrypted); }
        if parsed.byte_range { return Err(HlsError::ByteRange); }
        if parsed.variants.is_empty() { return Ok((url, parsed)); }
        let (_, next) = parsed.variants.iter().max_by_key(|(bandwidth, _)| bandwidth).ok_or(HlsError::InvalidPlaylist)?;
        url = url.join(next).map_err(|_| HlsError::InvalidPlaylist)?;
    }
    Err(HlsError::InvalidPlaylist)
}

/// Download an HLS VOD playlist, selecting the highest-bandwidth variant and
/// concatenating its media segments into the selected output file.
pub async fn download_hls(
    raw_url: &str,
    destination: impl AsRef<Path>,
    progress: Arc<AtomicU64>,
) -> Result<DownloadJob, HlsError> {
    let source = Url::parse(raw_url).map_err(|_| DownloadError::InvalidUrl)?;
    if !matches!(source.scheme(), "http" | "https") || source.host_str().is_none() {
        return Err(DownloadError::InvalidUrl.into());
    }
    let client = reqwest::Client::builder()
        .user_agent(concat!("Anythinh/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()?;
    let (media_url, playlist) = resolve_media_playlist(&client, source).await?;
    if !playlist.ended { return Err(HlsError::LivePlaylist); }
    if playlist.segments.is_empty() { return Err(HlsError::InvalidPlaylist); }

    let mut destination = destination.as_ref().to_path_buf();
    if playlist.map.is_some() { destination.set_extension("mp4"); }
    if tokio::fs::metadata(&destination).await.is_ok() {
        let parent = destination.parent().unwrap_or_else(|| Path::new("."));
        let stem = destination.file_stem().and_then(|name| name.to_str()).unwrap_or("video");
        let extension = destination.extension().and_then(|name| name.to_str()).unwrap_or("ts");
        for index in 1..=9999 {
            let candidate = parent.join(format!("{stem} ({index}).{extension}"));
            if tokio::fs::metadata(&candidate).await.is_err() { destination = candidate; break; }
        }
    }
    let mut partial_name = destination.as_os_str().to_os_string();
    partial_name.push(".part");
    let partial = PathBuf::from(partial_name);
    let mut file = OpenOptions::new().create(true).write(true).truncate(true).open(&partial).await?;
    let mut written = 0_u64;
    let mut resources = Vec::with_capacity(playlist.segments.len() + usize::from(playlist.map.is_some()));
    if let Some(map) = playlist.map { resources.push(media_url.join(&map).map_err(|_| HlsError::InvalidPlaylist)?); }
    for segment in playlist.segments { resources.push(media_url.join(&segment).map_err(|_| HlsError::InvalidPlaylist)?); }

    for resource in resources {
        let response = client.get(resource).send().await?.error_for_status()?;
        let mut body = response.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            file.write_all(&chunk).await?;
            written = written.saturating_add(chunk.len() as u64);
            progress.store(written, Ordering::Relaxed);
        }
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    tokio::fs::rename(&partial, &destination).await?;
    let filename = destination.file_name().and_then(|name| name.to_str()).unwrap_or("video.ts").to_owned();
    Ok(DownloadJob { url: raw_url.to_owned(), filename, state: JobState::Completed, received_bytes: written, total_bytes: None })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_vod_segments_and_map() {
        let parsed = parse_playlist("#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:3,\na.m4s\n#EXT-X-ENDLIST\n").unwrap();
        assert_eq!(parsed.map.as_deref(), Some("init.mp4"));
        assert_eq!(parsed.segments, ["a.m4s"]);
        assert!(parsed.ended);
    }
    #[test]
    fn selects_highest_bandwidth_variant() {
        let parsed = parse_playlist("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100000\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=900000\nhigh.m3u8\n").unwrap();
        assert_eq!(parsed.variants.iter().max_by_key(|(rate, _)| rate).unwrap().1, "high.m3u8");
    }
    #[test]
    fn flags_encryption_and_byte_ranges() {
        assert!(parse_playlist("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=key\n#EXT-X-ENDLIST\n").unwrap().encrypted);
        assert!(parse_playlist("#EXTM3U\n#EXT-X-BYTERANGE:10@0\n#EXT-X-ENDLIST\n").unwrap().byte_range);
    }
}
