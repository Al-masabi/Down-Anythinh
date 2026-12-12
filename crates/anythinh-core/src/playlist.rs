//! Small, dependency-light support for ordinary public M3U, PLS, and XSPF
//! link playlists. It intentionally does not interpret streaming HLS manifests.
use crate::{filename_from_url, MediaCandidate};
use thiserror::Error;
use url::Url;

const MAX_PLAYLIST_BYTES: usize = 2 * 1024 * 1024;
const MAX_ITEMS: usize = 500;

#[derive(Debug, Error)]
pub enum PlaylistError {
    #[error("Only valid HTTP or HTTPS playlist URLs are supported")]
    InvalidUrl,
    #[error("Playlist request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("Playlist response was not successful: {0}")]
    HttpStatus(reqwest::StatusCode),
    #[error("Playlist is larger than the 2 MiB safety limit")]
    TooLarge,
    #[error("Playlist has no recognizable downloadable entries")]
    Empty,
}

fn safe_join(base: &Url, value: &str) -> Option<String> {
    let value = value.trim().trim_matches('"').trim_matches('\'');
    if value.is_empty() || value.starts_with('#') || value.starts_with("javascript:") { return None; }
    let url = base.join(value).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

fn candidate(url: String, title: Option<String>) -> MediaCandidate {
    let title = title.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
        filename_from_url(&url).unwrap_or_else(|_| "media".into())
    });
    MediaCandidate { url, title }
}

/// Parse basic PLS and line-oriented M3U playlists; HLS manifests remain handled
/// by the HLS downloader and are deliberately not expanded into queue items here.
pub fn parse_link_playlist(text: &str, base: &Url) -> Vec<MediaCandidate> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("#ext-x-stream-inf") || lower.contains("#ext-x-targetduration") {
        return Vec::new();
    }
    let mut entries = Vec::new();
    if lower.contains("[playlist]") {
        let mut indexed: std::collections::BTreeMap<u32, (Option<String>, Option<String>)> = Default::default();
        for line in text.lines().map(str::trim) {
            let Some((key, value)) = line.split_once('=') else { continue };
            let key_lower = key.trim().to_ascii_lowercase();
            let (kind, number) = if let Some(n) = key_lower.strip_prefix("file") { (0, n) }
                else if let Some(n) = key_lower.strip_prefix("title") { (1, n) }
                else { continue };
            let Ok(number) = number.parse::<u32>() else { continue };
            let row = indexed.entry(number).or_default();
            if kind == 0 { row.0 = Some(value.trim().to_owned()); }
            else { row.1 = Some(value.trim().to_owned()); }
        }
        for (_, (url, title)) in indexed {
            if let Some(url) = url.and_then(|u| safe_join(base, &u)) {
                entries.push(candidate(url, title));
            }
        }
    } else if lower.contains("<playlist") || lower.contains("<tracklist") {
        let location = regex::Regex::new(r"(?is)<location[^>]*>\s*([^<]+)\s*</location>").unwrap();
        let title_re = regex::Regex::new(r"(?is)<track>.*?<title[^>]*>\s*([^<]+)\s*</title>.*?<location[^>]*>\s*([^<]+)\s*</location>.*?</track>").unwrap();
        for captures in title_re.captures_iter(text) {
            let (Some(title), Some(url)) = (captures.get(1), captures.get(2)) else { continue };
            if let Some(url) = safe_join(base, url.as_str()) { entries.push(candidate(url, Some(title.as_str().trim().to_owned()))); }
        }
        if entries.is_empty() {
            for captures in location.captures_iter(text) {
                if let Some(raw) = captures.get(1).and_then(|m| safe_join(base, m.as_str())) { entries.push(candidate(raw, None)); }
            }
        }
    } else {
        let mut title: Option<String> = None;
        for line in text.lines().map(str::trim) {
            if line.is_empty() { continue; }
            if let Some(value) = line.strip_prefix("#EXTINF:") {
                title = value.rsplit_once(',').map(|(_, name)| name.trim().to_owned());
                continue;
            }
            if line.starts_with('#') { continue; }
            if let Some(url) = safe_join(base, line) {
                entries.push(candidate(url, title.take()));
                if entries.len() >= MAX_ITEMS { break; }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    entries.retain(|entry| seen.insert(entry.url.clone()));
    entries.truncate(MAX_ITEMS);
    entries
}

/// Fetch a small public link playlist and resolve its relative entries.
pub async fn discover_playlist(raw_url: &str) -> Result<Vec<MediaCandidate>, PlaylistError> {
    let page = Url::parse(raw_url).map_err(|_| PlaylistError::InvalidUrl)?;
    if !matches!(page.scheme(), "http" | "https") || page.host_str().is_none() {
        return Err(PlaylistError::InvalidUrl);
    }
    let client = reqwest::Client::builder()
        .user_agent(concat!("Anythinh/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(30))
        .build()?;
    let mut response = client.get(page.clone()).send().await?;
    if !response.status().is_success() { return Err(PlaylistError::HttpStatus(response.status())); }
    if response.content_length().is_some_and(|n| n > MAX_PLAYLIST_BYTES as u64) { return Err(PlaylistError::TooLarge); }
    let final_url = response.url().clone();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > MAX_PLAYLIST_BYTES { return Err(PlaylistError::TooLarge); }
        bytes.extend_from_slice(&chunk);
    }
    let body = String::from_utf8_lossy(&bytes);
    let entries = parse_link_playlist(&body, &final_url);
    if entries.is_empty() { return Err(PlaylistError::Empty); }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_relative_m3u_items_and_skips_hls() {
        let base = Url::parse("https://example.test/lists/a.m3u").unwrap();
        let entries = parse_link_playlist("#EXTM3U\n#EXTINF:20,First clip\n../a.mp4\n../b.mp3", &base);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].title, "First clip");
        assert_eq!(entries[0].url, "https://example.test/a.mp4");
        assert!(parse_link_playlist("#EXTM3U\n#EXT-X-TARGETDURATION:10\na.ts", &base).is_empty());
    }
    #[test]
    fn parses_pls_entries_in_order() {
        let base = Url::parse("https://example.test/radio/playlist.pls").unwrap();
        let entries = parse_link_playlist("[playlist]\nFile2=two.mp3\nTitle2=Second\nFile1=one.mp3\nTitle1=First", &base);
        assert_eq!(entries.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(), vec!["First", "Second"]);
    }
}
