//! H.264 SEI scanning for embedded closed-caption data.
//!
//! Walks an Annex B elementary stream looking only at NAL headers and the
//! payload of type-6 (SEI) NALs: video slice data is never touched, let alone
//! decoded. SEI NALs are bounded and buffered so a NAL split across PES/TS
//! packet boundaries still parses, while every other NAL is skipped in place.
//!
//! The ATSC A/53 carriage is `user_data_registered_itu_t_t35` (SEI payload
//! type 4) with country code 0xB5, provider code 0x0031 and user identifier
//! "GA94"/type 0x03, followed by `cc_data` triplets. Anything else in the SEI
//! is skipped by its declared payload size.

/// Largest SEI NAL kept. Real caption SEIs are a few hundred bytes; the cap
/// keeps a malformed NAL from growing the buffer without bound.
const MAX_SEI_NAL: usize = 64 * 1024;
/// Largest A/53 user-data payload parsed.
const MAX_A53_PAYLOAD: usize = 1024;

const SEI_NAL_TYPE: u8 = 6;
const SEI_USER_DATA_REGISTERED: usize = 4;
const ITU_T_T35_COUNTRY_US: u8 = 0xB5;
const ATSC_PROVIDER_CODE: u16 = 0x0031;
const ATSC_USER_IDENTIFIER: [u8; 4] = *b"GA94";
const ATSC_USER_DATA_TYPE_CC: u8 = 0x03;

/// Receives the caption bytes a stream carries.
///
/// `pts` is the presentation timestamp of the access unit the bytes belong
/// to, already unwrapped to a monotonic tick count.
pub trait CcSink {
    /// A CEA-608 byte pair; `field` is 1 or 2.
    fn cc_608(&mut self, field: u8, b1: u8, b2: u8, pts: Option<i64>);
    /// Two bytes of a DTVCC (CEA-708) packet. `packet_start` marks the
    /// triplet that carries the DTVCC packet header.
    fn cc_708(&mut self, data: [u8; 2], packet_start: bool, pts: Option<i64>);
}

#[derive(Debug, Default, Clone, Copy)]
pub struct H264Stats {
    pub sei_nals: u64,
    pub a53_blocks: u64,
    pub cc_triplets: u64,
    /// SEI NALs dropped for exceeding [`MAX_SEI_NAL`].
    pub oversized_sei: u64,
}

/// Incremental Annex B / SEI parser.
pub struct H264SeiParser {
    zeros: u32,
    expecting_header: bool,
    collecting: bool,
    nal: Vec<u8>,
    overflow: bool,
    current_pts: Option<i64>,
    nal_pts: Option<i64>,
    /// Reused A/53 payload buffer (avoids a 1 KiB stack array per SEI NAL).
    payload_buf: [u8; MAX_A53_PAYLOAD],
    stats: H264Stats,
}

impl Default for H264SeiParser {
    fn default() -> Self {
        Self::new()
    }
}

impl H264SeiParser {
    pub fn new() -> Self {
        Self {
            zeros: 0,
            expecting_header: false,
            collecting: false,
            nal: Vec::with_capacity(512),
            overflow: false,
            current_pts: None,
            nal_pts: None,
            payload_buf: [0; MAX_A53_PAYLOAD],
            stats: H264Stats::default(),
        }
    }

    /// Drops partial NAL state after a stream discontinuity.
    pub fn reset(&mut self) {
        self.zeros = 0;
        self.expecting_header = false;
        self.collecting = false;
        self.nal.clear();
        self.overflow = false;
        self.current_pts = None;
        self.nal_pts = None;
    }

    pub fn stats(&self) -> H264Stats {
        self.stats
    }

    /// Feeds elementary-stream bytes belonging to the access unit at `pts`.
    pub fn push(&mut self, bytes: &[u8], pts: Option<i64>, sink: &mut dyn CcSink) {
        if pts.is_some() {
            self.current_pts = pts;
        }
        let mut data = bytes;
        while !data.is_empty() {
            if !self.collecting && !self.expecting_header {
                // Fast path: outside a SEI NAL nothing matters until the next
                // start code, so zero runs and ordinary bytes are handled in
                // bulk instead of branch-per-byte over slice data.
                if data[0] == 0 {
                    let run = data.iter().take_while(|&&b| b == 0).count();
                    self.zeros = self.zeros.saturating_add(run as u32);
                    data = &data[run..];
                    continue;
                }
                if self.zeros >= 2 && data[0] == 1 {
                    self.zeros = 0;
                    self.expecting_header = true;
                    data = &data[1..];
                    continue;
                }
                self.zeros = 0;
                match data.iter().position(|&b| b == 0) {
                    Some(pos) => data = &data[pos..],
                    None => return,
                }
                continue;
            }

            let b = data[0];
            data = &data[1..];
            if self.expecting_header {
                self.expecting_header = false;
                self.collecting = b & 0x1F == SEI_NAL_TYPE;
                self.nal.clear();
                self.overflow = false;
                self.nal_pts = self.current_pts;
                continue;
            }
            // Inside a SEI NAL (bounded by MAX_SEI_NAL): per-byte is fine.
            if b == 0 {
                self.zeros = self.zeros.saturating_add(1);
                if !self.overflow {
                    if self.nal.len() < MAX_SEI_NAL {
                        self.nal.push(0);
                    } else {
                        self.overflow = true;
                    }
                }
            } else if b == 1 && self.zeros >= 2 {
                self.finish_nal(sink);
                self.zeros = 0;
                self.expecting_header = true;
            } else {
                self.zeros = 0;
                if !self.overflow {
                    if self.nal.len() < MAX_SEI_NAL {
                        self.nal.push(b);
                    } else {
                        self.overflow = true;
                    }
                }
            }
        }
    }

    /// Finishes a SEI NAL still buffered at end of stream.
    pub fn flush(&mut self, sink: &mut dyn CcSink) {
        self.finish_nal(sink);
        self.expecting_header = false;
        self.collecting = false;
        self.zeros = 0;
    }

    fn finish_nal(&mut self, sink: &mut dyn CcSink) {
        if !self.collecting {
            return;
        }
        self.collecting = false;
        if self.overflow {
            self.stats.oversized_sei += 1;
            self.nal.clear();
            return;
        }
        // Trailing zero bytes belong to the next start code, not the NAL.
        let end = self.nal.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        self.stats.sei_nals += 1;
        let pts = self.nal_pts;
        parse_sei(
            &self.nal[..end],
            pts,
            sink,
            &mut self.stats,
            &mut self.payload_buf,
        );
        self.nal.clear();
    }
}

/// Reads RBSP bytes, undoing emulation prevention (`00 00 03`).
struct RbspReader<'a> {
    data: &'a [u8],
    pos: usize,
    zeros: u8,
}

impl<'a> RbspReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            zeros: 0,
        }
    }

    fn read(&mut self) -> Option<u8> {
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            self.pos += 1;
            if self.zeros >= 2 && b == 0x03 {
                self.zeros = 0;
                continue;
            }
            self.zeros = if b == 0 { self.zeros + 1 } else { 0 };
            return Some(b);
        }
        None
    }

    fn skip(&mut self, n: usize) {
        for _ in 0..n {
            if self.read().is_none() {
                break;
            }
        }
    }

    /// A SEI payload type/size field: bytes of 0xFF accumulate.
    fn read_extended(&mut self) -> Option<usize> {
        let mut value: usize = 0;
        loop {
            let b = self.read()?;
            value = value.checked_add(b as usize)?;
            if b != 0xFF {
                return Some(value);
            }
        }
    }
}

fn parse_sei(
    nal: &[u8],
    pts: Option<i64>,
    sink: &mut dyn CcSink,
    stats: &mut H264Stats,
    payload: &mut [u8; MAX_A53_PAYLOAD],
) {
    let mut reader = RbspReader::new(nal);
    while let Some(payload_type) = reader.read_extended() {
        let Some(payload_size) = reader.read_extended() else {
            break;
        };
        if payload_type == SEI_USER_DATA_REGISTERED {
            if payload_size > MAX_A53_PAYLOAD {
                reader.skip(payload_size);
                continue;
            }
            let mut len = 0;
            let mut complete = true;
            for _ in 0..payload_size {
                match reader.read() {
                    Some(b) => {
                        payload[len] = b;
                        len += 1;
                    }
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            if complete {
                parse_a53(&payload[..len], pts, sink, stats);
            }
        } else {
            reader.skip(payload_size);
        }
    }
}

/// Parses an ATSC A/53 `user_data_registered_itu_t_t35` payload.
fn parse_a53(payload: &[u8], pts: Option<i64>, sink: &mut dyn CcSink, stats: &mut H264Stats) {
    // country code, provider code, "GA94", user_data_type_code
    if payload.len() < 8 {
        return;
    }
    if payload[0] != ITU_T_T35_COUNTRY_US {
        return;
    }
    let provider = u16::from_be_bytes([payload[1], payload[2]]);
    if provider != ATSC_PROVIDER_CODE {
        return;
    }
    if payload[3..7] != ATSC_USER_IDENTIFIER {
        return;
    }
    if payload[7] != ATSC_USER_DATA_TYPE_CC {
        return;
    }
    stats.a53_blocks += 1;
    let cc = &payload[8..];
    let Some(&header) = cc.first() else {
        return;
    };
    let process_cc_data = header & 0x40 != 0;
    let cc_count = (header & 0x1F) as usize;
    if !process_cc_data {
        return;
    }
    // header + em_data + triplets + marker byte
    if cc.len() < 2 + cc_count * 3 + 1 {
        return;
    }
    let triplets = &cc[2..2 + cc_count * 3];
    for t in triplets.as_chunks::<3>().0 {
        // Five marker bits, then cc_valid and cc_type.
        if t[0] & 0xF8 != 0xF8 {
            continue;
        }
        let valid = t[0] & 0x04 != 0;
        if !valid {
            continue;
        }
        let cc_type = t[0] & 0x03;
        stats.cc_triplets += 1;
        match cc_type {
            0 => sink.cc_608(1, t[1], t[2], pts),
            1 => sink.cc_608(2, t[1], t[2], pts),
            2 => sink.cc_708([t[1], t[2]], false, pts),
            3 => sink.cc_708([t[1], t[2]], true, pts),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RecordingSink {
        c608: Vec<(u8, u8, u8, Option<i64>)>,
        c708: Vec<([u8; 2], bool, Option<i64>)>,
    }

    impl CcSink for RecordingSink {
        fn cc_608(&mut self, field: u8, b1: u8, b2: u8, pts: Option<i64>) {
            self.c608.push((field, b1, b2, pts));
        }

        fn cc_708(&mut self, data: [u8; 2], packet_start: bool, pts: Option<i64>) {
            self.c708.push((data, packet_start, pts));
        }
    }

    /// A SEI NAL (with start code) carrying one A/53 cc_data block.
    fn sei_nal(triplets: &[[u8; 3]]) -> Vec<u8> {
        let mut a53 = vec![
            ITU_T_T35_COUNTRY_US,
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
        nal.push(0x80); // rbsp trailing
        nal
    }

    fn triplet(cc_type: u8, b1: u8, b2: u8) -> [u8; 3] {
        [0xFC | (cc_type & 0x03), b1, b2]
    }

    #[test]
    fn extracts_608_and_708_triplets() {
        let nal = sei_nal(&[
            triplet(0, 0x94, 0x20),
            triplet(1, 0x15, 0x2C),
            triplet(3, 0x42, 0x01),
            triplet(2, 0x02, 0x03),
        ]);
        let mut parser = H264SeiParser::new();
        let mut sink = RecordingSink::default();
        parser.push(&nal, Some(1000), &mut sink);
        parser.flush(&mut sink);
        assert_eq!(
            sink.c608,
            vec![(1, 0x94, 0x20, Some(1000)), (2, 0x15, 0x2C, Some(1000))]
        );
        assert_eq!(
            sink.c708,
            vec![
                ([0x42, 0x01], true, Some(1000)),
                ([0x02, 0x03], false, Some(1000))
            ]
        );
        assert_eq!(parser.stats().a53_blocks, 1);
        assert_eq!(parser.stats().cc_triplets, 4);
    }

    #[test]
    fn sei_split_across_pushes_still_parses() {
        let nal = sei_nal(&[triplet(0, 0x94, 0x20)]);
        let mut parser = H264SeiParser::new();
        let mut sink = RecordingSink::default();
        for chunk in nal.chunks(3) {
            parser.push(chunk, Some(7), &mut sink);
        }
        parser.flush(&mut sink);
        assert_eq!(sink.c608, vec![(1, 0x94, 0x20, Some(7))]);
    }

    #[test]
    fn non_a53_user_data_is_ignored() {
        // user_data_registered_itu_t_t35 for a different provider.
        let payload = [0xB5, 0x00, 0x2F, 0x01, 0x02, 0x03];
        let mut nal = vec![0x00, 0x00, 0x01, 0x06, 0x04, payload.len() as u8];
        nal.extend_from_slice(&payload);
        nal.push(0x80);
        let mut parser = H264SeiParser::new();
        let mut sink = RecordingSink::default();
        parser.push(&nal, Some(1), &mut sink);
        parser.flush(&mut sink);
        assert!(sink.c608.is_empty());
        assert!(sink.c708.is_empty());
        assert_eq!(parser.stats().a53_blocks, 0);
    }

    #[test]
    fn other_sei_payloads_are_skipped_by_size() {
        // One SEI NAL: a buffering-period payload (type 0) before the
        // caption payload (type 4).
        let caption = sei_nal(&[triplet(0, 0x41, 0x42)]);
        let mut nal = vec![0x00, 0x00, 0x01, 0x06, 0x00, 0x04, 0x01, 0x02, 0x03, 0x04];
        nal.extend_from_slice(&caption[5..]); // skip start code + NAL header
        let mut parser = H264SeiParser::new();
        let mut sink = RecordingSink::default();
        parser.push(&nal, Some(5), &mut sink);
        parser.flush(&mut sink);
        assert_eq!(sink.c608, vec![(1, 0x41, 0x42, Some(5))]);
    }

    #[test]
    fn oversized_sei_is_dropped_without_growing() {
        let mut parser = H264SeiParser::new();
        let mut sink = RecordingSink::default();
        parser.push(&[0, 0, 1, 0x06], None, &mut sink);
        let chunk = [0x55u8; 4096];
        for _ in 0..(MAX_SEI_NAL / 4096 + 2) {
            parser.push(&chunk, None, &mut sink);
        }
        parser.push(&[0, 0, 1, 0x65, 0x88], None, &mut sink);
        parser.flush(&mut sink);
        assert!(parser.nal.capacity() <= MAX_SEI_NAL + 4096);
        assert_eq!(parser.stats().oversized_sei, 1);
    }

    #[test]
    fn truncated_cc_data_is_ignored() {
        // cc_count says 3 triplets but the payload ends after one.
        let mut a53 = vec![0xB5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03, 0x43, 0xFF];
        a53.extend_from_slice(&triplet(0, 0x94, 0x20));
        let mut nal = vec![0x00, 0x00, 0x01, 0x06, 0x04, a53.len() as u8];
        nal.extend_from_slice(&a53);
        let mut parser = H264SeiParser::new();
        let mut sink = RecordingSink::default();
        parser.push(&nal, Some(1), &mut sink);
        parser.flush(&mut sink);
        assert!(sink.c608.is_empty());
    }

    #[test]
    fn emulation_prevention_in_sei_payload_is_removed() {
        // Payload bytes contain 00 00 03, escaped on the wire as 00 00 03 03.
        let nal = [
            0x00, 0x00, 0x01, 0x06, 0x04, 0x04, 0xB5, 0x00, 0x00, 0x03, 0x03, 0x80,
        ];
        let mut parser = H264SeiParser::new();
        let mut sink = RecordingSink::default();
        parser.push(&nal, Some(1), &mut sink);
        parser.flush(&mut sink);
        // Not an A/53 block, but must not panic or misparse the size.
        assert_eq!(parser.stats().sei_nals, 1);
    }

    /// Escapes an RBSP payload into an EBSP (00 00 0x → 00 00 03 0x).
    fn escape(rbsp: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut zeros = 0;
        for &b in rbsp {
            if zeros >= 2 && b <= 3 {
                out.push(0x03);
                zeros = 0;
            }
            out.push(b);
            zeros = if b == 0 { zeros + 1 } else { 0 };
        }
        out
    }

    #[test]
    fn invalid_triplet_after_emulation_prevention_is_skipped() {
        // RBSP triplet 00 00 00 (invalid marker) then a valid FC 41 42.
        let rbsp = [
            0xB5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03, 0x42, 0xFF, 0x00, 0x00, 0x00, 0xFC,
            0x41, 0x42, 0xFF,
        ];
        let mut nal = vec![0x00, 0x00, 0x01, 0x06, 0x04, rbsp.len() as u8];
        nal.extend_from_slice(&escape(&rbsp));
        nal.push(0x80);
        let mut parser = H264SeiParser::new();
        let mut sink = RecordingSink::default();
        parser.push(&nal, Some(3), &mut sink);
        parser.flush(&mut sink);
        assert_eq!(sink.c608, vec![(1, 0x41, 0x42, Some(3))]);
        assert_eq!(parser.stats().cc_triplets, 1);
    }

    #[test]
    fn zero_run_state_survives_push_boundaries() {
        let nal = sei_nal(&[triplet(0, 0x41, 0x42)]);
        // Split inside the start code: the zero run must carry over.
        let split = nal.iter().position(|&b| b == 1).unwrap();
        let mut parser = H264SeiParser::new();
        let mut sink = RecordingSink::default();
        parser.push(&nal[..split], Some(9), &mut sink);
        parser.push(&nal[split..], None, &mut sink);
        parser.flush(&mut sink);
        assert_eq!(sink.c608, vec![(1, 0x41, 0x42, Some(9))]);
    }
}
