//! Environment-only configuration.
//!
//! Every value is optional except the upstream credentials, which come from
//! `DISPATCHARR_USER`/`DISPATCHARR_PASSWORD` or, like remux, from
//! `REMUX_XC_USER`/`REMUX_XC_PASSWORD`. Parsing goes through
//! [`Config::from_lookup`] so tests can feed a map instead of touching the
//! process environment.

use std::net::SocketAddr;

use caption_core::Caption608Channel;

/// Default HTTP listen address.
pub const DEFAULT_LISTEN: &str = "0.0.0.0:9192";
/// Default Dispatcharr base URL.
pub const DEFAULT_DISPATCHARR_URL: &str = "http://dispatcharr:9191";
/// Default live TS path; `{user}`, `{pass}` and `{channel_id}` are expanded.
pub const DEFAULT_LIVE_PATH_TEMPLATE: &str = "/live/{user}/{pass}/{channel_id}.ts";
/// Default caption channel and 708 service, matching remux's configuration.
pub const DEFAULT_608_CHANNEL: &str = "cc1";
pub const DEFAULT_708_SERVICE: u8 = 1;
/// Default HLS subtitle segment length and window.
pub const DEFAULT_SEGMENT_SECS: u64 = 4;
pub const DEFAULT_HLS_WINDOW: usize = 10;
/// Default number of cues kept per session for late-joining `/vtt` clients.
pub const DEFAULT_VTT_MAX_CUES: usize = 512;
/// Default cap on the channel list. Large enough for a full IPTV lineup
/// (Dispatcharr currently serves ~6.3k), while still bounding memory.
pub const DEFAULT_MAX_CHANNELS: usize = 10_000;
/// How long a session stays connected after its last subscriber leaves.
pub const DEFAULT_LINGER_SECS: u64 = 15;
/// Consecutive upstream failures before a session gives up.
pub const DEFAULT_MAX_FAILURES: u32 = 5;
/// Per-request upstream timeout.
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 15;

const MAX_SEGMENT_SECS: u64 = 60;
const MAX_HLS_WINDOW: usize = 100;
const MAX_VTT_CUES: usize = 100_000;
const MAX_CHANNELS: u64 = 100_000;
const MAX_FAILURES: u32 = 100;

/// Which upstream transport the caption session pulls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamFormat {
    /// Prefer the plain TS endpoint; HLS stays available for the video proxy.
    Auto,
    Ts,
    Hls,
}

impl UpstreamFormat {
    fn parse(value: &str) -> Result<Self, ConfigError> {
        match value.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "ts" => Ok(Self::Ts),
            "hls" => Ok(Self::Hls),
            other => Err(ConfigError::Invalid {
                name: "CAPTIOND_UPSTREAM_FORMAT",
                value: other.to_string(),
                reason: "expected ts, hls or auto".into(),
            }),
        }
    }

    /// `auto` resolves to TS: it is one connection and needs no playlist
    /// bookkeeping. HLS capture remains available when explicitly configured.
    pub fn resolved(self) -> Self {
        match self {
            Self::Auto => Self::Ts,
            other => other,
        }
    }
}

/// A fully parsed configuration.
#[derive(Clone)]
pub struct Config {
    pub listen: SocketAddr,
    pub dispatcharr_url: String,
    pub dispatcharr_user: String,
    pub dispatcharr_password: String,
    pub upstream_format: UpstreamFormat,
    pub live_path_template: String,
    /// Optional HLS path template; defaults to the live template with a
    /// trailing `.ts` swapped for `.m3u8`.
    pub hls_path_template: Option<String>,
    pub channel_refresh_secs: u64,
    pub caption_608_channel: Caption608Channel,
    pub caption_708_service: u8,
    pub segment_secs: u64,
    pub hls_window: usize,
    pub vtt_max_cues: usize,
    /// Channel-list cap; a larger upstream lineup is truncated with a warning.
    pub max_channels: usize,
    pub linger_secs: u64,
    /// Consecutive hard upstream failures before a session gives up.
    /// Stream-limit rejections are transient and retry instead of counting.
    pub upstream_max_failures: u32,
    pub request_timeout_secs: u64,
    /// Optional shared secret required as `?token=` under `/vtt/` and `/hls/`.
    pub token: String,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .field("dispatcharr_url", &self.dispatcharr_url)
            .field("dispatcharr_user", &"<redacted>")
            .field("dispatcharr_password", &"<redacted>")
            .field("upstream_format", &self.upstream_format)
            .field("live_path_template", &self.live_path_template)
            .field("hls_path_template", &self.hls_path_template)
            .field("channel_refresh_secs", &self.channel_refresh_secs)
            .field("caption_608_channel", &self.caption_608_channel)
            .field("caption_708_service", &self.caption_708_service)
            .field("segment_secs", &self.segment_secs)
            .field("hls_window", &self.hls_window)
            .field("vtt_max_cues", &self.vtt_max_cues)
            .field("max_channels", &self.max_channels)
            .field("linger_secs", &self.linger_secs)
            .field("upstream_max_failures", &self.upstream_max_failures)
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field(
                "token",
                &if self.token.is_empty() {
                    "<empty>"
                } else {
                    "<redacted>"
                },
            )
            .finish()
    }
}

/// Configuration problems, all reported without any secret value.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid {name}: {reason}")]
    Invalid {
        name: &'static str,
        value: String,
        reason: String,
    },
    #[error(
        "missing credentials: set DISPATCHARR_USER/DISPATCHARR_PASSWORD or REMUX_XC_USER/REMUX_XC_PASSWORD"
    )]
    MissingCredentials,
}

impl Config {
    /// Reads the process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Parses configuration from an arbitrary key lookup (tests use a map).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let raw = |key: &str| lookup(key).filter(|value| !value.is_empty());
        let get = |key: &str| {
            raw(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let text =
            |value: Option<String>, default: &str| value.unwrap_or_else(|| default.to_string());
        let parse_num =
            |name: &'static str, value: Option<String>, default: u64| -> Result<u64, ConfigError> {
                match value {
                    None => Ok(default),
                    Some(v) => v.parse::<u64>().map_err(|_| ConfigError::Invalid {
                        name,
                        value: v,
                        reason: "expected a non-negative integer".into(),
                    }),
                }
            };

        let listen_raw = text(get("CAPTIOND_LISTEN"), DEFAULT_LISTEN);
        let listen = listen_raw
            .parse::<SocketAddr>()
            .map_err(|_| ConfigError::Invalid {
                name: "CAPTIOND_LISTEN",
                value: listen_raw.clone(),
                reason: "expected host:port".into(),
            })?;

        let mut dispatcharr_url =
            get("DISPATCHARR_URL").unwrap_or_else(|| DEFAULT_DISPATCHARR_URL.to_string());
        while dispatcharr_url.ends_with('/') {
            dispatcharr_url.pop();
        }
        if !(dispatcharr_url.starts_with("http://") || dispatcharr_url.starts_with("https://")) {
            return Err(ConfigError::Invalid {
                name: "DISPATCHARR_URL",
                value: dispatcharr_url,
                reason: "expected an http:// or https:// URL".into(),
            });
        }

        // Credentials are taken verbatim: leading/trailing spaces may be real.
        let dispatcharr_user = raw("DISPATCHARR_USER")
            .or_else(|| raw("REMUX_XC_USER"))
            .ok_or(ConfigError::MissingCredentials)?;
        let dispatcharr_password = raw("DISPATCHARR_PASSWORD")
            .or_else(|| raw("REMUX_XC_PASSWORD"))
            .ok_or(ConfigError::MissingCredentials)?;

        let upstream_format = match get("CAPTIOND_UPSTREAM_FORMAT") {
            None => UpstreamFormat::Auto,
            Some(value) => UpstreamFormat::parse(&value)?,
        };

        let live_path_template = text(
            get("CAPTIOND_LIVE_PATH_TEMPLATE"),
            DEFAULT_LIVE_PATH_TEMPLATE,
        );
        if !live_path_template.contains("{channel_id}") && !live_path_template.contains("{id}") {
            return Err(ConfigError::Invalid {
                name: "CAPTIOND_LIVE_PATH_TEMPLATE",
                value: live_path_template,
                reason: "must contain {channel_id} (or {id})".into(),
            });
        }
        let hls_path_template = get("CAPTIOND_HLS_PATH_TEMPLATE");

        let channel_refresh_secs = parse_num(
            "CAPTIOND_CHANNEL_REFRESH_SECS",
            get("CAPTIOND_CHANNEL_REFRESH_SECS"),
            300,
        )?
        .max(1);

        let caption_608_channel = match get("CAPTION_608_CHANNEL") {
            None => Caption608Channel::default(),
            Some(value) => value
                .to_ascii_lowercase()
                .parse::<Caption608Channel>()
                .map_err(|_| ConfigError::Invalid {
                    name: "CAPTION_608_CHANNEL",
                    value,
                    reason: "expected cc1, cc2, cc3 or cc4".into(),
                })?,
        };
        let caption_708_service = parse_num(
            "CAPTION_708_SERVICE",
            get("CAPTION_708_SERVICE"),
            DEFAULT_708_SERVICE as u64,
        )?;
        if !(1..=63).contains(&caption_708_service) {
            return Err(ConfigError::Invalid {
                name: "CAPTION_708_SERVICE",
                value: caption_708_service.to_string(),
                reason: "expected 1..=63".into(),
            });
        }

        let segment_secs = parse_num(
            "CAPTIOND_SEGMENT_SECS",
            get("CAPTIOND_SEGMENT_SECS"),
            DEFAULT_SEGMENT_SECS,
        )?;
        if !(1..=MAX_SEGMENT_SECS).contains(&segment_secs) {
            return Err(ConfigError::Invalid {
                name: "CAPTIOND_SEGMENT_SECS",
                value: segment_secs.to_string(),
                reason: format!("expected 1..={MAX_SEGMENT_SECS}"),
            });
        }

        let hls_window = parse_num(
            "CAPTIOND_HLS_WINDOW",
            get("CAPTIOND_HLS_WINDOW"),
            DEFAULT_HLS_WINDOW as u64,
        )?;
        if !(1..=MAX_HLS_WINDOW as u64).contains(&hls_window) {
            return Err(ConfigError::Invalid {
                name: "CAPTIOND_HLS_WINDOW",
                value: hls_window.to_string(),
                reason: format!("expected 1..={MAX_HLS_WINDOW}"),
            });
        }

        let vtt_max_cues = parse_num(
            "CAPTIOND_VTT_MAX_CUES",
            get("CAPTIOND_VTT_MAX_CUES"),
            DEFAULT_VTT_MAX_CUES as u64,
        )?;
        if !(1..=MAX_VTT_CUES as u64).contains(&vtt_max_cues) {
            return Err(ConfigError::Invalid {
                name: "CAPTIOND_VTT_MAX_CUES",
                value: vtt_max_cues.to_string(),
                reason: format!("expected 1..={MAX_VTT_CUES}"),
            });
        }

        let max_channels = parse_num(
            "CAPTIOND_MAX_CHANNELS",
            get("CAPTIOND_MAX_CHANNELS"),
            DEFAULT_MAX_CHANNELS as u64,
        )?;
        if !(1..=MAX_CHANNELS).contains(&max_channels) {
            return Err(ConfigError::Invalid {
                name: "CAPTIOND_MAX_CHANNELS",
                value: max_channels.to_string(),
                reason: format!("expected 1..={MAX_CHANNELS}"),
            });
        }

        let linger_secs = parse_num(
            "CAPTIOND_LINGER_SECS",
            get("CAPTIOND_LINGER_SECS"),
            DEFAULT_LINGER_SECS,
        )?;
        let upstream_max_failures = parse_num(
            "CAPTIOND_UPSTREAM_MAX_FAILURES",
            get("CAPTIOND_UPSTREAM_MAX_FAILURES"),
            DEFAULT_MAX_FAILURES as u64,
        )?;
        if upstream_max_failures > MAX_FAILURES as u64 {
            return Err(ConfigError::Invalid {
                name: "CAPTIOND_UPSTREAM_MAX_FAILURES",
                value: upstream_max_failures.to_string(),
                reason: format!("expected at most {MAX_FAILURES}"),
            });
        }
        let request_timeout_secs = parse_num(
            "CAPTIOND_REQUEST_TIMEOUT_SECS",
            get("CAPTIOND_REQUEST_TIMEOUT_SECS"),
            DEFAULT_REQUEST_TIMEOUT_SECS,
        )?
        .max(1);
        let token = get("CAPTIOND_TOKEN").unwrap_or_default();

        Ok(Self {
            listen,
            dispatcharr_url,
            dispatcharr_user,
            dispatcharr_password,
            upstream_format,
            live_path_template,
            hls_path_template,
            channel_refresh_secs,
            caption_608_channel,
            caption_708_service: caption_708_service as u8,
            segment_secs,
            hls_window: hls_window as usize,
            vtt_max_cues: vtt_max_cues as usize,
            max_channels: max_channels as usize,
            linger_secs,
            upstream_max_failures: upstream_max_failures as u32,
            request_timeout_secs,
            token,
        })
    }

    fn expand(&self, template: &str, channel_id: u32) -> String {
        // `{password}` must be expanded before `{pass}`, which prefixes it.
        template
            .replace(
                "{password}",
                &urlencoding::encode(&self.dispatcharr_password),
            )
            .replace("{pass}", &urlencoding::encode(&self.dispatcharr_password))
            .replace("{user}", &urlencoding::encode(&self.dispatcharr_user))
            .replace("{channel_id}", &channel_id.to_string())
            .replace("{id}", &channel_id.to_string())
    }

    /// The live TS URL for a channel. Contains credentials: never log it.
    pub fn live_url(&self, channel_id: u32) -> String {
        format!(
            "{}{}",
            self.dispatcharr_url,
            self.expand(&self.live_path_template, channel_id)
        )
    }

    /// The live HLS playlist URL for a channel. Contains credentials: never
    /// log it.
    pub fn hls_url(&self, channel_id: u32) -> String {
        let template = match &self.hls_path_template {
            Some(template) => template.clone(),
            None if self.live_path_template.ends_with(".ts") => {
                format!("{}.m3u8", self.live_path_template.trim_end_matches(".ts"))
            }
            None => format!("{}.m3u8", self.live_path_template),
        };
        format!(
            "{}{}",
            self.dispatcharr_url,
            self.expand(&template, channel_id)
        )
    }

    /// The Xtream `player_api.php` URL. Contains credentials: never log it.
    pub fn api_url(&self, action: &str) -> String {
        format!(
            "{}/player_api.php?username={}&password={}&action={}",
            self.dispatcharr_url,
            urlencoding::encode(&self.dispatcharr_user),
            urlencoding::encode(&self.dispatcharr_password),
            action
        )
    }

    /// A channel URL safe to put in a log line: credentials are elided.
    pub fn redacted_url(&self, url: &str) -> String {
        let mut out = url.to_string();
        for secret in [&self.dispatcharr_user, &self.dispatcharr_password] {
            if secret.is_empty() {
                continue;
            }
            out = out.replace(secret.as_str(), "<redacted>");
            let encoded = urlencoding::encode(secret);
            if encoded != secret.as_str() {
                out = out.replace(encoded.as_ref(), "<redacted>");
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn config_from(pairs: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|key| map.get(key).cloned())
    }

    fn creds() -> Vec<(&'static str, &'static str)> {
        vec![
            ("DISPATCHARR_USER", "alice"),
            ("DISPATCHARR_PASSWORD", "secret"),
        ]
    }

    #[test]
    fn defaults_are_stable() {
        let config = config_from(&creds()).unwrap();
        assert_eq!(config.listen.to_string(), DEFAULT_LISTEN);
        assert_eq!(config.dispatcharr_url, DEFAULT_DISPATCHARR_URL);
        assert_eq!(config.upstream_format, UpstreamFormat::Auto);
        assert_eq!(config.upstream_format.resolved(), UpstreamFormat::Ts);
        assert_eq!(config.live_path_template, DEFAULT_LIVE_PATH_TEMPLATE);
        assert_eq!(config.channel_refresh_secs, 300);
        assert_eq!(config.caption_608_channel, Caption608Channel::Cc1);
        assert_eq!(config.caption_708_service, 1);
        assert_eq!(config.segment_secs, 4);
        assert_eq!(config.hls_window, 10);
        assert_eq!(config.vtt_max_cues, 512);
        assert_eq!(config.max_channels, DEFAULT_MAX_CHANNELS);
        assert_eq!(config.linger_secs, 15);
    }

    #[test]
    fn remux_credentials_are_the_fallback() {
        let config =
            config_from(&[("REMUX_XC_USER", "bob"), ("REMUX_XC_PASSWORD", "hunter2")]).unwrap();
        assert_eq!(config.dispatcharr_user, "bob");
        assert_eq!(config.dispatcharr_password, "hunter2");

        // The Dispatcharr-specific names win when both are set.
        let config = config_from(&[
            ("REMUX_XC_USER", "bob"),
            ("REMUX_XC_PASSWORD", "hunter2"),
            ("DISPATCHARR_USER", "alice"),
            ("DISPATCHARR_PASSWORD", "secret"),
        ])
        .unwrap();
        assert_eq!(config.dispatcharr_user, "alice");
        assert_eq!(config.dispatcharr_password, "secret");
    }

    #[test]
    fn credentials_are_required() {
        assert!(matches!(
            config_from(&[]),
            Err(ConfigError::MissingCredentials)
        ));
        assert!(matches!(
            config_from(&[("DISPATCHARR_USER", "alice")]),
            Err(ConfigError::MissingCredentials)
        ));
    }

    #[test]
    fn overrides_are_parsed() {
        let config = config_from(&[
            ("DISPATCHARR_USER", "alice"),
            ("DISPATCHARR_PASSWORD", "secret"),
            ("CAPTIOND_LISTEN", "127.0.0.1:1234"),
            ("DISPATCHARR_URL", "http://tuner:8080/"),
            ("CAPTIOND_UPSTREAM_FORMAT", "hls"),
            ("CAPTIOND_CHANNEL_REFRESH_SECS", "60"),
            ("CAPTION_608_CHANNEL", "CC2"),
            ("CAPTION_708_SERVICE", "2"),
            ("CAPTIOND_SEGMENT_SECS", "2"),
            ("CAPTIOND_HLS_WINDOW", "5"),
            ("CAPTIOND_VTT_MAX_CUES", "10"),
            ("CAPTIOND_MAX_CHANNELS", "20"),
            ("CAPTIOND_LINGER_SECS", "0"),
        ])
        .unwrap();
        assert_eq!(config.listen.to_string(), "127.0.0.1:1234");
        assert_eq!(config.dispatcharr_url, "http://tuner:8080");
        assert_eq!(config.upstream_format, UpstreamFormat::Hls);
        assert_eq!(config.channel_refresh_secs, 60);
        assert_eq!(config.caption_608_channel, Caption608Channel::Cc2);
        assert_eq!(config.caption_708_service, 2);
        assert_eq!(config.segment_secs, 2);
        assert_eq!(config.hls_window, 5);
        assert_eq!(config.vtt_max_cues, 10);
        assert_eq!(config.max_channels, 20);
        assert_eq!(config.linger_secs, 0);
    }

    #[test]
    fn invalid_values_are_rejected() {
        for pairs in [
            vec![("CAPTIOND_LISTEN", "nope")],
            vec![("CAPTIOND_UPSTREAM_FORMAT", "rtmp")],
            vec![("CAPTION_608_CHANNEL", "cc9")],
            vec![("CAPTION_708_SERVICE", "0")],
            vec![("CAPTION_708_SERVICE", "64")],
            vec![("CAPTIOND_SEGMENT_SECS", "0")],
            vec![("CAPTIOND_HLS_WINDOW", "0")],
            vec![("CAPTIOND_CHANNEL_REFRESH_SECS", "x")],
            vec![("CAPTIOND_MAX_CHANNELS", "0")],
            vec![("CAPTIOND_MAX_CHANNELS", "100001")],
        ] {
            let mut all = creds();
            all.extend(pairs);
            assert!(config_from(&all).is_err(), "{all:?}");
        }
    }

    #[test]
    fn urls_expand_the_template() {
        let config = config_from(&[
            ("DISPATCHARR_USER", "alice"),
            ("DISPATCHARR_PASSWORD", "p@ss word"),
            ("DISPATCHARR_URL", "http://tuner:9191"),
        ])
        .unwrap();
        assert_eq!(
            config.live_url(42),
            "http://tuner:9191/live/alice/p%40ss%20word/42.ts"
        );
        assert_eq!(
            config.hls_url(42),
            "http://tuner:9191/live/alice/p%40ss%20word/42.m3u8"
        );
        assert!(
            config
                .api_url("get_live_streams")
                .contains("action=get_live_streams")
        );
    }

    #[test]
    fn custom_path_template_is_honoured() {
        let config = config_from(&[
            ("DISPATCHARR_USER", "alice"),
            ("DISPATCHARR_PASSWORD", "secret"),
            ("CAPTIOND_LIVE_PATH_TEMPLATE", "/xtream/{user}/{pass}/{id}"),
            (
                "CAPTIOND_HLS_PATH_TEMPLATE",
                "/xtream/{user}/{pass}/{id}/hls.m3u8",
            ),
        ])
        .unwrap();
        assert_eq!(
            config.live_url(7),
            "http://dispatcharr:9191/xtream/alice/secret/7"
        );
        assert_eq!(
            config.hls_url(7),
            "http://dispatcharr:9191/xtream/alice/secret/7/hls.m3u8"
        );
    }

    #[test]
    fn password_placeholder_is_not_corrupted_by_pass() {
        let config = config_from(&[
            ("DISPATCHARR_USER", "alice"),
            ("DISPATCHARR_PASSWORD", "secret"),
            (
                "CAPTIOND_LIVE_PATH_TEMPLATE",
                "/live/{user}/{password}/{channel_id}.ts",
            ),
        ])
        .unwrap();
        assert_eq!(
            config.live_url(3),
            "http://dispatcharr:9191/live/alice/secret/3.ts"
        );
    }

    #[test]
    fn token_is_optional_and_parsed() {
        let config = config_from(&creds()).unwrap();
        assert!(config.token.is_empty());
        let mut pairs = creds();
        pairs.push(("CAPTIOND_TOKEN", "s3cret"));
        assert_eq!(config_from(&pairs).unwrap().token, "s3cret");
    }

    #[test]
    fn debug_redacts_secrets() {
        let config = config_from(&[
            ("DISPATCHARR_USER", "alice"),
            ("DISPATCHARR_PASSWORD", "hunter2"),
            ("CAPTIOND_TOKEN", "tok-123"),
        ])
        .unwrap();
        let debug = format!("{config:?}");
        assert!(!debug.contains("hunter2"), "{debug}");
        assert!(!debug.contains("alice"), "{debug}");
        assert!(!debug.contains("tok-123"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }

    #[test]
    fn credentials_are_not_trimmed() {
        let config = config_from(&[
            ("DISPATCHARR_USER", " alice "),
            ("DISPATCHARR_PASSWORD", " pw "),
        ])
        .unwrap();
        assert_eq!(config.dispatcharr_user, " alice ");
        assert_eq!(config.dispatcharr_password, " pw ");
    }

    #[test]
    fn redaction_hides_credentials() {
        let config = config_from(&creds()).unwrap();
        let url = config.live_url(5);
        let redacted = config.redacted_url(&url);
        assert!(!redacted.contains("alice"));
        assert!(!redacted.contains("secret"));
        assert!(redacted.contains("/5.ts"));
    }
}
