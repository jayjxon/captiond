//! The axum HTTP surface.

use std::{convert::Infallible, sync::Arc};

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use caption_core::CaptionOptions;
use serde::Deserialize;
use tokio::sync::broadcast;

use crate::{
    channels::{Channel, ChannelInfo, ChannelRegistry},
    config::Config,
    error::ApiError,
    hls::{self, HlsProxy, SegmentError, master_playlist},
    playlist,
    segmenter::cue_block,
    session::{SessionManager, Subscriber},
    upstream::UpstreamClient,
};

/// Shared state for every route.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub registry: Arc<ChannelRegistry>,
    pub sessions: Arc<SessionManager>,
    pub hls: Arc<HlsProxy>,
    pub upstream: UpstreamClient,
}

impl AppState {
    pub fn new(config: Config) -> Result<Self, reqwest::Error> {
        let config = Arc::new(config);
        let upstream = UpstreamClient::new(config.clone())?;
        let registry = Arc::new(ChannelRegistry::new(config.clone(), upstream.clone()));
        let sessions = Arc::new(SessionManager::new(
            config.clone(),
            registry.clone(),
            upstream.clone(),
        ));
        let hls = Arc::new(HlsProxy::new(config.clone(), upstream.clone()));
        Ok(Self {
            config,
            registry,
            sessions,
            hls,
            upstream,
        })
    }
}

/// Builds the router.
pub fn router(state: AppState) -> Router {
    let token_state = state.clone();
    Router::new()
        .route("/health", get(health))
        .route("/channels", get(channels))
        .route("/playlist.m3u", get(playlist))
        .route("/vtt/{file}", get(vtt).head(vtt_head))
        .route("/hls/{channel}/master.m3u8", get(master).head(channel_head))
        .route(
            "/hls/{channel}/subs.m3u8",
            get(subs_playlist).head(channel_head),
        )
        .route(
            "/hls/{channel}/subs/{file}",
            get(subs_segment).head(subs_segment_head),
        )
        .route(
            "/hls/{channel}/video.m3u8",
            get(video_playlist).head(channel_head),
        )
        .route(
            "/hls/{channel}/seg/{file}",
            get(video_segment).head(video_segment_head),
        )
        .with_state(state)
        .layer(middleware::from_fn_with_state(token_state, require_token))
}

/// Constant-time byte comparison for the shared token.
fn constant_time_eq(presented: &[u8], expected: &[u8]) -> bool {
    if presented.len() != expected.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in presented.iter().zip(expected) {
        difference |= a ^ b;
    }
    difference == 0
}

/// Requires `?token=` on `/vtt/`, `/hls/` and `/playlist.m3u` when
/// `CAPTIOND_TOKEN` is set.
async fn require_token(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let protected =
        path.starts_with("/vtt/") || path.starts_with("/hls/") || path == "/playlist.m3u";
    let expected = state.config.token.as_bytes();
    if !protected || expected.is_empty() {
        return next.run(request).await;
    }
    let presented = request.uri().query().and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "token")
            .map(|(_, value)| value.into_owned())
    });
    match presented {
        Some(token) if constant_time_eq(token.as_bytes(), expected) => next.run(request).await,
        _ => (StatusCode::UNAUTHORIZED, "missing or invalid token\n").into_response(),
    }
}

async fn health() -> &'static str {
    "ok\n"
}

/// M3U playlist of every channel, for Remux's `iptv-m3u` addon.
async fn playlist(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let entries = state
        .registry
        .playlist_entries()
        .await
        .map_err(|error| ApiError::from_upstream(&error))?;
    let body = playlist::render(
        &entries,
        &playlist::request_base(&headers),
        &state.config.token,
    );
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, playlist::CONTENT_TYPE)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .expect("valid response"))
}

async fn channels(State(state): State<AppState>) -> Result<Json<Vec<ChannelInfo>>, ApiError> {
    let channels = state
        .registry
        .list()
        .await
        .map_err(|error| ApiError::from_upstream(&error))?;
    Ok(Json(channels.iter().map(Channel::info).collect()))
}

fn hls_response(body: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .expect("valid response")
}

fn vtt_response(
    stream: impl futures::Stream<Item = Result<Bytes, Infallible>> + Send + 'static,
) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/vtt; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .expect("valid response")
}

fn vtt_body(body: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/vtt; charset=utf-8")
        .body(Body::from(body))
        .expect("valid response")
}

async fn resolve(state: &AppState, channel: &str) -> Result<Channel, ApiError> {
    state
        .registry
        .resolve(channel)
        .await
        .map_err(|error| ApiError::from_upstream(&error))?
        .ok_or_else(|| ApiError::NotFound("unknown channel".into()))
}

async fn acquire(
    state: &AppState,
    channel: &Channel,
    options: CaptionOptions,
) -> Result<Subscriber, ApiError> {
    state
        .sessions
        .acquire(channel, options)
        .await
        .map_err(|error| match error {
            crate::session::AcquireError::Limit => {
                ApiError::ServiceUnavailable("too many subscribers on this channel".into())
            }
            crate::session::AcquireError::Timeout => {
                ApiError::ServiceUnavailable("upstream did not answer in time".into())
            }
            crate::session::AcquireError::Upstream(crate::session::FailureKind::NotFound) => {
                ApiError::NotFound("channel not found upstream".into())
            }
            crate::session::AcquireError::Upstream(crate::session::FailureKind::StreamLimit) => {
                ApiError::ServiceUnavailable(
                    "upstream stream limit reached, try again shortly".into(),
                )
            }
            crate::session::AcquireError::Upstream(_) => {
                ApiError::BadGateway("upstream failure".into())
            }
        })
}

#[derive(Debug, Default, Deserialize)]
struct VttQuery {
    cc: Option<String>,
    service: Option<u8>,
}

fn options_for(state: &AppState, query: &VttQuery) -> Result<CaptionOptions, ApiError> {
    let mut options = CaptionOptions {
        enabled: true,
        channel_608: state.config.caption_608_channel,
        service_708: state.config.caption_708_service,
    };
    if let Some(cc) = &query.cc {
        options.channel_608 = cc
            .to_ascii_lowercase()
            .parse()
            .map_err(|_| ApiError::BadRequest("cc must be cc1, cc2, cc3 or cc4".into()))?;
    }
    if let Some(service) = query.service {
        if !(1..=63).contains(&service) {
            return Err(ApiError::BadRequest("service must be 1..=63".into()));
        }
        options.service_708 = service;
    }
    Ok(options)
}

/// Resolves a channel and validates the query, without touching the upstream.
async fn channel_and_options(
    state: &AppState,
    channel: &str,
    query: &VttQuery,
) -> Result<(Channel, CaptionOptions), ApiError> {
    let options = options_for(state, query)?;
    let channel = resolve(state, channel).await?;
    Ok((channel, options))
}

async fn acquire_for(
    state: &AppState,
    channel: &str,
    query: &VttQuery,
) -> Result<Subscriber, ApiError> {
    let (channel, options) = channel_and_options(state, channel, query).await?;
    acquire(state, &channel, options).await
}

async fn vtt(
    State(state): State<AppState>,
    Path(file): Path<String>,
    Query(query): Query<VttQuery>,
) -> Result<Response, ApiError> {
    let name = file.strip_suffix(".vtt").unwrap_or(&file);
    let subscriber = acquire_for(&state, name, &query).await?;
    Ok(vtt_response(vtt_stream(subscriber)))
}

/// HEAD on `/vtt/` only validates: no session, no upstream.
async fn vtt_head(
    State(state): State<AppState>,
    Path(file): Path<String>,
    Query(query): Query<VttQuery>,
) -> Result<StatusCode, ApiError> {
    let name = file.strip_suffix(".vtt").unwrap_or(&file);
    channel_and_options(&state, name, &query).await?;
    Ok(StatusCode::OK)
}

/// Live WebVTT: header, recent history, then cues as they are emitted.
fn vtt_stream(
    subscriber: Subscriber,
) -> impl futures::Stream<Item = Result<Bytes, Infallible>> + Send + 'static {
    async_stream::stream! {
        // Subscribe before snapshotting history so nothing is lost in between.
        let mut cues = subscriber.cues();
        let mut finished = subscriber.finished();
        yield Ok(Bytes::from_static(b"WEBVTT\n\n"));
        for cue in subscriber.history() {
            let block = cue_block(&cue);
            if !block.is_empty() {
                yield Ok(Bytes::from(block));
            }
        }
        // The session may have finished before this body started: watch
        // `changed()` alone would then wait forever.
        if *finished.borrow() {
            return;
        }
        loop {
            tokio::select! {
                changed = finished.changed() => {
                    if changed.is_err() || *finished.borrow() {
                        break;
                    }
                }
                result = cues.recv() => match result {
                    Ok(cue) => {
                        let block = cue_block(&cue);
                        if !block.is_empty() {
                            yield Ok(Bytes::from(block));
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(dropped)) => {
                        yield Ok(Bytes::from(format!("NOTE {dropped} captions dropped\n\n")));
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

async fn master(
    State(state): State<AppState>,
    Path(channel): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let channel = resolve(&state, &channel).await?;
    let base = playlist::request_base(&headers);
    let query = playlist::token_query(&state.config.token);
    Ok(hls_response(master_playlist(&base, channel.id, &query)))
}

/// HEAD for the channel-level HLS endpoints: resolve only, no upstream.
async fn channel_head(
    State(state): State<AppState>,
    Path(channel): Path<String>,
) -> Result<StatusCode, ApiError> {
    resolve(&state, &channel).await?;
    Ok(StatusCode::OK)
}

/// HEAD for subtitle segments: report what a GET would, without a body.
async fn subs_segment_head(
    State(state): State<AppState>,
    Path((channel, file)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let seq = file
        .strip_suffix(".vtt")
        .and_then(|seq| seq.parse::<u64>().ok())
        .ok_or_else(|| ApiError::BadRequest("expected subs/{seq}.vtt".into()))?;
    let channel = resolve(&state, &channel).await?;
    let options = CaptionOptions {
        enabled: true,
        channel_608: state.config.caption_608_channel,
        service_708: state.config.caption_708_service,
    };
    let subscriber = state
        .sessions
        .peek(&channel, options)
        .ok_or_else(|| ApiError::NotFound("no caption session for this channel".into()))?;
    subscriber
        .segment(seq)
        .map(|_| StatusCode::OK)
        .ok_or_else(|| {
            ApiError::NotFound(format!("subtitle segment {seq} is no longer in the window"))
        })
}

/// HEAD for video segments: validate the sequence against the cached
/// playlist, without fetching the segment itself.
async fn video_segment_head(
    State(state): State<AppState>,
    Path((channel, file)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let seq = file
        .strip_suffix(".ts")
        .and_then(|seq| seq.parse::<u64>().ok())
        .ok_or_else(|| ApiError::BadRequest("expected seg/{seq}.ts".into()))?;
    let channel = resolve(&state, &channel).await?;
    let url = state
        .hls
        .segment_url(channel.id, seq)
        .await
        .map_err(|error| ApiError::from_upstream(&error))?;
    url.map(|_| StatusCode::OK).ok_or_else(|| {
        ApiError::NotFound(format!(
            "video segment {seq} is not in the current playlist"
        ))
    })
}

async fn subs_playlist(
    State(state): State<AppState>,
    Path(channel): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let channel = resolve(&state, &channel).await?;
    let options = CaptionOptions {
        enabled: true,
        channel_608: state.config.caption_608_channel,
        service_708: state.config.caption_708_service,
    };
    // A player polling the subtitle rendition is a legitimate entry point, so
    // this ensures the caption session exists instead of waiting for a /vtt
    // viewer. Individual segment fetches still use `peek` (see `subs_segment`)
    // so a stale sequence number cannot mint a session. The video HLS proxy
    // and the caption session share Dispatcharr's upstream worker, so a video
    // client plus this session costs no extra provider slot.
    let subscriber = acquire(&state, &channel, options).await?;
    let base = playlist::request_base(&headers);
    let query = playlist::token_query(&state.config.token);
    let prefix = format!("{base}/hls/{}/", channel.id);
    let body = hls::absolutize_playlist(&subscriber.playlist(), &prefix, &query);
    Ok(hls_response(body))
}

async fn subs_segment(
    State(state): State<AppState>,
    Path((channel, file)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let seq = file
        .strip_suffix(".vtt")
        .and_then(|seq| seq.parse::<u64>().ok())
        .ok_or_else(|| ApiError::BadRequest("expected subs/{seq}.vtt".into()))?;
    let channel = resolve(&state, &channel).await?;
    let options = CaptionOptions {
        enabled: true,
        channel_608: state.config.caption_608_channel,
        service_708: state.config.caption_708_service,
    };
    let subscriber = state
        .sessions
        .peek(&channel, options)
        .ok_or_else(|| ApiError::NotFound("no caption session for this channel".into()))?;
    let segment = subscriber.segment(seq).ok_or_else(|| {
        ApiError::NotFound(format!("subtitle segment {seq} is no longer in the window"))
    })?;
    Ok(vtt_body(segment.to_webvtt()))
}

async fn video_playlist(
    State(state): State<AppState>,
    Path(channel): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let channel = resolve(&state, &channel).await?;
    let playlist = state
        .hls
        .playlist(channel.id)
        .await
        .map_err(|error| ApiError::from_upstream(&error))?;
    let base = playlist::request_base(&headers);
    let query = playlist::token_query(&state.config.token);
    let prefix = format!("{base}/hls/{}/", channel.id);
    let playlist = hls::absolutize_playlist(&playlist, &prefix, &query);
    Ok(hls_response(playlist))
}

async fn video_segment(
    State(state): State<AppState>,
    Path((channel, file)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let seq = file
        .strip_suffix(".ts")
        .and_then(|seq| seq.parse::<u64>().ok())
        .ok_or_else(|| ApiError::BadRequest("expected seg/{seq}.ts".into()))?;
    let channel = resolve(&state, &channel).await?;
    match state.hls.segment(channel.id, seq).await {
        Ok(Some(bytes)) => Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "video/mp2t")
            .body(Body::from(bytes))
            .expect("valid response")),
        Ok(None) => Err(ApiError::NotFound(format!(
            "video segment {seq} is not in the current playlist"
        ))),
        Err(SegmentError::NotFound) => Err(ApiError::NotFound(
            "video segment not found upstream".into(),
        )),
        Err(SegmentError::Upstream) => {
            Err(ApiError::BadGateway("upstream segment fetch failed".into()))
        }
    }
}

/// Binds a listener and serves the router (used by the binary and tests).
pub async fn serve(listener: tokio::net::TcpListener, state: AppState) -> std::io::Result<()> {
    axum::serve(listener, router(state)).await
}
