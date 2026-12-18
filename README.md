# captiond

CEA-608/708 closed-caption sidecar for MPEG-TS IPTV streams.

`captiond` pulls a live channel from an IPTV source (Dispatcharr's Xtream API by
default), extracts the closed captions embedded in the H.264 video, and serves
them as:

- **WebVTT** - `/vtt/{channel}.vtt`
- **HLS subtitle renditions** - `/hls/{channel}/master.m3u8`
- **M3U channel list** - `/playlist.m3u`, one entry per channel pointing at
  its master playlist (for Remux's `iptv-m3u` addon)

Nothing is transcoded: captions are parsed from the bitstream metadata
(A/53 `cc_data` in H.264 SEI NAL units), so a single core handles many
channels.

## Crates

| Crate | Purpose |
|---|---|
| `caption-core` | MPEG-TS demux, H.264 SEI parsing, CEA-608 and CEA-708 decoders, WebVTT output |
| `captiond` | The sidecar: config, upstream client, HTTP routes |

## Build & test

Requires a stable Rust toolchain (edition 2024).

```sh
cargo build --release --bin captiond
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

CI runs the same checks on every push to `main` and on pull requests.

## Docker

```sh
docker build -t captiond .
docker run --rm -e ... -p 9192:9192 captiond
```

The image is a multi-stage build: `rust:1.99-bookworm` compiles the binary and
`debian:bookworm-slim` runs it as a non-root user. The HTTP server listens on
port `9192` inside the container.

## Configuration

`captiond` is configured through environment variables only. Credentials are
required; everything else has a default.

| Variable | Default | Description |
|---|---|---|
| `DISPATCHARR_URL` | `http://dispatcharr:9191` | Dispatcharr base URL |
| `DISPATCHARR_USER` / `DISPATCHARR_PASSWORD` | fall back to `REMUX_XC_USER` / `REMUX_XC_PASSWORD` | Xtream credentials, the same source of truth as remux |
| `CAPTIOND_LISTEN` | `0.0.0.0:9192` | HTTP listen address |
| `CAPTIOND_UPSTREAM_FORMAT` | `auto` | `ts`, `hls` or `auto` (`auto` resolves to `ts`: one connection, no playlist bookkeeping) |
| `CAPTIOND_LIVE_PATH_TEMPLATE` | `/live/{user}/{pass}/{channel_id}.ts` | Upstream live path. Placeholders: `{user}`, `{pass}`/`{password}`, `{channel_id}`/`{id}` |
| `CAPTIOND_HLS_PATH_TEMPLATE` | live template with `.ts` swapped for `.m3u8` | Upstream HLS playlist path, same placeholders |
| `CAPTIOND_CHANNEL_REFRESH_SECS` | `300` | Channel list cache TTL; a miss re-resolves sooner |
| `CAPTIOND_MAX_CHANNELS` | `10000` | Cap on the channel list; a larger upstream lineup is truncated with a warning |
| `CAPTION_608_CHANNEL` | `cc1` | CEA-608 channel to render: `cc1`..`cc4` |
| `CAPTION_708_SERVICE` | `1` | CEA-708 service to render: `1`..`63` |
| `CAPTIOND_SEGMENT_SECS` | `4` | HLS subtitle segment length |
| `CAPTIOND_HLS_WINDOW` | `10` | Subtitle segments kept in the rolling playlist |
| `CAPTIOND_VTT_MAX_CUES` | `512` | Cue history kept per caption option set (bounded memory) |
| `CAPTIOND_LINGER_SECS` | `15` | How long a session keeps its upstream connection after the last subscriber leaves |
| `CAPTIOND_UPSTREAM_MAX_FAILURES` | `5` | Consecutive hard upstream failures before a session gives up; stream-limit rejections retry instead of counting |
| `CAPTIOND_REQUEST_TIMEOUT_SECS` | `15` | Timeout for non-streaming upstream requests |
| `CAPTIOND_TOKEN` | empty (no auth) | When set, every `/vtt/`, `/hls/` and `/playlist.m3u` request must carry `?token=`; `/health` and `/channels` stay open |
| `RUST_LOG` | `captiond=info,warn` | `tracing-subscriber` filter |

`CAPTION_608_CHANNEL` and `CAPTION_708_SERVICE` deliberately use the same names
as remux's configuration. Per-request overrides are available on the WebVTT
endpoint: `/vtt/{channel}.vtt?cc=cc2&service=2`.

## Status

Early work in progress.
