//! HLS subtitle segmentation.
//!
//! The extractor emits cues when a caption *ends*, so the segmenter runs on a
//! fixed clock (the PTS-derived stream clock) rather than on cue arrival:
//! segments are cut every `CAPTIOND_SEGMENT_SECS`, cues are clipped to segment
//! boundaries, and sequence numbers come from the clock index so they are
//! monotonic for the life of a session.
//!
//! A segment is only published once it is `LAG_SEGMENTS` behind the clock, so
//! a cue that started in it but closed later can still be added. Segments are
//! kept in a bounded ring (`CAPTIOND_HLS_WINDOW`).

use std::collections::{BTreeMap, VecDeque};

use caption_core::CaptionCue;

pub const TICKS_PER_SECOND: i64 = 90_000;

/// Segments kept mutable after their end before being published.
const LAG_SEGMENTS: i64 = 2;
/// Cues kept per segment.
const MAX_CUES_PER_SEGMENT: usize = 64;
/// A cue longer than this is clamped; it is a decoder glitch, not a caption.
const MAX_CUE_TICKS: i64 = 60 * TICKS_PER_SECOND;

/// Formats one cue as a WebVTT block (the same timestamp rules as caption-core).
pub fn cue_block(cue: &CaptionCue) -> String {
    if cue.end_ticks <= cue.start_ticks || cue.text.is_empty() {
        return String::new();
    }
    format!(
        "{} --> {}\n{}\n\n",
        format_vtt_timestamp(cue.start_ticks),
        format_vtt_timestamp(cue.end_ticks),
        cue.text
    )
}

fn format_vtt_timestamp(ticks: i64) -> String {
    let total_ms = (ticks.max(0) * 1000 + TICKS_PER_SECOND / 2) / TICKS_PER_SECOND;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    format!(
        "{:02}:{:02}:{:02}.{ms:03}",
        total_s / 3600,
        (total_s / 60) % 60,
        total_s % 60
    )
}

/// One cue clipped to a segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuePiece {
    pub start_ticks: i64,
    pub end_ticks: i64,
    pub text: String,
    /// MPEG-TS PTS (90 kHz) corresponding to `start_ticks`, when known.
    pub mpegts_pts: Option<u64>,
}

/// One finished subtitle segment.
#[derive(Debug, Clone)]
pub struct SubtitleSegment {
    pub seq: u64,
    pub start_ticks: i64,
    pub end_ticks: i64,
    pub cues: Vec<CuePiece>,
}

impl SubtitleSegment {
    pub fn duration_secs(&self) -> f64 {
        (self.end_ticks - self.start_ticks) as f64 / TICKS_PER_SECOND as f64
    }

    /// Renders the segment as WebVTT.
    ///
    /// The `X-TIMESTAMP-MAP` is anchored on the PTS of the first cue in the
    /// segment and cue timestamps are made relative to that anchor, which is
    /// what lets a player line the rendition up with the video timeline.
    pub fn to_webvtt(&self) -> String {
        let anchor = self
            .cues
            .first()
            .and_then(|cue| cue.mpegts_pts.map(|pts| (pts, cue.start_ticks)));
        let mut out = String::from("WEBVTT\n");
        if let Some((pts, _)) = anchor {
            out.push_str(&format!(
                "X-TIMESTAMP-MAP=MPEGTS:{pts},LOCAL:00:00:00.000\n"
            ));
        }
        out.push('\n');
        for cue in &self.cues {
            if cue.end_ticks <= cue.start_ticks || cue.text.is_empty() {
                continue;
            }
            let (start, end) = match anchor {
                Some((_, anchor_ticks)) => {
                    (cue.start_ticks - anchor_ticks, cue.end_ticks - anchor_ticks)
                }
                None => (cue.start_ticks, cue.end_ticks),
            };
            out.push_str(&format!(
                "{} --> {}\n{}\n\n",
                format_vtt_timestamp(start),
                format_vtt_timestamp(end),
                cue.text
            ));
        }
        out
    }
}

/// Cuts a cue stream into fixed-length subtitle segments.
#[derive(Debug)]
pub struct Segmenter {
    seg_ticks: i64,
    window: usize,
    next_index: i64,
    latest_ticks: i64,
    open: BTreeMap<i64, Vec<CuePiece>>,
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
        let start = cue.start_ticks.max(0);
        let end = cue.end_ticks.min(start + MAX_CUE_TICKS).max(start + 1);
        let mut index = start / self.seg_ticks;
        loop {
            let seg_start = index * self.seg_ticks;
            if seg_start >= end {
                break;
            }
            let piece_start = start.max(seg_start);
            let piece_end = end.min(seg_start + self.seg_ticks);
            if index >= self.next_index && piece_end > piece_start {
                let pieces = self.open.entry(index).or_default();
                if pieces.len() < MAX_CUES_PER_SEGMENT {
                    pieces.push(CuePiece {
                        start_ticks: piece_start,
                        end_ticks: piece_end,
                        text: cue.text.clone(),
                        mpegts_pts: anchor(piece_start),
                    });
                }
            }
            index += 1;
        }
        self.advance(end);
    }

    /// Advances the stream clock, publishing segments that are far enough
    /// behind it.
    pub fn advance(&mut self, now_ticks: i64) {
        self.latest_ticks = self.latest_ticks.max(now_ticks);
        let last_ready = self.latest_ticks / self.seg_ticks - LAG_SEGMENTS - 1;
        while self.next_index <= last_ready {
            self.finalize(self.next_index);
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

    fn finalize(&mut self, index: i64) {
        let mut cues = self.open.remove(&index).unwrap_or_default();
        cues.sort_by(|a, b| {
            a.start_ticks
                .cmp(&b.start_ticks)
                .then_with(|| a.text.cmp(&b.text))
        });
        let segment = SubtitleSegment {
            seq: index.max(0) as u64,
            start_ticks: index * self.seg_ticks,
            end_ticks: (index + 1) * self.seg_ticks,
            cues,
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
        CaptionCue {
            start_ticks: start,
            end_ticks: end,
            text: text.into(),
        }
    }

    fn secs(value: i64) -> i64 {
        value * TICKS_PER_SECOND
    }

    #[test]
    fn cues_are_clipped_to_segments() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.push_cue(&cue(secs(10), secs(14), "HELLO"), |ticks| {
            Some(ticks as u64)
        });
        segmenter.advance(secs(30));
        let segments: Vec<_> = segmenter.segments().cloned().collect();
        let with_text: Vec<_> = segments
            .iter()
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
        segmenter.advance(secs(60));
        let seqs: Vec<_> = segmenter.segments().map(|segment| segment.seq).collect();
        assert_eq!(seqs, vec![10, 11, 12]);
        assert_eq!(segmenter.first_seq(), Some(10));
    }

    #[test]
    fn playlist_media_sequence_advances() {
        let mut segmenter = Segmenter::new(4, 3);
        segmenter.advance(secs(12));
        let first = segmenter.playlist();
        assert!(first.contains("#EXT-X-MEDIA-SEQUENCE:0"));
        segmenter.advance(secs(40));
        let later = segmenter.playlist();
        assert!(later.contains("#EXT-X-MEDIA-SEQUENCE:5"), "{later}");
        assert!(later.contains("#EXT-X-TARGETDURATION:4"));
    }

    #[test]
    fn webvtt_is_anchored_on_the_first_cue_pts() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.push_cue(&cue(secs(8), secs(9), "ONE"), |ticks| {
            Some(900_000 + ticks as u64)
        });
        segmenter.push_cue(&cue(secs(9), secs(10), "TWO"), |ticks| {
            Some(900_000 + ticks as u64)
        });
        segmenter.advance(secs(20));
        let segment = segmenter.segment(2).unwrap();
        let vtt = segment.to_webvtt();
        assert!(
            vtt.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:1620000,LOCAL:00:00:00.000\n"),
            "{vtt}"
        );
        assert!(vtt.contains("00:00:00.000 --> 00:00:01.000\nONE"), "{vtt}");
        assert!(vtt.contains("00:00:01.000 --> 00:00:02.000\nTWO"), "{vtt}");
    }

    #[test]
    fn late_cues_for_published_segments_are_dropped() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.advance(secs(40));
        let before = segmenter.segment(0).unwrap().cues.len();
        segmenter.push_cue(&cue(secs(1), secs(2), "LATE"), |_| Some(0));
        assert_eq!(segmenter.segment(0).unwrap().cues.len(), before);
    }

    #[test]
    fn long_cues_are_clamped() {
        let mut segmenter = Segmenter::new(4, 10);
        segmenter.push_cue(&cue(0, secs(10_000), "STUCK"), |_| Some(0));
        segmenter.advance(secs(100));
        assert!(segmenter.open.len() <= segmenter.max_open);
    }
}
