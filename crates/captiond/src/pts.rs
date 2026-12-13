//! MPEG-TS PTS tracking.
//!
//! The caption extractor reports cue times relative to the first PTS it saw,
//! but HLS subtitle segments need an `X-TIMESTAMP-MAP` anchored on the real
//! MPEG-TS PTS (90 kHz) so a player can align them with the video. This module
//! makes one cheap pass over the same TS bytes the extractor consumes, records
//! `(extractor tick, raw PTS)` pairs, and maps a cue time back to PTS.
//!
//! It mirrors the extractor's clock rules (wrap-around and discontinuity
//! rebasing), so both timelines stay in step.

use std::collections::VecDeque;

use caption_core::{PTS_MASK, PtsClock};

/// PTS records kept: at ~1 per video frame this covers minutes of stream.
const MAX_RECORDS: usize = 1024;
/// A backward PES PTS step larger than this is a discontinuity, not B-frame
/// reordering (same threshold as caption-core).
const DISCONTINUITY_BACKWARD_TICKS: i64 = 45_000;
const TS_PACKET_SIZE: usize = 188;
const TS_SYNC_BYTE: u8 = 0x47;

#[derive(Debug, Clone, Copy)]
struct PtsRecord {
    ticks: i64,
    raw: u64,
}

/// Tracks PTS on the first video PID of the first program.
#[derive(Debug, Default)]
pub struct PtsTracker {
    leftover: Vec<u8>,
    clock: PtsClock,
    last: i64,
    offset: i64,
    records: VecDeque<PtsRecord>,
    pmt_pid: Option<u16>,
    video_pid: Option<u16>,
}

fn is_video_stream_type(stream_type: u8) -> bool {
    matches!(stream_type, 0x01 | 0x02 | 0x10 | 0x1B | 0x24 | 0x42 | 0xEA)
}

impl PtsTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds TS bytes, keeping packet-boundary state between calls.
    pub fn scan(&mut self, bytes: &[u8]) {
        let mut data = std::mem::take(&mut self.leftover);
        data.extend_from_slice(bytes);
        let mut offset = 0;
        while data.len() - offset >= TS_PACKET_SIZE {
            if data[offset] != TS_SYNC_BYTE {
                offset += 1;
                continue;
            }
            self.packet(&data[offset..offset + TS_PACKET_SIZE]);
            offset += TS_PACKET_SIZE;
        }
        self.leftover = data[offset..].to_vec();
        if self.leftover.len() > TS_PACKET_SIZE * 4 {
            self.leftover.clear();
        }
    }

    /// The newest stream time seen, in extractor ticks.
    pub fn latest_ticks(&self) -> Option<i64> {
        self.records.back().map(|record| record.ticks)
    }

    /// Maps an extractor tick time to the 33-bit MPEG-TS PTS.
    pub fn map(&self, ticks: i64) -> Option<u64> {
        let first = self.records.front()?;
        let record = self
            .records
            .iter()
            .rev()
            .find(|record| record.ticks <= ticks)
            .unwrap_or(first);
        let delta = ticks - record.ticks;
        let mapped = if delta >= 0 {
            record.raw.wrapping_add(delta as u64)
        } else {
            record.raw.wrapping_sub((-delta) as u64)
        };
        Some(mapped & PTS_MASK)
    }

    fn packet(&mut self, packet: &[u8]) {
        let pusi = packet[1] & 0x40 != 0;
        let pid = (((packet[1] & 0x1F) as u16) << 8) | packet[2] as u16;
        let adaptation = (packet[3] >> 4) & 0x03;
        let mut payload = &packet[4..];
        match adaptation {
            2 => return,
            3 => {
                let length = payload[0] as usize;
                if 1 + length >= payload.len() {
                    return;
                }
                payload = &payload[1 + length..];
            }
            _ => {}
        }
        if payload.is_empty() {
            return;
        }
        if pid == 0 && pusi {
            self.parse_pat(payload);
        } else if Some(pid) == self.pmt_pid && pusi {
            self.parse_pmt(payload);
        }
        if Some(pid) == self.video_pid && pusi {
            self.parse_pes(payload);
        }
    }

    fn section<'a>(&self, payload: &'a [u8]) -> Option<&'a [u8]> {
        let pointer = *payload.first()? as usize;
        payload.get(1 + pointer..)
    }

    fn parse_pat(&mut self, payload: &[u8]) {
        let Some(section) = self.section(payload) else {
            return;
        };
        if section.len() < 8 || section[0] != 0x00 {
            return;
        }
        let section_length = (((section[1] & 0x0F) as usize) << 8) | section[2] as usize;
        let end = (3 + section_length).min(section.len());
        let mut i = 8;
        while i + 4 <= end.saturating_sub(4) {
            let program_number = u16::from_be_bytes([section[i], section[i + 1]]);
            let pid = u16::from_be_bytes([section[i + 2], section[i + 3]]) & 0x1FFF;
            if program_number != 0 {
                self.pmt_pid = Some(pid);
                return;
            }
            i += 4;
        }
    }

    fn parse_pmt(&mut self, payload: &[u8]) {
        let Some(section) = self.section(payload) else {
            return;
        };
        if section.len() < 12 || section[0] != 0x02 {
            return;
        }
        let section_length = (((section[1] & 0x0F) as usize) << 8) | section[2] as usize;
        let end = (3 + section_length).min(section.len());
        if end < 12 {
            return;
        }
        let program_info_length =
            (u16::from_be_bytes([section[10], section[11]]) & 0x0FFF) as usize;
        let mut i = 12 + program_info_length;
        let mut video_pid = None;
        while i + 5 <= end.saturating_sub(4) {
            let stream_type = section[i];
            let pid = u16::from_be_bytes([section[i + 1], section[i + 2]]) & 0x1FFF;
            let es_info_length =
                (u16::from_be_bytes([section[i + 3], section[i + 4]]) & 0x0FFF) as usize;
            if video_pid.is_none() && is_video_stream_type(stream_type) {
                video_pid = Some(pid);
            }
            i += 5 + es_info_length;
        }
        if video_pid.is_some() {
            self.video_pid = video_pid;
        }
    }

    fn parse_pes(&mut self, payload: &[u8]) {
        if payload.len() < 14 || payload[0] != 0 || payload[1] != 0 || payload[2] != 1 {
            return;
        }
        let stream_id = payload[3];
        if !(0xE0..=0xEF).contains(&stream_id) {
            return;
        }
        let pts_dts_flags = (payload[7] >> 6) & 0x03;
        if pts_dts_flags < 2 {
            return;
        }
        let b = &payload[9..14];
        let raw = (((b[0] & 0x0E) as u64) << 29)
            | ((b[1] as u64) << 22)
            | (((b[2] & 0xFE) as u64) << 14)
            | ((b[3] as u64) << 7)
            | ((b[4] as u64) >> 1);
        self.record(raw);
    }

    fn record(&mut self, raw: u64) {
        let raw = raw & PTS_MASK;
        let mut ticks = self.clock.update(raw) + self.offset;
        if ticks + DISCONTINUITY_BACKWARD_TICKS < self.last {
            self.offset += self.last + 1 - ticks;
            ticks = self.last + 1;
        }
        let ticks = ticks.max(self.last);
        self.last = ticks;
        if self.records.len() >= MAX_RECORDS {
            self.records.pop_front();
        }
        self.records.push_back(PtsRecord { ticks, raw });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PMT_PID: u16 = 0x0100;
    const VIDEO_PID: u16 = 0x0101;

    fn ts_packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 184);
        let mut packet = vec![0xFFu8; TS_PACKET_SIZE];
        packet[0] = TS_SYNC_BYTE;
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
        body.extend_from_slice(&[0x1B]);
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
        let mut payload = vec![0x00, 0x00, 0x01, 0xE0];
        payload.extend_from_slice(&8u16.to_be_bytes());
        payload.push(0x84);
        payload.push(0x80);
        payload.push(5);
        payload.push(0x21 | (((pts >> 29) as u8) & 0x0E));
        payload.push((pts >> 22) as u8);
        payload.push(0x01 | (((pts >> 14) as u8) & 0xFE));
        payload.push((pts >> 7) as u8);
        payload.push(0x01 | (((pts << 1) as u8) & 0xFE));
        payload
    }

    fn stream(pts_values: &[u64]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&ts_packet(0, true, 0, &psi_payload(&pat_section())));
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
