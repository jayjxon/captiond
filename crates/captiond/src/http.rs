//! The axum HTTP surface.

use std::{convert::Infallible, sync::Arc};

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::Response,
    routing::get,
};
use bytes::Bytes;
use caption_core::CaptionOptions;
use futures::StreamExt;
use serde::Deserialize;
use tokio::sync::broadcast;

use crate::{
    channels::{Channel, ChannelInfo, ChannelRegistry},
    config::Config,
    error::ApiError,
    hls::{HlsProxy, master_playlist},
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
    Router::new()
        .route("/health", get(health))
        .route("/channels", get(channels))
        .route("/vtt/{file}", get(vtt))
        .route("/hls/{channel}/master.m3u8", get(master))
        .route("/hls/{channel}/subs.m3u8", get(subs_playlist))
        .route("/hls/{channel}/subs/{file}", get(subs_segment))
        .route("/hls/{channel}/video.m3u8", get(video_playlist))
        .route("/hls/{channel}/seg/{file}", get(video_segment))
        .with_state(state)
}

async fn health() -> &'static str {
    "ok\n"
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

async fn acquire_for(
    state: &AppState,
    channel: &str,
    query: &VttQuery,
) -> Result<Subscriber, ApiError> {
    let channel = resolve(state, channel).await?;
    let options = options_for(state, query)?;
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
) -> Result<Response, ApiError> {
    resolve(&state, &channel).await?;
    Ok(hls_response(master_playlist()))
}

async fn subs_playlist(
    State(state): State<AppState>,
    Path(channel): Path<String>,
) -> Result<Response, ApiError> {
    let subscriber = acquire_for(&state, &channel, &VttQuery::default()).await?;
    Ok(hls_response(subscriber.playlist()))
}

async fn subs_segment(
    State(state): State<AppState>,
    Path((channel, file)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let seq = file
        .strip_suffix(".vtt")
        .and_then(|seq| seq.parse::<u64>().ok())
        .ok_or_else(|| ApiError::BadRequest("expected subs/{seq}.vtt".into()))?;
    let subscriber = acquire_for(&state, &channel, &VttQuery::default()).await?;
    let segment = subscriber.segment(seq).ok_or_else(|| {
        ApiError::NotFound(format!("subtitle segment {seq} is no longer in the window"))
    })?;
    Ok(vtt_body(segment.to_webvtt()))
}

async fn video_playlist(
    State(state): State<AppState>,
    Path(channel): Path<String>,
) -> Result<Response, ApiError> {
    let channel = resolve(&state, &channel).await?;
    let playlist = state
        .hls
        .playlist(channel.id)
        .await
        .map_err(|error| ApiError::from_upstream(&error))?;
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
    let url = state
        .hls
        .segment_url(channel.id, seq)
        .await
        .map_err(|error| ApiError::from_upstream(&error))?
        .ok_or_else(|| {
            ApiError::NotFound(format!(
                "video segment {seq} is not in the current playlist"
            ))
        })?;
    let response = state
        .upstream
        .open_url(&url)
        .await
        .map_err(|error| ApiError::from_upstream(&error))?;
    let stream = response
        .bytes_stream()
        .map(|result| result.map_err(|_| std::io::Error::other("upstream segment stream failed")));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "video/mp2t")
        .body(Body::from_stream(stream))
        .map_err(|_| ApiError::Internal("could not build response".into()))
}

/// Used by the binary and tests to bind an ephemeral port.
pub async fn serve(listener: tokio::net::TcpListener, state: AppState) -> std::io::Result<()> {
    axum::serve(listener, router(state)).await
}
