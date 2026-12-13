//! The Dispatcharr channel registry.
//!
//! The Xtream channel list is cached for `CAPTIOND_CHANNEL_REFRESH_SECS` and
//! resolved by numeric id or by slug of the channel name. Ids can change when
//! Dispatcharr re-syncs a playlist, so a miss (or an upstream 404) triggers one
//! re-resolve instead of failing forever.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    config::Config,
    slug,
    upstream::{UpstreamClient, UpstreamError},
};

/// Hard cap on the channel list, so a hostile upstream cannot exhaust memory.
const MAX_CHANNELS: usize = 5000;
/// Don't hammer the upstream when clients ask for unknown channels.
const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

fn de_opt_i64<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(match value {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.parse().ok(),
        _ => None,
    })
}

fn de_u32<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let value = Value::deserialize(deserializer)?;
    let number = match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    };
    number
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| serde::de::Error::custom("expected a channel id"))
}

/// One channel as Dispatcharr reports it.
#[derive(Debug, Clone, Deserialize)]
pub struct Channel {
    #[serde(rename = "stream_id", deserialize_with = "de_u32")]
    pub id: u32,
    #[serde(default)]
    pub name: String,
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub num: Option<i64>,
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub category_id: Option<i64>,
    #[serde(default, rename = "stream_icon")]
    pub icon: Option<String>,
}

impl Channel {
    pub fn slug(&self) -> String {
        slug::slugify(&self.name)
    }

    pub fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id,
            name: self.name.clone(),
            num: self.num,
            slug: self.slug(),
        }
    }
}

/// The public view of a channel (`GET /channels`).
#[derive(Debug, Clone, Serialize)]
pub struct ChannelInfo {
    pub id: u32,
    pub name: String,
    pub num: Option<i64>,
    pub slug: String,
}

struct RegistryState {
    channels: Vec<Channel>,
    fetched: Option<Instant>,
}

/// Cached, slug-addressable channel list.
pub struct ChannelRegistry {
    config: Arc<Config>,
    upstream: UpstreamClient,
    state: Mutex<RegistryState>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl ChannelRegistry {
    pub fn new(config: Arc<Config>, upstream: UpstreamClient) -> Self {
        Self {
            config,
            upstream,
            state: Mutex::new(RegistryState {
                channels: Vec::new(),
                fetched: None,
            }),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn cached(&self) -> Vec<Channel> {
        self.state.lock().expect("registry lock").channels.clone()
    }

    fn is_fresh(&self) -> bool {
        let state = self.state.lock().expect("registry lock");
        state.fetched.is_some_and(|fetched| {
            fetched.elapsed() < Duration::from_secs(self.config.channel_refresh_secs)
        })
    }

    fn can_refresh_now(&self) -> bool {
        let state = self.state.lock().expect("registry lock");
        match state.fetched {
            None => true,
            Some(fetched) => fetched.elapsed() >= MIN_REFRESH_INTERVAL,
        }
    }

    /// Returns the channel list, refreshing it when the TTL expired.
    pub async fn list(&self) -> Result<Vec<Channel>, UpstreamError> {
        if !self.is_fresh() {
            self.refresh().await?;
        }
        Ok(self.cached())
    }

    /// Refreshes the list, unless another refresh is already running or the
    /// list was fetched moments ago.
    pub async fn refresh(&self) -> Result<(), UpstreamError> {
        let _guard = self.refresh_lock.lock().await;
        if self.is_fresh() {
            return Ok(());
        }
        let mut channels = self.upstream.fetch_live_streams().await?;
        if channels.len() > MAX_CHANNELS {
            channels.truncate(MAX_CHANNELS);
        }
        let mut state = self.state.lock().expect("registry lock");
        state.channels = channels;
        state.fetched = Some(Instant::now());
        Ok(())
    }

    /// Resolves `query` (numeric id or name slug), re-resolving once on a miss.
    pub async fn resolve(&self, query: &str) -> Result<Option<Channel>, UpstreamError> {
        let channels = self.list().await?;
        if let Some(channel) = find_channel(&channels, query) {
            return Ok(Some(channel));
        }
        if self.can_refresh_now() {
            self.refresh().await?;
            return Ok(find_channel(&self.cached(), query));
        }
        Ok(None)
    }

    /// After an upstream 404: refresh and look the channel up again, by id
    /// first and then by its old name (the id may have changed on re-sync).
    pub async fn re_resolve(&self, id: u32, name: &str) -> Result<Option<Channel>, UpstreamError> {
        if self.can_refresh_now() {
            self.refresh().await?;
        }
        let channels = self.cached();
        Ok(find_channel(&channels, &id.to_string()).or_else(|| find_channel(&channels, name)))
    }
}

/// Finds a channel by numeric id or by slug of its name.
pub fn find_channel(channels: &[Channel], query: &str) -> Option<Channel> {
    channels
        .iter()
        .find(|channel| slug::matches(query, channel.id, &channel.name))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(id: u32, name: &str) -> Channel {
        Channel {
            id,
            name: name.to_string(),
            num: Some(id as i64),
            category_id: Some(1),
            icon: None,
        }
    }

    #[test]
    fn xtream_json_is_tolerant_of_types() {
        let json = r#"[
            {"stream_id": 12, "name": "BBC One HD", "num": 1, "category_id": "5", "stream_icon": "http://x/i.png"},
            {"stream_id": "13", "name": "ITV", "num": "2", "category_id": 6}
        ]"#;
        let channels: Vec<Channel> = serde_json::from_str(json).unwrap();
        assert_eq!(channels[0].id, 12);
        assert_eq!(channels[0].num, Some(1));
        assert_eq!(channels[0].category_id, Some(5));
        assert_eq!(channels[1].id, 13);
        assert_eq!(channels[1].num, Some(2));
    }

    #[test]
    fn finds_by_id_and_slug() {
        let channels = vec![channel(12, "BBC One HD"), channel(13, "ITV 1")];
        assert_eq!(find_channel(&channels, "12").unwrap().id, 12);
        assert_eq!(find_channel(&channels, "bbc-one-hd").unwrap().id, 12);
        assert_eq!(find_channel(&channels, "BBC One HD").unwrap().id, 12);
        assert_eq!(find_channel(&channels, "itv-1").unwrap().id, 13);
        assert!(find_channel(&channels, "14").is_none());
        assert!(find_channel(&channels, "channel-4").is_none());
    }
}
