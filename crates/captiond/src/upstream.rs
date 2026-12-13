//! Dispatcharr upstream client.
//!
//! Two entry points cover everything the sidecar needs:
//!
//! - the Xtream API (`player_api.php`) for the channel list, and
//! - the live stream, either the plain MPEG-TS endpoint or the HLS playlist.
//!
//! Credentials live in the URL path, so this module never formats a full URL
//! into an error: [`UpstreamError`] carries a status code or a fixed
//! description only, and callers log [`Config::redacted_url`] when they must
//! show one.

use std::{collections::HashMap, sync::Arc, time::Duration};

use futures::StreamExt;
use reqwest::{Client, Response, StatusCode};
use url::Url;

use crate::config::Config;

/// Upper bound for a non-streaming response body (channel list, playlist).
const MAX_TEXT_BODY: usize = 8 * 1024 * 1024;
/// Upper bound for playlists; a live media playlist is a few KiB.
const MAX_PLAYLIST_SEGMENTS: usize = 200;

/// Anything that can go wrong talking to Dispatcharr.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum UpstreamError {
    #[error("upstream channel not found")]
    NotFound,
    #[error("upstream rejected the credentials")]
    Unauthorized,
    #[error("upstream stream limit reached")]
    StreamLimit,
    #[error("upstream returned HTTP {0}")]
    Status(u16),
    #[error("upstream network error: {0}")]
    Network(&'static str),
    #[error("upstream response was invalid: {0}")]
    Invalid(String),
}

/// Describes a reqwest error without its URL (which may hold credentials).
fn describe(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connection failed"
    } else if error.is_body() || error.is_decode() {
        "body error"
    } else if error.is_request() {
        "request failed"
    } else {
        "transport error"
    }
}

fn status_error(status: StatusCode) -> UpstreamError {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => UpstreamError::Unauthorized,
        StatusCode::NOT_FOUND => UpstreamError::NotFound,
        StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS => {
            UpstreamError::StreamLimit
        }
        other => UpstreamError::Status(other.as_u16()),
    }
}

/// One segment of an upstream HLS media playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct HlsSegment {
    /// Media sequence number on the upstream playlist.
    pub seq: u64,
    pub duration: f64,
    /// Absolute segment URL (may carry an upstream session token).
    pub url: String,
}

/// A parsed upstream HLS media playlist.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HlsPlaylist {
    pub media_sequence: u64,
    pub target_duration: u64,
    pub segments: Vec<HlsSegment>,
    pub end_list: bool,
}

impl HlsPlaylist {
    pub fn last_seq(&self) -> Option<u64> {
        self.segments.last().map(|segment| segment.seq)
    }
}

/// Parses a media playlist and resolves segment URIs against `base` (the URL
/// the playlist was finally served from, after redirects).
pub fn parse_media_playlist(text: &str, base: &Url) -> Result<HlsPlaylist, UpstreamError> {
    let mut playlist = HlsPlaylist::default();
    let mut pending_duration: Option<f64> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            playlist.media_sequence = value.trim().parse().unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            playlist.target_duration = value.trim().parse().unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("#EXTINF:") {
            pending_duration = Some(
                value
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .parse()
                    .unwrap_or(0.0),
            );
        } else if line == "#EXT-X-ENDLIST" {
            playlist.end_list = true;
        } else if line.starts_with("#EXT-X-STREAM-INF") {
            return Err(UpstreamError::Invalid(
                "got a master playlist, expected a media playlist".into(),
            ));
        } else if line.starts_with("#EXT-X-KEY") {
            if !line.contains("METHOD=NONE") {
                return Err(UpstreamError::Invalid(
                    "encrypted HLS is not supported".into(),
                ));
            }
        } else if line.starts_with("#EXT-X-MAP") {
            return Err(UpstreamError::Invalid("fMP4 HLS is not supported".into()));
        } else if line.starts_with("#EXT-X-BYTERANGE") {
            return Err(UpstreamError::Invalid(
                "byte-range HLS is not supported".into(),
            ));
        } else if !line.starts_with('#') {
            if playlist.segments.len() >= MAX_PLAYLIST_SEGMENTS {
                return Err(UpstreamError::Invalid(
                    "playlist has too many segments".into(),
                ));
            }
            let url = base
                .join(line)
                .map_err(|_| UpstreamError::Invalid("segment URI does not resolve".into()))?;
            if url.origin() != base.origin() {
                return Err(UpstreamError::Invalid(
                    "segment URI points at another origin".into(),
                ));
            }
            let index = playlist.segments.len() as u64;
            playlist.segments.push(HlsSegment {
                seq: playlist.media_sequence.saturating_add(index),
                duration: pending_duration.take().unwrap_or(0.0),
                url: url.to_string(),
            });
        }
    }
    Ok(playlist)
}

/// The HTTP client shared by the registry, sessions and the HLS proxy.
#[derive(Clone)]
pub struct UpstreamClient {
    client: Client,
    config: Arc<Config>,
}

impl UpstreamClient {
    pub fn new(config: Arc<Config>) -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .user_agent(concat!("captiond/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self { client, config })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(self.config.request_timeout_secs)
    }

    /// GET with a whole-request timeout, for small responses.
    async fn get_text_response(&self, url: &str) -> Result<Response, UpstreamError> {
        let response = self.send_headers(self.client.get(url)).await?;
        if !response.status().is_success() {
            return Err(status_error(response.status()));
        }
        Ok(response)
    }

    /// Reads a small response body, capped so a broken upstream cannot grow
    /// memory without bound.
    async fn read_capped(&self, response: Response) -> Result<Vec<u8>, UpstreamError> {
        let read = async {
            let mut body = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|error| UpstreamError::Network(describe(&error)))?;
                if body.len() + chunk.len() > MAX_TEXT_BODY {
                    return Err(UpstreamError::Invalid("response body too large".into()));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(body)
        };
        tokio::time::timeout(self.timeout(), read)
            .await
            .map_err(|_| UpstreamError::Network("timeout"))?
    }

    /// Fetches and parses the Xtream channel list.
    pub async fn fetch_live_streams(&self) -> Result<Vec<crate::channels::Channel>, UpstreamError> {
        let response = self
            .get_text_response(&self.config.api_url("get_live_streams"))
            .await?;
        let body = self.read_capped(response).await?;
        let values = serde_json::from_slice::<Vec<serde_json::Value>>(&body).map_err(|error| {
            UpstreamError::Invalid(format!("channel list is not valid JSON: {error}"))
        })?;
        let total = values.len();
        let mut channels = Vec::with_capacity(total);
        for value in values {
            match serde_json::from_value::<crate::channels::Channel>(value) {
                Ok(channel) => channels.push(channel),
                Err(error) => {
                    tracing::debug!(%error, "skipping malformed channel entry");
                }
            }
        }
        if channels.len() < total {
            tracing::debug!(
                skipped = total - channels.len(),
                "skipped malformed channel entries"
            );
        }
        Ok(channels)
    }

    /// Fetches the Xtream category list as id → name (for `group-title`).
    pub async fn fetch_live_categories(&self) -> Result<HashMap<i64, String>, UpstreamError> {
        let response = self
            .get_text_response(&self.config.api_url("get_live_categories"))
            .await?;
        let body = self.read_capped(response).await?;
        let values = serde_json::from_slice::<Vec<serde_json::Value>>(&body).map_err(|error| {
            UpstreamError::Invalid(format!("category list is not valid JSON: {error}"))
        })?;
        let mut categories = HashMap::new();
        for value in values {
            let id = value.get("category_id").and_then(|id| match id {
                serde_json::Value::Number(number) => number.as_i64(),
                serde_json::Value::String(text) => text.parse().ok(),
                _ => None,
            });
            let name = value
                .get("category_name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if let Some(id) = id
                && !name.is_empty()
            {
                categories.insert(id, name.to_string());
            }
        }
        Ok(categories)
    }

    /// Opens the live TS stream. No whole-request timeout: the body is live,
    /// only the header phase is bounded.
    pub async fn open_live_ts(&self, channel_id: u32) -> Result<Response, UpstreamError> {
        let response = self
            .send_headers(self.client.get(self.config.live_url(channel_id)))
            .await?;
        if !response.status().is_success() {
            return Err(status_error(response.status()));
        }
        Ok(response)
    }

    /// Sends a request and waits for the response headers, bounded by the
    /// configured timeout. The body (a live stream) is not time-limited here.
    async fn send_headers(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<Response, UpstreamError> {
        let response = tokio::time::timeout(self.timeout(), request.send())
            .await
            .map_err(|_| UpstreamError::Network("timeout"))?
            .map_err(|error| UpstreamError::Network(describe(&error)))?;
        Ok(response)
    }

    /// Fetches the live HLS media playlist text (following the 302 to the
    /// proxy session), with the final URL as its base.
    pub async fn fetch_hls_playlist_raw(
        &self,
        channel_id: u32,
    ) -> Result<(String, Url), UpstreamError> {
        let response = self
            .get_text_response(&self.config.hls_url(channel_id))
            .await?;
        let base = response.url().clone();
        let body = self.read_capped(response).await?;
        Ok((String::from_utf8_lossy(&body).into_owned(), base))
    }

    /// Fetches and parses the live HLS media playlist.
    pub async fn fetch_hls_playlist(&self, channel_id: u32) -> Result<HlsPlaylist, UpstreamError> {
        let (text, base) = self.fetch_hls_playlist_raw(channel_id).await?;
        parse_media_playlist(&text, &base)
    }

    /// Fetches one HLS segment (or any proxied URL) as a streaming response.
    /// Only the header phase is time-limited.
    pub async fn open_url(&self, url: &str) -> Result<Response, UpstreamError> {
        let response = self.send_headers(self.client.get(url)).await?;
        if !response.status().is_success() {
            return Err(status_error(response.status()));
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("http://tuner/proxy/hls/tok123/index.m3u8").unwrap()
    }

    #[test]
    fn parses_a_media_playlist() {
        let text = "#EXTM3U\n\
                    #EXT-X-VERSION:3\n\
                    #EXT-X-TARGETDURATION:4\n\
                    #EXT-X-MEDIA-SEQUENCE:17\n\
                    #EXTINF:4.000,\n\
                    17.ts\n\
                    #EXTINF:3.500,\n\
                    /absolute/18.ts\n\
                    #EXT-X-ENDLIST\n";
        let playlist = parse_media_playlist(text, &base()).unwrap();
        assert_eq!(playlist.media_sequence, 17);
        assert_eq!(playlist.target_duration, 4);
        assert!(playlist.end_list);
        assert_eq!(playlist.segments.len(), 2);
        assert_eq!(playlist.segments[0].seq, 17);
        assert_eq!(
            playlist.segments[0].url,
            "http://tuner/proxy/hls/tok123/17.ts"
        );
        assert_eq!(playlist.segments[1].seq, 18);
        assert_eq!(playlist.segments[1].url, "http://tuner/absolute/18.ts");
        assert_eq!(playlist.last_seq(), Some(18));
    }

    #[test]
    fn rejects_a_master_playlist() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nindex.m3u8\n";
        assert!(parse_media_playlist(text, &base()).is_err());
    }

    #[test]
    fn rejects_encrypted_fmp4_and_byte_range_playlists() {
        for text in [
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\n1.ts\n",
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n1.m4s\n",
            "#EXTM3U\n#EXT-X-BYTERANGE:1000@0\n#EXTINF:4,\n1.ts\n",
        ] {
            assert!(parse_media_playlist(text, &base()).is_err(), "{text}");
        }
        // An explicitly unencrypted playlist is fine.
        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:4,\n1.ts\n";
        assert!(parse_media_playlist(text, &base()).is_ok());
    }

    #[test]
    fn rejects_segments_from_another_origin() {
        let text = "#EXTM3U\n#EXTINF:4,\nhttp://evil.example/1.ts\n";
        assert!(parse_media_playlist(text, &base()).is_err());
        // Same origin with an absolute URL is fine.
        let text = "#EXTM3U\n#EXTINF:4,\nhttp://tuner/other/1.ts\n";
        assert!(parse_media_playlist(text, &base()).is_ok());
    }

    #[test]
    fn empty_playlist_is_fine() {
        let playlist = parse_media_playlist("#EXTM3U\n#EXT-X-TARGETDURATION:4\n", &base()).unwrap();
        assert!(playlist.segments.is_empty());
        assert_eq!(playlist.last_seq(), None);
    }

    #[test]
    fn upstream_errors_do_not_embed_urls() {
        let error = UpstreamError::Network("timeout");
        assert_eq!(error.to_string(), "upstream network error: timeout");
        let error = UpstreamError::Status(500);
        assert_eq!(error.to_string(), "upstream returned HTTP 500");
    }
}
