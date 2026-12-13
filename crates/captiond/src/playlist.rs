//! M3U playlist of the registry's channels, for Remux's `iptv-m3u` addon.
//!
//! Each entry points at the channel's master HLS playlist, so a player
//! configured with this URL gets both the video rendition and the subtitle
//! rendition captiond already serves. The base URL is derived from the
//! request, not from configuration: an internal fetch yields internal URLs and
//! a request through the public host yields public ones.

use axum::http::{HeaderMap, header};

use crate::channels::PlaylistChannel;

/// The M3U content type.
pub const CONTENT_TYPE: &str = "application/vnd.apple.mpegurl";

/// Keeps a header value from breaking the playlist line it is pasted into.
fn clean(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect()
}

/// First value of a (possibly comma-joined) header, cleaned.
fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let value = headers.get(name)?.to_str().ok()?;
    let first = clean(value.split(',').next()?.trim());
    (!first.is_empty()).then_some(first)
}

/// The base URL the client used: `X-Forwarded-Proto`/`X-Forwarded-Host` when
/// present (traefik sets them), else `http` and the request's `Host`.
pub fn request_base(headers: &HeaderMap) -> String {
    let scheme = match header_value(headers, "x-forwarded-proto") {
        Some(scheme) if scheme.eq_ignore_ascii_case("https") => "https",
        _ => "http",
    };
    let host = header_value(headers, "x-forwarded-host")
        .or_else(|| header_value(headers, header::HOST.as_str()))
        .unwrap_or_default();
    format!("{scheme}://{host}")
}

/// Escapes a value for an `EXTINF` quoted attribute.
fn attr(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '"' => '\'',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect()
}

/// The `?token=...` query for self-referencing URIs, empty when no token is
/// configured. Playlist URIs must carry it themselves: relative references
/// resolve against the playlist URI without its query (RFC 3986).
pub fn token_query(token: &str) -> String {
    if token.is_empty() {
        String::new()
    } else {
        format!("?token={}", urlencoding::encode(token))
    }
}

/// The display title after the comma: one line, no control characters.
fn title(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Renders the playlist. `base` is `scheme://host` without a trailing slash;
/// `token` is appended to every stream URL only when non-empty.
pub fn render(entries: &[PlaylistChannel], base: &str, token: &str) -> String {
    let query = token_query(token);
    let mut out = String::from("#EXTM3U\n");
    for entry in entries {
        let channel = &entry.channel;
        let number = channel.num.map(|num| num.to_string()).unwrap_or_default();
        let mut attrs = vec![
            format!(
                "tvg-id=\"{}\"",
                attr(channel.epg_channel_id.as_deref().unwrap_or(""))
            ),
            format!("tvg-chno=\"{number}\""),
            format!("tvg-name=\"{}\"", attr(&channel.name)),
            format!(
                "tvg-logo=\"{}\"",
                attr(channel.icon.as_deref().unwrap_or(""))
            ),
        ];
        if let Some(category) = &entry.category {
            attrs.push(format!("group-title=\"{}\"", attr(category)));
        }
        out.push_str("#EXTINF:-1 ");
        out.push_str(&attrs.join(" "));
        out.push(',');
        out.push_str(&title(&channel.name));
        out.push('\n');
        out.push_str(&format!("{base}/hls/{}/master.m3u8{query}\n", channel.id));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::Channel;

    fn channel(id: u32, num: Option<i64>, name: &str) -> Channel {
        Channel {
            id,
            name: name.to_string(),
            num,
            category_id: None,
            icon: None,
            epg_channel_id: None,
        }
    }

    fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        headers
    }

    #[test]
    fn renders_the_documented_format() {
        let mut first = channel(12, Some(1), "BBC One HD");
        first.epg_channel_id = Some("bbc1.uk".into());
        first.icon = Some("https://logo/12.png".into());
        let entries = vec![
            PlaylistChannel {
                channel: first,
                category: Some("News".into()),
            },
            PlaylistChannel {
                channel: channel(7, None, "Local"),
                category: None,
            },
        ];
        let text = render(&entries, "https://captions.example", "s3cret");
        assert_eq!(
            text,
            "#EXTM3U\n\
             #EXTINF:-1 tvg-id=\"bbc1.uk\" tvg-chno=\"1\" tvg-name=\"BBC One HD\" tvg-logo=\"https://logo/12.png\" group-title=\"News\",BBC One HD\n\
             https://captions.example/hls/12/master.m3u8?token=s3cret\n\
             #EXTINF:-1 tvg-id=\"\" tvg-chno=\"\" tvg-name=\"Local\" tvg-logo=\"\",Local\n\
             https://captions.example/hls/7/master.m3u8?token=s3cret\n"
        );
    }

    #[test]
    fn token_is_optional() {
        let entries = vec![PlaylistChannel {
            channel: channel(1, Some(1), "One"),
            category: None,
        }];
        let text = render(&entries, "http://captiond:9192", "");
        assert!(text.contains("http://captiond:9192/hls/1/master.m3u8\n"));
        assert!(!text.contains("token="));
    }

    #[test]
    fn empty_registry_is_a_valid_playlist() {
        assert_eq!(render(&[], "http://captiond:9192", ""), "#EXTM3U\n");
    }

    #[test]
    fn attributes_cannot_break_the_playlist() {
        let mut channel = channel(1, Some(1), "Name, with \"quotes\"");
        channel.epg_channel_id = Some("id\"with\nnewline".into());
        let entries = vec![PlaylistChannel {
            channel,
            category: Some("Cat\"egory".into()),
        }];
        let text = render(&entries, "http://host", "");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[1].contains("tvg-id=\"id'with newline\""), "{text}");
        assert!(lines[1].contains("group-title=\"Cat'egory\""), "{text}");
    }

    #[test]
    fn forwarded_headers_win_over_host() {
        let headers = header_map(&[
            ("host", "captiond:9192"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "captions.example.com"),
        ]);
        assert_eq!(request_base(&headers), "https://captions.example.com");
    }

    #[test]
    fn host_is_the_fallback() {
        let headers = header_map(&[("host", "captiond:9192")]);
        assert_eq!(request_base(&headers), "http://captiond:9192");
        // A forwarded host alone still uses the plain scheme.
        let headers = header_map(&[("x-forwarded-host", "captions.example.com")]);
        assert_eq!(request_base(&headers), "http://captions.example.com");
        // Neither header: an empty authority, never a panic.
        assert_eq!(request_base(&HeaderMap::new()), "http://");
    }
}
