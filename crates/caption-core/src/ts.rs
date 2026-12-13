//! Incremental MPEG-TS demultiplexer for closed-caption extraction.
//!
//! Only what captions need is assembled: the selected program's H.264 video
//! PID and, when the PMT advertises one, a private-data caption PID. Every
//! other packet is dropped after its 188-byte header has been read, and the
//! buffers that do hold payloads are reused, so a steady stream costs no
//! allocation per packet.
//!
//! The demuxer is fed arbitrary byte chunks: it keeps the partial 188-byte
//! packet between calls, resynchronises on the next sync byte after a bad
//! packet, and drops a partial PES on a continuity-counter gap instead of
//! splicing corrupt data into the video stream.
//!
//! PSI sections are length-checked but their CRC is not verified: a corrupt
//! PAT/PMT can only select a wrong PID, and every downstream parser is already
//! defensive against malformed payloads.

/// MPEG-TS packet size.
pub const TS_PACKET_SIZE: usize = 188;
/// MPEG-TS sync byte.
pub const TS_SYNC_BYTE: u8 = 0x47;

const PID_PAT: u16 = 0x0000;
/// Largest PSI section accepted; well above the 1021-byte spec maximum.
const MAX_SECTION_LEN: usize = 1024;
/// Cap on one PES packet. A video PES is unbounded when its length field is 0,
/// so without a cap a malformed stream could grow the buffer forever.
const MAX_PES_LEN: usize = 4 * 1024 * 1024;
/// Cap on PAT program entries; a real transport stream has a handful.
const MAX_PROGRAMS: usize = 256;

const STREAM_TYPE_H264: u8 = 0x1B;
const STREAM_TYPE_PRIVATE_DATA: u8 = 0x06;

const DESCRIPTOR_REGISTRATION: u8 = 0x05;
const DESCRIPTOR_VBI_TELETEXT: u8 = 0x56;
const DESCRIPTOR_VBI_SUBTITLE: u8 = 0x59;
const DESCRIPTOR_CAPTION_SERVICE: u8 = 0x86;
const REGISTRATION_ATSC: [u8; 4] = *b"GA94";

/// Receives the elementary streams the demuxer assembles.
///
/// `pts` is the raw 33-bit PES timestamp, when the PES header carried one.
pub trait ElementaryStreamSink {
    /// One complete (or PUSI-terminated) video PES payload.
    fn video_pes(&mut self, payload: &[u8], pts: Option<u64>);
    /// One complete (or PUSI-terminated) caption-data PES payload.
    fn caption_pes(&mut self, payload: &[u8], pts: Option<u64>);

    /// The stream had a discontinuity (an adaptation-field indicator or a
    /// continuity gap): any partially decoded state should be dropped.
    fn discontinuity(&mut self) {}
}

/// Counters useful for diagnostics and tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct TsStats {
    /// Packets whose sync byte was missing and required a resync.
    pub sync_errors: u64,
    /// Continuity-counter gaps on an assembled PID (a PES was dropped).
    pub continuity_errors: u64,
    /// PES buffers that hit [`MAX_PES_LEN`] and were dropped.
    pub pes_overflow: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProgramEntry {
    program_number: u16,
    pmt_pid: u16,
}

/// The PIDs selected from the PMT.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SelectedStreams {
    pub video_pid: Option<u16>,
    pub caption_pid: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PesKind {
    Video,
    Caption,
}

/// One TS packet's payload and the header flags a PES assembler needs.
struct PesPacket<'a> {
    payload: &'a [u8],
    pusi: bool,
    cc: u8,
    discontinuity: bool,
}

/// Reusable PES assembly buffer for one PID.
struct PesAssembler {
    buf: Vec<u8>,
    /// Total PES size including the 6-byte header; 0 until known / unbounded.
    expected: usize,
    last_cc: Option<u8>,
}

impl PesAssembler {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(64 * 1024),
            expected: 0,
            last_cc: None,
        }
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.expected = 0;
    }

    fn push(
        &mut self,
        packet: PesPacket<'_>,
        sink: &mut dyn ElementaryStreamSink,
        kind: PesKind,
        stats: &mut TsStats,
    ) {
        let PesPacket {
            payload,
            pusi,
            cc,
            discontinuity,
        } = packet;
        if discontinuity {
            // The spec says a discontinuity indicator means the continuity
            // counter may jump; it is not an error.
            self.reset();
            self.last_cc = None;
        }
        if let Some(last) = self.last_cc {
            if !pusi && cc == last {
                // Duplicate packet, allowed by the spec: drop it. A PUSI
                // packet is kept even with a repeated counter: it starts a
                // new PES after a lost packet.
                return;
            }
            if cc != (last + 1) & 0x0F {
                // Discontinuity: the partial PES can no longer be trusted.
                self.reset();
                stats.continuity_errors += 1;
                sink.discontinuity();
            }
        }
        self.last_cc = Some(cc);

        if pusi {
            self.flush(sink, kind);
        } else if self.buf.is_empty() {
            // Continuation without a start: nothing to attach it to.
            return;
        }

        if self.buf.len() + payload.len() > MAX_PES_LEN {
            self.reset();
            stats.pes_overflow += 1;
            return;
        }
        self.buf.extend_from_slice(payload);
        if self.expected == 0 && self.buf.len() >= 6 {
            let len = u16::from_be_bytes([self.buf[4], self.buf[5]]) as usize;
            if len > 0 {
                self.expected = 6 + len;
            }
        }
        if self.expected > 0 && self.buf.len() >= self.expected {
            self.flush(sink, kind);
        }
    }

    fn flush(&mut self, sink: &mut dyn ElementaryStreamSink, kind: PesKind) {
        if self.buf.len() >= 9 && self.buf[..3] == [0, 0, 1] {
            let packet_len = u16::from_be_bytes([self.buf[4], self.buf[5]]) as usize;
            let end = if packet_len == 0 {
                self.buf.len()
            } else {
                (6 + packet_len).min(self.buf.len())
            };
            let flags = self.buf[7];
            let payload_start = 9 + self.buf[8] as usize;
            let pts = if flags & 0x80 != 0 && self.buf.len() >= 14 {
                Some(read_pts(&self.buf[9..14]))
            } else {
                None
            };
            if payload_start < end {
                let payload = &self.buf[payload_start..end];
                match kind {
                    PesKind::Video => sink.video_pes(payload, pts),
                    PesKind::Caption => sink.caption_pes(payload, pts),
                }
            }
        }
        self.reset();
    }
}

/// A 33-bit PES timestamp from the five PTS bytes.
fn read_pts(b: &[u8]) -> u64 {
    (((b[0] as u64) >> 1) & 0x07) << 30
        | (b[1] as u64) << 22
        | ((b[2] as u64) >> 1) << 15
        | (b[3] as u64) << 7
        | ((b[4] as u64) >> 1)
}

/// Reassembles PSI sections that may span TS packets.
#[derive(Default)]
struct PsiAssembler {
    buf: Vec<u8>,
    expected: usize,
}

impl PsiAssembler {
    fn push(&mut self, payload: &[u8], pusi: bool, mut on_section: impl FnMut(&[u8])) {
        let mut data = payload;
        if pusi {
            let Some((&pointer, rest)) = data.split_first() else {
                return;
            };
            let pointer = pointer as usize;
            if pointer > rest.len() {
                self.buf.clear();
                self.expected = 0;
                return;
            }
            if !self.buf.is_empty() {
                self.append(&rest[..pointer]);
                if self.expected > 0 && self.buf.len() >= self.expected {
                    // A pointer_field that overshoots the section must not
                    // swallow it: hand over exactly the section.
                    let expected = self.expected;
                    on_section(&self.buf[..expected.min(self.buf.len())]);
                    self.buf.clear();
                    self.expected = 0;
                }
            }
            self.buf.clear();
            self.expected = 0;
            data = &rest[pointer..];
        }
        while !data.is_empty() {
            if self.expected == 0 {
                // Need the three-byte section header before the length is
                // known; a short fragment stays buffered across packets.
                let take = (3 - self.buf.len()).min(data.len());
                self.append(&data[..take]);
                data = &data[take..];
                if self.buf.len() < 3 {
                    return;
                }
                let section_len = (((self.buf[1] & 0x0F) as usize) << 8) | self.buf[2] as usize;
                self.expected = 3 + section_len;
                if self.expected > MAX_SECTION_LEN {
                    // Malformed length: drop the buffered PSI.
                    self.buf.clear();
                    self.expected = 0;
                    return;
                }
            }
            let need = self.expected.saturating_sub(self.buf.len());
            let take = need.min(data.len());
            self.append(&data[..take]);
            data = &data[take..];
            if self.buf.len() == self.expected {
                on_section(&self.buf);
                self.buf.clear();
                self.expected = 0;
            }
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        if self.buf.len() + bytes.len() <= MAX_SECTION_LEN {
            self.buf.extend_from_slice(bytes);
        }
    }
}

/// Incremental MPEG-TS demuxer.
pub struct TsDemuxer {
    carry: [u8; TS_PACKET_SIZE],
    carry_len: usize,
    pat: PsiAssembler,
    pmt: PsiAssembler,
    programs: Vec<ProgramEntry>,
    selected_program: Option<u16>,
    pmt_pid: Option<u16>,
    pmt_accum: PmtAccumulator,
    streams: SelectedStreams,
    caption_pid_override: Option<u16>,
    video_pes: PesAssembler,
    caption_pes: PesAssembler,
    stats: TsStats,
}

impl Default for TsDemuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl TsDemuxer {
    pub fn new() -> Self {
        Self {
            carry: [0; TS_PACKET_SIZE],
            carry_len: 0,
            pat: PsiAssembler::default(),
            pmt: PsiAssembler::default(),
            programs: Vec::new(),
            selected_program: None,
            pmt_pid: None,
            pmt_accum: PmtAccumulator::default(),
            streams: SelectedStreams::default(),
            caption_pid_override: None,
            video_pes: PesAssembler::new(),
            caption_pes: PesAssembler::new(),
            stats: TsStats::default(),
        }
    }

    /// Restricts decoding to `program_number`; the first program is used
    /// otherwise.
    pub fn select_program(&mut self, program_number: Option<u16>) {
        if self.selected_program != program_number {
            self.selected_program = program_number;
            self.programs.clear();
            self.pmt_pid = None;
            self.pmt = PsiAssembler::default();
            self.pmt_accum = PmtAccumulator::default();
            self.streams = SelectedStreams {
                video_pid: None,
                caption_pid: self.caption_pid_override,
            };
            self.video_pes.reset();
            self.caption_pes.reset();
        }
    }

    /// Forces the caption data PID, ignoring what the PMT advertises. Useful
    /// for providers whose private-data stream carries no descriptor.
    pub fn set_caption_pid(&mut self, pid: Option<u16>) {
        if self.caption_pid_override != pid {
            self.caption_pid_override = pid;
            self.streams.caption_pid = pid;
            self.caption_pes.reset();
        }
    }

    pub fn stats(&self) -> TsStats {
        self.stats
    }

    pub fn selected_streams(&self) -> SelectedStreams {
        self.streams
    }

    /// Feeds an arbitrary chunk of TS bytes.
    pub fn push(&mut self, mut bytes: &[u8], sink: &mut dyn ElementaryStreamSink) {
        if self.carry_len > 0 {
            let take = (TS_PACKET_SIZE - self.carry_len).min(bytes.len());
            self.carry[self.carry_len..self.carry_len + take].copy_from_slice(&bytes[..take]);
            self.carry_len += take;
            bytes = &bytes[take..];
            if self.carry_len == TS_PACKET_SIZE {
                // Only the chunk-boundary path copies; the direct path below
                // processes the caller's slice in place.
                let packet = self.carry;
                self.process_packet(&packet, sink);
                self.carry_len = 0;
            }
        }
        while bytes.len() >= TS_PACKET_SIZE {
            if bytes[0] == TS_SYNC_BYTE {
                let packet: &[u8; TS_PACKET_SIZE] = bytes[..TS_PACKET_SIZE]
                    .try_into()
                    .expect("slice length checked");
                self.process_packet(packet, sink);
                bytes = &bytes[TS_PACKET_SIZE..];
            } else {
                self.stats.sync_errors += 1;
                match bytes.iter().position(|&b| b == TS_SYNC_BYTE) {
                    Some(pos) => bytes = &bytes[pos..],
                    None => bytes = &[],
                }
            }
        }
        if !bytes.is_empty() {
            self.carry[..bytes.len()].copy_from_slice(bytes);
            self.carry_len = bytes.len();
        }
    }

    /// Flushes the PES packets still being assembled at end of stream.
    pub fn flush(&mut self, sink: &mut dyn ElementaryStreamSink) {
        self.video_pes.flush(sink, PesKind::Video);
        self.caption_pes.flush(sink, PesKind::Caption);
    }

    fn process_packet(
        &mut self,
        packet: &[u8; TS_PACKET_SIZE],
        sink: &mut dyn ElementaryStreamSink,
    ) {
        if packet[0] != TS_SYNC_BYTE {
            // Reachable through the carry buffer, which is filled before a
            // packet boundary is known.
            self.stats.sync_errors += 1;
            return;
        }
        if packet[1] & 0x80 != 0 {
            // transport_error_indicator: the payload is known corrupt.
            return;
        }
        let pusi = packet[1] & 0x40 != 0;
        let pid = (((packet[1] & 0x1F) as u16) << 8) | packet[2] as u16;
        let scrambling = packet[3] >> 6;
        let adaptation_control = (packet[3] >> 4) & 0x03;
        let cc = packet[3] & 0x0F;
        if scrambling != 0 {
            return;
        }
        let has_payload = adaptation_control & 0x01 != 0;
        let has_adaptation = adaptation_control & 0x02 != 0;
        let mut offset = 4;
        let mut discontinuity = false;
        if has_adaptation {
            let len = packet[4] as usize;
            if len > 0 {
                discontinuity = packet[5] & 0x80 != 0;
            }
            offset = 5 + len;
            if offset > TS_PACKET_SIZE {
                return;
            }
        }
        if discontinuity {
            sink.discontinuity();
        }
        if !has_payload || offset >= TS_PACKET_SIZE {
            return;
        }
        let payload = &packet[offset..];

        if pid == PID_PAT || Some(pid) == self.pmt_pid {
            self.handle_psi(pid, payload, pusi);
        } else if Some(pid) == self.streams.video_pid {
            self.video_pes.push(
                PesPacket {
                    payload,
                    pusi,
                    cc,
                    discontinuity,
                },
                sink,
                PesKind::Video,
                &mut self.stats,
            );
        } else if Some(pid) == self.streams.caption_pid {
            self.caption_pes.push(
                PesPacket {
                    payload,
                    pusi,
                    cc,
                    discontinuity,
                },
                sink,
                PesKind::Caption,
                &mut self.stats,
            );
        }
    }

    fn handle_psi(&mut self, pid: u16, payload: &[u8], pusi: bool) {
        if pid == PID_PAT {
            let asm = &mut self.pat;
            let programs = &mut self.programs;
            let selected = self.selected_program;
            let mut pmt_pid = self.pmt_pid;
            asm.push(payload, pusi, |section| {
                if section.first() == Some(&0x00) {
                    parse_pat(section, programs, selected, &mut pmt_pid);
                }
            });
            self.pmt_pid = pmt_pid;
        } else {
            let asm = &mut self.pmt;
            let accum = &mut self.pmt_accum;
            let mut complete = false;
            asm.push(payload, pusi, |section| {
                if section.first() == Some(&0x02) {
                    complete = parse_pmt(section, accum);
                }
            });
            if complete {
                let next = SelectedStreams {
                    video_pid: accum.video,
                    caption_pid: self.caption_pid_override.or(accum.caption),
                };
                if next.video_pid != self.streams.video_pid {
                    self.video_pes.reset();
                }
                if next.caption_pid != self.streams.caption_pid {
                    self.caption_pes.reset();
                }
                self.streams = next;
            }
        }
    }
}

/// The PMT as it is being received: a PMT may span several sections, and the
/// selection is only applied once the last one has arrived.
#[derive(Default)]
struct PmtAccumulator {
    active: bool,
    version: u8,
    last_section: u8,
    /// Bitmask of the sections received for this version.
    seen: u64,
    video: Option<u16>,
    caption: Option<u16>,
    undecorated_private: Vec<u16>,
}

fn parse_pat(
    section: &[u8],
    programs: &mut Vec<ProgramEntry>,
    selected: Option<u16>,
    pmt_pid: &mut Option<u16>,
) {
    if section.len() < 8 {
        return;
    }
    let section_len = (((section[1] & 0x0F) as usize) << 8) | section[2] as usize;
    let end = (3 + section_len).saturating_sub(4).min(section.len());
    let section_number = section[6];
    let last_section_number = section[7];
    // Sections of one PAT are consecutive; only the first clears, the rest
    // append, so a multi-section PAT keeps every program.
    if section_number == 0 {
        programs.clear();
    }
    let mut i = 8;
    while i + 4 <= end {
        let program_number = u16::from_be_bytes([section[i], section[i + 1]]);
        let pid = (((section[i + 2] & 0x1F) as u16) << 8) | section[i + 3] as u16;
        if program_number != 0 {
            // A repeated PAT section must not grow the list without bound.
            if let Some(existing) = programs
                .iter_mut()
                .find(|p| p.program_number == program_number)
            {
                existing.pmt_pid = pid;
            } else if programs.len() < MAX_PROGRAMS {
                programs.push(ProgramEntry {
                    program_number,
                    pmt_pid: pid,
                });
            }
        }
        i += 4;
    }
    if section_number != last_section_number {
        return;
    }
    *pmt_pid = match selected {
        // An explicitly requested program that is absent must not silently
        // fall back to another one.
        Some(number) => programs
            .iter()
            .find(|p| p.program_number == number)
            .map(|p| p.pmt_pid),
        None => programs.first().map(|p| p.pmt_pid),
    };
}

/// Accumulates one PMT section. Returns true once the last section has been
/// seen and the selection is complete.
fn parse_pmt(section: &[u8], accum: &mut PmtAccumulator) -> bool {
    if section.len() < 12 {
        return false;
    }
    let section_len = (((section[1] & 0x0F) as usize) << 8) | section[2] as usize;
    let end = (3 + section_len).saturating_sub(4).min(section.len());
    let section_number = section[6];
    let last_section_number = section[7];
    let version = (section[5] >> 1) & 0x1F;
    if accum.active && accum.version != version {
        accum.active = false;
    }
    if !accum.active {
        if section_number != 0 {
            // A middle section without its first: nothing trustworthy to add.
            return false;
        }
        *accum = PmtAccumulator {
            active: true,
            version,
            last_section: last_section_number,
            ..Default::default()
        };
    }
    accum.last_section = accum.last_section.max(last_section_number);
    accum.seen |= 1u64 << (section_number & 63);
    let program_info_len = (((section[10] & 0x0F) as usize) << 8) | section[11] as usize;
    let mut i = 12 + program_info_len;
    while i + 5 <= end {
        let stream_type = section[i];
        let pid = (((section[i + 1] & 0x1F) as u16) << 8) | section[i + 2] as u16;
        let es_info_len = (((section[i + 3] & 0x0F) as usize) << 8) | section[i + 4] as usize;
        let desc_start = i + 5;
        let desc_end = (desc_start + es_info_len).min(end);
        match stream_type {
            STREAM_TYPE_H264 if accum.video.is_none() => accum.video = Some(pid),
            STREAM_TYPE_PRIVATE_DATA => {
                let mut is_caption = false;
                let mut is_other = false;
                let mut j = desc_start;
                while j + 2 <= desc_end {
                    let tag = section[j];
                    let len = section[j + 1] as usize;
                    let body_end = (j + 2 + len).min(desc_end);
                    let body = &section[j + 2..body_end];
                    match tag {
                        DESCRIPTOR_CAPTION_SERVICE => is_caption = true,
                        DESCRIPTOR_REGISTRATION
                            if body.len() >= 4 && body[..4] == REGISTRATION_ATSC =>
                        {
                            is_caption = true
                        }
                        DESCRIPTOR_VBI_TELETEXT | DESCRIPTOR_VBI_SUBTITLE => is_other = true,
                        _ => {}
                    }
                    j = body_end;
                }
                if is_caption {
                    accum.caption = Some(pid);
                } else if !is_other {
                    accum.undecorated_private.push(pid);
                }
            }
            _ => {}
        }
        i = desc_start + es_info_len;
    }
    // Complete only when every section of this version arrived: a lost
    // middle section must not select a partial stream list.
    let needed = if accum.last_section >= 63 {
        u64::MAX
    } else {
        (1u64 << (accum.last_section + 1)) - 1
    };
    if accum.seen & needed != needed {
        return false;
    }
    // A lone private stream without any descriptor is how some providers
    // carry raw caption bytes; with several there is no way to tell which.
    // An operator can force one with `set_caption_pid`.
    if accum.caption.is_none() && accum.undecorated_private.len() == 1 {
        accum.caption = accum.undecorated_private.first().copied();
    }
    accum.active = false;
    true
}

/// Collects caption PES payloads by PID, for tests and diagnostics.
#[derive(Default)]
pub struct CapturingSink {
    pub video: Vec<(Option<u64>, Vec<u8>)>,
    pub caption: Vec<(Option<u64>, Vec<u8>)>,
}

impl ElementaryStreamSink for CapturingSink {
    fn video_pes(&mut self, payload: &[u8], pts: Option<u64>) {
        self.video.push((pts, payload.to_vec()));
    }

    fn caption_pes(&mut self, payload: &[u8], pts: Option<u64>) {
        self.caption.push((pts, payload.to_vec()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts_packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> [u8; TS_PACKET_SIZE] {
        assert!(payload.len() <= 184);
        let mut p = [0xFFu8; TS_PACKET_SIZE];
        p[0] = TS_SYNC_BYTE;
        p[1] = ((pusi as u8) << 6) | ((pid >> 8) as u8 & 0x1F);
        p[2] = pid as u8;
        p[3] = 0x10 | (cc & 0x0F);
        p[4..4 + payload.len()].copy_from_slice(payload);
        p
    }

    /// A packet whose adaptation field fills the rest, leaving a short payload.
    fn ts_packet_padded(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> [u8; TS_PACKET_SIZE] {
        let mut p = ts_packet(pid, pusi, cc, payload);
        let adaptation_len = 183 - payload.len();
        p[3] |= 0x20; // adaptation field present
        p[4] = adaptation_len as u8;
        p[5] = 0x00; // adaptation flags
        p[5 + adaptation_len..5 + adaptation_len + payload.len()].copy_from_slice(payload);
        p
    }

    fn pat_section(program: u16, pmt_pid: u16) -> Vec<u8> {
        pat_section_at(&[(program, pmt_pid)], 0, 0)
    }

    fn pat_section_at(entries: &[(u16, u16)], section: u8, last: u8) -> Vec<u8> {
        let mut s = vec![0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, section, last];
        for (program, pmt_pid) in entries {
            s.extend_from_slice(&program.to_be_bytes());
            s.extend_from_slice(&(0xE000 | pmt_pid).to_be_bytes());
        }
        s.extend_from_slice(&[0, 0, 0, 0]); // CRC (not checked)
        let section_len = s.len() - 3;
        s[1] = 0xB0 | ((section_len >> 8) as u8 & 0x0F);
        s[2] = section_len as u8;
        s
    }

    fn pmt_section(program: u16, streams: &[(u8, u16, &[u8])]) -> Vec<u8> {
        pmt_section_at(program, streams, 0, 0)
    }

    fn pmt_section_at(
        program: u16,
        streams: &[(u8, u16, &[u8])],
        section: u8,
        last: u8,
    ) -> Vec<u8> {
        let mut body = vec![0xC1, section, last];
        body.extend_from_slice(&(0xE000u16 | 0x0100).to_be_bytes()); // PCR pid
        body.extend_from_slice(&0xF000u16.to_be_bytes()); // program info length
        for (stream_type, pid, descriptors) in streams {
            body.push(*stream_type);
            body.extend_from_slice(&(0xE000 | pid).to_be_bytes());
            body.extend_from_slice(&(0xF000 | descriptors.len() as u16).to_be_bytes());
            body.extend_from_slice(descriptors);
        }
        let mut s = vec![0x02, 0x00, 0x00];
        s.extend_from_slice(&program.to_be_bytes());
        s.extend_from_slice(&body);
        s.extend_from_slice(&[0, 0, 0, 0]); // CRC (not checked)
        let section_len = s.len() - 3;
        s[1] = 0xB0 | ((section_len >> 8) as u8 & 0x0F);
        s[2] = section_len as u8;
        s
    }

    fn psi_payload(section: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8]; // pointer_field
        p.extend_from_slice(section);
        p
    }

    fn pes(stream_id: u8, pts: u64, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0x00, 0x00, 0x01, stream_id];
        let packet_len = payload.len() + 8; // header after length: 3 + 5 PTS
        p.extend_from_slice(&(packet_len as u16).to_be_bytes());
        p.push(0x84); // marker + PTS only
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

    fn push_pes(demux: &mut TsDemuxer, pid: u16, pes: &[u8], sink: &mut CapturingSink) {
        let mut cc = 0u8;
        for (i, chunk) in pes.chunks(184).enumerate() {
            let packet = ts_packet(pid, i == 0, cc, chunk);
            demux.push(&packet, sink);
            cc = (cc + 1) & 0x0F;
        }
    }

    #[test]
    fn selects_video_and_caption_pids_from_pat_and_pmt() {
        let mut demux = TsDemuxer::new();
        let mut sink = CapturingSink::default();
        demux.push(
            &ts_packet(PID_PAT, true, 0, &psi_payload(&pat_section(1, 0x100))),
            &mut sink,
        );
        let pmt = pmt_section(
            1,
            &[
                (STREAM_TYPE_H264, 0x101, &[]),
                (STREAM_TYPE_PRIVATE_DATA, 0x102, &[0x86, 0x01, 0x00]),
            ],
        );
        demux.push(&ts_packet(0x100, true, 0, &psi_payload(&pmt)), &mut sink);
        assert_eq!(
            demux.selected_streams(),
            SelectedStreams {
                video_pid: Some(0x101),
                caption_pid: Some(0x102),
            }
        );
    }

    #[test]
    fn reassembles_a_pes_split_across_packets() {
        let mut demux = TsDemuxer::new();
        let mut sink = CapturingSink::default();
        demux.push(
            &ts_packet(PID_PAT, true, 0, &psi_payload(&pat_section(1, 0x100))),
            &mut sink,
        );
        demux.push(
            &ts_packet(
                0x100,
                true,
                0,
                &psi_payload(&pmt_section(1, &[(STREAM_TYPE_H264, 0x101, &[])])),
            ),
            &mut sink,
        );
        let payload = vec![0xAB; 400];
        let pes = pes(0xE0, 90_000, &payload);
        push_pes(&mut demux, 0x101, &pes, &mut sink);
        assert_eq!(sink.video.len(), 1);
        assert_eq!(sink.video[0].0, Some(90_000));
        assert_eq!(sink.video[0].1, payload);
    }

    #[test]
    fn adaptation_field_is_skipped() {
        let mut demux = TsDemuxer::new();
        let mut sink = CapturingSink::default();
        demux.push(
            &ts_packet(PID_PAT, true, 0, &psi_payload(&pat_section(1, 0x100))),
            &mut sink,
        );
        demux.push(
            &ts_packet(
                0x100,
                true,
                0,
                &psi_payload(&pmt_section(1, &[(STREAM_TYPE_H264, 0x101, &[])])),
            ),
            &mut sink,
        );
        let pes = pes(0xE0, 0, &[1, 2, 3]);
        let mut packet = [0xFFu8; TS_PACKET_SIZE];
        packet[0] = TS_SYNC_BYTE;
        packet[1] = 0x41; // PUSI, video PID 0x0101
        packet[2] = 0x01;
        packet[3] = 0x30; // adaptation + payload
        packet[4] = 3; // adaptation length
        packet[5] = 0;
        packet[6] = 0;
        packet[7] = 0;
        packet[8..8 + pes.len()].copy_from_slice(&pes);
        demux.push(&packet, &mut sink);
        assert_eq!(sink.video.len(), 1);
        assert_eq!(sink.video[0].1, vec![1, 2, 3]);
    }

    #[test]
    fn continuity_gap_drops_the_partial_pes() {
        let mut demux = TsDemuxer::new();
        let mut sink = CapturingSink::default();
        demux.push(
            &ts_packet(PID_PAT, true, 0, &psi_payload(&pat_section(1, 0x100))),
            &mut sink,
        );
        demux.push(
            &ts_packet(
                0x100,
                true,
                0,
                &psi_payload(&pmt_section(1, &[(STREAM_TYPE_H264, 0x101, &[])])),
            ),
            &mut sink,
        );
        let pes = pes(0xE0, 0, &vec![7u8; 300]);
        // First packet starts the PES, second skips a continuity counter.
        demux.push(&ts_packet(0x101, true, 0, &pes[..184]), &mut sink);
        demux.push(&ts_packet(0x101, false, 5, &pes[184..]), &mut sink);
        assert!(sink.video.is_empty());
        assert_eq!(demux.stats().continuity_errors, 1);
    }

    #[test]
    fn pts_wraps_at_33_bits() {
        // The raw value is 33-bit; wrap handling lives in the PTS clock.
        let p = read_pts(&[0x0E, 0xFF, 0xFF, 0xFF, 0xFE]);
        assert_eq!(p, (1u64 << 33) - 1);
        assert_eq!(read_pts(&[0x21, 0x00, 0x01, 0x00, 0x01]), 0);
    }

    #[test]
    fn resyncs_after_garbage() {
        let mut demux = TsDemuxer::new();
        let mut sink = CapturingSink::default();
        let mut bytes = vec![0xAA; 17];
        bytes.extend_from_slice(&ts_packet(
            PID_PAT,
            true,
            0,
            &psi_payload(&pat_section(1, 0x100)),
        ));
        demux.push(&bytes, &mut sink);
        assert_eq!(demux.stats().sync_errors, 1);
        assert_eq!(demux.pmt_pid, Some(0x100));
    }

    fn select_video(demux: &mut TsDemuxer, sink: &mut CapturingSink) {
        demux.push(
            &ts_packet(PID_PAT, true, 0, &psi_payload(&pat_section(1, 0x100))),
            sink,
        );
        demux.push(
            &ts_packet(
                0x100,
                true,
                0,
                &psi_payload(&pmt_section(1, &[(STREAM_TYPE_H264, 0x101, &[])])),
            ),
            sink,
        );
    }

    /// A PSI fragment shorter than the three-byte section header used to be
    /// buffered with an unknown length, and the next packet looped forever.
    #[test]
    fn short_psi_fragment_does_not_stall() {
        let mut demux = TsDemuxer::new();
        let mut sink = CapturingSink::default();
        let section = pat_section(1, 0x100);
        // Adaptation-field padding leaves a two-byte payload, no stuffing.
        demux.push(
            &ts_packet_padded(PID_PAT, true, 0, &[0x00, section[0]]),
            &mut sink,
        );
        demux.push(&ts_packet(PID_PAT, false, 1, &section[1..]), &mut sink);
        assert_eq!(demux.pmt_pid, Some(0x100));
    }

    #[test]
    fn multi_section_pat_keeps_every_program() {
        let mut demux = TsDemuxer::new();
        let mut sink = CapturingSink::default();
        let mut payload = vec![0u8];
        payload.extend_from_slice(&pat_section_at(&[(1, 0x100)], 0, 1));
        payload.extend_from_slice(&pat_section_at(&[(2, 0x200)], 1, 1));
        demux.push(&ts_packet(PID_PAT, true, 0, &payload), &mut sink);
        demux.select_program(Some(2));
        demux.push(&ts_packet(PID_PAT, true, 0, &payload), &mut sink);
        assert_eq!(demux.pmt_pid, Some(0x200));
    }

    #[test]
    fn selected_program_absent_leaves_pmt_unset() {
        let mut demux = TsDemuxer::new();
        let mut sink = CapturingSink::default();
        demux.select_program(Some(9));
        demux.push(
            &ts_packet(PID_PAT, true, 0, &psi_payload(&pat_section(1, 0x100))),
            &mut sink,
        );
        assert_eq!(demux.pmt_pid, None);
    }

    #[test]
    fn multi_section_pmt_unions_streams() {
        let mut demux = TsDemuxer::new();
        let mut sink = CapturingSink::default();
        demux.push(
            &ts_packet(PID_PAT, true, 0, &psi_payload(&pat_section(1, 0x100))),
            &mut sink,
        );
        let first = pmt_section_at(1, &[(STREAM_TYPE_H264, 0x101, &[])], 0, 1);
        let second = pmt_section_at(
            1,
            &[(STREAM_TYPE_PRIVATE_DATA, 0x102, &[0x86, 0x01, 0x00])],
            1,
            1,
        );
        demux.push(&ts_packet(0x100, true, 0, &psi_payload(&first)), &mut sink);
        demux.push(&ts_packet(0x100, true, 1, &psi_payload(&second)), &mut sink);
        assert_eq!(
            demux.selected_streams(),
            SelectedStreams {
                video_pid: Some(0x101),
                caption_pid: Some(0x102),
            }
        );
    }

    #[test]
    fn transport_error_packet_is_dropped() {
        let mut demux = TsDemuxer::new();
        let mut sink = CapturingSink::default();
        select_video(&mut demux, &mut sink);
        let pes = pes(0xE0, 0, &[1, 2, 3]);
        let mut packet = ts_packet(0x101, true, 0, &pes);
        packet[1] |= 0x80; // transport_error_indicator
        demux.push(&packet, &mut sink);
        assert!(sink.video.is_empty());
    }

    #[test]
    fn discontinuity_indicator_is_not_a_continuity_error() {
        let mut demux = TsDemuxer::new();
        let mut sink = CapturingSink::default();
        select_video(&mut demux, &mut sink);
        let pes = pes(0xE0, 0, &vec![7u8; 300]);
        demux.push(&ts_packet(0x101, true, 0, &pes[..184]), &mut sink);
        let mut packet = [0xFFu8; TS_PACKET_SIZE];
        packet[0] = TS_SYNC_BYTE;
        packet[1] = 0x01;
        packet[2] = 0x01;
        packet[3] = 0x35; // adaptation + payload, cc 5
        packet[4] = 1; // adaptation length
        packet[5] = 0x80; // discontinuity_indicator
        packet[6..6 + 130].copy_from_slice(&pes[184..]);
        demux.push(&packet, &mut sink);
        assert_eq!(demux.stats().continuity_errors, 0);
    }

    /// A PCR-only adaptation packet in the middle of a PES must not disturb
    /// the assembly (its continuity counter does not advance).
    #[test]
    fn pcr_only_adaptation_packet_keeps_the_pes() {
        let mut demux = TsDemuxer::new();
        let mut sink = CapturingSink::default();
        select_video(&mut demux, &mut sink);
        let payload = vec![0xAB; 300];
        let pes = pes(0xE0, 0, &payload);
        demux.push(&ts_packet(0x101, true, 0, &pes[..184]), &mut sink);
        // Adaptation-only packet, same cc as the previous packet.
        let mut pcr = [0xFFu8; TS_PACKET_SIZE];
        pcr[0] = TS_SYNC_BYTE;
        pcr[1] = 0x01;
        pcr[2] = 0x01;
        pcr[3] = 0x20; // adaptation only, cc 0
        pcr[4] = 183;
        pcr[5] = 0x10; // PCR flag
        demux.push(&pcr, &mut sink);
        demux.push(&ts_packet(0x101, false, 1, &pes[184..]), &mut sink);
        assert_eq!(sink.video.len(), 1);
        assert_eq!(sink.video[0].1, payload);
        assert_eq!(demux.stats().continuity_errors, 0);
    }
}
