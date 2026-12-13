# captiond

CEA-608/708 closed-caption sidecar for MPEG-TS IPTV streams.

`captiond` pulls a live channel from an IPTV source (Dispatcharr's Xtream API by
default), extracts the closed captions embedded in the H.264 video, and serves
them as:

- **WebVTT** - `/vtt/{channel}.vtt`
- **HLS subtitle renditions** - `/hls/{channel}/master.m3u8`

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

`captiond` is configured through environment variables. The sidecar is still
under construction: variable names, defaults and meanings are documented here
once `crates/captiond` defines them.

| Variable | Default | Description |
|---|---|---|

## Status

Early work in progress.
