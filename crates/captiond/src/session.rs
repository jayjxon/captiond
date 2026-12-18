//! Shared caption sessions.
//!
//! One [`Session`] exists per channel: a supervisor task owns the single
//! upstream connection and feeds every active [`Group`] (one per caption
//! option set) from the same TS bytes. HTTP subscribers attach to a group via a
//! bounded broadcast of cues, so two viewers of a channel never open two
//! upstream streams.
//!
//! A session outlives its last subscriber by `CAPTIOND_LINGER_SECS`, which
//! absorbs client reconnects without churning the (small) upstream stream
//! budget. A stream-limit rejection is transient (the provider's
//! concurrent-stream cap is shared with normal viewing), so it is retried
//! with its own backoff instead of ending the session. Every queue here is
//! bounded, every wait is either timeout-bounded or interruptible by
//! shutdown, and a panicking supervisor still marks the session finished
//! through [`FinishGuard`].

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicI64, AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use caption_core::{
    Caption608Channel, CaptionCue, CaptionEvent, CaptionExtractor, CaptionOptions, CaptionOutput,
};
use futures::StreamExt;
use tokio::sync::{broadcast, watch};
use tracing::{debug, warn};

use crate::{
    channels::{Channel, ChannelRegistry},
    config::{Config, UpstreamFormat},
    lock,
    pts::PtsTracker,
    segmenter::{Segmenter, SubtitleSegment, TICKS_PER_SECOND},
    upstream::{HlsPlaylist, UpstreamClient, UpstreamError},
};

const CUE_BROADCAST_CAPACITY: usize = 256;
const SEGMENT_BROADCAST_CAPACITY: usize = 32;
const MAX_SUBSCRIBERS_PER_SESSION: usize = 64;
/// Distinct caption option sets per session (cc1..cc4 x 708 services).
const MAX_GROUPS_PER_SESSION: usize = 16;
/// Concurrent channel sessions (each owns one upstream connection).
const MAX_SESSIONS: usize = 256;
/// How much recent cue history a late `/vtt` client gets replayed.
const VTT_REPLAY_TICKS: i64 = 15 * TICKS_PER_SECOND;
const BACKOFF_BASE: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Stream-limit rejections are transient (the provider's concurrent-stream
/// cap is shared with normal viewing and channel zapping), so they back off
/// more gently than a hard failure: 5 s doubling to the same 30 s cap.
const STREAM_LIMIT_BACKOFF_BASE: Duration = Duration::from_secs(5);
/// A live stream that sends nothing for this long is considered dead.
const STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// A stream that ends sooner than this is treated as a failure, not a normal
/// end, so an immediate-EOF upstream cannot spin the reconnect loop.
const RAPID_RECONNECT: Duration = Duration::from_secs(5);
/// Pause after a channel id was re-resolved.
const RETRY_PAUSE: Duration = Duration::from_millis(500);

/// Moves a cue from the extractor's timeline onto the session timeline.
fn offset_cue(cue: CaptionCue, timeline_offset: i64) -> CaptionCue {
    CaptionCue {
        start_ticks: cue.start_ticks.saturating_add(timeline_offset),
        end_ticks: cue.end_ticks.saturating_add(timeline_offset),
        text: cue.text,
        position: cue.position,
    }
}

fn backoff(failures: u32) -> Duration {
    BACKOFF_BASE
        .saturating_mul(1u32 << failures.saturating_sub(1).min(5))
        .min(BACKOFF_MAX)
}

/// Whether an upstream error is transient: worth retrying without counting
/// toward the give-up threshold. The stream limit is the provider's
/// concurrent-stream cap, shared with normal viewing, so it clears by itself.
fn is_transient(error: &UpstreamError) -> bool {
    matches!(error, UpstreamError::StreamLimit)
}

/// Pause before retrying a stream-limit rejection: 5 s, doubling, capped at
/// [`BACKOFF_MAX`].
fn stream_limit_backoff(attempts: u32) -> Duration {
    let doublings = attempts.saturating_sub(1).min(3);
    (STREAM_LIMIT_BACKOFF_BASE * (1u32 << doublings)).min(BACKOFF_MAX)
}

/// What to do after a failed pull.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FailureDecision {
    /// Pause before the next attempt.
    pause: Duration,
    /// Stop the session: the ordinary-failure threshold was reached.
    give_up: bool,
}

/// The supervisor's failure bookkeeping.
///
/// Ordinary failures share one count and give up after `max_failures`
/// consecutive tries. Stream-limit rejections are transient: they have their
/// own count, never give up, and back off from 5 s to 30 s. A rejection after
/// a connection had been established restarts that backoff.
#[derive(Debug)]
struct FailurePolicy {
    max_failures: u32,
    failures: u32,
    stream_limits: u32,
}

impl FailurePolicy {
    fn new(max_failures: u32) -> Self {
        Self {
            max_failures: max_failures.max(1),
            failures: 0,
            stream_limits: 0,
        }
    }

    /// Records a failed pull. `connected` is whether the upstream connection
    /// had been established before this failure.
    fn record(&mut self, error: &UpstreamError, connected: bool) -> FailureDecision {
        if is_transient(error) {
            if connected {
                self.stream_limits = 0;
            }
            self.stream_limits = self.stream_limits.saturating_add(1);
            return FailureDecision {
                pause: stream_limit_backoff(self.stream_limits),
                give_up: false,
            };
        }
        self.failures = self.failures.saturating_add(1);
        FailureDecision {
            pause: backoff(self.failures),
            give_up: self.failures >= self.max_failures,
        }
    }

    /// A pull ended normally or the channel was re-resolved: nothing is
    /// failing any more.
    fn reset(&mut self) {
        self.failures = 0;
        self.stream_limits = 0;
    }
}

/// The caption options a group decodes, as a hashable key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct OptionsKey {
    channel: u8,
    service: u8,
}

impl OptionsKey {
    fn new(options: &CaptionOptions) -> Self {
        let channel = match options.channel_608 {
            Caption608Channel::Cc1 => 1,
            Caption608Channel::Cc2 => 2,
            Caption608Channel::Cc3 => 3,
            Caption608Channel::Cc4 => 4,
        };
        Self {
            channel,
            service: options.service_708,
        }
    }
}

/// One extractor + segmenter + broadcast set for a caption option pair.
struct Group {
    options: CaptionOptions,
    extractor: Mutex<CaptionExtractor>,
    cue_tx: broadcast::Sender<CaptionCue>,
    segment_tx: broadcast::Sender<u64>,
    history: Mutex<VecDeque<CaptionCue>>,
    segments: Mutex<Segmenter>,
    subscribers: AtomicUsize,
}

impl Group {
    fn new(options: CaptionOptions, config: &Config) -> Self {
        let (cue_tx, _) = broadcast::channel(CUE_BROADCAST_CAPACITY);
        let (segment_tx, _) = broadcast::channel(SEGMENT_BROADCAST_CAPACITY);
        Self {
            extractor: Mutex::new(CaptionExtractor::new(options)),
            cue_tx,
            segment_tx,
            history: Mutex::new(VecDeque::new()),
            segments: Mutex::new(Segmenter::new(config.segment_secs, config.hls_window)),
            subscribers: AtomicUsize::new(0),
            options,
        }
    }

    fn reset_extractor(&self) {
        *lock(&self.extractor) = CaptionExtractor::new(self.options);
    }

    fn push_output(&self, bytes: &[u8]) -> CaptionOutput {
        lock(&self.extractor).push_ts_output(bytes)
    }

    fn flush_output(&self) -> CaptionOutput {
        lock(&self.extractor).flush_output()
    }

    /// Fans output out to `/vtt` subscribers and the segmenter. Cue times are
    /// on the session timeline (`timeline_offset` continues across
    /// reconnects), while `tracker` knows the current connection's PTS.
    ///
    /// Closed cues feed the WebVTT stream and its history; display-time
    /// events feed the HLS segmenter, so subtitle segments carry text as soon
    /// as it is shown instead of after it is erased.
    fn handle_output(
        &self,
        output: CaptionOutput,
        tracker: &PtsTracker,
        timeline_offset: i64,
        max_cues: usize,
    ) {
        let CaptionOutput { cues, events } = output;
        if !cues.is_empty() {
            let mut history = lock(&self.history);
            for cue in cues {
                let cue = offset_cue(cue, timeline_offset);
                let _ = self.cue_tx.send(cue.clone());
                history.push_back(cue);
                while history.len() > max_cues {
                    history.pop_front();
                }
            }
        }
        if events.is_empty() {
            return;
        }
        let mut segments = lock(&self.segments);
        for event in events {
            let event = match event {
                CaptionEvent::Show { id, cue } => CaptionEvent::Show {
                    id,
                    cue: offset_cue(cue, timeline_offset),
                },
                CaptionEvent::End { id, end_ticks } => CaptionEvent::End {
                    id,
                    end_ticks: end_ticks.saturating_add(timeline_offset),
                },
            };
            segments.push_event(&event, |ticks| tracker.map(ticks - timeline_offset));
        }
        let latest = segments.segments().last().map(|segment| segment.seq);
        drop(segments);
        if let Some(seq) = latest {
            let _ = self.segment_tx.send(seq);
        }
    }

    fn advance(&self, now: i64, tracker: &PtsTracker, timeline_offset: i64) {
        let mut segments = lock(&self.segments);
        segments.advance(now, |ticks| tracker.map(ticks - timeline_offset));
        let latest = segments.segments().last().map(|segment| segment.seq);
        drop(segments);
        if let Some(seq) = latest {
            let _ = self.segment_tx.send(seq);
        }
    }

    fn history(&self, latest_ticks: i64) -> Vec<CaptionCue> {
        let threshold = latest_ticks.saturating_sub(VTT_REPLAY_TICKS);
        let history = lock(&self.history);
        history
            .iter()
            .filter(|cue| cue.end_ticks >= threshold)
            .cloned()
            .collect()
    }
}

struct SubscriberCount {
    count: usize,
    generation: u64,
}

/// A live caption session for one channel.
pub struct Session {
    /// The channel id; it changes when a 404 re-resolve finds a new id.
    channel_id: AtomicU32,
    channel_name: String,
    groups: Mutex<HashMap<OptionsKey, Arc<Group>>>,
    subscribers: Mutex<SubscriberCount>,
    shutdown: watch::Sender<bool>,
    finished: watch::Sender<bool>,
    status: watch::Sender<SessionStatus>,
    latest_ticks: AtomicI64,
    timeline_offset: AtomicI64,
    /// Last upstream HLS media sequence consumed, kept across reconnects so a
    /// replay does not duplicate cues.
    hls_last_seq: Mutex<Option<u64>>,
    linger: Duration,
}

impl Session {
    fn new(channel: &Channel, config: &Config) -> Self {
        let (shutdown, _) = watch::channel(false);
        let (finished, _) = watch::channel(false);
        let (status, _) = watch::channel(SessionStatus::Connecting);
        Self {
            channel_id: AtomicU32::new(channel.id),
            channel_name: channel.name.clone(),
            groups: Mutex::new(HashMap::new()),
            subscribers: Mutex::new(SubscriberCount {
                count: 0,
                generation: 0,
            }),
            shutdown,
            finished,
            status,
            latest_ticks: AtomicI64::new(0),
            timeline_offset: AtomicI64::new(0),
            hls_last_seq: Mutex::new(None),
            linger: Duration::from_secs(config.linger_secs),
        }
    }

    pub fn channel_id(&self) -> u32 {
        self.channel_id.load(Ordering::Relaxed)
    }

    fn groups(&self) -> Vec<Arc<Group>> {
        lock(&self.groups).values().cloned().collect()
    }

    fn reset_extractors(&self) {
        for group in self.groups() {
            group.reset_extractor();
        }
    }

    fn feed(&self, bytes: &[u8], tracker: &PtsTracker, timeline_offset: i64, max_cues: usize) {
        for group in self.groups() {
            let output = group.push_output(bytes);
            group.handle_output(output, tracker, timeline_offset, max_cues);
        }
        if let Some(ticks) = tracker.latest_ticks() {
            let now = ticks.saturating_add(timeline_offset);
            self.latest_ticks.store(now, Ordering::Relaxed);
            for group in self.groups() {
                group.advance(now, tracker, timeline_offset);
            }
        }
    }

    fn flush(&self, tracker: &PtsTracker, timeline_offset: i64, max_cues: usize) {
        for group in self.groups() {
            let output = group.flush_output();
            group.handle_output(output, tracker, timeline_offset, max_cues);
        }
    }

    fn latest_ticks(&self) -> i64 {
        self.latest_ticks.load(Ordering::Relaxed)
    }
}

/// An attached HTTP subscriber; dropping it detaches and may stop the session
/// after the linger period.
pub struct Subscriber {
    session: Arc<Session>,
    group: Arc<Group>,
}

impl Subscriber {
    pub fn cues(&self) -> broadcast::Receiver<CaptionCue> {
        self.group.cue_tx.subscribe()
    }

    pub fn segment_events(&self) -> broadcast::Receiver<u64> {
        self.group.segment_tx.subscribe()
    }

    pub fn finished(&self) -> watch::Receiver<bool> {
        self.session.finished.subscribe()
    }

    pub fn is_finished(&self) -> bool {
        *self.session.finished.borrow()
    }

    pub fn history(&self) -> Vec<CaptionCue> {
        self.group.history(self.session.latest_ticks())
    }

    pub fn playlist(&self) -> String {
        lock(&self.group.segments).playlist()
    }

    pub fn segment(&self, seq: u64) -> Option<SubtitleSegment> {
        lock(&self.group.segments).segment(seq).cloned()
    }

    /// Waits until the session has an upstream connection (or reports why it
    /// does not), so HTTP handlers can answer 502/503 instead of streaming an
    /// empty body.
    async fn wait_ready(&self, timeout: Duration) -> Result<(), AcquireError> {
        let mut status = self.session.status.subscribe();
        let wait = async {
            loop {
                let current = status.borrow().clone();
                match current {
                    SessionStatus::Connecting => {
                        status
                            .changed()
                            .await
                            .map_err(|_| AcquireError::Upstream(FailureKind::Other))?;
                    }
                    SessionStatus::Streaming => return Ok(()),
                    SessionStatus::Failed(kind) => return Err(AcquireError::Upstream(kind)),
                }
            }
        };
        tokio::time::timeout(timeout, wait)
            .await
            .map_err(|_| AcquireError::Timeout)?
    }
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        self.group.subscribers.fetch_sub(1, Ordering::Relaxed);
        let mut subscribers = lock(&self.session.subscribers);
        subscribers.count = subscribers.count.saturating_sub(1);
        if subscribers.count == 0 {
            subscribers.generation = subscribers.generation.wrapping_add(1);
            let generation = subscribers.generation;
            let weak = Arc::downgrade(&self.session);
            let linger = self.session.linger;
            tokio::spawn(async move {
                tokio::time::sleep(linger).await;
                if let Some(session) = weak.upgrade() {
                    let subscribers = lock(&session.subscribers);
                    if subscribers.count == 0 && subscribers.generation == generation {
                        session.shutdown.send_replace(true);
                    }
                }
            });
        }
    }
}

/// Why a subscriber could not attach.
#[derive(Debug, thiserror::Error)]
pub enum AcquireError {
    #[error("too many subscribers on this channel")]
    Limit,
    #[error("upstream did not answer in time")]
    Timeout,
    #[error("upstream error: {0:?}")]
    Upstream(FailureKind),
}

/// A clone-friendly classification of an upstream failure, for the HTTP layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    NotFound,
    Unauthorized,
    StreamLimit,
    Other,
}

impl From<&UpstreamError> for FailureKind {
    fn from(error: &UpstreamError) -> Self {
        match error {
            UpstreamError::NotFound => Self::NotFound,
            UpstreamError::Unauthorized => Self::Unauthorized,
            UpstreamError::StreamLimit => Self::StreamLimit,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone)]
enum SessionStatus {
    Connecting,
    Streaming,
    Failed(FailureKind),
}

/// Owns every live session, keyed by channel id.
pub struct SessionManager {
    config: Arc<Config>,
    registry: Arc<ChannelRegistry>,
    upstream: UpstreamClient,
    sessions: Arc<Mutex<HashMap<u32, Arc<Session>>>>,
}

impl SessionManager {
    pub fn new(
        config: Arc<Config>,
        registry: Arc<ChannelRegistry>,
        upstream: UpstreamClient,
    ) -> Self {
        Self {
            config,
            registry,
            upstream,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Attaches to the channel's session, starting it (and its upstream
    /// connection) if needed, and waits for the connection to be ready.
    pub async fn acquire(
        &self,
        channel: &Channel,
        options: CaptionOptions,
    ) -> Result<Subscriber, AcquireError> {
        let subscriber = self.attach(channel, options)?;
        subscriber
            .wait_ready(Duration::from_secs(self.config.request_timeout_secs))
            .await?;
        Ok(subscriber)
    }

    /// Read-only attach for playlist/segment requests: never starts a session
    /// or a group, and never waits for the upstream.
    pub fn peek(&self, channel: &Channel, options: CaptionOptions) -> Option<Subscriber> {
        let key = OptionsKey::new(&options);
        let sessions = lock(&self.sessions);
        let session = sessions.get(&channel.id)?;
        if *session.finished.borrow() || *session.shutdown.borrow() {
            return None;
        }
        let group = lock(&session.groups).get(&key).cloned()?;
        {
            let mut subscribers = lock(&session.subscribers);
            if subscribers.count >= MAX_SUBSCRIBERS_PER_SESSION {
                return None;
            }
            subscribers.count = subscribers.count.saturating_add(1);
            subscribers.generation = subscribers.generation.wrapping_add(1);
        }
        group.subscribers.fetch_add(1, Ordering::Relaxed);
        Some(Subscriber {
            session: session.clone(),
            group,
        })
    }

    fn attach(
        &self,
        channel: &Channel,
        options: CaptionOptions,
    ) -> Result<Subscriber, AcquireError> {
        let key = OptionsKey::new(&options);
        let mut sessions = lock(&self.sessions);
        let reuse = sessions
            .get(&channel.id)
            .filter(|session| !*session.finished.borrow() && !*session.shutdown.borrow());
        let session = match reuse {
            Some(session) => session.clone(),
            None => {
                if sessions.len() >= MAX_SESSIONS {
                    sessions.retain(|_, session| {
                        !*session.finished.borrow() && !*session.shutdown.borrow()
                    });
                    if sessions.len() >= MAX_SESSIONS {
                        return Err(AcquireError::Limit);
                    }
                }
                let session = Arc::new(Session::new(channel, &self.config));
                sessions.insert(channel.id, session.clone());
                spawn_supervisor(
                    session.clone(),
                    self.config.clone(),
                    self.registry.clone(),
                    self.upstream.clone(),
                    Arc::downgrade(&self.sessions),
                );
                session
            }
        };
        let group = {
            let mut groups = lock(&session.groups);
            if !groups.contains_key(&key) && groups.len() >= MAX_GROUPS_PER_SESSION {
                // Evict an unused option set before refusing.
                let idle = groups
                    .iter()
                    .find(|(_, group)| group.subscribers.load(Ordering::Relaxed) == 0)
                    .map(|(key, _)| *key);
                match idle {
                    Some(idle) => {
                        groups.remove(&idle);
                    }
                    None => return Err(AcquireError::Limit),
                }
            }
            let group = match groups.get(&key) {
                Some(group) => group.clone(),
                None => {
                    let group = Arc::new(Group::new(options, &self.config));
                    groups.insert(key, group.clone());
                    group
                }
            };
            // Count while holding the map lock, so eviction cannot orphan us.
            group.subscribers.fetch_add(1, Ordering::Relaxed);
            group
        };
        {
            let mut subscribers = lock(&session.subscribers);
            if subscribers.count >= MAX_SUBSCRIBERS_PER_SESSION {
                group.subscribers.fetch_sub(1, Ordering::Relaxed);
                return Err(AcquireError::Limit);
            }
            subscribers.count = subscribers.count.saturating_add(1);
            subscribers.generation = subscribers.generation.wrapping_add(1);
        }
        drop(sessions);
        Ok(Subscriber { session, group })
    }
}

/// Marks the session finished and removes it from the manager map, even if
/// the supervisor panicked.
struct FinishGuard {
    session: Arc<Session>,
    sessions: Weak<Mutex<HashMap<u32, Arc<Session>>>>,
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        self.session.finished.send_replace(true);
        if let Some(sessions) = self.sessions.upgrade() {
            let mut sessions = lock(&sessions);
            let id = self.session.channel_id();
            if sessions
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, &self.session))
            {
                sessions.remove(&id);
            }
        }
    }
}

fn spawn_supervisor(
    session: Arc<Session>,
    config: Arc<Config>,
    registry: Arc<ChannelRegistry>,
    upstream: UpstreamClient,
    sessions: Weak<Mutex<HashMap<u32, Arc<Session>>>>,
) {
    tokio::spawn(async move {
        let guard = FinishGuard {
            session: session.clone(),
            sessions: sessions.clone(),
        };
        supervise(session, config, registry, upstream, sessions).await;
        drop(guard);
    });
}

enum PullOutcome {
    /// Shutdown was requested.
    Stopped,
    /// The upstream ended the stream cleanly; reconnect with a pause.
    Ended,
    /// The channel was re-resolved; retry with the new identity.
    Retry {
        id: Option<u32>,
        name: Option<String>,
    },
    Failed(UpstreamError),
}

async fn wait_shutdown(session: &Session) -> bool {
    let mut shutdown = session.shutdown.subscribe();
    if *shutdown.borrow() {
        return true;
    }
    shutdown.changed().await.is_ok() && *shutdown.borrow()
}

/// Sleeps, returning false when shutdown interrupted the sleep.
async fn sleep_or_shutdown(session: &Session, duration: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => true,
        _ = wait_shutdown(session) => false,
    }
}

/// Moves a session from `old_id` to `new_id` in the manager map (unless a
/// live session already serves the new id).
fn rekey(
    sessions: &Weak<Mutex<HashMap<u32, Arc<Session>>>>,
    session: &Arc<Session>,
    old_id: u32,
    new_id: u32,
) {
    session.channel_id.store(new_id, Ordering::Relaxed);
    if old_id == new_id {
        return;
    }
    let Some(sessions) = sessions.upgrade() else {
        return;
    };
    let mut sessions = lock(&sessions);
    if sessions
        .get(&old_id)
        .is_some_and(|current| Arc::ptr_eq(current, session))
    {
        sessions.remove(&old_id);
    }
    let vacant = sessions
        .get(&new_id)
        .is_none_or(|current| *current.finished.borrow() || *current.shutdown.borrow());
    if vacant {
        sessions.insert(new_id, session.clone());
    }
}

async fn supervise(
    session: Arc<Session>,
    config: Arc<Config>,
    registry: Arc<ChannelRegistry>,
    upstream: UpstreamClient,
    sessions: Weak<Mutex<HashMap<u32, Arc<Session>>>>,
) {
    let mut policy = FailurePolicy::new(config.upstream_max_failures);
    let mut channel_id = session.channel_id();
    let mut channel_name = session.channel_name.clone();
    loop {
        if *session.shutdown.borrow() {
            break;
        }
        session.status.send_replace(SessionStatus::Connecting);
        let started = tokio::time::Instant::now();
        let outcome = pull(
            &session,
            &config,
            &registry,
            &upstream,
            channel_id,
            &channel_name,
        )
        .await;
        match outcome {
            PullOutcome::Stopped => break,
            PullOutcome::Ended => {
                // A stream that ends immediately must not spin the loop.
                let rapid = started.elapsed() < RAPID_RECONNECT;
                if rapid {
                    policy.failures = policy.failures.saturating_add(1);
                } else {
                    policy.reset();
                }
                debug!(channel = channel_id, rapid, "upstream stream ended");
                if rapid && policy.failures >= config.upstream_max_failures {
                    warn!(
                        channel = channel_id,
                        "upstream keeps ending immediately, giving up"
                    );
                    break;
                }
                let pause = if rapid {
                    backoff(policy.failures)
                } else {
                    Duration::from_secs(1)
                };
                if !sleep_or_shutdown(&session, pause).await {
                    break;
                }
            }
            PullOutcome::Retry { id, name } => {
                if let Some(new_id) = id
                    && new_id != channel_id
                {
                    rekey(&sessions, &session, channel_id, new_id);
                    channel_id = new_id;
                }
                if let Some(name) = name {
                    channel_name = name;
                }
                policy.reset();
                if !sleep_or_shutdown(&session, RETRY_PAUSE).await {
                    break;
                }
            }
            PullOutcome::Failed(error) => {
                // The status tells whether this pull had a live connection
                // before failing, which restarts the stream-limit backoff.
                let connected = matches!(*session.status.borrow(), SessionStatus::Streaming);
                let decision = policy.record(&error, connected);
                let kind = FailureKind::from(&error);
                if decision.give_up {
                    session.status.send_replace(SessionStatus::Failed(kind));
                    warn!(
                        channel = channel_id,
                        failures = policy.failures,
                        error = %error,
                        "giving up after repeated upstream failures"
                    );
                    break;
                }
                if is_transient(&error) {
                    // Waiting for a stream slot is not a failure of the
                    // session: stay Connecting so subscribers keep the last
                    // served segments and a new acquire waits rather than
                    // getting an immediate error.
                    session.status.send_replace(SessionStatus::Connecting);
                    warn!(
                        channel = channel_id,
                        attempts = policy.stream_limits,
                        error = %error,
                        pause = ?decision.pause,
                        "upstream stream limit reached, retrying"
                    );
                } else {
                    session.status.send_replace(SessionStatus::Failed(kind));
                    warn!(
                        channel = channel_id,
                        failures = policy.failures,
                        error = %error,
                        "upstream pull failed"
                    );
                }
                if !sleep_or_shutdown(&session, decision.pause).await {
                    break;
                }
            }
        }
    }
}

async fn pull(
    session: &Session,
    config: &Config,
    registry: &ChannelRegistry,
    upstream: &UpstreamClient,
    channel_id: u32,
    channel_name: &str,
) -> PullOutcome {
    // A reconnect restarts the extractor's PTS clock at zero. Continue the
    // session timeline where it stopped so segment sequence numbers and cue
    // times stay monotonic.
    let previous = session.latest_ticks();
    let timeline_offset = if previous > 0 {
        previous.saturating_add(1)
    } else {
        0
    };
    session
        .timeline_offset
        .store(timeline_offset, Ordering::Relaxed);
    session.reset_extractors();
    let mut tracker = PtsTracker::new();
    match config.upstream_format.resolved() {
        UpstreamFormat::Hls => {
            pull_hls(
                session,
                config,
                registry,
                upstream,
                channel_id,
                channel_name,
                &mut tracker,
                timeline_offset,
            )
            .await
        }
        _ => {
            pull_ts(
                session,
                config,
                registry,
                upstream,
                channel_id,
                channel_name,
                &mut tracker,
                timeline_offset,
            )
            .await
        }
    }
}

/// One re-resolve attempt after an upstream 404.
async fn resolve_404(
    registry: &ChannelRegistry,
    channel_id: u32,
    channel_name: &str,
) -> PullOutcome {
    match registry.re_resolve(channel_id, channel_name).await {
        Ok(Some(channel)) if channel.id != channel_id || channel.name != channel_name => {
            PullOutcome::Retry {
                id: Some(channel.id),
                name: Some(channel.name),
            }
        }
        Ok(_) => PullOutcome::Failed(UpstreamError::NotFound),
        Err(error) => PullOutcome::Failed(error),
    }
}

/// Opens a connection while staying interruptible by shutdown.
async fn open_ts(
    session: &Session,
    upstream: &UpstreamClient,
    channel_id: u32,
) -> Result<Option<reqwest::Response>, UpstreamError> {
    tokio::select! {
        _ = wait_shutdown(session) => Ok(None),
        result = upstream.open_live_ts(channel_id) => result.map(Some),
    }
}

async fn open_playlist(
    session: &Session,
    upstream: &UpstreamClient,
    channel_id: u32,
) -> Result<Option<HlsPlaylist>, UpstreamError> {
    tokio::select! {
        _ = wait_shutdown(session) => Ok(None),
        result = upstream.fetch_hls_playlist(channel_id) => result.map(Some),
    }
}

async fn open_segment(
    session: &Session,
    upstream: &UpstreamClient,
    url: &str,
) -> Result<Option<reqwest::Response>, UpstreamError> {
    tokio::select! {
        _ = wait_shutdown(session) => Ok(None),
        result = upstream.open_url(url) => result.map(Some),
    }
}

#[allow(clippy::too_many_arguments)]
async fn pull_ts(
    session: &Session,
    config: &Config,
    registry: &ChannelRegistry,
    upstream: &UpstreamClient,
    channel_id: u32,
    channel_name: &str,
    tracker: &mut PtsTracker,
    timeline_offset: i64,
) -> PullOutcome {
    let response = match open_ts(session, upstream, channel_id).await {
        Ok(Some(response)) => response,
        Ok(None) => return PullOutcome::Stopped,
        Err(UpstreamError::NotFound) => {
            return resolve_404(registry, channel_id, channel_name).await;
        }
        Err(error) => return PullOutcome::Failed(error),
    };
    session.status.send_replace(SessionStatus::Streaming);
    let mut stream = response.bytes_stream();
    let mut shutdown = session.shutdown.subscribe();
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_ok() && *shutdown.borrow() {
                    return PullOutcome::Stopped;
                }
            }
            chunk = tokio::time::timeout(STALL_TIMEOUT, stream.next()) => {
                match chunk {
                    Err(_) => return PullOutcome::Failed(UpstreamError::Network("stream stalled")),
                    Ok(None) => {
                        session.flush(tracker, timeline_offset, config.vtt_max_cues);
                        return PullOutcome::Ended;
                    }
                    Ok(Some(Err(_))) => return PullOutcome::Failed(UpstreamError::Network("stream error")),
                    Ok(Some(Ok(bytes))) => {
                        tracker.scan(&bytes);
                        session.feed(&bytes, tracker, timeline_offset, config.vtt_max_cues);
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn pull_hls(
    session: &Session,
    config: &Config,
    registry: &ChannelRegistry,
    upstream: &UpstreamClient,
    channel_id: u32,
    channel_name: &str,
    tracker: &mut PtsTracker,
    timeline_offset: i64,
) -> PullOutcome {
    // Consumed sequence numbers survive reconnects; a restarted upstream
    // playlist (lower media sequence) is treated as a new stream.
    let mut last_seq = *lock(&session.hls_last_seq);
    let mut last_progress = tokio::time::Instant::now();
    loop {
        if *session.shutdown.borrow() {
            return PullOutcome::Stopped;
        }
        let playlist = match open_playlist(session, upstream, channel_id).await {
            Ok(Some(playlist)) => playlist,
            Ok(None) => return PullOutcome::Stopped,
            Err(UpstreamError::NotFound) => {
                return resolve_404(registry, channel_id, channel_name).await;
            }
            Err(error) => return PullOutcome::Failed(error),
        };
        session.status.send_replace(SessionStatus::Streaming);
        if playlist
            .last_seq()
            .is_some_and(|last| last_seq.is_some_and(|seen| last < seen))
        {
            last_seq = None;
            *lock(&session.hls_last_seq) = None;
        }
        let pause = Duration::from_secs(playlist.target_duration.clamp(1, 10)) / 2;
        let mut new_segments = 0;
        for segment in playlist.segments {
            if last_seq.is_some_and(|last| segment.seq <= last) {
                continue;
            }
            let response = match open_segment(session, upstream, &segment.url).await {
                Ok(Some(response)) => response,
                Ok(None) => return PullOutcome::Stopped,
                Err(error) => return PullOutcome::Failed(error),
            };
            let mut stream = response.bytes_stream();
            let mut shutdown = session.shutdown.subscribe();
            loop {
                tokio::select! {
                    changed = shutdown.changed() => {
                        if changed.is_ok() && *shutdown.borrow() {
                            return PullOutcome::Stopped;
                        }
                    }
                    chunk = tokio::time::timeout(STALL_TIMEOUT, stream.next()) => {
                        match chunk {
                            Err(_) => return PullOutcome::Failed(UpstreamError::Network("segment stalled")),
                            Ok(None) => break,
                            Ok(Some(Err(_))) => return PullOutcome::Failed(UpstreamError::Network("stream error")),
                            Ok(Some(Ok(bytes))) => {
                                tracker.scan(&bytes);
                                session.feed(&bytes, tracker, timeline_offset, config.vtt_max_cues);
                            }
                        }
                    }
                }
            }
            last_seq = Some(segment.seq);
            *lock(&session.hls_last_seq) = last_seq;
            new_segments += 1;
            last_progress = tokio::time::Instant::now();
        }
        if last_progress.elapsed() > STALL_TIMEOUT {
            return PullOutcome::Failed(UpstreamError::Network("hls playlist stopped advancing"));
        }
        if playlist.end_list {
            session.flush(tracker, timeline_offset, config.vtt_max_cues);
            return PullOutcome::Ended;
        }
        let pause = if new_segments > 0 {
            Duration::from_millis(250)
        } else {
            pause
        };
        if !sleep_or_shutdown(session, pause).await {
            return PullOutcome::Stopped;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn network() -> UpstreamError {
        UpstreamError::Network("timeout")
    }

    #[test]
    fn only_the_stream_limit_is_transient() {
        assert!(is_transient(&UpstreamError::StreamLimit));
        for error in [
            UpstreamError::NotFound,
            UpstreamError::Unauthorized,
            UpstreamError::Status(500),
            network(),
            UpstreamError::Invalid("bad".to_string()),
        ] {
            assert!(!is_transient(&error), "{error:?}");
        }
    }

    #[test]
    fn stream_limit_backoff_starts_at_five_seconds_and_caps_at_thirty() {
        assert_eq!(stream_limit_backoff(0), Duration::from_secs(5));
        assert_eq!(stream_limit_backoff(1), Duration::from_secs(5));
        assert_eq!(stream_limit_backoff(2), Duration::from_secs(10));
        assert_eq!(stream_limit_backoff(3), Duration::from_secs(20));
        assert_eq!(stream_limit_backoff(4), Duration::from_secs(30));
        assert_eq!(stream_limit_backoff(u32::MAX), Duration::from_secs(30));
    }

    #[test]
    fn stream_limit_never_exhausts_the_failure_threshold() {
        let mut policy = FailurePolicy::new(2);
        for _ in 0..20 {
            let decision = policy.record(&UpstreamError::StreamLimit, false);
            assert!(!decision.give_up, "a stream limit is transient");
        }
        assert_eq!(policy.failures, 0, "it has its own counter");
        // Ordinary errors are neither diluted nor advanced by that streak.
        assert!(!policy.record(&network(), false).give_up);
        let decision = policy.record(&network(), false);
        assert!(decision.give_up, "a non-StreamLimit error still gives up");
        assert_eq!(decision.pause, backoff(2));
    }

    #[test]
    fn a_connected_stream_limit_restarts_the_backoff() {
        let mut policy = FailurePolicy::new(3);
        for _ in 0..5 {
            policy.record(&UpstreamError::StreamLimit, false);
        }
        assert_eq!(
            policy.record(&UpstreamError::StreamLimit, false).pause,
            Duration::from_secs(30)
        );
        // A rejection after a served connection starts over.
        assert_eq!(
            policy.record(&UpstreamError::StreamLimit, true).pause,
            Duration::from_secs(5)
        );
    }

    #[test]
    fn ordinary_failures_keep_their_own_backoff() {
        let mut policy = FailurePolicy::new(5);
        assert_eq!(policy.record(&network(), false).pause, backoff(1));
        // A stream limit in between does not touch that count.
        policy.record(&UpstreamError::StreamLimit, false);
        assert_eq!(policy.record(&network(), false).pause, backoff(2));
        policy.reset();
        assert_eq!(policy.record(&network(), false).pause, backoff(1));
    }
}
