//! Conservative media discovery for ordinary HTML pages. This is not a site
//! extractor (it does not bypass authentication, DRM, or anti-bot systems).
use regex::Regex;
use thiserror::Error;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaCandidate {
    pub url: String,
    pub title: String,
}

#[derive(Debug, Error)]
pub enum ExtractError {
    #[error("Only valid HTTP or HTTPS page URLs are supported")]
    InvalidUrl,
    #[error("Page request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("Page response was not successful: {0}")]
    HttpStatus(reqwest::StatusCode),
    #[error("Page HTML is larger than the 8 MiB safety limit")]
    PageTooLarge,
}

fn parse_page_url(raw_url: &str) -> Result<Url, ExtractError> {
    let page = Url::parse(raw_url).map_err(|_| ExtractError::InvalidUrl)?;
    if !matches!(page.scheme(), "http" | "https") || page.host_str().is_none() {
        return Err(ExtractError::InvalidUrl);
    }
    Ok(page)
}

/// Discover explicit video/audio sources and common Open Graph media metadata.
/// Returns deduplicated absolute URLs, with relative links resolved against page URL.
pub async fn discover_media(raw_url: &str) -> Result<Vec<MediaCandidate>, ExtractError> {
    let page = parse_page_url(raw_url)?;
    let response = reqwest::Client::builder()
        .user_agent(concat!("Anythinh/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()?
        .get(page.clone())
        .send().await?;
    if !response.status().is_success() { return Err(ExtractError::HttpStatus(response.status())); }
    let final_page = response.url().clone();
    const MAX_HTML_BYTES: usize = 8 * 1024 * 1024;
    if response.content_length().is_some_and(|n| n > MAX_HTML_BYTES as u64) {
        return Err(ExtractError::PageTooLarge);
    }
    let mut body = Vec::new();
    let mut response = response;
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > MAX_HTML_BYTES {
            return Err(ExtractError::PageTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    let body = String::from_utf8_lossy(&body);
    Ok(candidates_from_html(&final_page, &body))
}

fn candidates_from_html(final_page: &Url, body: &str) -> Vec<MediaCandidate> {
    let media = Regex::new(r#"(?is)<(?:video|audio|source)\b[^>]*\bsrc\s*=\s*[\"']([^\"']+)[\"']|<(?:meta|link)\b[^>]*(?:property|name|rel)\s*=\s*[\"'](?:og:video(?::url)?|og:audio(?::url)?|twitter:player:stream|video_src)[\"'][^>]*(?:content|href)\s*=\s*[\"']([^\"']+)[\"']|<(?:meta|link)\b[^>]*(?:content|href)\s*=\s*[\"']([^\"']+)[\"'][^>]*(?:property|name|rel)\s*=\s*[\"'](?:og:video(?::url)?|og:audio(?::url)?|twitter:player:stream|video_src)[\"']|<a\b[^>]*\bhref\s*=\s*[\"']([^\"']+\.(?:mp4|m4v|webm|mov|mp3|m4a|aac|ogg|opus|m3u8)(?:\?[^\"']*)?)[\"']"#).expect("static media-discovery regex");
    let mut found = Vec::new();
    for captures in media.captures_iter(body) {
        let raw = (1..=4).find_map(|i| captures.get(i)).or_else(|| captures.get(5));
        let Some(raw) = raw else { continue };
        let raw = raw.as_str().trim();
        if raw.is_empty() || raw.starts_with("data:") { continue; }
        let Ok(absolute) = final_page.join(raw) else { continue };
        if !matches!(absolute.scheme(), "http" | "https") { continue; }
        let candidate = absolute.to_string();
        if !found.iter().any(|item: &MediaCandidate| item.url == candidate) {
            found.push(MediaCandidate { url: candidate, title: super::filename_from_url(absolute.as_str()).unwrap_or_else(|_| "media".into()) });
        }
        if found.len() >= 100 { break; }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_only_http_pages() {
        assert!(matches!(parse_page_url("file:///tmp/a"), Err(ExtractError::InvalidUrl)));
        assert!(parse_page_url("https://example.test/video").is_ok());
    }

    #[test]
    fn discovers_and_deduplicates_relative_video_urls() {
        let page = Url::parse("https://example.test/watch/1").unwrap();
        let candidates = candidates_from_html(&page,
            r#"<video><source src="../media/clip.mp4"></video><a href="../media/clip.mp4">download</a><meta property="og:video" content="https://cdn.example/stream.m3u8">"#);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].url, "https://example.test/media/clip.mp4");
        assert_eq!(candidates[1].url, "https://cdn.example/stream.m3u8");
    }
}
