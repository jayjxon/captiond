//! Pass-through HLS proxy for the video rendition.
//!
//! Dispatcharr's HLS is a per-client session: its playlist redirects to a
//! tokenised proxy URL and the segments live under that token. The proxy
//! fetches the media playlist once per short TTL, rewrites segment URIs to
//! `/hls/{channel}/seg/{seq}.ts`, and streams segments on demand.
//!
//! Refreshes are single-flight per channel, and published segments (which are
//! immutable) go through a small bounded cache that also coalesces concurrent
//! requests for the same segment.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures::StreamExt;
use tokio::sync::{Mutex as AsyncMutex, OnceCell};
use url::Url;

use crate::{
    config::Config,
    lock,
    upstream::{UpstreamClient, UpstreamError, parse_media_playlist},
};

/// A media playlist older than this is refetched.
const PLAYLIST_TTL: Duration = Duration::from_secs(2);
/// Channels whose playlist is cached at once.
const MAX_CACHED_CHANNELS: usize = 128;
/// Segments kept in the shared cache (each is a few MiB at most).
const MAX_SEGMENT_ENTRIES: usize = 6;
/// Hard cap for one buffered segment.
const MAX_SEGMENT_BYTES: usize = 16 * 1024 * 1024;

struct CachedPlaylist {
    fetched: Instant,
    segments: HashMap<u64, String>,
    playlist: String,
}

/// Why a segment could not be fetched, in a form all waiters can share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentError {
    NotFound,
    Upstream,
}

impl From<&UpstreamError> for SegmentError {
    fn from(error: &UpstreamError) -> Self {
        match error {
            UpstreamError::NotFound => Self::NotFound,
            _ => Self::Upstream,
        }
    }
}

/// A segment fetch shared by every concurrent requester.
type SegmentCell = Arc<OnceCell<Result<Bytes, SegmentError>>>;

#[derive(Default)]
struct SegmentState {
    entries: HashMap<(u32, u64), SegmentCell>,
    order: VecDeque<(u32, u64)>,
}

/// Caches rewritten media playlists and segments per channel.
pub struct HlsProxy {
    config: Arc<Config>,
    upstream: UpstreamClient,
    cached: Mutex<HashMap<u32, CachedPlaylist>>,
    /// One async gate per channel, so concurrent misses fetch once.
    refreshing: Mutex<HashMap<u32, Weak<AsyncMutex<()>>>>,
    segments: Mutex<SegmentState>,
}

impl HlsProxy {
    pub fn new(config: Arc<Config>, upstream: UpstreamClient) -> Self {
        Self {
            config,
            upstream,
            cached: Mutex::new(HashMap::new()),
            refreshing: Mutex::new(HashMap::new()),
            segments: Mutex::new(SegmentState::default()),
        }
    }

    /// The proxied media playlist for a channel.
    pub async fn playlist(&self, channel_id: u32) -> Result<String, UpstreamError> {
        if let Some(playlist) = self.fresh_playlist(channel_id) {
            return Ok(playlist);
        }
        self.refresh(channel_id).await
    }

    /// The upstream URL for one segment sequence number.
    ///
    /// A missing sequence number with a fresh playlist is not a reason to hit
    /// the upstream again: the player is behind the window or retrying.
    pub async fn segment_url(
        &self,
        channel_id: u32,
        seq: u64,
    ) -> Result<Option<String>, UpstreamError> {
        {
            let cached = lock(&self.cached);
            if let Some(entry) = cached
                .get(&channel_id)
                .filter(|entry| entry.fetched.elapsed() < PLAYLIST_TTL)
            {
                return Ok(entry.segments.get(&seq).cloned());
            }
        }
        self.refresh(channel_id).await?;
        let cached = lock(&self.cached);
        Ok(cached
            .get(&channel_id)
            .and_then(|entry| entry.segments.get(&seq).cloned()))
    }

    /// Fetches (or reuses) one immutable video segment.
    pub async fn segment(&self, channel_id: u32, seq: u64) -> Result<Option<Bytes>, SegmentError> {
        let Some(url) = self
            .segment_url(channel_id, seq)
            .await
            .map_err(|_| SegmentError::Upstream)?
        else {
            return Ok(None);
        };
        let key = (channel_id, seq);
        let cell = {
            let mut state = lock(&self.segments);
            if let Some(cell) = state.entries.get(&key) {
                cell.clone()
            } else {
                while state.entries.len() >= MAX_SEGMENT_ENTRIES {
                    let Some(oldest) = state.order.pop_front() else {
                        break;
                    };
                    state.entries.remove(&oldest);
                }
                let cell = Arc::new(OnceCell::new());
                state.entries.insert(key, cell.clone());
                state.order.push_back(key);
                cell
            }
        };
        let result = cell
            .get_or_init(|| async {
                match self.fetch_segment(&url).await {
                    Ok(bytes) => Ok(bytes),
                    Err(error) => Err(SegmentError::from(&error)),
                }
            })
            .await;
        match result {
            Ok(bytes) => Ok(Some(bytes.clone())),
            Err(error) => {
                // Never remember a failure: the next request retries.
                let mut state = lock(&self.segments);
                if state
                    .entries
                    .get(&key)
                    .is_some_and(|entry| Arc::ptr_eq(entry, &cell))
                {
                    state.entries.remove(&key);
                    state.order.retain(|queued| *queued != key);
                }
                Err(*error)
            }
        }
    }

    fn fresh_playlist(&self, channel_id: u32) -> Option<String> {
        let cached = lock(&self.cached);
        let entry = cached.get(&channel_id)?;
        (entry.fetched.elapsed() < PLAYLIST_TTL).then(|| entry.playlist.clone())
    }

    fn gate(&self, channel_id: u32) -> Arc<AsyncMutex<()>> {
        let mut gates = lock(&self.refreshing);
        if let Some(gate) = gates.get(&channel_id).and_then(Weak::upgrade) {
            return gate;
        }
        gates.retain(|_, weak| weak.strong_count() > 0);
        let gate = Arc::new(AsyncMutex::new(()));
        gates.insert(channel_id, Arc::downgrade(&gate));
        gate
    }

    async fn refresh(&self, channel_id: u32) -> Result<String, UpstreamError> {
        let gate = self.gate(channel_id);
        let _guard = gate.lock().await;
        // Somebody may have refreshed while we waited for the gate.
        if let Some(playlist) = self.fresh_playlist(channel_id) {
            return Ok(playlist);
        }
        let (text, base) = self.upstream.fetch_hls_playlist_raw(channel_id).await?;
        let (playlist, segments) = rewrite_media_playlist(&text, &base)?;
        let mut cached = lock(&self.cached);
        if cached.len() >= MAX_CACHED_CHANNELS && !cached.contains_key(&channel_id) {
            // Evict one entry instead of wiping the cache (and stampeding).
            let oldest = cached
                .iter()
                .min_by_key(|(_, entry)| entry.fetched)
                .map(|(id, _)| *id);
            if let Some(oldest) = oldest {
                cached.remove(&oldest);
            }
        }
        cached.insert(
            channel_id,
            CachedPlaylist {
                fetched: Instant::now(),
                segments: segments.into_iter().collect(),
                playlist: playlist.clone(),
            },
        );
        Ok(playlist)
    }

    async fn fetch_segment(&self, url: &str) -> Result<Bytes, UpstreamError> {
        let response = self.upstream.open_url(url).await?;
        let read = async {
            let mut body = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| UpstreamError::Network("stream error"))?;
                if body.len() + chunk.len() > MAX_SEGMENT_BYTES {
                    return Err(UpstreamError::Invalid("segment too large".into()));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(Bytes::from(body))
        };
        tokio::time::timeout(Duration::from_secs(self.config.request_timeout_secs), read)
            .await
            .map_err(|_| UpstreamError::Network("timeout"))?
    }
}

impl std::fmt::Debug for HlsProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HlsProxy")
            .field(
                "dispatcharr_url",
                &self.config.redacted_url(&self.config.dispatcharr_url),
            )
            .finish_non_exhaustive()
    }
}

/// Rewrites a media playlist's segment URIs to `/hls/{channel}/seg/{seq}.ts`.
///
/// Returns the rewritten playlist and the `(seq, upstream URL)` pairs.
pub fn rewrite_media_playlist(
    text: &str,
    base: &Url,
) -> Result<(String, Vec<(u64, String)>), UpstreamError> {
    let parsed = parse_media_playlist(text, base)?;
    let urls: Vec<(u64, String)> = parsed
        .segments
        .iter()
        .map(|segment| (segment.seq, segment.url.clone()))
        .collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0u64;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            out.push_str(line);
            out.push('\n');
        } else {
            let seq = parsed.media_sequence + index;
            out.push_str(&format!("seg/{seq}.ts\n"));
            index += 1;
        }
    }
    Ok((out, urls))
}

/// The master playlist: one proxied video variant plus the subtitle rendition.
///
/// URIs are absolute (with `query`, the token when configured): a client that
/// resolves a relative reference against the playlist URI drops its query
/// string per RFC 3986 and would lose the token.
pub fn master_playlist(base: &str, channel_id: u32, query: &str) -> String {
    let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
    out.push_str(&format!(
        "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",DEFAULT=YES,\
         AUTOSELECT=YES,FORCED=NO,LANGUAGE=\"en\",URI=\"{base}/hls/{channel_id}/subs.m3u8{query}\"\n"
    ));
    out.push_str("#EXT-X-STREAM-INF:BANDWIDTH=5000000,SUBTITLES=\"subs\"\n");
    out.push_str(&format!("{base}/hls/{channel_id}/video.m3u8{query}\n"));
    out
}

/// Makes every relative URI line absolute under `prefix` and appends `query`
/// (the token) to it. Tag lines and already-absolute URIs are left alone.
pub fn absolutize_playlist(playlist: &str, prefix: &str, query: &str) -> String {
    let mut out = String::with_capacity(playlist.len() + 64);
    for line in playlist.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') || line.contains("://") {
            // Tags and already-absolute URIs are emitted as they are.
            out.push_str(line);
        } else {
            out.push_str(prefix);
            out.push_str(line);
            out.push_str(query);
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("http://tuner/proxy/hls/tok/index.m3u8").unwrap()
    }

    #[test]
    fn segment_uris_are_rewritten() {
        let text = "#EXTM3U\n\
                    #EXT-X-TARGETDURATION:4\n\
                    #EXT-X-MEDIA-SEQUENCE:7\n\
                    #EXTINF:4.000,\n\
                    7.ts\n\
                    #EXTINF:4.000,\n\
                    8.ts\n";
        let (rewritten, urls) = rewrite_media_playlist(text, &base()).unwrap();
        assert!(rewritten.contains("seg/7.ts\n"), "{rewritten}");
        assert!(rewritten.contains("seg/8.ts\n"), "{rewritten}");
        assert!(rewritten.contains("#EXT-X-MEDIA-SEQUENCE:7"));
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0].0, 7);
        assert_eq!(urls[0].1, "http://tuner/proxy/hls/tok/7.ts");
    }

    #[test]
    fn master_has_absolute_tokenized_renditions() {
        let master = master_playlist("https://captions.example", 12, "?token=s3cret");
        assert!(master.contains("TYPE=SUBTITLES"), "{master}");
        assert!(
            master.contains("URI=\"https://captions.example/hls/12/subs.m3u8?token=s3cret\""),
            "{master}"
        );
        assert!(
            master.contains("\nhttps://captions.example/hls/12/video.m3u8?token=s3cret\n"),
            "{master}"
        );
        // Without a token the query disappears entirely.
        let master = master_playlist("http://captiond:9192", 3, "");
        assert!(
            master.contains("URI=\"http://captiond:9192/hls/3/subs.m3u8\""),
            "{master}"
        );
        assert!(
            master.contains("http://captiond:9192/hls/3/video.m3u8"),
            "{master}"
        );
    }

    #[test]
    fn relative_uris_are_absolutized_with_the_query() {
        let playlist = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n#EXTINF:4.000,\nseg/7.ts\nseg/8.ts\n";
        let text = absolutize_playlist(playlist, "https://captions.example/hls/12/", "?token=t");
        assert_eq!(
            text,
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n#EXTINF:4.000,\n\
             https://captions.example/hls/12/seg/7.ts?token=t\n\
             https://captions.example/hls/12/seg/8.ts?token=t\n"
        );
        // No token: no query.
        let text = absolutize_playlist("seg/1.ts\n", "http://host/hls/1/", "");
        assert_eq!(text, "http://host/hls/1/seg/1.ts\n");
        // An already-absolute URI is not prefixed twice.
        let text = absolutize_playlist("https://cdn/1.ts\n", "http://host/", "?token=t");
        assert_eq!(text, "https://cdn/1.ts\n");
    }

    #[test]
    fn segment_errors_are_classified() {
        assert_eq!(
            SegmentError::from(&UpstreamError::NotFound),
            SegmentError::NotFound
        );
        assert_eq!(
            SegmentError::from(&UpstreamError::Status(500)),
            SegmentError::Upstream
        );
        assert_eq!(
            SegmentError::from(&UpstreamError::StreamLimit),
            SegmentError::Upstream
        );
    }
}
