//! Pass-through HLS proxy for the video rendition.
//!
//! Dispatcharr's HLS is a per-client session: its playlist redirects to a
//! tokenised proxy URL and the segments live under that token. The proxy
//! fetches the media playlist once per short TTL, rewrites segment URIs to
//! `/hls/{channel}/seg/{seq}.ts`, and streams segments on demand. Nothing is
//! cached beyond the current playlist window.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use url::Url;

use crate::{
    config::Config,
    upstream::{UpstreamClient, UpstreamError, parse_media_playlist},
};

/// A media playlist older than this is refetched.
const PLAYLIST_TTL: Duration = Duration::from_secs(2);
/// Channels whose playlist is cached at once.
const MAX_CACHED_CHANNELS: usize = 128;

struct CachedPlaylist {
    fetched: Instant,
    segments: HashMap<u64, String>,
    playlist: String,
}

/// Caches rewritten media playlists and segment URLs per channel.
pub struct HlsProxy {
    config: Arc<Config>,
    upstream: UpstreamClient,
    cached: Mutex<HashMap<u32, CachedPlaylist>>,
}

impl HlsProxy {
    pub fn new(config: Arc<Config>, upstream: UpstreamClient) -> Self {
        Self {
            config,
            upstream,
            cached: Mutex::new(HashMap::new()),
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
    pub async fn segment_url(
        &self,
        channel_id: u32,
        seq: u64,
    ) -> Result<Option<String>, UpstreamError> {
        if let Some(url) = self.lookup(channel_id, seq, false) {
            return Ok(Some(url));
        }
        self.refresh(channel_id).await?;
        Ok(self.lookup(channel_id, seq, true))
    }

    fn fresh_playlist(&self, channel_id: u32) -> Option<String> {
        let cached = self.cached.lock().expect("hls cache lock");
        let entry = cached.get(&channel_id)?;
        (entry.fetched.elapsed() < PLAYLIST_TTL).then(|| entry.playlist.clone())
    }

    fn lookup(&self, channel_id: u32, seq: u64, allow_stale: bool) -> Option<String> {
        let cached = self.cached.lock().expect("hls cache lock");
        let entry = cached.get(&channel_id)?;
        if !allow_stale && entry.fetched.elapsed() >= PLAYLIST_TTL {
            return None;
        }
        entry.segments.get(&seq).cloned()
    }

    async fn refresh(&self, channel_id: u32) -> Result<String, UpstreamError> {
        let (text, base) = self.upstream.fetch_hls_playlist_raw(channel_id).await?;
        let (playlist, segments) = rewrite_media_playlist(&text, &base)?;
        let mut cached = self.cached.lock().expect("hls cache lock");
        if cached.len() >= MAX_CACHED_CHANNELS && !cached.contains_key(&channel_id) {
            cached.clear();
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
pub fn master_playlist() -> String {
    let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
    out.push_str(
        "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",DEFAULT=YES,\
         AUTOSELECT=YES,FORCED=NO,LANGUAGE=\"en\",URI=\"subs.m3u8\"\n",
    );
    out.push_str("#EXT-X-STREAM-INF:BANDWIDTH=5000000,SUBTITLES=\"subs\"\n");
    out.push_str("video.m3u8\n");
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
    fn master_has_a_subtitle_rendition() {
        let master = master_playlist();
        assert!(master.contains("TYPE=SUBTITLES"));
        assert!(master.contains("URI=\"subs.m3u8\""));
        assert!(master.contains("video.m3u8"));
    }
}
