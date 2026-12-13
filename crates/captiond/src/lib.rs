//! `captiond`: a sidecar that turns embedded CEA-608/708 captions from a live
//! IPTV channel into WebVTT and HLS subtitle renditions.
//!
//! The crate is split into small pieces so the pipeline is easy to follow:
//!
//! - [`config`]: environment-only configuration.
//! - [`channels`]: the Dispatcharr channel registry (cached, slug-addressable).
//! - [`upstream`]: the Dispatcharr Xtream/HLS client (credentials never logged).
//! - [`pts`]: MPEG-TS PTS tracking, used to anchor subtitle timestamps.
//! - [`segmenter`]: cuts the cue stream into HLS subtitle segments.
//! - [`session`]: one shared upstream connection per channel, many subscribers.
//! - [`hls`]: pass-through HLS proxy for the video rendition.
//! - [`playlist`]: the M3U channel list for Remux's `iptv-m3u` addon.
//! - [`http`]: the axum routes.

pub mod channels;
pub mod config;
pub mod error;
pub mod hls;
pub mod http;
pub mod playlist;
pub mod pts;
pub mod segmenter;
pub mod session;
pub mod slug;
pub mod upstream;

pub use config::{Config, UpstreamFormat};
pub use http::{AppState, router};

/// Locks a mutex, ignoring poisoning: a panic elsewhere must not take the
/// whole sidecar down.
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
