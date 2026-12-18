//! HLS subtitle segmentation.
//!
//! Captions arrive as display-time events: text is written into the segments
//! as soon as it is visible, with a provisional end, and amended when it is
//! erased. The segmenter runs on a fixed clock (the PTS-derived stream
//! clock) rather than on event arrival: segments are cut every
//! `CAPTIOND_SEGMENT_SECS`, pieces are clipped to segment boundaries, and
//! sequence numbers stay contiguous for the life of a session.
//!
//! A segment is only published once it is `LAG_SEGMENTS` behind the clock, so
//! a caption that started in it but continued later can still be extended or
//! clipped. Once published a segment is immutable, which bounds any stale
//! text to one segment. Segments are kept in a bounded ring
//! (`CAPTIOND_HLS_WINDOW`).
//!
//! Large forward jumps in the stream clock (a PTS discontinuity after an
//! encoder restart) are treated as a gap: the intervening empty segments are
//! skipped and the sequence numbering closes the gap, instead of emitting
//! thousands of segments and jumping `EXT-X-MEDIA-SEQUENCE`.

use std::collections::{BTreeMap, VecDeque};

use caption_core::{CaptionCue, CaptionEvent, CaptionPosition, CueId};

pub const TICKS_PER_SECOND: i64 = 90_000;

/// Segments kept mutable after their end before being published. One segment
/// is the smallest grace that lets a cue closing just past a boundary keep its
/// first part; zero drops it and captions cut out at every segment boundary.
const LAG_SEGMENTS: i64 = 1;
/// Cues kept per segment.
const MAX_CUES_PER_SEGMENT: usize = 64;
/// A cue longer than this is clamped; it is a decoder glitch, not a caption.
const MAX_CUE_TICKS: i64 = 60 * TICKS_PER_SECOND;
/// A forward jump larger than this is a discontinuity, not stream progress.
const MAX_FORWARD_GAP_TICKS: i64 = 60 * TICKS_PER_SECOND;

/// Formats one cue as a WebVTT block (the same timestamp rules as caption-core).
pub fn cue_block(cue: &CaptionCue) -> String {
    if cue.end_ticks <= cue.start_ticks || cue.text.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    write_cue(
        &mut out,
        cue.start_ticks,
        cue.end_ticks,
        &cue.text,
        cue.position,
    );
    out
}

/// Writes one WebVTT cue into `out`. A known position becomes cue settings on
/// the timestamp line; without one the output is exactly the plain form.
fn write_cue(
    out: &mut String,
    start_ticks: i64,
    end_ticks: i64,
    text: &str,
    position: Option<CaptionPosition>,
) {
    out.push_str(&format_vtt_timestamp(start_ticks));
    out.push_str(" --> ");
    out.push_str(&format_vtt_timestamp(end_ticks));
    if let Some(position) = position {
        use std::fmt::Write;
        let _ = write!(
            out,
            " line:{}% position:{}% align:{} size:{}%",
            position.line_pct,
            position.column_pct,
            position.align.as_str(),
            position.width_pct,
        );
    }
    out.push('\n');
    out.push_str(text);
    out.push_str("\n\n");
}

fn format_vtt_timestamp(ticks: i64) -> String {
    let total_ms = ticks
        .max(0)
        .saturating_mul(1000)
        .saturating_add(TICKS_PER_SECOND / 2)
        / TICKS_PER_SECOND;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    format!(
        "{:02}:{:02}:{:02}.{ms:03}",
        total_s / 3600,
        (total_s / 60) % 60,
        total_s % 60
    )
}

/// An empty playlist, served before a session has produced anything.
pub fn empty_playlist(target_duration: u64) -> String {
    format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{target_duration}\n#EXT-X-MEDIA-SEQUENCE:0\n"
    )
}

/// One cue clipped to a segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuePiece {
    pub start_ticks: i64,
    pub end_ticks: i64,
    pub text: String,
    pub position: Option<CaptionPosition>,
}

/// One finished subtitle segment.
#[derive(Debug, Clone)]
pub struct SubtitleSegment {
    pub seq: u64,
    pub start_ticks: i64,
    pub end_ticks: i64,
    /// MPEG-TS PTS (90 kHz) of the segment start, when known.
    pub start_pts: Option<u64>,
    pub cues: Vec<CuePiece>,
}

impl SubtitleSegment {
    pub fn duration_secs(&self) -> f64 {
        (self.end_ticks - self.start_ticks) as f64 / TICKS_PER_SECOND as f64
    }

    /// Renders the segment as WebVTT.
    ///
    /// `X-TIMESTAMP-MAP` is always present and anchored on the segment start:
    /// `LOCAL` is the segment's timestamp on the caption timeline and `MPEGTS`
    /// is the matching MPEG-TS PTS, so cue timestamps stay on one continuous
    /// timeline while players align the rendition with the video.
    pub fn to_webvtt(&self) -> String {
        let mpegts = self.start_pts.unwrap_or(0);
        let mut out = format!(
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{mpegts},LOCAL:{}\n\n",
            format_vtt_timestamp(self.start_ticks)
        );
        for cue in &self.cues {
            if cue.end_ticks <= cue.start_ticks || cue.text.is_empty() {
                continue;
            }
            write_cue(
                &mut out,
                cue.start_ticks,
                cue.end_ticks,
                &cue.text,
                cue.position,
            );
        }
        out
    }
}

/// A cue piece before its segment is published. `id` is kept only while the
/// segment is mutable, so a display-time caption can still be amended.
#[derive(Debug, Clone)]
struct StoredPiece {
    id: Option<CueId>,
    piece: CuePiece,
}

#[derive(Default, Debug)]
struct OpenSegment {
    cues: Vec<StoredPiece>,
    start_pts: Option<u64>,
}

impl OpenSegment {
    /// Adds a piece unless the same text already covers its range (608 and
    /// 708 often carry the same caption).
    fn push(&mut self, id: Option<CueId>, piece: CuePiece) {
        // A continuation of the same caption extends the last piece in place
        // instead of leaving a run of adjacent identical cues.
        if let Some(existing) = self.cues.iter_mut().find(|existing| {
            existing.id == id
                && existing.piece.text == piece.text
                && existing.piece.position == piece.position
                && existing.piece.end_ticks == piece.start_ticks
        }) {
            existing.piece.end_ticks = piece.end_ticks;
            return;
        }
        if self.cues.len() >= MAX_CUES_PER_SEGMENT {
            return;
        }
        let duplicate = self.cues.iter().any(|existing| {
            existing.piece.text == piece.text
                && existing.piece.position == piece.position
                && piece.start_ticks < existing.piece.end_ticks
                && existing.piece.start_ticks < piece.end_ticks
        });
        if !duplicate {
            self.cues.push(StoredPiece { id, piece });
        }
    }
}

/// Cuts a cue stream into fixed-length subtitle segments.
#[derive(Debug)]
pub struct Segmenter {
    seg_ticks: i64,
    window: usize,
    next_index: i64,
    latest_ticks: i64,
    /// Segments skipped after forward discontinuities, so sequence numbers
    /// stay contiguous.
    dropped: u64,
    open: BTreeMap<i64, OpenSegment>,
    finalized: VecDeque<SubtitleSegment>,
    max_open: usize,
}

impl Segmenter {
    pub fn new(segment_secs: u64, window: usize) -> Self {
        let seg_ticks = (segment_secs.max(1) as i64) * TICKS_PER_SECOND;
        let window = window.max(1);
        Self {
            seg_ticks,
            window,
            next_index: 0,
            latest_ticks: 0,
            dropped: 0,
            open: BTreeMap::new(),
            finalized: VecDeque::new(),
            max_open: window + LAG_SEGMENTS as usize + 4,
        }
    }

    pub fn segment_secs(&self) -> u64 {
        (self.seg_ticks / TICKS_PER_SECOND) as u64
    }

    /// The stream clock's latest position.
    pub fn latest_ticks(&self) -> i64 {
        self.latest_ticks
    }

    pub fn first_seq(&self) -> Option<u64> {
        self.finalized.front().map(|segment| segment.seq)
    }

    pub fn segments(&self) -> impl Iterator<Item = &SubtitleSegment> {
        self.finalized.iter()
    }

    pub fn segment(&self, seq: u64) -> Option<&SubtitleSegment> {
        self.finalized.iter().find(|segment| segment.seq == seq)
    }

    pub fn target_duration(&self) -> u64 {
        (self.seg_ticks / TICKS_PER_SECOND).max(1) as u64
    }

    /// Adds a cue (clipped to segment boundaries) and advances the clock to
    /// the cue's end. `anchor` maps an extractor tick to the MPEG-TS PTS.
    pub fn push_cue(&mut self, cue: &CaptionCue, anchor: impl Fn(i64) -> Option<u64>) {
        self.push_piece(cue, None, &anchor, true);
    }

    /// Adds a display-time event.
    ///
    /// A `Show` writes its text into the open segments (the end is
    /// provisional) without moving the clock: the stream clock decides when a
    /// segment is complete. An `End` clips every still-open piece of that cue,
    /// which bounds stale text to what was already published.
    pub fn push_event(&mut self, event: &CaptionEvent, anchor: impl Fn(i64) -> Option<u64>) {
        match event {
            CaptionEvent::Show { id, cue } => self.push_piece(cue, Some(*id), &anchor, false),
            CaptionEvent::End { id, end_ticks } => self.amend(*id, *end_ticks),
        }
    }

    /// Clips a displayed caption to its true end in segments that are still
    /// open. Published segments stay immutable: a late end leaves at most one
    /// segment of stale text.
    pub fn amend(&mut self, id: CueId, end_ticks: i64) {
        let end = end_ticks.max(0);
        for segment in self.open.values_mut() {
            segment.cues.retain_mut(|stored| {
                if stored.id != Some(id) {
                    return true;
                }
                if stored.piece.start_ticks >= end {
                    return false;
                }
                stored.piece.end_ticks = stored.piece.end_ticks.min(end);
                stored.piece.end_ticks > stored.piece.start_ticks
            });
        }
    }

    fn push_piece(
        &mut self,
        cue: &CaptionCue,
        id: Option<CueId>,
        anchor: &impl Fn(i64) -> Option<u64>,
        advance_clock: bool,
    ) {
        let start = cue.start_ticks.max(0);
        let end = cue
            .end_ticks
            .min(start.saturating_add(MAX_CUE_TICKS))
            .max(start.saturating_add(1));
        self.skip_forward_gap(start);
        // Published segments can no longer accept cues; skip straight past them.
        let mut index = (start / self.seg_ticks).max(self.next_index);
        loop {
            let seg_start = index.saturating_mul(self.seg_ticks);
            if seg_start >= end {
                break;
            }
            let piece_start = start.max(seg_start);
            let piece_end = end.min(seg_start.saturating_add(self.seg_ticks));
            if index >= self.next_index && piece_end > piece_start {
                let entry = self.open.entry(index).or_insert_with(|| OpenSegment {
                    cues: Vec::new(),
                    start_pts: anchor(seg_start),
                });
                entry.push(
                    id,
                    CuePiece {
                        start_ticks: piece_start,
                        end_ticks: piece_end,
                        text: cue.text.clone(),
                        position: cue.position,
                    },
                );
            }
            index = index.saturating_add(1);
        }
        if advance_clock {
            self.advance(end, anchor);
        }
    }

    /// Advances the stream clock, publishing segments that are far enough
    /// behind it.
    pub fn advance(&mut self, now_ticks: i64, anchor: impl Fn(i64) -> Option<u64>) {
        self.skip_forward_gap(now_ticks);
        self.latest_ticks = self.latest_ticks.max(now_ticks);
        let last_ready = self.latest_ticks / self.seg_ticks - LAG_SEGMENTS - 1;
        while self.next_index <= last_ready {
            self.finalize(self.next_index, &anchor);
            self.next_index += 1;
        }
        while self.open.len() > self.max_open {
            let Some(&oldest) = self.open.keys().next() else {
                break;
            };
            self.open.remove(&oldest);
        }
    }

    /// The rolling HLS subtitle playlist.
    pub fn playlist(&self) -> String {
        let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
        out.push_str(&format!(
            "#EXT-X-TARGETDURATION:{}\n",
            self.target_duration()
        ));
        out.push_str(&format!(
            "#EXT-X-MEDIA-SEQUENCE:{}\n",
            self.first_seq().unwrap_or(0)
        ));
        for segment in &self.finalized {
            out.push_str(&format!(
                "#EXTINF:{:.3},\nsubs/{}.vtt\n",
                segment.duration_secs(),
                segment.seq
            ));
        }
        out
    }

    fn seq_for(&self, index: i64) -> u64 {
        (index.max(0) as u64).saturating_sub(self.dropped)
    }

    fn skip_forward_gap(&mut self, ticks: i64) {
        if ticks <= self.latest_ticks.saturating_add(MAX_FORWARD_GAP_TICKS) {
            return;
        }
        let target = ticks / self.seg_ticks - LAG_SEGMENTS - 1;
        if target > self.next_index {
            self.dropped = self
                .dropped
                .saturating_add((target - self.next_index) as u64);
            self.next_index = target;
            self.open.clear();
        }
    }

    fn finalize(&mut self, index: i64, anchor: &impl Fn(i64) -> Option<u64>) {
        let mut open = self.open.remove(&index).unwrap_or_default();
        open.cues.sort_by(|a, b| {
            a.piece
                .start_ticks
                .cmp(&b.piece.start_ticks)
                .then_with(|| a.piece.text.cmp(&b.piece.text))
                .then_with(|| a.piece.position.cmp(&b.piece.position))
        });
        let start_ticks = index.saturating_mul(self.seg_ticks);
        let segment = SubtitleSegment {
            seq: self.seq_for(index),
            start_ticks,
            end_ticks: start_ticks.saturating_add(self.seg_ticks),
            start_pts: open.start_pts.or_else(|| anchor(start_ticks)),
            cues: open.cues.into_iter().map(|stored| stored.piece).collect(),
        };
        self.finalized.push_back(segment);
        while self.finalized.len() > self.window {
            self.finalized.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(start: i64, end: i64, text: &str) -> CaptionCue {
        CaptionCue::new(start, end, text)
    }

    fn positioned(start: i64, end: i64, text: &str, position: CaptionPosition) -> CaptionCue {
        CaptionCue::new(start, end, text).with_position(Some(position))
    }

    fn secs(value: i64) -> i64 {
        value * TICKS_PER_SECOND
    }

    fn no_anchor(_: i64) -> Option<u64> {
        None
    }

    #[test]
    fn cues_are_clipped_to_segments() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.push_cue(&cue(secs(10), secs(14), "HELLO"), |ticks| {
            Some(ticks as u64)
        });
        segmenter.advance(secs(30), no_anchor);
        let with_text: Vec<_> = segmenter
            .segments()
            .filter(|segment| !segment.cues.is_empty())
            .collect();
        assert_eq!(with_text.len(), 2);
        assert_eq!(with_text[0].seq, 2);
        assert_eq!(
            (
                with_text[0].cues[0].start_ticks,
                with_text[0].cues[0].end_ticks
            ),
            (secs(10), secs(12))
        );
        assert_eq!(with_text[1].seq, 3);
        assert_eq!(
            (
                with_text[1].cues[0].start_ticks,
                with_text[1].cues[0].end_ticks
            ),
            (secs(12), secs(14))
        );
    }

    #[test]
    fn segments_advance_even_without_cues_and_the_window_is_bounded() {
        let mut segmenter = Segmenter::new(4, 3);
        segmenter.advance(secs(60), no_anchor);
        let seqs: Vec<_> = segmenter.segments().map(|segment| segment.seq).collect();
        assert_eq!(seqs, vec![11, 12, 13]);
        assert_eq!(segmenter.first_seq(), Some(11));
    }

    #[test]
    fn playlist_media_sequence_advances() {
        let mut segmenter = Segmenter::new(4, 3);
        segmenter.advance(secs(12), no_anchor);
        let first = segmenter.playlist();
        assert!(first.contains("#EXT-X-MEDIA-SEQUENCE:0"));
        segmenter.advance(secs(40), no_anchor);
        let later = segmenter.playlist();
        assert!(later.contains("#EXT-X-MEDIA-SEQUENCE:6"), "{later}");
        assert!(later.contains("#EXT-X-TARGETDURATION:4"));
    }

    #[test]
    fn cue_block_renders_position_as_settings() {
        // A centred box at 25% with size 75 would span -12.5..62.5; the clamp
        // slides it to 37 so it starts at 0.
        let position = CaptionPosition::new(100, 25, 75, caption_core::CaptionAlign::Center);
        assert_eq!(position.column_pct, 37);
        assert_eq!(
            cue_block(&positioned(secs(1), secs(2), "HI", position)),
            "00:00:01.000 --> 00:00:02.000 line:100% position:37% align:center size:75%\nHI\n\n"
        );
    }

    #[test]
    fn cue_block_without_position_is_unchanged() {
        assert_eq!(
            cue_block(&cue(secs(1), secs(2), "HI")),
            "00:00:01.000 --> 00:00:02.000\nHI\n\n"
        );
    }

    #[test]
    fn position_is_clamped_to_the_screen() {
        // A right-anchored box that would start left of the screen is slid
        // right, keeping its width; the line is clamped to the bottom.
        let position = CaptionPosition::new(250, 10, 90, caption_core::CaptionAlign::End);
        assert_eq!(position.line_pct, 100);
        assert_eq!(position.column_pct, 90);
        assert_eq!(position.width_pct, 90);
        assert_eq!(
            cue_block(&positioned(0, secs(1), "X", position)),
            "00:00:00.000 --> 00:00:01.000 line:100% position:90% align:end size:90%\nX\n\n"
        );
    }

    #[test]
    fn webvtt_is_anchored_on_the_segment_start() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.push_cue(&cue(secs(8), secs(9), "ONE"), |ticks| {
            Some(900_000 + ticks as u64)
        });
        segmenter.push_cue(&cue(secs(9), secs(10), "TWO"), |ticks| {
            Some(900_000 + ticks as u64)
        });
        segmenter.advance(secs(20), |ticks| Some(900_000 + ticks as u64));
        let segment = segmenter.segment(2).unwrap();
        let vtt = segment.to_webvtt();
        assert!(
            vtt.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:1620000,LOCAL:00:00:08.000\n"),
            "{vtt}"
        );
        assert!(vtt.contains("00:00:08.000 --> 00:00:09.000\nONE"), "{vtt}");
        assert!(vtt.contains("00:00:09.000 --> 00:00:10.000\nTWO"), "{vtt}");
    }

    #[test]
    fn empty_segments_still_carry_a_timestamp_map() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.advance(secs(12), |ticks| Some(90_000 + ticks as u64));
        let segment = segmenter.segment(0).unwrap();
        assert!(segment.cues.is_empty());
        assert_eq!(segment.start_pts, Some(90_000));
        assert!(
            segment
                .to_webvtt()
                .contains("X-TIMESTAMP-MAP=MPEGTS:90000,LOCAL:00:00:00.000")
        );
    }

    #[test]
    fn late_cues_for_published_segments_are_dropped() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.advance(secs(40), no_anchor);
        let before = segmenter.segment(0).unwrap().cues.len();
        segmenter.push_cue(&cue(secs(1), secs(2), "LATE"), |_| Some(0));
        assert_eq!(segmenter.segment(0).unwrap().cues.len(), before);
    }

    #[test]
    fn long_cues_are_clamped() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.push_cue(&cue(0, secs(10_000), "STUCK"), |_| Some(0));
        segmenter.advance(secs(100), no_anchor);
        assert!(segmenter.open.len() <= segmenter.max_open);
    }

    fn show(id: u64, start: i64, end: i64, text: &str) -> CaptionEvent {
        CaptionEvent::Show {
            id: CueId(id),
            cue: cue(start, end, text),
        }
    }

    fn show_at(
        id: u64,
        start: i64,
        end: i64,
        text: &str,
        position: CaptionPosition,
    ) -> CaptionEvent {
        CaptionEvent::Show {
            id: CueId(id),
            cue: positioned(start, end, text, position),
        }
    }

    fn end(id: u64, at: i64) -> CaptionEvent {
        CaptionEvent::End {
            id: CueId(id),
            end_ticks: at,
        }
    }

    fn pieces(segment: &SubtitleSegment) -> Vec<(i64, i64, &str)> {
        segment
            .cues
            .iter()
            .map(|cue| (cue.start_ticks, cue.end_ticks, cue.text.as_str()))
            .collect()
    }

    #[test]
    fn displayed_caption_is_amended_in_open_segments() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.push_event(&show(1, secs(1), secs(3), "HI"), no_anchor);
        segmenter.push_event(&end(1, secs(2)), no_anchor);
        segmenter.advance(secs(10), no_anchor);
        assert_eq!(
            pieces(segmenter.segment(0).unwrap()),
            vec![(secs(1), secs(2), "HI")]
        );
    }

    /// A segment that is already published cannot be amended: the stale tail
    /// stays, but it is bounded by one segment.
    #[test]
    fn late_end_leaves_at_most_one_segment_of_stale_text() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.push_event(&show(1, secs(1), secs(3), "HI"), no_anchor);
        segmenter.advance(secs(40), no_anchor);
        let before = pieces(segmenter.segment(0).unwrap());
        let before: Vec<_> = before
            .into_iter()
            .map(|(s, e, t)| (s, e, t.to_string()))
            .collect();
        segmenter.push_event(&end(1, secs(2)), no_anchor);
        let after = pieces(segmenter.segment(0).unwrap());
        let after: Vec<_> = after
            .into_iter()
            .map(|(s, e, t)| (s, e, t.to_string()))
            .collect();
        assert_eq!(before, after, "published segments are immutable");
        let stale = after[0].1 - secs(2);
        assert!(stale > 0 && stale <= secs(4), "{after:?}");
    }

    #[test]
    fn continuation_merges_into_one_piece_without_overlap() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.push_event(&show(1, 0, secs(1), "HI"), no_anchor);
        segmenter.push_event(&show(1, secs(1), secs(2), "HI"), no_anchor);
        segmenter.push_event(&end(1, secs(2)), no_anchor);
        segmenter.advance(secs(10), no_anchor);
        // One continuous caption, not two adjacent identical cues.
        assert_eq!(
            pieces(segmenter.segment(0).unwrap()),
            vec![(0, secs(2), "HI")]
        );
    }

    #[test]
    fn identical_overlapping_text_is_stored_once() {
        let mut segmenter = Segmenter::new(4, 10);
        // The same caption from 608 and from 708, slightly offset.
        segmenter.push_event(&show(1, 0, secs(1), "HI"), no_anchor);
        segmenter.push_event(&show(2, 10, secs(1) + 10, "HI"), no_anchor);
        segmenter.advance(secs(10), no_anchor);
        assert_eq!(
            pieces(segmenter.segment(0).unwrap()),
            vec![(0, secs(1), "HI")]
        );
    }

    #[test]
    fn simultaneous_windows_with_the_same_text_are_kept_apart() {
        let mut segmenter = Segmenter::new(4, 10);
        let left = CaptionPosition::new(50, 0, 50, caption_core::CaptionAlign::Start);
        let right = CaptionPosition::new(50, 50, 50, caption_core::CaptionAlign::Start);
        segmenter.push_event(&show_at(1, 0, secs(1), "HI", left), no_anchor);
        segmenter.push_event(&show_at(2, 0, secs(1), "HI", right), no_anchor);
        segmenter.advance(secs(10), no_anchor);
        let cues = &segmenter.segment(0).unwrap().cues;
        assert_eq!(cues.len(), 2, "{cues:?}");
        assert_eq!(cues[0].position, Some(left));
        assert_eq!(cues[1].position, Some(right));
    }

    #[test]
    fn forward_jumps_keep_sequence_numbers_contiguous() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.advance(secs(40), no_anchor);
        let last_seq = segmenter.segments().last().unwrap().seq;
        // 26 hours later the encoder restarts and the PTS jumps forward.
        segmenter.advance(secs(26 * 3600), no_anchor);
        segmenter.advance(secs(26 * 3600 + 40), no_anchor);
        let seqs: Vec<_> = segmenter.segments().map(|segment| segment.seq).collect();
        // The gap is closed: the sequence continues right after the last
        // published segment instead of jumping 26 hours ahead.
        assert!(seqs.first() > Some(&last_seq), "{seqs:?}");
        assert!(seqs.last().unwrap() - last_seq <= 20, "{seqs:?}");
        // Contiguous, and only the window is kept.
        assert!(
            seqs.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "{seqs:?}"
        );
        assert_eq!(seqs.len(), 10);
    }
}
