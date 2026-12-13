//! The Dispatcharr channel registry.
//!
//! The Xtream channel list is cached for `CAPTIOND_CHANNEL_REFRESH_SECS` and
//! resolved by numeric id or by slug of the channel name. Ids can change when
//! Dispatcharr re-syncs a playlist, so a miss (or an upstream 404) triggers one
//! re-resolve instead of failing forever.
//!
//! The list is kept behind an `Arc` with id and slug indexes built once per
//! refresh, so a resolve clones only the channel it matched.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    config::Config,
    lock, slug,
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

/// The cached list plus the indexes used to resolve it.
struct RegistryState {
    channels: Arc<Vec<Channel>>,
    by_id: HashMap<u32, usize>,
    by_slug: HashMap<String, usize>,
    fetched: Option<Instant>,
}

impl RegistryState {
    fn new(channels: Vec<Channel>, fetched: Option<Instant>) -> Self {
        let channels = Arc::new(channels);
        let mut by_id = HashMap::with_capacity(channels.len());
        let mut by_slug = HashMap::with_capacity(channels.len());
        for (index, channel) in channels.iter().enumerate() {
            // First entry wins for duplicate ids or slugs.
            by_id.entry(channel.id).or_insert(index);
            let channel_slug = slug::slugify(&channel.name);
            if !channel_slug.is_empty() {
                by_slug.entry(channel_slug).or_insert(index);
            }
        }
        Self {
            channels,
            by_id,
            by_slug,
            fetched,
        }
    }

    fn is_fresh(&self, ttl: Duration) -> bool {
        self.fetched.is_some_and(|fetched| fetched.elapsed() < ttl)
    }

    /// Resolves a numeric id or a name slug, cloning only the match.
    fn find(&self, query: &str) -> Option<Channel> {
        let numeric = query.parse::<u32>().ok();
        let query_slug = slug::slugify(query);
        let index = numeric
            .and_then(|id| self.by_id.get(&id).copied())
            .or_else(|| {
                if query_slug.is_empty() {
                    None
                } else {
                    self.by_slug.get(&query_slug).copied()
                }
            })?;
        Some(self.channels[index].clone())
    }

    /// After a 404: the id must still carry the old name, otherwise the id was
    /// reused by a different channel and the old name is the safer identity.
    fn re_resolve(&self, id: u32, name: &str) -> Option<Channel> {
        if let Some(channel) = self.find(&id.to_string())
            && slug::slugify(&channel.name) == slug::slugify(name)
        {
            return Some(channel);
        }
        self.find(name)
    }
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
            state: Mutex::new(RegistryState::new(Vec::new(), None)),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn ttl(&self) -> Duration {
        Duration::from_secs(self.config.channel_refresh_secs)
    }

    fn is_fresh(&self) -> bool {
        lock(&self.state).is_fresh(self.ttl())
    }

    fn can_refresh_now(&self) -> bool {
        let state = lock(&self.state);
        match state.fetched {
            None => true,
            Some(fetched) => fetched.elapsed() >= MIN_REFRESH_INTERVAL,
        }
    }

    fn find(&self, query: &str) -> Option<Channel> {
        lock(&self.state).find(query)
    }

    /// Returns the channel list, refreshing it when the TTL expired.
    pub async fn list(&self) -> Result<Arc<Vec<Channel>>, UpstreamError> {
        if !self.is_fresh() {
            self.refresh().await?;
        }
        Ok(lock(&self.state).channels.clone())
    }

    /// Refreshes the list when the TTL expired.
    pub async fn refresh(&self) -> Result<(), UpstreamError> {
        self.fetch_into_state(false).await
    }

    /// Refreshes even inside the TTL (an upstream 404 is a strong signal that
    /// the playlist was re-synced).
    async fn refresh_forced(&self) -> Result<(), UpstreamError> {
        self.fetch_into_state(true).await
    }

    async fn fetch_into_state(&self, force: bool) -> Result<(), UpstreamError> {
        let _guard = self.refresh_lock.lock().await;
        if !force && self.is_fresh() {
            return Ok(());
        }
        let mut channels = self.upstream.fetch_live_streams().await?;
        if channels.len() > MAX_CHANNELS {
            channels.truncate(MAX_CHANNELS);
        }
        let mut state = lock(&self.state);
        *state = RegistryState::new(channels, Some(Instant::now()));
        Ok(())
    }

    /// Resolves `query` (numeric id or name slug), re-resolving once on a miss.
    pub async fn resolve(&self, query: &str) -> Result<Option<Channel>, UpstreamError> {
        if !self.is_fresh() {
            self.refresh().await?;
        }
        if let Some(channel) = self.find(query) {
            return Ok(Some(channel));
        }
        if self.can_refresh_now() {
            self.refresh_forced().await?;
            return Ok(self.find(query));
        }
        Ok(None)
    }

    /// After an upstream 404: refresh and look the channel up again. The id
    /// must still match the old name; a reused id is not followed.
    pub async fn re_resolve(&self, id: u32, name: &str) -> Result<Option<Channel>, UpstreamError> {
        self.refresh_forced().await?;
        Ok(lock(&self.state).re_resolve(id, name))
    }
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

    fn state(channels: Vec<Channel>) -> RegistryState {
        RegistryState::new(channels, None)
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
        let state = state(vec![channel(12, "BBC One HD"), channel(13, "ITV 1")]);
        assert_eq!(state.find("12").unwrap().id, 12);
        assert_eq!(state.find("bbc-one-hd").unwrap().id, 12);
        assert_eq!(state.find("BBC One HD").unwrap().id, 12);
        assert_eq!(state.find("itv-1").unwrap().id, 13);
        assert!(state.find("14").is_none());
        assert!(state.find("channel-4").is_none());
    }

    #[test]
    fn duplicate_names_keep_the_first_channel() {
        let state = state(vec![channel(1, "News"), channel(2, "News")]);
        assert_eq!(state.find("news").unwrap().id, 1);
        assert_eq!(state.find("2").unwrap().id, 2);
    }

    #[test]
    fn indexes_are_rebuilt_on_replacement() {
        let mut state = state(vec![channel(1, "Old Name")]);
        assert!(state.find("new-name").is_none());
        state = RegistryState::new(vec![channel(1, "New Name")], state.fetched);
        assert!(state.find("old-name").is_none());
        assert_eq!(state.find("new-name").unwrap().id, 1);
    }

    #[test]
    fn re_resolve_does_not_follow_a_reused_id() {
        // Id 1 used to be "News"; it is now "Shopping" and "News" moved to 2.
        let state = state(vec![channel(1, "Shopping"), channel(2, "News")]);
        assert_eq!(state.re_resolve(1, "News").unwrap().id, 2);
        // The id still carries the old name: keep it.
        assert_eq!(state.re_resolve(2, "News").unwrap().id, 2);
        // Nothing matches: give up instead of streaming a different channel.
        assert!(state.re_resolve(1, "Gone").is_none());
    }
}
