//! End-to-end tests: a mock Dispatcharr server streams a synthetic MPEG-TS
//! with CEA-608/708 captions, and the real captiond router is exercised over
//! HTTP. No real network is involved.

use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use caption_core::cea608;
use captiond::{AppState, Config, UpstreamFormat, http::serve};
use futures::{Stream, StreamExt};
use tokio::net::TcpListener;

const USER: &str = "user";
const PASS: &str = "pass";

// ── Mock Dispatcharr ────────────────────────────────────────────────────────

#[derive(Default)]
struct Stats {
    live_requests: AtomicUsize,
    live_not_found: AtomicUsize,
    active_streams: AtomicUsize,
    hls_playlists: AtomicUsize,
    hls_segments: AtomicUsize,
}

struct ActiveGuard(Arc<Stats>);

impl ActiveGuard {
    fn new(stats: Arc<Stats>) -> Self {
        stats.active_streams.fetch_add(1, Ordering::SeqCst);
        Self(stats)
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active_streams.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct Mock {
    stats: Arc<Stats>,
    channels: Arc<Vec<(u32, &'static str)>>,
    fail_api: bool,
    fail_stream: Option<u32>,
    limit_stream: Option<u32>,
    use_708: bool,
    /// Simulates a playlist re-sync: `(old id, new id)`, applied after the
    /// first live request for the old id returns 404.
    resync: Option<(u32, u32)>,
    resynced: Arc<std::sync::atomic::AtomicBool>,
}

impl Default for Mock {
    fn default() -> Self {
        Self {
            stats: Arc::new(Stats::default()),
            channels: Arc::new(vec![(1, "BBC One HD"), (2, "ITV 1")]),
            fail_api: false,
            fail_stream: None,
            limit_stream: None,
            use_708: false,
            resync: None,
            resynced: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

impl Mock {
    /// The channel list as clients see it right now.
    fn visible_channels(&self) -> Vec<(u32, &'static str)> {
        self.channels
            .iter()
            .map(|(id, name)| {
                if let Some((old, new)) = self.resync
                    && *id == old
                    && self.resynced.load(Ordering::SeqCst)
                {
                    return (new, *name);
                }
                (*id, *name)
            })
            .collect()
    }
}

fn mock_router(mock: Mock) -> Router {
    Router::new()
        .route("/player_api.php", get(api))
        .route("/live/{user}/{pass}/{file}", get(live))
        .route("/proxy/hls/{token}/index.m3u8", get(hls_playlist))
        .route("/proxy/hls/{token}/{file}", get(hls_segment))
        .with_state(mock)
}

async fn api(State(mock): State<Mock>, Query(query): Query<HashMap<String, String>>) -> Response {
    if mock.fail_api {
        return (StatusCode::INTERNAL_SERVER_ERROR, "api down").into_response();
    }
    if query.get("username").map(String::as_str) != Some(USER)
        || query.get("password").map(String::as_str) != Some(PASS)
    {
        return (StatusCode::UNAUTHORIZED, "bad credentials").into_response();
    }
    if query.get("action").map(String::as_str) == Some("get_live_categories") {
        // String ids exercise the tolerant category parsing.
        return Json(vec![
            serde_json::json!({"category_id": "1", "category_name": "News"}),
            serde_json::json!({"category_id": 2, "category_name": "Sports"}),
        ])
        .into_response();
    }
    let channels: Vec<_> = mock
        .visible_channels()
        .iter()
        .map(|(id, name)| {
            serde_json::json!({
                "stream_id": id,
                "name": name,
                "num": id,
                "category_id": 1,
                "epg_channel_id": format!("epg{id}"),
                "stream_icon": format!("http://logo/{id}.png"),
            })
        })
        .collect();
    Json(channels).into_response()
}

async fn live(
    State(mock): State<Mock>,
    Path((user, pass, file)): Path<(String, String, String)>,
) -> Response {
    if user != USER || pass != PASS {
        return (StatusCode::UNAUTHORIZED, "bad credentials").into_response();
    }
    if let Some(id) = file
        .strip_suffix(".m3u8")
        .and_then(|id| id.parse::<u32>().ok())
    {
        if !mock
            .visible_channels()
            .iter()
            .any(|(channel, _)| *channel == id)
        {
            return (StatusCode::NOT_FOUND, "no such channel").into_response();
        }
        return (
            StatusCode::FOUND,
            [(header::LOCATION, format!("/proxy/hls/tok{id}/index.m3u8"))],
        )
            .into_response();
    }
    let Some(id) = file
        .strip_suffix(".ts")
        .and_then(|id| id.parse::<u32>().ok())
    else {
        return (StatusCode::NOT_FOUND, "no such stream").into_response();
    };
    if let Some((old, _new)) = mock.resync
        && id == old
        && !mock.resynced.load(Ordering::SeqCst)
    {
        mock.resynced.store(true, Ordering::SeqCst);
        mock.stats.live_not_found.fetch_add(1, Ordering::SeqCst);
        return (StatusCode::NOT_FOUND, "playlist re-synced").into_response();
    }
    if !mock
        .visible_channels()
        .iter()
        .any(|(channel, _)| *channel == id)
    {
        return (StatusCode::NOT_FOUND, "no such channel").into_response();
    }
    if mock.fail_stream == Some(id) {
        return (StatusCode::INTERNAL_SERVER_ERROR, "encoder down").into_response();
    }
    if mock.limit_stream == Some(id) {
        return (StatusCode::SERVICE_UNAVAILABLE, "stream limit").into_response();
    }
    mock.stats.live_requests.fetch_add(1, Ordering::SeqCst);
    let stream = ts_stream(mock.stats.clone(), mock.use_708);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "video/mp2t")
        .body(Body::from_stream(stream))
        .unwrap()
}

fn ts_stream(stats: Arc<Stats>, use_708: bool) -> impl Stream<Item = Result<Bytes, Infallible>> {
    async_stream::stream! {
        let _guard = ActiveGuard::new(stats);
        let mut second = 0u64;
        loop {
            yield Ok(Bytes::from(ts_second(second, use_708)));
            second += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn hls_playlist(State(mock): State<Mock>, Path(token): Path<String>) -> Response {
    mock.stats.hls_playlists.fetch_add(1, Ordering::SeqCst);
    let id = token.strip_prefix("tok").unwrap_or("0");
    let text = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n\
         #EXTINF:4.000,\n100.ts\n#EXTINF:4.000,\n101.ts\n# token {id}\n"
    );
    (
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        text,
    )
        .into_response()
}

async fn hls_segment(
    State(mock): State<Mock>,
    Path((_token, file)): Path<(String, String)>,
) -> Response {
    mock.stats.hls_segments.fetch_add(1, Ordering::SeqCst);
    let seq = file
        .strip_suffix(".ts")
        .and_then(|seq| seq.parse::<u64>().ok())
        .unwrap_or(100);
    let seconds = seq.saturating_sub(100) * 2;
    let mut bytes = ts_second(seconds, false);
    bytes.extend_from_slice(&ts_second(seconds + 1, false));
    ([(header::CONTENT_TYPE, "video/mp2t")], Bytes::from(bytes)).into_response()
}

// ── Synthetic MPEG-TS ──────────────────────────────────────────────────────

const PAT_PID: u16 = 0x0000;
const PMT_PID: u16 = 0x0100;
const VIDEO_PID: u16 = 0x0101;

fn ts_packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() <= 184);
    let mut packet = vec![0xFFu8; 188];
    packet[0] = 0x47;
    packet[1] = ((pusi as u8) << 6) | ((pid >> 8) as u8 & 0x1F);
    packet[2] = pid as u8;
    packet[3] = 0x10 | (cc & 0x0F);
    packet[4..4 + payload.len()].copy_from_slice(payload);
    packet
}

fn psi_payload(section: &[u8]) -> Vec<u8> {
    let mut payload = vec![0u8];
    payload.extend_from_slice(section);
    payload
}

fn pat_section() -> Vec<u8> {
    let mut section = vec![0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00];
    section.extend_from_slice(&1u16.to_be_bytes());
    section.extend_from_slice(&(0xE000 | PMT_PID).to_be_bytes());
    section.extend_from_slice(&[0, 0, 0, 0]);
    section
}

fn pmt_section() -> Vec<u8> {
    let mut body = vec![0xC1, 0x00, 0x00];
    body.extend_from_slice(&(0xE000 | VIDEO_PID).to_be_bytes());
    body.extend_from_slice(&0xF000u16.to_be_bytes());
    body.push(0x1B);
    body.extend_from_slice(&(0xE000 | VIDEO_PID).to_be_bytes());
    body.extend_from_slice(&0xF000u16.to_be_bytes());
    let mut section = vec![0x02, 0x00, 0x00];
    section.extend_from_slice(&1u16.to_be_bytes());
    section.extend_from_slice(&body);
    section.extend_from_slice(&[0, 0, 0, 0]);
    let section_length = section.len() - 3;
    section[1] = 0xB0 | ((section_length >> 8) as u8 & 0x0F);
    section[2] = section_length as u8;
    section
}

fn pes(stream_id: u8, pts: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0x00, 0x00, 0x01, stream_id];
    out.extend_from_slice(&((payload.len() + 8) as u16).to_be_bytes());
    out.push(0x84);
    out.push(0x80);
    out.push(5);
    out.push(0x21 | (((pts >> 29) as u8) & 0x0E));
    out.push((pts >> 22) as u8);
    out.push(0x01 | (((pts >> 14) as u8) & 0xFE));
    out.push((pts >> 7) as u8);
    out.push(0x01 | (((pts << 1) as u8) & 0xFE));
    out.extend_from_slice(payload);
    out
}

fn push_stream(out: &mut Vec<u8>, pid: u16, pes: &[u8], cc: &mut u8) {
    for (i, chunk) in pes.chunks(184).enumerate() {
        out.extend_from_slice(&ts_packet(pid, i == 0, *cc, chunk));
        *cc = (*cc + 1) & 0x0F;
    }
}

fn triplet(cc_type: u8, b1: u8, b2: u8) -> [u8; 3] {
    [0xFC | (cc_type & 0x03), b1, b2]
}

fn sei_nal(triplets: &[[u8; 3]]) -> Vec<u8> {
    let mut a53 = vec![
        0xB5,
        0x00,
        0x31,
        b'G',
        b'A',
        b'9',
        b'4',
        0x03,
        0x40 | triplets.len() as u8,
        0xFF,
    ];
    for triplet in triplets {
        a53.extend_from_slice(triplet);
    }
    a53.push(0xFF);
    let mut nal = vec![0x00, 0x00, 0x00, 0x01, 0x06, 0x04, a53.len() as u8];
    nal.extend_from_slice(&a53);
    nal.push(0x80);
    nal
}

fn caption_triplets(pairs: &[(u8, u8)]) -> Vec<[u8; 3]> {
    pairs
        .iter()
        .map(|&(b1, b2)| triplet(0, cea608::with_parity(b1), cea608::with_parity(b2)))
        .collect()
}

/// A DTVCC window for CEA-708 service 1 showing `text`.
fn sei_708_nal(text: &[u8]) -> Vec<u8> {
    let mut payload = vec![
        (1 << 5) | 9,
        0x98,
        0x23,
        0x00,
        0x00,
        0x00,
        0x0F,
        0x00,
        text[0],
        text[1],
    ];
    if payload.len() % 2 == 0 {
        payload.push(0);
    }
    let size_code = payload.len().div_ceil(2) as u8;
    let mut dtvcc = vec![size_code];
    dtvcc.extend_from_slice(&payload);
    let mut triplets = Vec::new();
    for (n, pair) in dtvcc.chunks(2).enumerate() {
        triplets.push(triplet(if n == 0 { 3 } else { 2 }, pair[0], pair[1]));
    }
    sei_nal(&triplets)
}

fn ts_second(second: u64, use_708: bool) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&ts_packet(PAT_PID, true, 0, &psi_payload(&pat_section())));
    out.extend_from_slice(&ts_packet(PMT_PID, true, 0, &psi_payload(&pmt_section())));
    let pts = 90_000 * (second + 1);
    let mut cc = 0u8;
    let nal = if use_708 {
        match second % 4 {
            0 => Some(sei_708_nal(b"HI")),
            2 => Some(sei_708_nal(b"BY")),
            _ => None,
        }
    } else if second.is_multiple_of(2) {
        Some(sei_nal(&caption_triplets(&[
            (0x14, 0x20),
            (0x14, 0x70),
            (b'H', b'I'),
            (0x14, 0x2F),
        ])))
    } else {
        Some(sei_nal(&caption_triplets(&[(0x14, 0x2C)])))
    };
    if let Some(nal) = nal {
        push_stream(&mut out, VIDEO_PID, &pes(0xE0, pts, &nal), &mut cc);
    }
    out
}

// ── Harness ────────────────────────────────────────────────────────────────

struct Harness {
    app: String,
    client: reqwest::Client,
    stats: Arc<Stats>,
}

fn test_config(upstream: &str) -> Config {
    Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        dispatcharr_url: upstream.to_string(),
        dispatcharr_user: USER.into(),
        dispatcharr_password: PASS.into(),
        upstream_format: UpstreamFormat::Ts,
        live_path_template: "/live/{user}/{pass}/{channel_id}.ts".into(),
        hls_path_template: None,
        channel_refresh_secs: 300,
        caption_608_channel: caption_core::Caption608Channel::Cc1,
        caption_708_service: 1,
        segment_secs: 1,
        hls_window: 10,
        vtt_max_cues: 512,
        max_channels: 10_000,
        linger_secs: 2,
        upstream_max_failures: 1,
        request_timeout_secs: 5,
        token: String::new(),
    }
}

async fn harness_with(mock: Mock, tweak: impl FnOnce(&mut Config)) -> Harness {
    let stats = mock.stats.clone();
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(mock_listener, mock_router(mock)).await.unwrap();
    });

    let mut config = test_config(&format!("http://{mock_addr}"));
    tweak(&mut config);
    let state = AppState::new(config).unwrap();
    let app_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    tokio::spawn(async move {
        serve(app_listener, state).await.unwrap();
    });
    Harness {
        app: format!("http://{app_addr}"),
        client: reqwest::Client::new(),
        stats,
    }
}

async fn harness() -> Harness {
    harness_with(Mock::default(), |_| {}).await
}

async fn read_until(response: reqwest::Response, needle: &str, timeout: Duration) -> String {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Err(_) => panic!("timed out waiting for body (got {} bytes)", body.len()),
            Ok(None) => panic!(
                "body ended early (got {} bytes: {:?})",
                body.len(),
                String::from_utf8_lossy(&body)
            ),
            Ok(Some(Err(error))) => panic!("body error: {error}"),
            Ok(Some(Ok(chunk))) => {
                body.extend_from_slice(&chunk);
                let text = String::from_utf8_lossy(&body).into_owned();
                if text.contains(needle) {
                    return text;
                }
            }
        }
    }
}

/// Sequence number of the first subtitle segment, from a relative or an
/// absolute URI line.
fn subtitle_seq(playlist: &str) -> u64 {
    playlist
        .lines()
        .find_map(|line| line.split("/subs/").nth(1))
        .and_then(|rest| rest.split(['.', '?']).next())
        .and_then(|seq| seq.parse().ok())
        .expect("segment in playlist")
}

fn media_sequence(playlist: &str) -> u64 {
    playlist
        .lines()
        .find_map(|line| line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
}

async fn wait_for_playlist(
    harness: &Harness,
    channel: &str,
    predicate: impl Fn(&str) -> bool,
) -> String {
    wait_for_playlist_with(harness, channel, "", predicate).await
}

async fn wait_for_playlist_with(
    harness: &Harness,
    channel: &str,
    query: &str,
    predicate: impl Fn(&str) -> bool,
) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let text = harness
            .client
            .get(format!("{}/hls/{channel}/subs.m3u8{query}", harness.app))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        if predicate(&text) {
            return text;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "subtitle playlist did not advance: {text}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn health_and_channel_list() {
    let harness = harness().await;
    let health = harness
        .client
        .get(format!("{}/health", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(health, "ok\n");

    let channels: serde_json::Value = serde_json::from_str(
        &harness
            .client
            .get(format!("{}/channels", harness.app))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(channels[0]["id"], 1);
    assert_eq!(channels[0]["name"], "BBC One HD");
    assert_eq!(channels[0]["slug"], "bbc-one-hd");
    assert_eq!(channels[1]["slug"], "itv-1");
}

#[tokio::test]
async fn playlist_lists_every_channel() {
    let harness = harness().await;
    let response = harness
        .client
        .get(format!("{}/playlist.m3u", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/vnd.apple.mpegurl"
    );
    let body = response.text().await.unwrap();
    let base = &harness.app;
    assert_eq!(
        body,
        format!(
            "#EXTM3U\n\
             #EXTINF:-1 tvg-id=\"epg1\" tvg-chno=\"1\" tvg-name=\"BBC One HD\" tvg-logo=\"http://logo/1.png\" group-title=\"News\",BBC One HD\n\
             {base}/hls/1/master.m3u8\n\
             #EXTINF:-1 tvg-id=\"epg2\" tvg-chno=\"2\" tvg-name=\"ITV 1\" tvg-logo=\"http://logo/2.png\" group-title=\"News\",ITV 1\n\
             {base}/hls/2/master.m3u8\n"
        )
    );
}

#[tokio::test]
async fn playlist_uses_the_forwarded_base_url() {
    let harness = harness().await;
    let url = format!("{}/playlist.m3u", harness.app);
    let forwarded = harness
        .client
        .get(&url)
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "captions.example.com")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        forwarded.contains("https://captions.example.com/hls/1/master.m3u8"),
        "{forwarded}"
    );
    // No forwarded headers: the request's own Host is the base.
    let direct = harness
        .client
        .get(&url)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        direct.contains(&format!("{}/hls/1/master.m3u8", harness.app)),
        "{direct}"
    );
}

#[tokio::test]
async fn playlist_honours_the_channel_cap() {
    let harness = harness_with(Mock::default(), |config| config.max_channels = 1).await;
    let body = harness
        .client
        .get(format!("{}/playlist.m3u", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body.matches("#EXTINF").count(), 1, "{body}");
    assert!(body.contains("/hls/1/master.m3u8"), "{body}");
}

#[tokio::test]
async fn playlist_appends_the_token_only_when_configured() {
    let harness = harness().await;
    let body = harness
        .client
        .get(format!("{}/playlist.m3u", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!body.contains("token="), "{body}");

    let harness = harness_with(Mock::default(), |config| {
        config.token = "s3cret".into();
    })
    .await;
    let body = harness
        .client
        .get(format!("{}/playlist.m3u?token=s3cret", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("/hls/1/master.m3u8?token=s3cret"), "{body}");
    assert!(body.contains("/hls/2/master.m3u8?token=s3cret"), "{body}");
}

#[tokio::test]
async fn playlist_of_an_empty_registry_is_valid() {
    let harness = harness_with(
        Mock {
            channels: Arc::new(Vec::new()),
            ..Mock::default()
        },
        |_| {},
    )
    .await;
    let response = harness
        .client
        .get(format!("{}/playlist.m3u", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "#EXTM3U\n");
}

#[tokio::test]
async fn vtt_by_slug_and_id_emits_cues() {
    let harness = harness().await;
    let by_slug = harness
        .client
        .get(format!("{}/vtt/bbc-one-hd.vtt", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(by_slug.status(), StatusCode::OK);
    let body = read_until(by_slug, "HI", Duration::from_secs(10)).await;
    assert!(body.starts_with("WEBVTT"), "{body}");
    assert!(body.contains("-->"), "{body}");

    let by_id = harness
        .client
        .get(format!("{}/vtt/1.vtt", harness.app))
        .send()
        .await
        .unwrap();
    let body = read_until(by_id, "HI", Duration::from_secs(10)).await;
    assert!(body.contains("HI"), "{body}");
}

#[tokio::test]
async fn vtt_serves_708_captions() {
    let harness = harness_with(
        Mock {
            use_708: true,
            ..Mock::default()
        },
        |_| {},
    )
    .await;
    let response = harness
        .client
        .get(format!("{}/vtt/1.vtt?service=1", harness.app))
        .send()
        .await
        .unwrap();
    let body = read_until(response, "HI", Duration::from_secs(10)).await;
    assert!(body.contains("HI"), "{body}");
}

#[tokio::test]
async fn hls_subtitle_playlist_advances_and_segments_have_timestamp_maps() {
    let harness = harness().await;
    // The subtitle rendition only exists while a caption session runs.
    let vtt = harness
        .client
        .get(format!("{}/vtt/1.vtt", harness.app))
        .send()
        .await
        .unwrap();
    let _ = read_until(vtt, "HI", Duration::from_secs(10)).await;

    let first = wait_for_playlist(&harness, "1", |playlist| playlist.contains("#EXTINF")).await;
    let first_seq = subtitle_seq(&first);

    let segment = harness
        .client
        .get(format!("{}/hls/1/subs/{first_seq}.vtt", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(segment.starts_with("WEBVTT"), "{segment}");
    assert!(segment.contains("X-TIMESTAMP-MAP=MPEGTS:"), "{segment}");

    let first_media_sequence = media_sequence(&first);
    let later = wait_for_playlist(&harness, "1", |playlist| {
        media_sequence(playlist) > first_media_sequence
    })
    .await;
    assert!(media_sequence(&later) > first_media_sequence);
}

/// The whole chain without HTTP: TS bytes -> caption-core events -> subtitle
/// segments -> WebVTT. A caption that is displayed but never erased still
/// reaches the segment while it is on screen, instead of waiting for an erase
/// that may never come.
#[test]
fn displayed_caption_reaches_webvtt_before_it_is_erased() {
    use caption_core::{CaptionExtractor, CaptionOptions};
    use captiond::segmenter::Segmenter;

    let mut stream = Vec::new();
    stream.extend_from_slice(&ts_packet(PAT_PID, true, 0, &psi_payload(&pat_section())));
    stream.extend_from_slice(&ts_packet(PMT_PID, true, 0, &psi_payload(&pmt_section())));
    let mut cc = 0u8;
    // 0s: RCL, PAC, "HI", EOC: the caption is displayed.
    push_stream(
        &mut stream,
        VIDEO_PID,
        &pes(
            0xE0,
            90_000,
            &sei_nal(&caption_triplets(&[
                (0x14, 0x20),
                (0x14, 0x70),
                (b'H', b'I'),
                (0x14, 0x2F),
            ])),
        ),
        &mut cc,
    );

    // Later video with no caption bytes: the clock moves on, the caption is
    // still displayed (never erased), and the reorder queue settles.
    push_stream(
        &mut stream,
        VIDEO_PID,
        &pes(
            0xE0,
            9 * 90_000,
            &sei_nal(&caption_triplets(&[(0x00, 0x00)])),
        ),
        &mut cc,
    );

    let mut extractor = CaptionExtractor::new(CaptionOptions {
        enabled: true,
        ..Default::default()
    });
    let mut segmenter = Segmenter::new(4, 10);
    let mut output = extractor.push_ts_output(&stream);
    let rest = extractor.flush_output();
    output.events.extend(rest.events);
    for event in &output.events {
        segmenter.push_event(event, |_| Some(0));
    }
    // No erase: the stream clock simply moves on and segment 0 completes
    // with the caption covering it.
    segmenter.advance(8 * 90_000, |_| Some(0));
    let vtt = segmenter.segment(0).unwrap().to_webvtt();
    assert!(
        vtt.contains(
            "00:00:00.000 --> 00:00:04.000 line:100% position:0% align:start size:100%\nHI"
        ),
        "{vtt}"
    );

    // The same caption erased at 3s: the amend clips the provisional end
    // while the segment is still open.
    let mut stream = Vec::new();
    stream.extend_from_slice(&ts_packet(PAT_PID, true, 0, &psi_payload(&pat_section())));
    stream.extend_from_slice(&ts_packet(PMT_PID, true, 0, &psi_payload(&pmt_section())));
    let mut cc = 0u8;
    for (pts, pairs) in [
        (
            90_000,
            &[(0x14, 0x20), (0x14, 0x70), (b'H', b'I'), (0x14, 0x2F)][..],
        ),
        (360_000, &[(0x14, 0x2C)][..]),
    ] {
        push_stream(
            &mut stream,
            VIDEO_PID,
            &pes(0xE0, pts, &sei_nal(&caption_triplets(pairs))),
            &mut cc,
        );
    }
    let mut segmenter = Segmenter::new(4, 10);
    let mut extractor = CaptionExtractor::new(CaptionOptions {
        enabled: true,
        ..Default::default()
    });
    let mut output = extractor.push_ts_output(&stream);
    let rest = extractor.flush_output();
    output.events.extend(rest.events);
    for event in &output.events {
        segmenter.push_event(event, |_| Some(0));
    }
    segmenter.advance(8 * 90_000, |_| Some(0));
    let vtt = segmenter.segment(0).unwrap().to_webvtt();
    assert!(
        vtt.contains(
            "00:00:00.000 --> 00:00:03.000 line:100% position:0% align:start size:100%\nHI"
        ),
        "{vtt}"
    );
}

/// A caption shown for longer than the hold-back used to be emitted only at
/// its erase, by which time the segments it covered were already published:
/// its text was lost. Displayed pieces are written while the segments are
/// still open, so every segment gets its share.
#[test]
fn long_caption_is_not_lost_to_the_hold_back() {
    use caption_core::{CaptionExtractor, CaptionOptions};
    use captiond::segmenter::Segmenter;

    let mut stream = Vec::new();
    stream.extend_from_slice(&ts_packet(PAT_PID, true, 0, &psi_payload(&pat_section())));
    stream.extend_from_slice(&ts_packet(PMT_PID, true, 0, &psi_payload(&pmt_section())));
    let mut cc = 0u8;
    let mut push = |stream: &mut Vec<u8>, pts: u64, pairs: &[(u8, u8)]| {
        push_stream(
            stream,
            VIDEO_PID,
            &pes(0xE0, pts, &sei_nal(&caption_triplets(pairs))),
            &mut cc,
        );
    };
    // 0s: displayed. 1..=9s: still displayed (null pairs keep the clock).
    push(
        &mut stream,
        90_000,
        &[(0x14, 0x20), (0x14, 0x70), (b'H', b'I'), (0x14, 0x2F)],
    );
    for second in 1..=9u64 {
        push(&mut stream, 90_000 * (second + 1), &[(0, 0)]);
    }
    // 10s: erased. Then the clock runs on.
    push(&mut stream, 90_000 * 11, &[(0x14, 0x2C)]);
    for second in 11..=12u64 {
        push(&mut stream, 90_000 * (second + 1), &[(0, 0)]);
    }

    let mut extractor = CaptionExtractor::new(CaptionOptions {
        enabled: true,
        ..Default::default()
    });
    let mut output = extractor.push_ts_output(&stream);
    let rest = extractor.flush_output();
    output.events.extend(rest.events);
    let mut segmenter = Segmenter::new(4, 10);
    for event in &output.events {
        segmenter.push_event(event, |_| Some(0));
    }
    segmenter.advance(16 * 90_000, |_| Some(0));
    // Segment 0 was published at 8s, before the erase at 10s, and still
    // carries the caption.
    let first = segmenter.segment(0).unwrap().to_webvtt();
    assert!(
        first.contains(
            "00:00:00.000 --> 00:00:04.000 line:100% position:0% align:start size:100%\nHI"
        ),
        "{first}"
    );
    let second = segmenter.segment(1).unwrap().to_webvtt();
    assert!(
        second.contains(
            "00:00:04.000 --> 00:00:08.000 line:100% position:0% align:start size:100%\nHI"
        ),
        "{second}"
    );
    // Segment 2 was still open when the erase arrived: clipped at 10s, no
    // text after the caption ended.
    let third = segmenter.segment(2).unwrap().to_webvtt();
    assert!(
        third.contains(
            "00:00:08.000 --> 00:00:10.000 line:100% position:0% align:start size:100%\nHI"
        ),
        "{third}"
    );
}

/// TS -> extractor -> segmenter -> WebVTT: a caption's placement survives
/// the whole chain as WebVTT cue settings.
#[test]
fn positioned_caption_reaches_the_webvtt_segment() {
    use caption_core::{CaptionExtractor, CaptionOptions};
    use captiond::segmenter::Segmenter;

    let mut stream = Vec::new();
    stream.extend_from_slice(&ts_packet(PAT_PID, true, 0, &psi_payload(&pat_section())));
    stream.extend_from_slice(&ts_packet(PMT_PID, true, 0, &psi_payload(&pmt_section())));
    let mut cc = 0u8;
    for (pts, pairs) in [
        (90_000u64, &[(0x14, 0x20), (0x14, 0x70), (b'H', b'I')][..]),
        (180_000, &[(0x14, 0x2F)][..]), // EOC: displayed on row 15
        (270_000, &[(0x14, 0x2C)][..]), // EDM
    ] {
        push_stream(
            &mut stream,
            VIDEO_PID,
            &pes(0xE0, pts, &sei_nal(&caption_triplets(pairs))),
            &mut cc,
        );
    }

    let mut extractor = CaptionExtractor::new(CaptionOptions {
        enabled: true,
        ..Default::default()
    });
    let mut output = extractor.push_ts_output(&stream);
    let rest = extractor.flush_output();
    output.events.extend(rest.events);
    let mut segmenter = Segmenter::new(4, 10);
    for event in &output.events {
        segmenter.push_event(event, |_| Some(0));
    }
    segmenter.advance(8 * 90_000, |_| Some(0));
    let vtt = segmenter.segment(0).unwrap().to_webvtt();
    assert!(
        vtt.contains(
            "00:00:01.000 --> 00:00:02.000 line:100% position:0% align:start size:100%\nHI"
        ),
        "{vtt}"
    );
}

#[tokio::test]
async fn master_playlist_has_a_subtitle_rendition() {
    let harness = harness().await;
    let master = harness
        .client
        .get(format!("{}/hls/1/master.m3u8", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(master.contains("TYPE=SUBTITLES"), "{master}");
    assert!(
        master.contains(&format!("URI=\"{}/hls/1/subs.m3u8\"", harness.app)),
        "{master}"
    );
    assert!(
        master.contains(&format!("{}/hls/1/video.m3u8", harness.app)),
        "{master}"
    );
}

#[tokio::test]
async fn video_playlist_is_rewritten_and_segments_are_proxied() {
    let harness = harness().await;
    let playlist = harness
        .client
        .get(format!("{}/hls/1/video.m3u8", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(playlist.contains("seg/100.ts"), "{playlist}");
    assert!(playlist.contains("seg/101.ts"), "{playlist}");
    assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:100"), "{playlist}");

    let segment = harness
        .client
        .get(format!("{}/hls/1/seg/100.ts", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(segment.status(), StatusCode::OK);
    let bytes = segment.bytes().await.unwrap();
    assert_eq!(bytes.first(), Some(&0x47));
}

/// Every URI inside a generated playlist is absolute and carries the token:
/// a client resolving a relative reference would drop the query (RFC 3986)
/// and get a 401 on the follow-up request.
#[tokio::test]
async fn playlists_carry_absolute_tokenized_uris() {
    let harness = harness_with(Mock::default(), |config| {
        config.token = "s3cret".into();
    })
    .await;
    let query = "?token=s3cret";
    let master = harness
        .client
        .get(format!("{}/hls/1/master.m3u8{query}", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        master.contains(&format!("URI=\"{}/hls/1/subs.m3u8{query}\"", harness.app)),
        "{master}"
    );
    assert!(
        master.contains(&format!("{}/hls/1/video.m3u8{query}", harness.app)),
        "{master}"
    );

    let video = harness
        .client
        .get(format!("{}/hls/1/video.m3u8{query}", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        video.contains(&format!("{}/hls/1/seg/100.ts{query}", harness.app)),
        "{video}"
    );
    assert!(
        video.contains(&format!("{}/hls/1/seg/101.ts{query}", harness.app)),
        "{video}"
    );

    let subs = wait_for_playlist_with(&harness, "1", query, |playlist| {
        playlist.contains("#EXTINF")
    })
    .await;
    let seq = subtitle_seq(&subs);
    assert!(
        subs.contains(&format!("{}/hls/1/subs/{seq}.vtt{query}", harness.app)),
        "{subs}"
    );
}

#[tokio::test]
async fn playlists_omit_the_query_when_no_token_is_configured() {
    let harness = harness().await;
    let master = harness
        .client
        .get(format!("{}/hls/1/master.m3u8", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let video = harness
        .client
        .get(format!("{}/hls/1/video.m3u8", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let subs = wait_for_playlist(&harness, "1", |playlist| playlist.contains("#EXTINF")).await;
    for playlist in [&master, &video, &subs] {
        assert!(!playlist.contains("token="), "{playlist}");
    }
    assert!(
        master.contains(&format!("URI=\"{}/hls/1/subs.m3u8\"", harness.app)),
        "{master}"
    );
    assert!(
        video.contains(&format!("{}/hls/1/seg/100.ts", harness.app)),
        "{video}"
    );
    assert!(
        subs.contains(&format!(
            "{}/hls/1/subs/{}.vtt",
            harness.app,
            subtitle_seq(&subs)
        )),
        "{subs}"
    );
}

/// Follows the chain exactly as written, the way ffprobe does: nothing is
/// stripped from the URIs, so a relative reference (or a lost query) breaks
/// the walk.
#[tokio::test]
async fn a_probe_following_the_chain_keeps_the_token() {
    let harness = harness_with(Mock::default(), |config| {
        config.token = "s3cret".into();
    })
    .await;
    let master = harness
        .client
        .get(format!("{}/hls/1/master.m3u8?token=s3cret", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let variant = master
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .expect("video variant");
    assert!(variant.starts_with(&harness.app), "{variant}");
    assert!(variant.ends_with("?token=s3cret"), "{variant}");

    let video = harness
        .client
        .get(variant)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let segment = video
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .expect("video segment");
    assert!(segment.starts_with(&harness.app), "{segment}");
    assert!(segment.ends_with("?token=s3cret"), "{segment}");
    let response = harness.client.get(segment).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await.unwrap().first(), Some(&0x47));

    let media = master
        .lines()
        .find(|line| line.starts_with("#EXT-X-MEDIA:"))
        .expect("subtitle rendition");
    let subs = media
        .split("URI=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("subtitle URI");
    assert!(subs.starts_with(&harness.app), "{subs}");
    assert!(subs.ends_with("?token=s3cret"), "{subs}");
    let response = harness.client.get(subs).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn head_vtt_validates_without_starting_a_stream() {
    let harness = harness().await;
    let response = harness
        .client
        .head(format!("{}/vtt/1.vtt", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(harness.stats.live_requests.load(Ordering::SeqCst), 0);
    let response = harness
        .client
        .head(format!("{}/vtt/nope.vtt", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unknown_channel_is_404() {
    let harness = harness().await;
    let response = harness
        .client
        .get(format!("{}/vtt/does-not-exist.vtt", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn bad_credentials_are_502() {
    let harness = harness_with(Mock::default(), |config| {
        config.dispatcharr_password = "wrong".into();
    })
    .await;
    let response = harness
        .client
        .get(format!("{}/channels", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn upstream_stream_limit_is_503() {
    let harness = harness_with(
        Mock {
            limit_stream: Some(2),
            ..Mock::default()
        },
        |_| {},
    )
    .await;
    let response = harness
        .client
        .get(format!("{}/vtt/itv-1.vtt", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn upstream_stream_failure_is_502() {
    let harness = harness_with(
        Mock {
            fail_stream: Some(2),
            ..Mock::default()
        },
        |_| {},
    )
    .await;
    let response = harness
        .client
        .get(format!("{}/vtt/itv-1.vtt", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn hls_upstream_capture_emits_cues() {
    let harness = harness_with(Mock::default(), |config| {
        config.upstream_format = UpstreamFormat::Hls;
    })
    .await;
    let response = harness
        .client
        .get(format!("{}/vtt/1.vtt", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_until(response, "HI", Duration::from_secs(10)).await;
    assert!(body.contains("HI"), "{body}");
}

#[tokio::test]
async fn two_subscribers_share_one_upstream_connection() {
    let harness = harness().await;
    let first = harness
        .client
        .get(format!("{}/vtt/1.vtt", harness.app))
        .send()
        .await
        .unwrap();
    let second = harness
        .client
        .get(format!("{}/vtt/1.vtt", harness.app))
        .send()
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        read_until(first, "HI", Duration::from_secs(10)),
        read_until(second, "HI", Duration::from_secs(10))
    );
    assert!(a.contains("HI") && b.contains("HI"));
    assert_eq!(harness.stats.live_requests.load(Ordering::SeqCst), 1);
    assert_eq!(harness.stats.active_streams.load(Ordering::SeqCst), 1);
}

/// A player that never opens `/vtt` still gets the subtitle rendition:
/// polling the subtitle playlist ensures the caption session, and the video
/// HLS proxy shares the same upstream worker.
#[tokio::test]
async fn player_flow_fills_the_subtitle_rendition_without_a_vtt_client() {
    let harness = harness().await;
    let master = harness
        .client
        .get(format!("{}/hls/1/master.m3u8", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        master.contains(&format!("URI=\"{}/hls/1/subs.m3u8\"", harness.app)),
        "{master}"
    );
    let video = harness
        .client
        .get(format!("{}/hls/1/video.m3u8", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(video.status(), StatusCode::OK);

    let playlist = wait_for_playlist(&harness, "1", |playlist| playlist.contains("#EXTINF")).await;
    let seq = subtitle_seq(&playlist);
    let segment = harness
        .client
        .get(format!("{}/hls/1/subs/{seq}.vtt", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(segment.starts_with("WEBVTT"), "{segment}");
    assert!(segment.contains("X-TIMESTAMP-MAP=MPEGTS:"), "{segment}");
}

/// Segments are read-only: a stale sequence number must not start a session.
#[tokio::test]
async fn subtitle_segment_without_a_session_is_404_and_starts_nothing() {
    let harness = harness().await;
    let segment = harness
        .client
        .get(format!("{}/hls/1/subs/0.vtt", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(segment.status(), StatusCode::NOT_FOUND);
    assert_eq!(harness.stats.live_requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn token_gates_vtt_and_hls_but_not_health_or_channels() {
    let harness = harness_with(Mock::default(), |config| {
        config.token = "s3cret".into();
    })
    .await;
    for path in ["/vtt/1.vtt", "/hls/1/master.m3u8", "/playlist.m3u"] {
        let response = harness
            .client
            .get(format!("{}{}", harness.app, path))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    for path in ["/health", "/channels"] {
        let response = harness
            .client
            .get(format!("{}{}", harness.app, path))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
    let wrong = harness
        .client
        .get(format!("{}/vtt/1.vtt?token=nope", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    let right = harness
        .client
        .get(format!("{}/vtt/1.vtt?token=s3cret", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(right.status(), StatusCode::OK);
    let hls = harness
        .client
        .get(format!("{}/hls/1/master.m3u8?token=s3cret", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(hls.status(), StatusCode::OK);
    let playlist = harness
        .client
        .get(format!("{}/playlist.m3u?token=s3cret", harness.app))
        .send()
        .await
        .unwrap();
    assert_eq!(playlist.status(), StatusCode::OK);
}

#[tokio::test]
async fn concurrent_video_playlist_requests_fetch_once() {
    let harness = harness().await;
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let client = harness.client.clone();
        let url = format!("{}/hls/1/video.m3u8", harness.app);
        tasks.push(tokio::spawn(async move {
            client.get(url).send().await.unwrap().text().await.unwrap()
        }));
    }
    for task in tasks {
        let playlist = task.await.unwrap();
        assert!(playlist.contains("seg/100.ts"), "{playlist}");
    }
    assert_eq!(harness.stats.hls_playlists.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn concurrent_segment_requests_fetch_once() {
    let harness = harness().await;
    // Warm the video playlist so the segment URL is known.
    let _ = harness
        .client
        .get(format!("{}/hls/1/video.m3u8", harness.app))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let client = harness.client.clone();
        let url = format!("{}/hls/1/seg/100.ts", harness.app);
        tasks.push(tokio::spawn(async move {
            client.get(url).send().await.unwrap().bytes().await.unwrap()
        }));
    }
    for task in tasks {
        let bytes = task.await.unwrap();
        assert_eq!(bytes.first(), Some(&0x47));
    }
    assert_eq!(harness.stats.hls_segments.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_re_resolved_session_is_found_by_its_new_id() {
    let harness = harness_with(
        Mock {
            resync: Some((1, 5)),
            ..Mock::default()
        },
        |_| {},
    )
    .await;
    let first = harness
        .client
        .get(format!("{}/vtt/1.vtt", harness.app))
        .send()
        .await
        .unwrap();
    let body = read_until(first, "HI", Duration::from_secs(10)).await;
    assert!(body.contains("HI"), "{body}");

    // The session moved to channel 5 after the 404: a client resolving the new
    // id shares it instead of opening a second upstream connection.
    let second = harness
        .client
        .get(format!("{}/vtt/5.vtt", harness.app))
        .send()
        .await
        .unwrap();
    let body = read_until(second, "HI", Duration::from_secs(10)).await;
    assert!(body.contains("HI"), "{body}");
    assert_eq!(harness.stats.live_requests.load(Ordering::SeqCst), 1);
    assert_eq!(harness.stats.live_not_found.load(Ordering::SeqCst), 1);
}
