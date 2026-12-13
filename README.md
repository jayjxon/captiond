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

## Status

Early work in progress.
