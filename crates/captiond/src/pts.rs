//! MPEG-TS PTS tracking.
//!
//! The caption extractor reports cue times relative to the first PTS it saw,
//! but HLS subtitle segments need an `X-TIMESTAMP-MAP` anchored on the real
//! MPEG-TS PTS (90 kHz) so a player can align them with the video.
//!
//! Instead of parsing TS packets by hand, this runs a second
//! [`caption_core::ts::TsDemuxer`] over the very same bytes the extractor
//! consumes and mirrors the extractor's clock rules (wrap-around, backward
//! discontinuity rebasing, monotonic clamping). Same demuxer, same PES
//! sequence, same clock - so the recorded `(extractor tick, raw PTS)` pairs
//! line up with the cues.

use std::collections::VecDeque;

use caption_core::{
    PTS_MASK, PtsClock,
    ts::{ElementaryStreamSink, TsDemuxer},
};

/// PTS records kept: at ~1 per video frame this covers minutes of stream.
const MAX_RECORDS: usize = 1024;
/// A backward PES PTS step larger than this is a discontinuity, not B-frame
/// reordering (same threshold as caption-core).
const DISCONTINUITY_BACKWARD_TICKS: i64 = 45_000;

#[derive(Debug, Clone, Copy)]
struct PtsRecord {
    ticks: i64,
    raw: u64,
}

#[derive(Debug, Default)]
struct PtsState {
    clock: PtsClock,
    last: i64,
    offset: i64,
    records: VecDeque<PtsRecord>,
}

impl PtsState {
    /// Mirrors `caption_core`'s pipeline clock: unwrap the 33-bit PTS, rebase
    /// after a backward discontinuity, and never go backwards.
    fn record(&mut self, pts: Option<u64>) {
        let Some(raw) = pts else { return };
        let raw = raw & PTS_MASK;
        let mut ticks = self.clock.update(raw) + self.offset;
        if ticks + DISCONTINUITY_BACKWARD_TICKS < self.last {
            self.offset += self.last + 1 - ticks;
            ticks = self.last + 1;
        }
        let ticks = ticks.max(self.last);
        // A reordered frame (B-frame decode order) carries an earlier PTS than
        // the clock already reached. Recording it would pair that PTS with a
        // tick it never reached, and every later lookup would inherit the
        // difference: the subtitle timeline then runs that far ahead of the
        // video. The previous record already holds the right offset.
        if self
            .records
            .back()
            .is_some_and(|record| ticks <= record.ticks)
        {
            return;
        }
        self.last = ticks;
        if self.records.len() >= MAX_RECORDS {
            self.records.pop_front();
        }
        self.records.push_back(PtsRecord { ticks, raw });
    }
}

impl ElementaryStreamSink for PtsState {
    fn video_pes(&mut self, _payload: &[u8], pts: Option<u64>) {
        self.record(pts);
    }

    fn caption_pes(&mut self, _payload: &[u8], pts: Option<u64>) {
        self.record(pts);
    }
}

/// Tracks PTS with the same demuxer the caption extractor uses.
#[derive(Default)]
pub struct PtsTracker {
    demux: TsDemuxer,
    state: PtsState,
}

impl std::fmt::Debug for PtsTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtsTracker")
            .field("records", &self.state.records.len())
            .field("latest_ticks", &self.latest_ticks())
            .finish_non_exhaustive()
    }
}

impl PtsTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds TS bytes; packet-boundary state is kept between calls.
    pub fn scan(&mut self, bytes: &[u8]) {
        self.demux.push(bytes, &mut self.state);
    }

    /// The newest stream time seen, in extractor ticks.
    pub fn latest_ticks(&self) -> Option<i64> {
        self.state.records.back().map(|record| record.ticks)
    }

    /// Maps an extractor tick time to the 33-bit MPEG-TS PTS.
    pub fn map(&self, ticks: i64) -> Option<u64> {
        let first = self.state.records.front()?;
        // Records are monotonic in `ticks`.
        let position = self
            .state
            .records
            .partition_point(|record| record.ticks <= ticks);
        let record = if position == 0 {
            first
        } else {
            &self.state.records[position - 1]
        };
        let delta = ticks - record.ticks;
        let mapped = if delta >= 0 {
            record.raw.saturating_add(delta as u64)
        } else {
            record.raw.saturating_sub(delta.unsigned_abs())
        };
        Some(mapped & PTS_MASK)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAT_PID: u16 = 0x0000;
    const PMT_PID: u16 = 0x0100;
    const VIDEO_PID: u16 = 0x0101;

    fn ts_packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 184);
        let mut packet = vec![0xFFu8; 188];
        packet[0] = 0x47;
        packet[1] = ((pusi as u8) << 6) | ((pid >> 8) as u8 & 0x1F);
        packet[2] = pid as u8;
        packet[3] = 0x10 | (cc & 0x0F);
        packet[4..4 + payload.len()].copy_from_slice(payload);
        packet
    }

    fn psi_payload(section: &[u8]) -> Vec<u8> {
        let mut payload = vec![0u8];
        payload.extend_from_slice(section);
        payload
    }

    fn pat_section() -> Vec<u8> {
        let mut section = vec![0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00];
        section.extend_from_slice(&1u16.to_be_bytes());
        section.extend_from_slice(&(0xE000 | PMT_PID).to_be_bytes());
        section.extend_from_slice(&[0, 0, 0, 0]);
        section
    }

    fn pmt_section() -> Vec<u8> {
        let mut body = vec![0xC1, 0x00, 0x00];
        body.extend_from_slice(&(0xE000 | VIDEO_PID).to_be_bytes());
        body.extend_from_slice(&0xF000u16.to_be_bytes());
        body.push(0x1B);
        body.extend_from_slice(&(0xE000 | VIDEO_PID).to_be_bytes());
        body.extend_from_slice(&0xF000u16.to_be_bytes());
        let mut section = vec![0x02, 0x00, 0x00];
        section.extend_from_slice(&1u16.to_be_bytes());
        section.extend_from_slice(&body);
        section.extend_from_slice(&[0, 0, 0, 0]);
        let section_length = section.len() - 3;
        section[1] = 0xB0 | ((section_length >> 8) as u8 & 0x0F);
        section[2] = section_length as u8;
        section
    }

    fn pes(pts: u64) -> Vec<u8> {
        // One byte of ES payload: the demuxer only hands a PES to the sink
        // when there is payload after the header.
        let mut payload = vec![0x00, 0x00, 0x01, 0xE0];
        payload.extend_from_slice(&9u16.to_be_bytes());
        payload.push(0x84);
        payload.push(0x80);
        payload.push(5);
        payload.push(0x21 | (((pts >> 29) as u8) & 0x0E));
        payload.push((pts >> 22) as u8);
        payload.push(0x01 | (((pts >> 14) as u8) & 0xFE));
        payload.push((pts >> 7) as u8);
        payload.push(0x01 | (((pts << 1) as u8) & 0xFE));
        payload.push(0x00);
        payload
    }

    fn stream(pts_values: &[u64]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&ts_packet(PAT_PID, true, 0, &psi_payload(&pat_section())));
        out.extend_from_slice(&ts_packet(PMT_PID, true, 0, &psi_payload(&pmt_section())));
        for (i, pts) in pts_values.iter().enumerate() {
            out.extend_from_slice(&ts_packet(VIDEO_PID, true, i as u8, &pes(*pts)));
        }
        out
    }

    #[test]
    fn maps_ticks_to_pts() {
        let mut tracker = PtsTracker::new();
        tracker.scan(&stream(&[90_000, 180_000, 270_000]));
        assert_eq!(tracker.latest_ticks(), Some(180_000));
        assert_eq!(tracker.map(0), Some(90_000));
        assert_eq!(tracker.map(45_000), Some(135_000));
        assert_eq!(tracker.map(90_000), Some(180_000));
        assert_eq!(tracker.map(500_000), Some(590_000));
        // A tick before the first record extrapolates backwards.
        assert_eq!(tracker.map(-1000), Some(89_000));
    }

    /// A B-frame arrives with an earlier PTS than the clock already reached;
    /// its record must not shift the tick-to-PTS map.
    #[test]
    fn reordered_pes_do_not_shift_the_map() {
        let mut tracker = PtsTracker::new();
        // Decode order: 90_000, then a B-frame at 72_000, then 108_000.
        tracker.scan(&stream(&[90_000, 72_000, 108_000]));
        assert_eq!(tracker.map(0), Some(90_000));
        assert_eq!(tracker.map(9_000), Some(99_000));
    }

    #[test]
    fn survives_odd_chunk_boundaries() {
        let bytes = stream(&[90_000, 180_000]);
        let mut tracker = PtsTracker::new();
        for chunk in bytes.chunks(7) {
            tracker.scan(chunk);
        }
        assert_eq!(tracker.latest_ticks(), Some(90_000));
        assert_eq!(tracker.map(0), Some(90_000));
    }

    #[test]
    fn handles_wrap_and_backward_jumps() {
        let near_wrap = PTS_MASK - 90_000 + 1;
        let mut tracker = PtsTracker::new();
        tracker.scan(&stream(&[near_wrap, 100]));
        assert_eq!(tracker.latest_ticks(), Some(90_100));
        // A discontinuity backwards keeps the timeline monotonic and records
        // the new PTS at the new tick.
        tracker.scan(&stream(&[10_000]));
        let latest = tracker.latest_ticks().unwrap();
        assert!(latest > 90_000);
        assert_eq!(tracker.map(latest), Some(10_000));
    }
}
