//! CEA-608/708 closed-caption extraction from MPEG-TS streams.
//!
//! Captions in live IPTV are embedded in the H.264 video (ATSC A/53 `cc_data`
//! in SEI user data, or a private-data caption PID), not carried as subtitle
//! streams. This crate demuxes MPEG-TS ([`ts`]), scans H.264 SEI NALs
//! ([`h264`]), decodes CEA-608 ([`cea608`]) and CEA-708 ([`cea708`]), and emits
//! timed text ([`CaptionCue`], WebVTT/SRT). Video is never decoded or
//! re-encoded.
//!
//! The public entry point is [`CaptionExtractor`]:
//!
//! ```
//! use caption_core::{CaptionExtractor, CaptionOptions};
//! let mut extractor = CaptionExtractor::new(CaptionOptions::default());
//! let cues = extractor.push_ts(&[]); // feed TS bytes as they arrive
//! let rest = extractor.flush();
//! assert!(cues.is_empty() && rest.is_empty());
//! ```
//!
//! # Provenance
//!
//! Snapshot of the `captions` module from the Remux repository
//! (`jayjxon/remux`), branch `feat/cea608-708-captions` at commit `dd874ef7`,
//! taken on 2026-12-12. The source was a moving target (still being edited
//! upstream); this copy is a point-in-time snapshot, not a live mirror.

pub mod cea608;
pub mod cea708;
pub mod h264;
pub mod ts;

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashSet, VecDeque},
    sync::atomic::{AtomicU64, Ordering},
};

use h264::CcSink;
use serde::{Deserialize, Serialize};

/// Ticks per second: MPEG-TS PTS is a 90 kHz clock.
pub const TICKS_PER_SECOND: i64 = 90_000;
/// Mask of the 33-bit MPEG-TS timestamp.
pub const PTS_MASK: u64 = (1 << 33) - 1;
/// Completed cues kept before the oldest are dropped.
const MAX_CUES: usize = 512;
/// How far a displayed caption is provisionally kept on screen before more
/// caption data is seen. Continuations extend it; an erase clips it.
pub const PROVISIONAL_TICKS: i64 = TICKS_PER_SECOND;
/// How long one word may keep growing before its pieces are emitted anyway:
/// a slow word must not hold the caption back.
const WORD_BUILD_TICKS: i64 = TICKS_PER_SECOND;

/// The CEA-608 channel to render.
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::EnumString,
    strum_macros::Display,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum Caption608Channel {
    #[default]
    Cc1,
    Cc2,
    Cc3,
    Cc4,
}

impl Caption608Channel {
    pub fn channel(self) -> cea608::Channel {
        match self {
            Caption608Channel::Cc1 => cea608::Channel::Cc1,
            Caption608Channel::Cc2 => cea608::Channel::Cc2,
            Caption608Channel::Cc3 => cea608::Channel::Cc3,
            Caption608Channel::Cc4 => cea608::Channel::Cc4,
        }
    }
}

/// What the extractor decodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptionOptions {
    /// Master switch. When off, input is consumed but nothing is decoded.
    pub enabled: bool,
    /// CEA-708 caption service (1–63); 1 is the primary service.
    pub service_708: u8,
    /// CEA-608 channel to render.
    pub channel_608: Caption608Channel,
}

impl Default for CaptionOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            service_708: 1,
            channel_608: Caption608Channel::Cc1,
        }
    }
}

/// How a caption is aligned within its box.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CaptionAlign {
    /// Left-aligned (the default when nothing says otherwise).
    #[default]
    Start,
    Center,
    End,
}

impl CaptionAlign {
    /// The WebVTT `align:` keyword.
    pub fn as_str(self) -> &'static str {
        match self {
            CaptionAlign::Start => "start",
            CaptionAlign::Center => "center",
            CaptionAlign::End => "end",
        }
    }
}

/// Where a caption sits on screen, in percent of the video rectangle.
///
/// The decoders fill this from the CEA-608 screen grid or the CEA-708 window
/// anchor. Percentages are clamped to `0..=100` and the cue box is kept inside
/// the screen, so the values are always valid WebVTT cue settings.
///
/// `column_pct` follows WebVTT's `position` semantics: it is the anchor the
/// cue box is aligned to, not always its left edge. With `align:start` the box
/// extends right from it, with `align:center` it is symmetric around it, and
/// with `align:end` it extends left from it (the anchor is the right edge).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CaptionPosition {
    /// Top of the caption box, as a percentage from the top of the screen.
    pub line_pct: u8,
    /// WebVTT `position` anchor in percent: left edge, centre or right edge,
    /// depending on `align`.
    pub column_pct: u8,
    /// Width of the caption box in percent.
    pub width_pct: u8,
    pub align: CaptionAlign,
}

impl CaptionPosition {
    /// Builds a position, clamping every percentage and keeping the cue box
    /// inside `0..=100` according to `align`:
    ///
    /// - `start`: the anchor is the left edge, so the width is cut at the
    ///   right edge;
    /// - `center`: the anchor is the centre, so the box is slid sideways
    ///   when it would overhang either edge;
    /// - `end`: the anchor is the right edge, so the box is slid right when
    ///   it would start left of the screen.
    ///
    /// Sliding rather than shrinking keeps the text extent for centred and
    /// right-aligned boxes; only a start-anchored box shrinks, because its
    /// anchor (the text's left edge) is the part that must not move.
    pub fn new(line_pct: u8, column_pct: u8, width_pct: u8, align: CaptionAlign) -> Self {
        let line_pct = line_pct.min(100);
        let mut column_pct = column_pct.min(100);
        let mut width_pct = width_pct.min(100);
        match align {
            CaptionAlign::Start => width_pct = width_pct.min(100 - column_pct),
            CaptionAlign::Center => {
                let left = width_pct / 2;
                let right = width_pct - left;
                column_pct = column_pct.clamp(left, 100 - right);
            }
            CaptionAlign::End => column_pct = column_pct.max(width_pct),
        }
        Self {
            line_pct,
            column_pct,
            width_pct,
            align,
        }
    }
}

/// One timed caption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptionCue {
    /// Start in 90 kHz ticks, relative to the first timestamp seen.
    pub start_ticks: i64,
    /// End in 90 kHz ticks, relative to the first timestamp seen.
    pub end_ticks: i64,
    /// The caption text, lines separated by `\n`.
    pub text: String,
    /// Where the caption is displayed, when the decoder knows.
    pub position: Option<CaptionPosition>,
}

impl CaptionCue {
    /// A cue with no known position: rendered exactly like before positions
    /// existed.
    pub fn new(start_ticks: i64, end_ticks: i64, text: impl Into<String>) -> Self {
        Self {
            start_ticks,
            end_ticks,
            text: text.into(),
            position: None,
        }
    }

    pub fn with_position(mut self, position: Option<CaptionPosition>) -> Self {
        self.position = position;
        self
    }

    pub fn start_seconds(&self) -> f64 {
        self.start_ticks as f64 / TICKS_PER_SECOND as f64
    }

    pub fn end_seconds(&self) -> f64 {
        self.end_ticks as f64 / TICKS_PER_SECOND as f64
    }

    pub fn duration_ticks(&self) -> i64 {
        self.end_ticks - self.start_ticks
    }
}

/// Identity of one displayed caption. Every piece emitted while that caption
/// stays on screen shares it, so an early end can amend them together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CueId(pub u64);

/// A display-time caption event.
///
/// [`CaptionCue`] is only complete once a caption ends, so it arrives after
/// the text was shown. These events are emitted as soon as text is visible:
/// a [`Show`](CaptionEvent::Show) covers the text from its start with a
/// provisional end, and an [`End`](CaptionEvent::End) finalises it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptionEvent {
    /// The caption is visible over `cue`'s range. Its end is provisional: a
    /// later `Show` with the same id continues it, an `End` clips it.
    Show { id: CueId, cue: CaptionCue },
    /// The caption ended at `end_ticks`; anything after it is not displayed.
    End { id: CueId, end_ticks: i64 },
}

/// Cues and display-time events produced by one feed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CaptionOutput {
    /// Closed captions, suitable for `/vtt` history and legacy consumers.
    pub cues: Vec<CaptionCue>,
    /// Display-time events, for consumers that deliver captions live.
    pub events: Vec<CaptionEvent>,
}

fn format_timestamp(ticks: i64, vtt: bool) -> String {
    let ticks = ticks.max(0);
    let total_ms = (ticks * 1000 + TICKS_PER_SECOND / 2) / TICKS_PER_SECOND;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let m = (total_s / 60) % 60;
    let h = total_s / 3600;
    if vtt {
        format!("{h:02}:{m:02}:{s:02}.{ms:03}")
    } else {
        format!("{h:02}:{m:02}:{s:02},{ms:03}")
    }
}

/// Serialises cues as WebVTT.
pub fn cues_to_webvtt(cues: &[CaptionCue]) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for cue in cues {
        if cue.end_ticks <= cue.start_ticks || cue.text.is_empty() {
            continue;
        }
        out.push_str(&format!(
            "{} --> {}\n{}\n\n",
            format_timestamp(cue.start_ticks, true),
            format_timestamp(cue.end_ticks, true),
            cue.text
        ));
    }
    out
}

/// Serialises cues as SubRip (SRT).
pub fn cues_to_srt(cues: &[CaptionCue]) -> String {
    let mut out = String::new();
    let mut index = 1;
    for cue in cues {
        if cue.end_ticks <= cue.start_ticks || cue.text.is_empty() {
            continue;
        }
        out.push_str(&format!(
            "{index}\n{} --> {}\n{}\n\n",
            format_timestamp(cue.start_ticks, false),
            format_timestamp(cue.end_ticks, false),
            cue.text
        ));
        index += 1;
    }
    out
}

/// Unwraps the 33-bit MPEG-TS PTS into a monotonic tick count relative to the
/// first timestamp seen. Handles wrap-around and small backward steps.
#[derive(Debug, Default, Clone, Copy)]
pub struct PtsClock {
    last_raw: Option<u64>,
    unwrapped: i64,
    base: Option<i64>,
}

impl PtsClock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Feeds one raw 33-bit PTS and returns its relative tick count.
    pub fn update(&mut self, raw: u64) -> i64 {
        let raw = raw & PTS_MASK;
        if let Some(last) = self.last_raw {
            let forward = raw.wrapping_sub(last) & PTS_MASK;
            let delta = if forward >= (1 << 32) {
                forward as i64 - (1 << 33)
            } else {
                forward as i64
            };
            self.unwrapped = self.unwrapped.saturating_add(delta);
        }
        self.last_raw = Some(raw);
        let base = *self.base.get_or_insert(self.unwrapped);
        self.unwrapped - base
    }
}

/// An open caption whose end is not known yet.
struct OpenCue {
    start: i64,
    text: String,
    position: Option<CaptionPosition>,
    /// Display-time identity shared by this caption's visible pieces.
    id: CueId,
    /// End of the last piece emitted for `id`.
    event_end: i64,
}

/// Captions one writer can show at once: a 608 channel uses one slot, 708 one
/// per visible window.
const MAX_OPEN: usize = cea708::WINDOWS;

/// Turns changing visible text into timed cues and display-time events.
#[derive(Default)]
struct CueWriter {
    /// One open caption per slot, keyed by 708 window id (0 for 608).
    open: [Option<OpenCue>; MAX_OPEN],
    done: VecDeque<CaptionCue>,
    events: Vec<CaptionEvent>,
}

/// Whether `new` (which extends `old`) finishes a word: the added text has a
/// space, or the caption now ends at punctuation.
fn completes_word(old: &str, new: &str) -> bool {
    let added = &new[old.len()..];
    added.chars().any(char::is_whitespace)
        || new.chars().last().is_some_and(|c| ".,!?;:'\"-".contains(c))
}

/// One id space for every writer: 608 and 708 captions (and a reconnected
/// stream's fresh extractor) must never share an id, or an end would amend
/// another caption's pieces.
static NEXT_CUE_ID: AtomicU64 = AtomicU64::new(0);

impl CueWriter {
    fn alloc_id(&mut self) -> CueId {
        CueId(NEXT_CUE_ID.fetch_add(1, Ordering::Relaxed))
    }

    /// Reports the text now on screen at `at`, with no position.
    #[cfg(test)]
    fn update(&mut self, text: &str, at: i64) {
        self.update_keyed(0, text, at, None);
    }

    /// Reports the text now on screen in `key`'s slot at `at`.
    ///
    /// Typed text (the new value extends the old one) grows the open cue in
    /// place instead of producing one cue per character; a replacement closes
    /// the old cue and opens a new one. Slots are independent, so two 708
    /// windows can be visible at once.
    ///
    /// Closed cues keep that behaviour. Display-time events additionally mark
    /// the text visible as soon as it appears: a `Show` with a provisional
    /// end, continued while the text stays, ended when it is erased.
    fn update_keyed(&mut self, key: usize, text: &str, at: i64, position: Option<CaptionPosition>) {
        let key = key.min(MAX_OPEN - 1);
        let at = at.max(0);
        if let Some(open) = &self.open[key] {
            if open.text == text && open.position == position {
                self.advance_key(key, at);
                return;
            }
            if !text.is_empty() && text.starts_with(open.text.as_str()) {
                // A paint that only extends the word being typed is not a new
                // caption piece: grow the open text in place and let the
                // continuations carry it. Only a completed word (or one that
                // has been building for too long) starts a fresh piece, so
                // consumers get word-level updates instead of one per paint.
                //
                // The position follows the text: a longer line widens the
                // cue box, so the new extent is stored on the open cue
                // instead of ending it. Splitting on every widened paint
                // would emit one cue per character.
                if !completes_word(&open.text, text)
                    && at.saturating_sub(open.start) < WORD_BUILD_TICKS
                {
                    let open = self.open[key].as_mut().expect("an open cue");
                    open.text.clear();
                    open.text.push_str(text);
                    open.position = position;
                    self.advance_key(key, at);
                    return;
                }
                if open.position == position {
                    // Typed text: the old text ended at `at`, the longer text
                    // starts there under a fresh id.
                    self.end_open_key(key, at);
                    let id = self.alloc_id();
                    let event_end = at.saturating_add(PROVISIONAL_TICKS);
                    let open = self.open[key].as_mut().expect("an open cue");
                    open.text.clear();
                    open.text.push_str(text);
                    open.id = id;
                    open.event_end = event_end;
                    let cue = CaptionCue {
                        start_ticks: at,
                        end_ticks: event_end,
                        text: open.text.clone(),
                        position,
                    };
                    self.events.push(CaptionEvent::Show { id, cue });
                    return;
                }
            }
        }
        // A replacement or an erase.
        self.end_open_key(key, at);
        if let Some(open) = self.open[key].take() {
            self.finish(open, at);
        }
        if !text.is_empty() {
            let id = self.alloc_id();
            let event_end = at.saturating_add(PROVISIONAL_TICKS);
            self.events.push(CaptionEvent::Show {
                id,
                cue: CaptionCue {
                    start_ticks: at,
                    end_ticks: event_end,
                    text: text.to_string(),
                    position,
                },
            });
            self.open[key] = Some(OpenCue {
                start: at,
                text: text.to_string(),
                position,
                id,
                event_end,
            });
        }
    }

    /// Keeps every open caption's provisional end ahead of `at` while it is
    /// still displayed: one continuation per provisional window, no gap and
    /// no overlapping text.
    fn advance(&mut self, at: i64) {
        for key in 0..MAX_OPEN {
            self.advance_key(key, at);
        }
    }

    fn advance_key(&mut self, key: usize, at: i64) {
        let at = at.max(0);
        let Some(open) = self.open[key].as_mut() else {
            return;
        };
        if at < open.event_end {
            return;
        }
        let id = open.id;
        let start = open.event_end;
        let end = at.saturating_add(PROVISIONAL_TICKS);
        let text = open.text.clone();
        let position = open.position;
        open.event_end = end;
        self.events.push(CaptionEvent::Show {
            id,
            cue: CaptionCue {
                start_ticks: start,
                end_ticks: end,
                text,
                position,
            },
        });
    }

    /// Ends the open display-time caption in `key`'s slot at `at`, covering
    /// any gap since the last piece first so no displayed text is lost.
    fn end_open_key(&mut self, key: usize, at: i64) {
        let Some(open) = self.open[key].as_mut() else {
            return;
        };
        let id = open.id;
        let start = open.event_end;
        let gap = at > start;
        let text = if gap {
            open.text.clone()
        } else {
            String::new()
        };
        let position = open.position;
        open.event_end = at.max(start);
        if gap {
            self.events.push(CaptionEvent::Show {
                id,
                cue: CaptionCue {
                    start_ticks: start,
                    end_ticks: at,
                    text,
                    position,
                },
            });
        }
        self.events.push(CaptionEvent::End { id, end_ticks: at });
    }

    /// Whether any slot still displays a caption.
    fn has_open(&self) -> bool {
        self.open.iter().any(Option::is_some)
    }

    /// Ends every open caption at `at`: a consumer that stops sending updates
    /// for them (a suppressed mirror) must not leave them to be re-emitted by
    /// the next continuation.
    fn end_all(&mut self, at: i64) {
        for key in 0..MAX_OPEN {
            self.end_open_key(key, at);
            if let Some(open) = self.open[key].take() {
                self.finish(open, at);
            }
        }
    }

    fn finish(&mut self, open: OpenCue, at: i64) {
        if open.text.is_empty() || at <= open.start {
            return;
        }
        // Merge with the previous cue only when the same text simply
        // continues (no gap): a repeated caption later is its own cue.
        if let Some(last) = self.done.back_mut()
            && last.text == open.text
            && last.position == open.position
            && open.start <= last.end_ticks + 1
        {
            last.end_ticks = last.end_ticks.max(at);
            return;
        }
        if self.done.len() >= MAX_CUES {
            self.done.pop_front();
        }
        self.done.push_back(CaptionCue {
            start_ticks: open.start,
            end_ticks: at,
            text: open.text,
            position: open.position,
        });
    }

    fn flush(&mut self, at: i64) {
        for key in 0..MAX_OPEN {
            self.flush_key(key, at);
        }
    }

    fn flush_key(&mut self, key: usize, at: i64) {
        let Some(open) = self.open[key].take() else {
            return;
        };
        // A caption still on screen at end of stream gets one second so it
        // is not lost to a zero-length cue.
        let end = if at > open.start {
            at
        } else {
            open.start + TICKS_PER_SECOND
        };
        let id = open.id;
        let position = open.position;
        if end > open.event_end {
            self.events.push(CaptionEvent::Show {
                id,
                cue: CaptionCue {
                    start_ticks: open.event_end,
                    end_ticks: end,
                    text: open.text.clone(),
                    position,
                },
            });
        }
        self.events.push(CaptionEvent::End { id, end_ticks: end });
        self.finish(open, end);
    }

    fn drain(&mut self, out: &mut Vec<CaptionCue>) {
        out.extend(self.done.drain(..));
    }

    fn drain_events(&mut self, out: &mut Vec<CaptionEvent>) {
        out.append(&mut self.events);
    }
}

/// How a private-data caption PID payload is framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawMode {
    /// ATSC `cc_data` triplets without the A/53 header.
    Triplets,
    /// Bare CEA-608 byte pairs (field 1).
    Pairs,
}

/// Splits a private-data caption PID payload into caption bytes.
#[derive(Default)]
struct RawCaptionData {
    buf: Vec<u8>,
    mode: Option<RawMode>,
}

impl RawCaptionData {
    fn reset(&mut self) {
        self.buf.clear();
        self.mode = None;
    }

    fn push(&mut self, payload: &[u8], pts: Option<i64>, sink: &mut impl h264::CcSink) {
        self.buf.extend_from_slice(payload);
        if self.mode.is_none() && self.buf.len() >= 6 {
            // Two triplet-looking groups before assuming cc_data framing: a
            // 608 pair stream can coincidentally start with one high-parity
            // byte, but not with two matching marker patterns.
            let triplet_like = |offset: usize| self.buf[offset] & 0xF8 == 0xF8;
            let triplets = triplet_like(0) && triplet_like(3);
            self.mode = Some(if triplets {
                RawMode::Triplets
            } else {
                RawMode::Pairs
            });
        }
        let group = match self.mode {
            Some(RawMode::Triplets) => 3,
            Some(RawMode::Pairs) => 2,
            None => return,
        };
        let mut i = 0;
        while i + group <= self.buf.len() {
            let g = &self.buf[i..i + group];
            if group == 3 {
                if g[0] & 0xF8 == 0xF8 && g[0] & 0x04 != 0 {
                    match g[0] & 0x03 {
                        0 => sink.cc_608(1, g[1], g[2], pts),
                        1 => sink.cc_608(2, g[1], g[2], pts),
                        2 => sink.cc_708([g[1], g[2]], false, pts),
                        _ => sink.cc_708([g[1], g[2]], true, pts),
                    }
                }
            } else {
                sink.cc_608(1, g[0], g[1], pts);
            }
            i += group;
        }
        self.buf.drain(..i);
    }
}

/// The CcSink view over the decoders and their cue writers.
struct CcView<'a> {
    d608: &'a mut cea608::Cea608Decoder,
    d708: &'a mut cea708::Cea708Decoder,
    writer608: &'a mut CueWriter,
    writer708: &'a mut CueWriter,
    channel608: cea608::Channel,
    fallback_pts: i64,
    /// Newest time a 608 caption was on screen; 708 is a mirror of it while
    /// this is recent.
    last_608_activity: &'a mut Option<i64>,
}

impl h264::CcSink for CcView<'_> {
    fn cc_608(&mut self, field: u8, b1: u8, b2: u8, pts: Option<i64>) {
        self.d608.push_pair(field, b1, b2);
        let at = pts.unwrap_or(self.fallback_pts);
        if let Some((text, position)) = self.d608.take_display(self.channel608) {
            self.writer608.update_keyed(0, text, at, position);
        }
        // Even a null pair is a clock tick: keep a displayed caption's
        // provisional end ahead of it.
        self.writer608.advance(at);
        if self.writer608.has_open() {
            *self.last_608_activity = Some(at);
            // The 708 copy is often sent before the 608 one: end it now that
            // the better copy is on screen.
            self.writer708.end_all(at);
        }
    }

    fn cc_708(&mut self, data: [u8; 2], packet_start: bool, pts: Option<i64>) {
        let now = pts.unwrap_or(self.fallback_pts);
        self.d708.push(data, packet_start, now);
        let at = now + self.d708.delay_ticks();
        let prefer_608 = self
            .last_608_activity
            .is_some_and(|last| at - last <= PREFER_608_TICKS);
        if prefer_608 {
            // Broadcasts carry the same caption in both standards. While the
            // 608 copy is displayed, the 708 mirror (with its own, often
            // wrong, window anchors) only duplicates it: drop the updates and
            // end whatever of it was already written.
            let _ = self.d708.take_dirty_captions();
            self.writer708.end_all(at);
        } else if let Some(captions) = self.d708.take_dirty_captions() {
            for caption in captions {
                self.writer708.update_keyed(
                    caption.window as usize,
                    &caption.text,
                    at,
                    caption.position,
                );
            }
        }
        self.writer708.advance(at);
    }
}

/// One caption byte group waiting for its place in presentation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CcItem {
    /// A CEA-608 byte pair on field 1 or 2.
    Field608 { field: u8, b1: u8, b2: u8 },
    /// Two bytes of a DTVCC (CEA-708) packet.
    Dtvcc708 { data: [u8; 2], packet_start: bool },
}

/// A queued byte group; ordered by PTS, then by arrival.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PendingCc {
    pts: i64,
    seq: u64,
    item: CcItem,
}

/// Collects caption bytes with their PTS instead of decoding them at once.
///
/// The 608/708 byte streams are serial in *presentation* order, but H.264 SEI
/// data arrives in decode order: with B-frames, a later picture's captions can
/// arrive before an earlier one's, interleaving the byte stream character by
/// character. The pipeline drains this queue in PTS order before decoding.
struct PendingSink<'a> {
    pending: &'a mut BinaryHeap<Reverse<PendingCc>>,
    next_seq: &'a mut u64,
    fallback_pts: i64,
}

impl PendingSink<'_> {
    fn push(&mut self, pts: Option<i64>, item: CcItem) {
        self.pending.push(Reverse(PendingCc {
            pts: pts.unwrap_or(self.fallback_pts),
            seq: *self.next_seq,
            item,
        }));
        *self.next_seq += 1;
    }
}

impl h264::CcSink for PendingSink<'_> {
    fn cc_608(&mut self, field: u8, b1: u8, b2: u8, pts: Option<i64>) {
        self.push(pts, CcItem::Field608 { field, b1, b2 });
    }

    fn cc_708(&mut self, data: [u8; 2], packet_start: bool, pts: Option<i64>) {
        self.push(pts, CcItem::Dtvcc708 { data, packet_start });
    }
}

/// The whole decode chain, minus the TS demuxer.
struct Pipeline {
    h264: h264::H264SeiParser,
    d608: cea608::Cea608Decoder,
    d708: cea708::Cea708Decoder,
    raw: RawCaptionData,
    clock: PtsClock,
    writer608: CueWriter,
    writer708: CueWriter,
    channel608: cea608::Channel,
    /// Decode-time of the newest caption byte group handed to the decoders.
    last_pts: i64,
    /// Newest unwrapped PTS seen on input, including not-yet-decoded groups.
    max_pts: i64,
    /// Whether any PES carried a PTS. Without one there is nothing to reorder.
    seen_pts: bool,
    /// Caption byte groups waiting to be decoded in presentation order.
    pending: BinaryHeap<Reverse<PendingCc>>,
    next_seq: u64,
    /// Added to clock ticks after a backward PTS jump, so cue time keeps
    /// advancing instead of freezing.
    pts_offset: i64,
    /// Recent 608 display events, kept across batches so a 708 copy of the
    /// same caption that arrives in a later batch is still folded into it.
    recent_608: Vec<CaptionEvent>,
    /// Newest time a 608 caption was on screen. The 708 track mirrors it, so
    /// while this is recent the mirror is suppressed.
    last_608_activity: Option<i64>,
}

/// Drops 708 display events that duplicate a 608 event: the same caption
/// ([`same_caption`]), starting within `tolerance` ticks. Position is ignored,
/// so a caption carried by both standards at different placements is still
/// folded; repeated captions within the 708 writer itself are untouched
/// (simultaneous windows stay apart in the segmenter). A dropped `Show`'s
/// `End` goes with it; ids are one global space (`NEXT_CUE_ID`), so no kept
/// caption can be clipped by a dropped end.
///
/// `kept` is not just this batch: the 708 copy of a caption often arrives in
/// a later push than the 608 one, so the caller passes the recent 608 events
/// too. Without that, both copies of every caption survived and a player
/// showed the same line twice, once at the 608 position and once at the 708
/// window's.
/// Whether two renderings of one caption are the same text: equal, or one
/// still being typed into the other. 608 paints a line a word at a time while
/// 708 replaces the whole window at once, so at any instant one copy is a
/// prefix of the other. Whitespace is ignored because the two standards
/// indent differently.
fn same_caption(a: &str, b: &str) -> bool {
    fn words(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }
    let (a, b) = (words(a), words(b));
    if a == b {
        return true;
    }
    let (short, long) = if a.len() <= b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    short.len() >= 2 && long.starts_with(short.as_str())
}

fn fold_duplicate_708_events(
    kept: &[CaptionEvent],
    events: Vec<CaptionEvent>,
    tolerance: i64,
) -> Vec<CaptionEvent> {
    let mut dropped: HashSet<CueId> = HashSet::new();
    for event in &events {
        let CaptionEvent::Show { id, cue } = event else {
            continue;
        };
        let duplicate = kept.iter().any(|kept| {
            let CaptionEvent::Show { cue: kept_cue, .. } = kept else {
                return false;
            };
            same_caption(&kept_cue.text, &cue.text)
                && (cue.start_ticks - kept_cue.start_ticks).abs() <= tolerance
        });
        if duplicate {
            dropped.insert(*id);
        }
    }
    events
        .into_iter()
        .filter(|event| {
            let id = match event {
                CaptionEvent::Show { id, .. } | CaptionEvent::End { id, .. } => id,
            };
            !dropped.contains(id)
        })
        .collect()
}

/// How long after a 608 caption was last displayed the 708 mirror stays
/// suppressed: the two copies of one caption can start a second apart.
const PREFER_608_TICKS: i64 = 2 * TICKS_PER_SECOND;
/// How far apart two copies of one caption may start and still be folded:
/// the 708 copy can trail the 608 one by a couple of seconds.
const DUPLICATE_FOLD_TICKS: i64 = 5 * TICKS_PER_SECOND;
/// Recent 608 display events kept for that fold.
const FOLD_HISTORY: usize = 256;
/// A backward PES PTS step larger than this is a discontinuity (channel
/// change, encoder restart), not B-frame reordering.
const DISCONTINUITY_BACKWARD_TICKS: i64 = 45_000;
/// How far caption bytes are held to undo B-frame reordering: one second at
/// the 90 kHz clock. Real reordering is a few frames; the cap bounds latency
/// and memory on a stream that never advances its PTS.
const REORDER_WINDOW_TICKS: i64 = 90_000;

impl Pipeline {
    fn new(options: CaptionOptions) -> Self {
        Self {
            h264: h264::H264SeiParser::new(),
            d608: cea608::Cea608Decoder::new(),
            d708: cea708::Cea708Decoder::new(options.service_708),
            raw: RawCaptionData::default(),
            clock: PtsClock::new(),
            writer608: CueWriter::default(),
            writer708: CueWriter::default(),
            channel608: options.channel_608.channel(),
            last_pts: 0,
            max_pts: 0,
            seen_pts: false,
            pending: BinaryHeap::new(),
            next_seq: 0,
            pts_offset: 0,
            recent_608: Vec::new(),
            last_608_activity: None,
        }
    }

    /// Drops partially decoded state after a stream discontinuity: a new
    /// stream must not inherit an old screen, DTVCC packet or open cue.
    ///
    /// Byte groups already parsed are decoded first, in order, so a routine
    /// continuity gap does not silently discard up to a reorder window of
    /// captions; then every decoder and the open cue start over.
    fn reset_after_discontinuity(&mut self) {
        // Finish the NAL still buffered (the parser only completes one when
        // the next start code arrives), decode everything parsed, then start
        // over: a routine continuity gap must not discard a reorder window of
        // captions.
        {
            let mut sink = PendingSink {
                pending: &mut self.pending,
                next_seq: &mut self.next_seq,
                fallback_pts: self.last_pts,
            };
            self.h264.flush(&mut sink);
        }
        self.drain_pending(true);
        self.raw.reset();
        self.h264.reset();
        self.d608.reset();
        self.d708.reset();
        self.recent_608.clear();
        self.last_608_activity = None;
        self.writer608.flush(self.last_pts);
        self.writer708.flush(self.last_pts);
    }

    fn finish(&mut self) {
        {
            let mut sink = PendingSink {
                pending: &mut self.pending,
                next_seq: &mut self.next_seq,
                fallback_pts: self.last_pts,
            };
            self.h264.flush(&mut sink);
        }
        self.drain_pending(true);
        self.writer608.flush(self.last_pts);
        self.writer708.flush(self.last_pts);
    }

    /// Decodes queued byte groups whose position is settled: everything older
    /// than the reorder window, or all of them (`force`, at end of stream).
    fn drain_pending(&mut self, force: bool) {
        let cutoff = if force || !self.seen_pts {
            i64::MAX
        } else {
            self.max_pts - REORDER_WINDOW_TICKS
        };
        while self
            .pending
            .peek()
            .is_some_and(|Reverse(pending)| pending.pts <= cutoff)
        {
            let Some(Reverse(pending)) = self.pending.pop() else {
                break;
            };
            let mut view = CcView {
                d608: &mut self.d608,
                d708: &mut self.d708,
                writer608: &mut self.writer608,
                writer708: &mut self.writer708,
                channel608: self.channel608,
                fallback_pts: self.last_pts,
                last_608_activity: &mut self.last_608_activity,
            };
            match pending.item {
                CcItem::Field608 { field, b1, b2 } => {
                    view.cc_608(field, b1, b2, Some(pending.pts));
                }
                CcItem::Dtvcc708 { data, packet_start } => {
                    view.cc_708(data, packet_start, Some(pending.pts));
                }
            }
            self.last_pts = self.last_pts.max(pending.pts);
        }
        // Keep displayed captions alive on the stream clock, not only when a
        // caption byte arrives: during a silent stretch nothing extends an
        // open cue's provisional end, and the segments that cover the stretch
        // are published (and frozen) while it is still on screen. Advancing to
        // a point behind the reorder cutoff stays behind every queued pair, so
        // a later update can never be timestamped before the last one shown.
        if !force && self.seen_pts {
            let at = (self.max_pts - REORDER_WINDOW_TICKS - PROVISIONAL_TICKS).max(0);
            self.writer608.advance(at);
            self.writer708.advance(at);
        }
    }

    /// Unwraps a PES PTS and keeps caption time monotonic across real
    /// discontinuities. Small backward steps are B-frame reordering and are
    /// left alone: the reorder queue puts them back in presentation order.
    fn ticks(&mut self, pts: Option<u64>) -> Option<i64> {
        pts.map(|raw| {
            let mut ticks = self.clock.update(raw) + self.pts_offset;
            if ticks + DISCONTINUITY_BACKWARD_TICKS < self.max_pts {
                self.pts_offset += self.max_pts + 1 - ticks;
                ticks = self.max_pts + 1;
                self.reset_after_discontinuity();
            }
            self.max_pts = self.max_pts.max(ticks);
            self.seen_pts = true;
            ticks
        })
    }

    /// Everything produced since the last call: closed cues and display-time
    /// events.
    fn take_output(&mut self) -> CaptionOutput {
        let cues = self.take_cues();
        let mut events = Vec::new();
        self.writer608.drain_events(&mut events);
        self.remember_608(&events);
        let mut events708 = Vec::new();
        self.writer708.drain_events(&mut events708);
        // Display-time events feed the HLS segmenter, whose own dedup
        // keys on position (so simultaneous windows stay apart) — fold
        // cross-standard duplicates here first, as `take_cues` does.
        // Without this, a caption carried by both 608 and 708 at
        // different placements is emitted twice and clients that ignore
        // line positioning overprint the copies.
        events.extend(fold_duplicate_708_events(
            &self.recent_608,
            events708,
            DUPLICATE_FOLD_TICKS,
        ));
        CaptionOutput { cues, events }
    }

    /// Keeps this batch's 608 events for folding later 708 copies, dropping
    /// the ones no 708 copy can still match.
    fn remember_608(&mut self, events: &[CaptionEvent]) {
        self.recent_608.extend(events.iter().cloned());
        let newest = self
            .recent_608
            .iter()
            .filter_map(|event| match event {
                CaptionEvent::Show { cue, .. } => Some(cue.start_ticks),
                CaptionEvent::End { .. } => None,
            })
            .max()
            .unwrap_or(0);
        self.recent_608.retain(|event| match event {
            CaptionEvent::Show { cue, .. } => cue.start_ticks + DUPLICATE_FOLD_TICKS >= newest,
            CaptionEvent::End { end_ticks, .. } => *end_ticks + DUPLICATE_FOLD_TICKS >= newest,
        });
        if self.recent_608.len() > FOLD_HISTORY {
            let excess = self.recent_608.len() - FOLD_HISTORY;
            self.recent_608.drain(..excess);
        }
    }

    fn take_cues(&mut self) -> Vec<CaptionCue> {
        let mut from_608 = Vec::new();
        self.writer608.drain(&mut from_608);
        let mut from_708 = Vec::new();
        self.writer708.drain(&mut from_708);
        // Many streams carry the same caption in both 608 and 708; fold a
        // 708 cue into an overlapping 608 cue with the same words. Repeated
        // captions within one decoder are kept apart.
        for cue in from_708 {
            let duplicate = from_608.iter().any(|kept| {
                same_caption(&kept.text, &cue.text)
                    && cue.start_ticks <= kept.end_ticks + TICKS_PER_SECOND / 2
                    && kept.start_ticks <= cue.end_ticks + TICKS_PER_SECOND / 2
            });
            if !duplicate {
                from_608.push(cue);
            }
        }
        from_608.sort_by(|a, b| {
            a.start_ticks
                .cmp(&b.start_ticks)
                .then_with(|| a.text.cmp(&b.text))
                .then_with(|| a.position.cmp(&b.position))
        });
        from_608
    }
}

impl ts::ElementaryStreamSink for Pipeline {
    fn video_pes(&mut self, payload: &[u8], pts: Option<u64>) {
        let ticks = self.ticks(pts);
        let fallback_pts = ticks.unwrap_or(self.last_pts);
        {
            let mut sink = PendingSink {
                pending: &mut self.pending,
                next_seq: &mut self.next_seq,
                fallback_pts,
            };
            self.h264.push(payload, ticks, &mut sink);
        }
        self.drain_pending(false);
    }

    fn caption_pes(&mut self, payload: &[u8], pts: Option<u64>) {
        let ticks = self.ticks(pts);
        let fallback_pts = ticks.unwrap_or(self.last_pts);
        {
            let mut sink = PendingSink {
                pending: &mut self.pending,
                next_seq: &mut self.next_seq,
                fallback_pts,
            };
            self.raw.push(payload, ticks, &mut sink);
        }
        self.drain_pending(false);
    }

    fn discontinuity(&mut self) {
        self.reset_after_discontinuity();
    }
}

/// Pull-based caption extractor: feed it TS bytes, take timed text out.
///
/// ```
/// use caption_core::{CaptionExtractor, CaptionOptions};
/// let mut extractor = CaptionExtractor::new(CaptionOptions { enabled: true, ..Default::default() });
/// let cues = extractor.push_ts(&[]);
/// assert!(cues.is_empty());
/// ```
pub struct CaptionExtractor {
    demux: ts::TsDemuxer,
    pipeline: Pipeline,
    enabled: bool,
}

impl CaptionExtractor {
    pub fn new(options: CaptionOptions) -> Self {
        Self {
            demux: ts::TsDemuxer::new(),
            pipeline: Pipeline::new(options),
            enabled: options.enabled,
        }
    }

    /// Restricts extraction to one MPEG-TS program (the first by default).
    pub fn select_program(&mut self, program_number: Option<u16>) {
        self.demux.select_program(program_number);
    }

    /// Forces the private-data caption PID (for providers without a PMT
    /// caption descriptor).
    pub fn set_caption_pid(&mut self, pid: Option<u16>) {
        self.demux.set_caption_pid(pid);
    }

    /// Feeds an arbitrary chunk of MPEG-TS bytes and returns the cues that
    /// completed while doing so.
    pub fn push_ts(&mut self, bytes: &[u8]) -> Vec<CaptionCue> {
        self.push_ts_output(bytes).cues
    }

    /// Feeds bytes and returns both closed cues and display-time events.
    ///
    /// The events are emitted when a caption appears (with a provisional end)
    /// and amended as it continues or ends, so a consumer can deliver text
    /// before the caption is erased. The cues are the same closed captions
    /// [`push_ts`](Self::push_ts) returns.
    pub fn push_ts_output(&mut self, bytes: &[u8]) -> CaptionOutput {
        if !self.enabled {
            return CaptionOutput::default();
        }
        self.demux.push(bytes, &mut self.pipeline);
        self.pipeline.take_output()
    }

    /// Feeds bytes and returns only the display-time events.
    pub fn push_ts_events(&mut self, bytes: &[u8]) -> Vec<CaptionEvent> {
        self.push_ts_output(bytes).events
    }

    /// End of stream: closes open cues and returns what remains.
    pub fn flush(&mut self) -> Vec<CaptionCue> {
        self.flush_output().cues
    }

    /// End of stream: closes open cues and display-time events.
    pub fn flush_output(&mut self) -> CaptionOutput {
        if !self.enabled {
            return CaptionOutput::default();
        }
        self.demux.flush(&mut self.pipeline);
        self.pipeline.finish();
        self.pipeline.take_output()
    }

    /// End of stream, display-time events only.
    pub fn flush_events(&mut self) -> Vec<CaptionEvent> {
        self.flush_output().events
    }

    /// Returns the cues completed so far without closing the open one.
    pub fn take_cues(&mut self) -> Vec<CaptionCue> {
        self.pipeline.take_cues()
    }

    /// Takes the completed cues as a WebVTT document.
    pub fn take_webvtt(&mut self) -> String {
        cues_to_webvtt(&self.take_cues())
    }

    pub fn demux_stats(&self) -> ts::TsStats {
        self.demux.stats()
    }
}

/// Decodes a whole TS buffer and returns its cues.
pub fn extract_captions_from_ts(bytes: &[u8], options: CaptionOptions) -> Vec<CaptionCue> {
    let mut extractor = CaptionExtractor::new(options);
    let mut cues = extractor.push_ts(bytes);
    cues.extend(extractor.flush());
    cues
}

/// Decodes a whole TS buffer and returns its cues as WebVTT.
pub fn extract_webvtt_from_ts(bytes: &[u8], options: CaptionOptions) -> String {
    cues_to_webvtt(&extract_captions_from_ts(bytes, options))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ts::ElementaryStreamSink;

    #[test]
    fn pts_clock_handles_wrap() {
        let mut clock = PtsClock::new();
        let near_wrap = PTS_MASK - 99;
        assert_eq!(clock.update(near_wrap), 0);
        // 100 ticks to the wrap, then 400 past it.
        assert_eq!(clock.update(400), 500);
    }

    #[test]
    fn pts_clock_handles_small_backward_steps() {
        let mut clock = PtsClock::new();
        assert_eq!(clock.update(10_000), 0);
        assert_eq!(clock.update(20_000), 10_000);
        assert_eq!(clock.update(15_000), 5_000);
    }

    #[test]
    fn timestamp_formatting() {
        assert_eq!(format_timestamp(0, true), "00:00:00.000");
        assert_eq!(format_timestamp(90_000, true), "00:00:01.000");
        assert_eq!(format_timestamp(90_000 + 45_000, false), "00:00:01,500");
        assert_eq!(
            format_timestamp(3_600 * TICKS_PER_SECOND, true),
            "01:00:00.000"
        );
        assert_eq!(format_timestamp(-5, true), "00:00:00.000");
    }

    #[test]
    fn webvtt_and_srt_output() {
        let cues = vec![
            CaptionCue::new(90_000, 180_000, "HELLO"),
            CaptionCue::new(180_000, 180_000, "EMPTY"),
        ];
        assert_eq!(
            cues_to_webvtt(&cues),
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHELLO\n\n"
        );
        assert_eq!(
            cues_to_srt(&cues),
            "1\n00:00:01,000 --> 00:00:02,000\nHELLO\n\n"
        );
    }

    #[test]
    fn caption_position_clamps_the_box_per_alignment() {
        // The cue box implied by WebVTT's position/size/align.
        fn bounds(position: CaptionPosition) -> (i16, i16) {
            let width = position.width_pct as i16;
            match position.align {
                CaptionAlign::Start => {
                    let left = position.column_pct as i16;
                    (left, left + width)
                }
                CaptionAlign::Center => {
                    let left = position.column_pct as i16 - width / 2;
                    (left, left + width)
                }
                CaptionAlign::End => {
                    let right = position.column_pct as i16;
                    (right - width, right)
                }
            }
        }

        // Start: the anchor is the left edge, so the width is cut.
        let start = CaptionPosition::new(50, 90, 20, CaptionAlign::Start);
        assert_eq!((start.column_pct, start.width_pct), (90, 10));
        assert_eq!(bounds(start), (90, 100));
        // Center: the anchor is the centre, so the box slides right at the
        // left edge and left at the right one, keeping its width.
        let left = CaptionPosition::new(50, 10, 40, CaptionAlign::Center);
        assert_eq!((left.column_pct, left.width_pct), (20, 40));
        assert_eq!(bounds(left), (0, 40));
        let right = CaptionPosition::new(50, 95, 40, CaptionAlign::Center);
        assert_eq!((right.column_pct, right.width_pct), (80, 40));
        assert_eq!(bounds(right), (60, 100));
        // End: the anchor is the right edge, so the box slides right when it
        // would start off-screen.
        let end = CaptionPosition::new(50, 10, 40, CaptionAlign::End);
        assert_eq!((end.column_pct, end.width_pct), (40, 40));
        assert_eq!(bounds(end), (0, 40));
        let full = CaptionPosition::new(50, 0, 100, CaptionAlign::End);
        assert_eq!((full.column_pct, full.width_pct), (100, 100));
        assert_eq!(bounds(full), (0, 100));
        // The line is the top of the box, clamped like everything else.
        assert_eq!(
            CaptionPosition::new(250, 0, 0, CaptionAlign::Start).line_pct,
            100
        );
    }

    #[test]
    fn cue_writer_grows_typed_text_in_place() {
        let mut w = CueWriter::default();
        w.update("A", 0);
        w.update("AB", 10);
        w.update("ABC", 20);
        w.flush(100);
        let mut out = Vec::new();
        w.drain(&mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "ABC");
        assert_eq!(out[0].start_ticks, 0);
        assert_eq!(out[0].end_ticks, 100);
    }

    #[test]
    fn cue_writer_emits_word_level_pieces() {
        let mut w = CueWriter::default();
        w.update("THE", 0);
        w.update("THE Q", 10);
        w.update("THE QU", 20);
        w.update("THE QUI", 30);
        w.update("THE QUICK", 40);
        w.update("THE QUICK ", 50);
        w.update("THE QUICK B", 60);
        w.flush(100);
        let mut out = Vec::new();
        w.drain(&mut out);
        // The settled cue still holds the whole screen.
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "THE QUICK B");
        // But only word boundaries produced display pieces.
        let shows: Vec<String> = w
            .events
            .iter()
            .filter_map(|event| match event {
                CaptionEvent::Show { cue, .. } => Some(cue.text.clone()),
                CaptionEvent::End { .. } => None,
            })
            .collect();
        assert_eq!(
            shows,
            vec![
                "THE".to_string(),
                "THE Q".to_string(),
                "THE QUICK ".to_string()
            ]
        );
    }

    #[test]
    fn cue_writer_releases_a_word_that_takes_too_long() {
        let mut w = CueWriter::default();
        w.update("THE", 0);
        w.update("THE Q", WORD_BUILD_TICKS);
        let shows = w
            .events
            .iter()
            .filter(|event| matches!(event, CaptionEvent::Show { .. }))
            .count();
        assert_eq!(shows, 2, "{:?}", w.events);
    }

    #[test]
    fn cue_writer_replaces_captions() {
        let mut w = CueWriter::default();
        w.update("ONE", 0);
        w.update("TWO", 50);
        w.flush(100);
        let mut out = Vec::new();
        w.drain(&mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].text, "ONE");
        assert_eq!((out[0].start_ticks, out[0].end_ticks), (0, 50));
        assert_eq!(out[1].text, "TWO");
        assert_eq!((out[1].start_ticks, out[1].end_ticks), (50, 100));
    }

    #[test]
    fn cue_writer_keeps_simultaneous_captions_apart() {
        let mut w = CueWriter::default();
        let left = CaptionPosition::new(50, 0, 50, CaptionAlign::Start);
        let right = CaptionPosition::new(50, 50, 50, CaptionAlign::Start);
        // Two windows showing the same text in different places.
        w.update_keyed(0, "HI", 0, Some(left));
        w.update_keyed(1, "HI", 0, Some(right));
        w.flush(100);
        let mut out = Vec::new();
        w.drain(&mut out);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0].position, Some(left));
        assert_eq!(out[1].position, Some(right));
    }

    #[test]
    fn cue_history_is_capped() {
        let mut w = CueWriter::default();
        for n in 0..(MAX_CUES as i64 + 10) {
            w.update(&format!("C{n}"), n * 10);
            w.update("", n * 10 + 5);
        }
        let mut out = Vec::new();
        w.drain(&mut out);
        assert_eq!(out.len(), MAX_CUES);
    }

    #[test]
    fn pts_reordering_is_preserved_until_the_reorder_queue() {
        let mut p = Pipeline::new(CaptionOptions::default());
        assert_eq!(p.ticks(Some(1000)), Some(0));
        assert_eq!(p.ticks(Some(2000)), Some(1000));
        // A B-frame PTS goes backwards: kept as-is so the queue can put it
        // back in presentation order (it is not a discontinuity).
        assert_eq!(p.ticks(Some(1500)), Some(500));
        assert_eq!(p.ticks(Some(3000)), Some(2000));
        assert_eq!(p.ticks(None), None);
    }

    #[test]
    fn large_backward_pts_step_is_a_discontinuity() {
        let mut p = Pipeline::new(CaptionOptions::default());
        assert_eq!(p.ticks(Some(1000)), Some(0));
        assert_eq!(p.ticks(Some(200_000)), Some(199_000));
        // Two seconds back: rebased just past the newest time, not reordered.
        assert_eq!(p.ticks(Some(2_000)), Some(199_001));
        assert_eq!(p.max_pts, 199_001);
    }

    #[test]
    fn captions_without_pts_are_not_held_for_reordering() {
        let mut p = Pipeline::new(CaptionOptions::default());
        p.video_pes(&sei_nal(&caption_triplets(&[(b'H', b'I')])), None);
        p.finish();
        assert_eq!(p.d608.channel_text(cea608::Channel::Cc1), "HI");
    }

    /// FOX NEWS HD, captured live: a character pair arrives before the PAC
    /// that positions it (B-frame decode order). Decoded in arrival order the
    /// stray pair stays on row 1 forever; in presentation order it is one row.
    #[test]
    fn observed_b_frame_order_does_not_leave_stale_rows() {
        let mut stream = base_stream(false);
        let mut cc = 0u8;
        for (pts, pair) in [
            (323_657_370u64, (b'F', b'o')),
            (323_651_340, (0x14, 0x52)), // PAC row 14, indent 4
            (323_666_370, (b'r', b'd')),
        ] {
            push_stream(
                &mut stream,
                VIDEO_PID,
                &pes(0xE0, pts, &sei_nal(&caption_triplets(&[pair]))),
                &mut cc,
            );
        }
        let cues = extract_captions_from_ts(&stream, enabled());
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!(cues[0].text, "    Ford");
    }

    #[test]
    fn caption_pairs_are_decoded_in_presentation_order() {
        let mut stream = base_stream(false);
        let mut cc = 0u8;
        // PES packets arrive in decode order: 90k, 96k, then the B-frame
        // at 93k. Presentation order is 90k, 93k, 96k.
        for (pts, pair) in [
            (90_000, (b'A', b'B')),
            (96_000, (b'E', b'F')),
            (93_000, (b'C', b'D')),
        ] {
            push_stream(
                &mut stream,
                VIDEO_PID,
                &pes(0xE0, pts, &sei_nal(&caption_triplets(&[pair]))),
                &mut cc,
            );
        }
        let cues = extract_captions_from_ts(&stream, enabled());
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!(cues[0].text, "ABCDEF");
    }

    #[test]
    fn duplicate_608_and_708_cues_are_folded_but_repeats_are_kept() {
        let mut p = Pipeline::new(CaptionOptions::default());
        p.writer608.update("HI", 0);
        p.writer608.update("", 1000);
        p.writer708.update("HI", 10);
        p.writer708.update("", 900);
        let cues = p.take_cues();
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "HI");

        // The same text twice from one decoder is two captions, not a dup.
        p.writer608.update("HI", 2000);
        p.writer608.update("", 3000);
        p.writer608.update("HI", 3100);
        p.writer608.update("", 4000);
        assert_eq!(p.take_cues().len(), 2);
    }

    // ── Display-time events ─────────────────────────────────────────────────

    fn take_events(w: &mut CueWriter) -> Vec<CaptionEvent> {
        let mut out = Vec::new();
        w.drain_events(&mut out);
        out
    }

    /// Feeds CEA-608 pairs the way the pipeline does: decode, report the
    /// displayed text, tick the display-time writer.
    fn feed_608(dec: &mut cea608::Cea608Decoder, w: &mut CueWriter, at: i64, pairs: &[(u8, u8)]) {
        for &(b1, b2) in pairs {
            dec.push_pair(1, cea608::with_parity(b1), cea608::with_parity(b2));
            if let Some(text) = dec.take_display_text(cea608::Channel::Cc1) {
                w.update(text, at);
            }
            w.advance(at);
        }
    }

    fn shows(events: &[CaptionEvent]) -> Vec<(i64, i64, &str, CueId)> {
        events
            .iter()
            .filter_map(|event| match event {
                CaptionEvent::Show { id, cue } => {
                    Some((cue.start_ticks, cue.end_ticks, cue.text.as_str(), *id))
                }
                CaptionEvent::End { .. } => None,
            })
            .collect()
    }

    fn ends(events: &[CaptionEvent]) -> Vec<(CueId, i64)> {
        events
            .iter()
            .filter_map(|event| match event {
                CaptionEvent::End { id, end_ticks } => Some((*id, *end_ticks)),
                CaptionEvent::Show { .. } => None,
            })
            .collect()
    }

    #[test]
    fn pop_on_is_shown_on_eoc_and_ended_by_edm() {
        let mut dec = cea608::Cea608Decoder::new();
        let mut w = CueWriter::default();
        feed_608(
            &mut dec,
            &mut w,
            0,
            &[(0x14, 0x20), (0x14, 0x70), (b'H', b'I')],
        );
        assert!(take_events(&mut w).is_empty(), "pop-on text is not visible");
        feed_608(&mut dec, &mut w, 90_000, &[(0x14, 0x2F)]); // EOC
        let shown = take_events(&mut w);
        assert_eq!(
            shows(&shown),
            vec![(90_000, 90_000 + PROVISIONAL_TICKS, "HI", shown_id(&shown))]
        );
        feed_608(&mut dec, &mut w, 180_000, &[(0x14, 0x2C)]); // EDM
        let ended = take_events(&mut w);
        assert_eq!(ends(&ended), vec![(shown_id(&shown), 180_000)]);
    }

    fn shown_id(events: &[CaptionEvent]) -> CueId {
        events
            .iter()
            .find_map(|event| match event {
                CaptionEvent::Show { id, .. } => Some(*id),
                CaptionEvent::End { .. } => None,
            })
            .expect("a show event")
    }

    #[test]
    fn paint_on_grows_the_visible_text_without_a_piece_per_character() {
        let mut dec = cea608::Cea608Decoder::new();
        let mut w = CueWriter::default();
        feed_608(&mut dec, &mut w, 0, &[(0x14, 0x29), (0x14, 0x70)]);
        assert!(take_events(&mut w).is_empty());
        feed_608(&mut dec, &mut w, 10_000, &[(b'O', 0)]);
        let first = take_events(&mut w);
        assert_eq!(shows(&first)[0].2, "O");
        feed_608(&mut dec, &mut w, 20_000, &[(b'K', 0)]);
        // Still the same word: the text grows in place, no new piece.
        assert!(take_events(&mut w).is_empty());
        feed_608(&mut dec, &mut w, 40_000, &[(b'!', 0)]);
        let second = take_events(&mut w);
        // Punctuation completes the word: the old text ends where the longer
        // text starts, no gap, no overlap.
        assert_eq!(ends(&second), vec![(shows(&first)[0].3, 40_000)]);
        assert_eq!(
            shows(&second),
            vec![(
                40_000,
                40_000 + PROVISIONAL_TICKS,
                "OK!",
                shows(&second)[0].3
            )]
        );
        feed_608(&mut dec, &mut w, 50_000, &[(0x14, 0x2C)]); // EDM
        assert_eq!(
            ends(&take_events(&mut w)),
            vec![(shows(&second)[0].3, 50_000)]
        );
    }

    #[test]
    fn roll_up_keeps_every_line() {
        let mut dec = cea608::Cea608Decoder::new();
        let mut w = CueWriter::default();
        feed_608(
            &mut dec,
            &mut w,
            0,
            &[(0x14, 0x25), (0x14, 0x70), (b'A', b'B')],
        );
        let first = take_events(&mut w);
        assert_eq!(shows(&first)[0].2, "AB");
        feed_608(&mut dec, &mut w, 10_000, &[(0x14, 0x2D)]); // CR
        feed_608(&mut dec, &mut w, 20_000, &[(b'C', b'D')]);
        let grown = take_events(&mut w);
        assert_eq!(shows(&grown).last().unwrap().2, "AB\nCD");
        assert_eq!(ends(&grown), vec![(shows(&first)[0].3, 20_000)]);
    }

    #[test]
    fn long_caption_is_continued_without_gaps_or_overlap() {
        let mut w = CueWriter::default();
        w.update("HI", 0);
        let first = take_events(&mut w);
        let id = shown_id(&first);
        w.advance(PROVISIONAL_TICKS);
        let continued = take_events(&mut w);
        assert_eq!(
            shows(&continued),
            vec![(PROVISIONAL_TICKS, 2 * PROVISIONAL_TICKS, "HI", id)]
        );
        w.advance(PROVISIONAL_TICKS + 10);
        assert!(take_events(&mut w).is_empty(), "still inside the window");
        w.update("", 2 * PROVISIONAL_TICKS + 20);
        let ended = take_events(&mut w);
        assert_eq!(
            shows(&ended),
            vec![(2 * PROVISIONAL_TICKS, 2 * PROVISIONAL_TICKS + 20, "HI", id)]
        );
        assert_eq!(ends(&ended), vec![(id, 2 * PROVISIONAL_TICKS + 20)]);
    }

    #[test]
    fn early_erase_clips_the_provisional_end() {
        let mut w = CueWriter::default();
        w.update("HI", 0);
        let shown = take_events(&mut w);
        let id = shown_id(&shown);
        let provisional = shows(&shown)[0].1;
        w.update("", 30_000);
        let ended = take_events(&mut w);
        assert!(30_000 < provisional);
        assert_eq!(ends(&ended), vec![(id, 30_000)]);
    }

    /// The same caption carried by 608 (bottom-row placement) and by
    /// 708 (window placement) at the same time must reach the segmenter
    /// once: clients that ignore `line:` positioning would otherwise
    /// overprint the two copies. A different caption, and the same
    /// caption later, are not duplicates.
    #[test]
    fn duplicate_708_display_events_fold_into_608() {
        let at_608 = CaptionPosition::new(93, 6, 93, CaptionAlign::Start);
        let at_708 = CaptionPosition::new(65, 4, 76, CaptionAlign::Start);
        let kept = vec![CaptionEvent::Show {
            id: CueId(1),
            cue: CaptionCue::new(0, TICKS_PER_SECOND, "HI").with_position(Some(at_608)),
        }];
        let events = vec![
            CaptionEvent::Show {
                id: CueId(2),
                cue: CaptionCue::new(0, TICKS_PER_SECOND, "HI").with_position(Some(at_708)),
            },
            CaptionEvent::End {
                id: CueId(2),
                end_ticks: TICKS_PER_SECOND,
            },
            CaptionEvent::Show {
                id: CueId(3),
                cue: CaptionCue::new(0, TICKS_PER_SECOND, "BYE"),
            },
            CaptionEvent::Show {
                id: CueId(4),
                cue: CaptionCue::new(10 * TICKS_PER_SECOND, 11 * TICKS_PER_SECOND, "HI"),
            },
        ];
        let folded = super::fold_duplicate_708_events(&kept, events, TICKS_PER_SECOND);
        let kept_ids: Vec<CueId> = folded
            .iter()
            .map(|event| match event {
                CaptionEvent::Show { id, .. } | CaptionEvent::End { id, .. } => *id,
            })
            .collect();
        assert_eq!(kept_ids, vec![CueId(3), CueId(4)]);
    }

    /// A 708 copy that arrives in a later batch than the 608 one is still the
    /// same caption: folding only within one batch showed every caption twice.
    #[test]
    fn a_708_copy_from_a_later_batch_is_folded() {
        let mut p = Pipeline::new(CaptionOptions::default());
        p.writer608.update("HI", 0);
        assert_eq!(shows(&p.take_output().events).len(), 1);
        p.writer708.update("HI", 2 * TICKS_PER_SECOND);
        assert!(p.take_output().events.is_empty());
        // A caption the 608 side never showed is kept.
        p.writer708.update("BYE", 4 * TICKS_PER_SECOND);
        assert_eq!(shows(&p.take_output().events).len(), 1);
    }

    /// No caption bytes arrive during a silent stretch, but the caption is
    /// still displayed: its provisional end has to follow the video clock, or
    /// the segment covering the stretch is published without it.
    #[test]
    fn a_displayed_caption_is_extended_by_the_video_clock() {
        let mut p = Pipeline::new(CaptionOptions::default());
        p.video_pes(
            &sei_nal(&caption_triplets(&[
                (0x14, 0x20),
                (0x14, 0x70),
                (b'H', b'I'),
                (0x14, 0x2F),
            ])),
            Some(90_000),
        );
        p.video_pes(&sei_nal(&[]), Some(90_000 + TICKS_PER_SECOND as u64));
        let shown = p.take_output();
        let id = shown_id(&shown.events);
        let first_end = shows(&shown.events)[0].1;
        assert_eq!(first_end, PROVISIONAL_TICKS);

        p.video_pes(&sei_nal(&[]), Some(90_000 + 5 * TICKS_PER_SECOND as u64));
        let extended = p.take_output();
        let continued: Vec<_> = shows(&extended.events)
            .into_iter()
            .filter(|show| show.3 == id)
            .collect();
        assert!(!continued.is_empty(), "{:?}", extended.events);
        assert!(continued.last().unwrap().1 > first_end);
    }

    /// A 708 copy that arrives in a later batch than its 608 original is
    /// still the same caption, and must not be shown a second time.
    #[test]
    fn a_708_copy_in_a_later_batch_is_folded_into_608() {
        let mut p = Pipeline::new(CaptionOptions::default());
        p.writer608.update("HI", 0);
        let first = p.take_output();
        assert_eq!(shows(&first.events).len(), 1);
        p.writer708.update("HI", 2 * TICKS_PER_SECOND);
        let second = p.take_output();
        assert!(second.events.is_empty(), "{:?}", second.events);
        // A different caption is not a duplicate.
        p.writer708.update("BYE", 60 * TICKS_PER_SECOND);
        let third = p.take_output();
        assert_eq!(shows(&third.events).len(), 1, "{:?}", third.events);
    }

    /// Builds one DTVCC packet carrying a service block, as 2-byte pairs.
    fn dtvcc_pairs(seq: u8, block: &[u8]) -> Vec<[u8; 2]> {
        let mut payload = vec![(1 << 5) | (block.len() as u8 & 0x1F)];
        payload.extend_from_slice(block);
        if payload.len() % 2 == 0 {
            payload.push(0);
        }
        let size_code = payload.len().div_ceil(2) as u8;
        let mut bytes = vec![(seq << 6) | size_code];
        bytes.extend_from_slice(&payload);
        bytes.chunks(2).map(|pair| [pair[0], pair[1]]).collect()
    }

    /// Feeds one DTVCC service block, reporting every window slot to `w`.
    fn feed_708(dec: &mut cea708::Cea708Decoder, w: &mut CueWriter, at: i64, block: &[u8]) {
        for (n, pair) in dtvcc_pairs(0, block).iter().enumerate() {
            dec.push(*pair, n == 0, at);
            if let Some(captions) = dec.take_dirty_captions() {
                for caption in captions {
                    w.update_keyed(caption.window as usize, &caption.text, at, caption.position);
                }
            }
            w.advance(at);
        }
    }

    /// While the 608 copy of a caption is displayed, the 708 mirror is not
    /// shown - whichever of the two arrives first - and the mirror comes back
    /// once 608 has nothing.
    #[test]
    fn the_708_mirror_is_suppressed_while_608_is_displayed() {
        let mut d608 = cea608::Cea608Decoder::new();
        let mut d708 = cea708::Cea708Decoder::new(1);
        let mut w608 = CueWriter::default();
        let mut w708 = CueWriter::default();
        let mut last = None;
        {
            let mut view = CcView {
                d608: &mut d608,
                d708: &mut d708,
                writer608: &mut w608,
                writer708: &mut w708,
                channel608: cea608::Channel::Cc1,
                fallback_pts: 0,
                last_608_activity: &mut last,
            };
            // The 708 mirror arrives first: nothing on 608 yet, so it shows.
            let block = [0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, b'H', b'I'];
            for (n, pair) in dtvcc_pairs(0, &block).iter().enumerate() {
                view.cc_708(*pair, n == 0, Some(0));
            }
            // The 608 copy of the same caption appears.
            for (b1, b2) in [(0x14, 0x20), (0x14, 0x70), (b'H', b'I'), (0x14, 0x2F)] {
                view.cc_608(
                    1,
                    cea608::with_parity(b1),
                    cea608::with_parity(b2),
                    Some(90_000),
                );
            }
            // A later 708 update is dropped while 608 is displayed.
            let block = [
                0x88, 0x01, 0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, b'B', b'Y', b'E',
            ];
            for (n, pair) in dtvcc_pairs(1, &block).iter().enumerate() {
                view.cc_708(*pair, n == 0, Some(180_000));
            }
            // 608 is erased, and after the grace window 708 drives again.
            view.cc_608(
                1,
                cea608::with_parity(0x14),
                cea608::with_parity(0x2C),
                Some(270_000),
            );
            let block = [
                0x88, 0x01, 0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, b'O', b'K',
            ];
            for (n, pair) in dtvcc_pairs(2, &block).iter().enumerate() {
                view.cc_708(*pair, n == 0, Some(5 * TICKS_PER_SECOND));
            }
        }
        let events = take_events(&mut w708);
        let texts: Vec<&str> = shows(&events).iter().map(|show| show.2.trim()).collect();
        assert_eq!(texts, vec!["HI", "OK"], "{events:?}");
        assert_eq!(
            ends(&events).len(),
            1,
            "the mirror cue was ended: {events:?}"
        );
        // 608 itself is unaffected.
        let events = take_events(&mut w608);
        assert_eq!(shows(&events)[0].2, "HI");
    }

    /// A window that is hidden no longer displays text, and the consumer has
    /// to be told: an empty entry for its slot is what ends the cue. Leaving
    /// it out kept the cue open and re-emitted it into every later segment.
    #[test]
    fn hiding_a_708_window_ends_its_cue() {
        let mut dec = cea708::Cea708Decoder::new(1);
        let mut w = CueWriter::default();
        feed_708(
            &mut dec,
            &mut w,
            0,
            &[0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, b'H', b'I'],
        );
        let shown = take_events(&mut w);
        let id = shows(&shown)[0].3;
        feed_708(&mut dec, &mut w, 90_000, &[0x8A, 0x01]); // HDW window 0
        let ended = take_events(&mut w);
        assert_eq!(ends(&ended), vec![(id, 90_000)]);
    }

    #[test]
    fn cea708_window_show_and_hide() {
        let mut dec = cea708::Cea708Decoder::new(1);
        let mut w = CueWriter::default();
        let block = [
            0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, b'H', b'I', 0x89,
            0x01, // DF0 visible, DSW
        ];
        let mut payload = vec![(1 << 5) | (block.len() as u8 & 0x1F)];
        payload.extend_from_slice(&block);
        if payload.len() % 2 == 0 {
            payload.push(0);
        }
        let size_code = payload.len().div_ceil(2) as u8;
        let mut bytes = vec![size_code];
        bytes.extend_from_slice(&payload);
        for (n, pair) in bytes.chunks(2).enumerate() {
            dec.push([pair[0], pair[1]], n == 0, 0);
            if let Some(text) = dec.take_dirty_text() {
                w.update(text, 0);
            }
            w.advance(0);
        }
        let shown = take_events(&mut w);
        assert_eq!(shows(&shown)[0].2, "HI");
        // HDW window 0.
        let hide = [0x8A, 0x01];
        let mut payload = vec![(1 << 5) | (hide.len() as u8 & 0x1F)];
        payload.extend_from_slice(&hide);
        if payload.len() % 2 == 0 {
            payload.push(0);
        }
        let size_code = payload.len().div_ceil(2) as u8;
        let mut bytes = vec![(1 << 6) | size_code];
        bytes.extend_from_slice(&payload);
        for (n, pair) in bytes.chunks(2).enumerate() {
            dec.push([pair[0], pair[1]], n == 0, 90_000);
            if let Some(text) = dec.take_dirty_text() {
                w.update(text, 90_000);
            }
            w.advance(90_000);
        }
        let ended = take_events(&mut w);
        assert_eq!(ends(&ended), vec![(shows(&shown)[0].3, 90_000)]);
    }

    /// Two visible 708 windows reach the writer as two cues, each carrying its
    /// own position (the 708 counterpart of the 608 position test).
    #[test]
    fn two_708_windows_become_two_positioned_cues() {
        let mut dec = cea708::Cea708Decoder::new(1);
        let mut w = CueWriter::default();
        let block = [
            0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, b'A', b'A', // DF0 at 0,0
            0x99, 0x23, 0x0A, 0x14, 0x00, 0x0F, 0x00, b'B', b'B', // DF1 at 10,20
        ];
        let mut payload = vec![(1 << 5) | (block.len() as u8 & 0x1F)];
        payload.extend_from_slice(&block);
        if payload.len() % 2 == 0 {
            payload.push(0);
        }
        let size_code = payload.len().div_ceil(2) as u8;
        let mut bytes = vec![size_code];
        bytes.extend_from_slice(&payload);
        for (n, pair) in bytes.chunks(2).enumerate() {
            dec.push([pair[0], pair[1]], n == 0, 0);
            if let Some(captions) = dec.take_dirty_captions() {
                for caption in captions {
                    w.update_keyed(caption.window as usize, &caption.text, 0, caption.position);
                }
            }
            w.advance(0);
        }
        w.flush(90_000);
        let mut out = Vec::new();
        w.drain(&mut out);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!((out[0].text.as_str(), out[1].text.as_str()), ("AA", "BB"));
        assert_ne!(out[0].position, out[1].position);
    }

    #[test]
    fn push_ts_output_emits_events_at_display_time() {
        let mut stream = base_stream(false);
        let mut cc = 0u8;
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
                ])),
            ),
            &mut cc,
        );
        push_stream(
            &mut stream,
            VIDEO_PID,
            &pes(0xE0, 180_000, &sei_nal(&caption_triplets(&[(0x14, 0x2F)]))),
            &mut cc,
        );
        push_stream(
            &mut stream,
            VIDEO_PID,
            &pes(0xE0, 270_000, &sei_nal(&caption_triplets(&[(0x14, 0x2C)]))),
            &mut cc,
        );
        let mut extractor = CaptionExtractor::new(enabled());
        let mut output = extractor.push_ts_output(&stream);
        let rest = extractor.flush_output();
        output.cues.extend(rest.cues);
        output.events.extend(rest.events);
        assert_eq!(output.cues.len(), 1, "{output:?}");
        let shown = shows(&output.events);
        assert_eq!(
            shown.iter().map(|s| s.2).collect::<Vec<_>>(),
            vec!["HI"],
            "{output:?}"
        );
        assert_eq!(shown[0].0, 90_000, "shown when EOC displays it");
        assert_eq!(ends(&output.events), vec![(shown[0].3, 180_000)]);
    }

    // ── Synthetic MPEG-TS fixtures ──────────────────────────────────────────

    const PAT_PID: u16 = 0x0000;
    const PMT_PID: u16 = 0x0100;
    const VIDEO_PID: u16 = 0x0101;
    const DATA_PID: u16 = 0x0102;

    fn ts_packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 184);
        let mut p = vec![0xFFu8; ts::TS_PACKET_SIZE];
        p[0] = ts::TS_SYNC_BYTE;
        p[1] = ((pusi as u8) << 6) | ((pid >> 8) as u8 & 0x1F);
        p[2] = pid as u8;
        p[3] = 0x10 | (cc & 0x0F);
        p[4..4 + payload.len()].copy_from_slice(payload);
        p
    }

    fn psi_payload(section: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8];
        p.extend_from_slice(section);
        p
    }

    fn pat_section() -> Vec<u8> {
        let mut s = vec![0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00];
        s.extend_from_slice(&1u16.to_be_bytes());
        s.extend_from_slice(&(0xE000 | PMT_PID).to_be_bytes());
        s.extend_from_slice(&[0, 0, 0, 0]);
        s
    }

    fn pmt_section(with_data_pid: bool) -> Vec<u8> {
        let mut streams = vec![(0x1B, VIDEO_PID, Vec::new())];
        if with_data_pid {
            // Private data with a CEA-608 caption service descriptor.
            streams.push((0x06, DATA_PID, vec![0x86, 0x01, 0x00]));
        }
        let mut body = vec![0xC1, 0x00, 0x00];
        body.extend_from_slice(&(0xE000 | VIDEO_PID).to_be_bytes());
        body.extend_from_slice(&0xF000u16.to_be_bytes());
        for (stream_type, pid, descriptors) in streams {
            body.push(stream_type);
            body.extend_from_slice(&(0xE000 | pid).to_be_bytes());
            body.extend_from_slice(&(0xF000 | descriptors.len() as u16).to_be_bytes());
            body.extend_from_slice(&descriptors);
        }
        let mut s = vec![0x02, 0x00, 0x00];
        s.extend_from_slice(&1u16.to_be_bytes());
        s.extend_from_slice(&body);
        s.extend_from_slice(&[0, 0, 0, 0]);
        let section_len = s.len() - 3;
        s[1] = 0xB0 | ((section_len >> 8) as u8 & 0x0F);
        s[2] = section_len as u8;
        s
    }

    fn pes(stream_id: u8, pts: u64, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0x00, 0x00, 0x01, stream_id];
        p.extend_from_slice(&((payload.len() + 8) as u16).to_be_bytes());
        p.push(0x84);
        p.push(0x80);
        p.push(5);
        p.push(0x21 | (((pts >> 29) as u8) & 0x0E));
        p.push((pts >> 22) as u8);
        p.push(0x01 | (((pts >> 14) as u8) & 0xFE));
        p.push((pts >> 7) as u8);
        p.push(0x01 | (((pts << 1) as u8) & 0xFE));
        p.extend_from_slice(payload);
        p
    }

    /// Appends one PES as TS packets, keeping `cc` continuous across PESes on
    /// the same PID (a restart would look like duplicate packets).
    fn push_stream(out: &mut Vec<u8>, pid: u16, pes: &[u8], cc: &mut u8) {
        for (i, chunk) in pes.chunks(184).enumerate() {
            out.extend_from_slice(&ts_packet(pid, i == 0, *cc, chunk));
            *cc = (*cc + 1) & 0x0F;
        }
    }

    fn triplet(cc_type: u8, b1: u8, b2: u8) -> [u8; 3] {
        [0xFC | (cc_type & 0x03), b1, b2]
    }

    /// A SEI NAL carrying A/53 cc_data triplets.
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
        for t in triplets {
            a53.extend_from_slice(t);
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

    fn base_stream(with_data_pid: bool) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&ts_packet(PAT_PID, true, 0, &psi_payload(&pat_section())));
        out.extend_from_slice(&ts_packet(
            PMT_PID,
            true,
            0,
            &psi_payload(&pmt_section(with_data_pid)),
        ));
        out
    }

    fn enabled() -> CaptionOptions {
        CaptionOptions {
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn end_to_end_608_pop_on_to_webvtt() {
        let mut stream = base_stream(false);
        let mut cc = 0u8;
        // 1s: RCL, PAC row 15, "HI"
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
                ])),
            ),
            &mut cc,
        );
        // 2s: EOC brings it on screen.
        push_stream(
            &mut stream,
            VIDEO_PID,
            &pes(0xE0, 180_000, &sei_nal(&caption_triplets(&[(0x14, 0x2F)]))),
            &mut cc,
        );
        // 3s: EDM clears it.
        push_stream(
            &mut stream,
            VIDEO_PID,
            &pes(0xE0, 270_000, &sei_nal(&caption_triplets(&[(0x14, 0x2C)]))),
            &mut cc,
        );

        let mut extractor = CaptionExtractor::new(enabled());
        let mut cues = Vec::new();
        // Deliberately odd chunk boundaries to exercise TS/PES reassembly.
        for chunk in stream.chunks(7) {
            cues.extend(extractor.push_ts(chunk));
        }
        cues.extend(extractor.flush());
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!(cues[0].text, "HI");
        assert_eq!(cues[0].start_ticks, 90_000);
        assert_eq!(cues[0].end_ticks, 180_000);
        assert_eq!(
            cues_to_webvtt(&cues),
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHI\n\n"
        );
    }

    #[test]
    fn end_to_end_608_position_reaches_the_cue() {
        let mut stream = base_stream(false);
        let mut cc = 0u8;
        // 1s: RCL, PAC row 15 indent 4, "AA". 2s: EOC. 3s: EDM.
        for (pts, pairs) in [
            (90_000u64, &[(0x14, 0x20), (0x14, 0x72), (b'A', b'A')][..]),
            (180_000, &[(0x14, 0x2F)][..]),
            (270_000, &[(0x14, 0x2C)][..]),
        ] {
            push_stream(
                &mut stream,
                VIDEO_PID,
                &pes(0xE0, pts, &sei_nal(&caption_triplets(pairs))),
                &mut cc,
            );
        }
        let cues = extract_captions_from_ts(&stream, enabled());
        assert_eq!(cues.len(), 1, "{cues:?}");
        let position = cues[0].position.expect("a position");
        assert_eq!(position.line_pct, 93, "row 15 starts at 93%");
        assert_eq!(position.column_pct, 12, "indent 4 of 32 columns");
        assert_eq!(position.width_pct, 6, "AA is two of 32 columns");
        assert_eq!(position.align, CaptionAlign::Start);
    }

    #[test]
    fn end_to_end_pts_wrap() {
        let mut stream = base_stream(false);
        let mut cc = 0u8;
        let base = PTS_MASK - 90_000 + 1; // 2^33 - 90000
        push_stream(
            &mut stream,
            VIDEO_PID,
            &pes(
                0xE0,
                base,
                &sei_nal(&caption_triplets(&[
                    (0x14, 0x20),
                    (0x14, 0x70),
                    (b'H', b'I'),
                ])),
            ),
            &mut cc,
        );
        push_stream(
            &mut stream,
            VIDEO_PID,
            &pes(0xE0, 100, &sei_nal(&caption_triplets(&[(0x14, 0x2F)]))),
            &mut cc,
        );
        push_stream(
            &mut stream,
            VIDEO_PID,
            &pes(0xE0, 90_100, &sei_nal(&caption_triplets(&[(0x14, 0x2C)]))),
            &mut cc,
        );
        let cues = extract_captions_from_ts(&stream, enabled());
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!(cues[0].text, "HI");
        assert_eq!(cues[0].start_ticks, 90_100);
        assert_eq!(cues[0].end_ticks, 180_100);
    }

    #[test]
    fn end_to_end_708_window() {
        let mut stream = base_stream(false);
        // DTVCC packet: service 1 block with DF0 (visible) and "HI".
        let mut payload = vec![
            (1 << 5) | 9,
            0x98,
            0x23,
            0x00,
            0x00,
            0x00,
            0x0F,
            0x00,
            b'H',
            b'I',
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
        let mut cc = 0u8;
        push_stream(
            &mut stream,
            VIDEO_PID,
            &pes(0xE0, 90_000, &sei_nal(&triplets)),
            &mut cc,
        );
        let cues = extract_captions_from_ts(&stream, enabled());
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!(cues[0].text, "HI");
        assert_eq!(cues[0].start_ticks, 0);
    }

    #[test]
    fn end_to_end_private_data_pid_raw_608() {
        let mut stream = base_stream(true);
        // Raw 608 pairs on the data PID: RDC, PAC, "OK".
        let mut raw = Vec::new();
        for (b1, b2) in [(0x14, 0x29), (0x14, 0x70), (b'O', b'K')] {
            raw.push(cea608::with_parity(b1));
            raw.push(cea608::with_parity(b2));
        }
        push_stream(&mut stream, DATA_PID, &pes(0xBD, 90_000, &raw), &mut 0);
        let cues = extract_captions_from_ts(&stream, enabled());
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!(cues[0].text, "OK");
    }

    #[test]
    fn end_to_end_private_data_pid_cc_data_triplets() {
        let mut stream = base_stream(true);
        // cc_data triplets (no A/53 header) on the data PID: RDC, PAC, "OK".
        let mut raw = Vec::new();
        for t in caption_triplets(&[(0x14, 0x29), (0x14, 0x70), (b'O', b'K')]) {
            raw.extend_from_slice(&t);
        }
        push_stream(&mut stream, DATA_PID, &pes(0xBD, 90_000, &raw), &mut 0);
        let cues = extract_captions_from_ts(&stream, enabled());
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!(cues[0].text, "OK");
    }

    #[test]
    fn disabled_extractor_ignores_input() {
        let mut stream = base_stream(false);
        push_stream(
            &mut stream,
            VIDEO_PID,
            &pes(
                0xE0,
                90_000,
                &sei_nal(&caption_triplets(&[(0x14, 0x29), (b'A', b' ')])),
            ),
            &mut 0,
        );
        let mut extractor = CaptionExtractor::new(CaptionOptions::default());
        assert!(extractor.push_ts(&stream).is_empty());
        assert!(extractor.flush().is_empty());
    }

    /// Deterministic pseudo-random bytes: arbitrary input must never panic.
    #[test]
    fn arbitrary_bytes_never_panic() {
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        };
        for round in 0..64 {
            let len = (next() as usize) * 16 + 1;
            let bytes: Vec<u8> = (0..len).map(|_| next()).collect();
            let mut extractor = CaptionExtractor::new(enabled());
            let mut offset = 0;
            while offset < bytes.len() {
                let step = ((next() as usize) % 64 + 1).min(bytes.len() - offset);
                extractor.push_ts(&bytes[offset..offset + step]);
                offset += step;
            }
            let _ = extractor.flush();
            // Also hammer the decoders directly.
            let mut d608 = cea608::Cea608Decoder::new();
            let mut d708 = cea708::Cea708Decoder::new(round % 63 + 1);
            for pair in bytes.as_chunks::<2>().0 {
                d608.push_pair(round % 2 + 1, pair[0], pair[1]);
                d708.push([pair[0], pair[1]], round % 3 == 0, 0);
            }
        }
    }
}
