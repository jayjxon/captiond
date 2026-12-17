//! CEA-708 (DTVCC) caption decoder.
//!
//! Reassembles DTVCC packets from `cc_data` triplets (cc_type 3 starts a
//! packet and carries its sequence number and size, cc_type 2 continues it),
//! splits them into service blocks, and interprets the C0/C1/G0/G1/C2/C3/G2/G3
//! code space of the configured service (service 1 by default) into the
//! eight-window model of ANSI/CTA-708-E: DefineWindow, SetWindowAttributes,
//! pen attributes/colour/location, display/hide/toggle/clear/delete, reset and
//! delays. Window contents are fixed grids, so memory stays bounded.
//!
//! Plain text is the output; colours, borders and effects are parsed and kept
//! on the window but not rendered.

use crate::{CaptionAlign, CaptionPosition};

pub const WINDOWS: usize = 8;
pub const MAX_ROWS: usize = 15;
pub const MAX_COLS: usize = 42;
/// Largest DTVCC packet: header + 127 payload bytes.
const MAX_PACKET: usize = 128;

/// Pen attributes from SetPenAttributes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PenAttributes {
    pub text_tag: u8,
    pub pen_size: u8,
    pub pen_offset: u8,
    pub font_tag: u8,
    pub edge_type: u8,
    pub underline: bool,
    pub italics: bool,
}

/// Pen colours from SetPenColor (6-bit RGB components).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PenColor {
    pub foreground: u8,
    pub background: u8,
    pub edge: u8,
}

/// One 708 window.
#[derive(Clone)]
pub struct Window {
    pub defined: bool,
    pub visible: bool,
    pub priority: u8,
    pub anchor_vertical: u8,
    pub anchor_horizontal: u8,
    pub anchor_point: u8,
    pub row_count: u8,
    pub column_count: u8,
    pub pen_row: u8,
    pub pen_column: u8,
    pub justify: u8,
    pub print_direction: u8,
    pub scroll_direction: u8,
    pub word_wrap: bool,
    pub pen_attributes: PenAttributes,
    pub pen_color: PenColor,
    text: [[char; MAX_COLS]; MAX_ROWS],
}

impl Default for Window {
    fn default() -> Self {
        Self {
            defined: false,
            visible: false,
            priority: 0,
            anchor_vertical: 0,
            anchor_horizontal: 0,
            anchor_point: 0,
            row_count: 1,
            column_count: 1,
            pen_row: 0,
            pen_column: 0,
            justify: 0,
            print_direction: 0,
            scroll_direction: 0,
            word_wrap: false,
            pen_attributes: PenAttributes::default(),
            pen_color: PenColor::default(),
            text: [[' '; MAX_COLS]; MAX_ROWS],
        }
    }
}

impl Window {
    fn clear(&mut self) {
        self.text = [[' '; MAX_COLS]; MAX_ROWS];
    }

    fn rows(&self) -> usize {
        (self.row_count as usize).clamp(1, MAX_ROWS)
    }

    fn columns(&self) -> usize {
        (self.column_count as usize).clamp(1, MAX_COLS)
    }

    fn scroll_up(&mut self) {
        let rows = self.rows();
        let cols = self.columns();
        for r in 1..rows {
            for c in 0..cols {
                self.text[r - 1][c] = self.text[r][c];
            }
        }
        self.text[rows - 1] = [' '; MAX_COLS];
    }

    fn write_char(&mut self, c: char) {
        let rows = self.rows();
        let cols = self.columns();
        if self.pen_row as usize >= rows {
            self.scroll_up();
            self.pen_row = (rows - 1) as u8;
        }
        if self.pen_column as usize >= cols {
            if !self.word_wrap {
                return;
            }
            self.pen_column = 0;
            self.pen_row += 1;
            if self.pen_row as usize >= rows {
                self.scroll_up();
                self.pen_row = (rows - 1) as u8;
            }
        }
        self.text[self.pen_row as usize][self.pen_column as usize] = c;
        self.pen_column += 1;
    }

    fn backspace(&mut self) {
        if self.pen_column > 0 {
            self.pen_column -= 1;
            let row = (self.pen_row as usize).min(MAX_ROWS - 1);
            let col = (self.pen_column as usize).min(MAX_COLS - 1);
            self.text[row][col] = ' ';
        }
    }

    fn carriage_return(&mut self) {
        self.pen_column = 0;
        self.pen_row += 1;
        if self.pen_row as usize >= self.rows() {
            self.scroll_up();
            self.pen_row = (self.rows() - 1) as u8;
        }
    }

    /// The window's non-empty lines, joined with `\n`.
    pub fn text(&self) -> String {
        let mut out = String::new();
        self.write_text(&mut out);
        out
    }

    /// Appends the window's non-empty lines to `out`, without allocating.
    fn write_text(&self, out: &mut String) {
        let mut first_line = true;
        for row in self.text.iter().take(self.rows()) {
            let Some(last) = row[..self.columns()].iter().rposition(|&c| c != ' ') else {
                continue;
            };
            if !first_line {
                out.push('\n');
            }
            out.extend(row[..=last].iter());
            first_line = false;
        }
    }

    /// Where this window is displayed, from its anchor and justification.
    ///
    /// The anchor is already a percentage of the screen. Justification picks
    /// the WebVTT alignment and the box width (full spans to the right edge),
    /// and SetPenLocation refines the column of a left-justified window.
    /// Anchors outside 0–100 carry no usable position.
    pub fn position(&self) -> Option<CaptionPosition> {
        if !self.defined || !self.visible {
            return None;
        }
        if self.anchor_vertical > 100 || self.anchor_horizontal > 100 {
            return None;
        }
        let justify = self.justify & 0x03;
        let align = match justify {
            1 => CaptionAlign::Center,
            2 => CaptionAlign::End,
            _ => CaptionAlign::Start,
        };
        let width_pct = if justify == 3 {
            100 - self.anchor_horizontal
        } else {
            (self.columns() as u32 * 100 / MAX_COLS as u32) as u8
        };
        // SetPenLocation places the text inside the window: a left-justified
        // window starts where its first written column does.
        let pen_offset = if justify == 0 {
            let first_col = self
                .text
                .iter()
                .take(self.rows())
                .find_map(|row| row[..self.columns()].iter().position(|&c| c != ' '))
                .unwrap_or(0);
            (first_col as u32 * 100 / MAX_COLS as u32) as u8
        } else {
            0
        };
        let column_pct = self.anchor_horizontal.saturating_add(pen_offset);
        Some(CaptionPosition::new(
            self.anchor_vertical,
            column_pct,
            width_pct,
            align,
        ))
    }
}

/// One visible window's text and position, reused across reads.
#[derive(Default)]
pub struct VisibleCaption {
    /// Window id (0–7).
    pub window: u8,
    /// The window's text, lines joined with `\n`.
    pub text: String,
    /// Where the window is displayed, when its anchor is usable.
    pub position: Option<CaptionPosition>,
}

/// One caption service: eight windows, the current pen target and the
/// one-shot command delay.
struct Service {
    windows: [Window; WINDOWS],
    current: Option<usize>,
    /// When a DLY delay expires, on the caption clock. Commands still execute
    /// immediately; their visible effect is deferred by shifting cue times to
    /// this deadline (see `delay_ticks`).
    delay_until: Option<i64>,
    /// Whether the visible text changed since it was last read.
    dirty: bool,
    /// Reused buffer for the visible text.
    text_buf: String,
    /// Reused per-window captions (text and position), in window-id order.
    captions: Vec<VisibleCaption>,
}

impl Default for Service {
    fn default() -> Self {
        Self {
            windows: std::array::from_fn(|_| Window::default()),
            current: None,
            delay_until: None,
            dirty: false,
            text_buf: String::new(),
            captions: Vec::new(),
        }
    }
}

impl Service {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Ticks the current DLY still defers text by at `now`.
    fn delay_ticks(&self, now: i64) -> i64 {
        self.delay_until
            .map(|deadline| (deadline - now).max(0))
            .unwrap_or(0)
    }

    fn current_mut(&mut self) -> Option<&mut Window> {
        let id = self.current?;
        self.windows[id].defined.then(|| &mut self.windows[id])
    }

    fn write_char(&mut self, c: char) {
        if let Some(w) = self.current_mut() {
            w.write_char(c);
        }
    }

    fn clear_windows(&mut self, map: u8) {
        for (id, window) in self.windows.iter_mut().enumerate() {
            if map & (1 << id) != 0 {
                window.clear();
            }
        }
    }

    fn set_visible(&mut self, map: u8, visible: bool) {
        for (id, window) in self.windows.iter_mut().enumerate() {
            if map & (1 << id) != 0 && window.defined {
                window.visible = visible;
            }
        }
    }

    fn toggle_windows(&mut self, map: u8) {
        for (id, window) in self.windows.iter_mut().enumerate() {
            if map & (1 << id) != 0 && window.defined {
                window.visible = !window.visible;
            }
        }
    }

    fn delete_windows(&mut self, map: u8) {
        for id in 0..WINDOWS {
            if map & (1 << id) != 0 {
                self.windows[id] = Window::default();
                if self.current == Some(id) {
                    self.current = None;
                }
            }
        }
    }

    /// Visible window text in reading order (top to bottom, left to right).
    fn visible_text(&self) -> String {
        let mut buf = String::new();
        self.write_visible_text(&mut buf);
        buf
    }

    /// Refreshes the per-window captions. Buffers are reused, so a repeated
    /// read does not allocate.
    ///
    /// One caption per window slot, in window-id order. A window that is not
    /// visible (never shown, cleared, hidden, deleted or reset) is reported
    /// with empty text: the consumer keys on the window id, so that empty
    /// entry is how it learns the text it was showing has gone away. Skipping
    /// those slots left every stale window's cue open forever, re-emitting it
    /// into every later segment.
    fn collect_visible_captions(&mut self) {
        for (id, window) in self.windows.iter().enumerate() {
            if id == self.captions.len() {
                self.captions.push(VisibleCaption::default());
            }
            let caption = &mut self.captions[id];
            caption.window = id as u8;
            caption.text.clear();
            caption.position = None;
            if window.defined && window.visible {
                window.write_text(&mut caption.text);
                caption.position = window.position();
            }
        }
        self.captions.truncate(WINDOWS);
    }

    /// Appends the visible window text, ordered by anchor position.
    fn write_visible_text(&self, out: &mut String) {
        let mut order = [0usize; WINDOWS];
        let mut count = 0;
        for (id, window) in self.windows.iter().enumerate() {
            if window.defined && window.visible {
                order[count] = id;
                count += 1;
            }
        }
        let key = |id: usize| {
            (
                self.windows[id].anchor_vertical,
                self.windows[id].anchor_horizontal,
                id,
            )
        };
        // Eight windows at most: insertion sort beats allocating a Vec.
        for i in 1..count {
            let mut j = i;
            while j > 0 && key(order[j]) < key(order[j - 1]) {
                order.swap(j, j - 1);
                j -= 1;
            }
        }
        for &id in &order[..count] {
            let window = &self.windows[id];
            let has_text = window
                .text
                .iter()
                .take(window.rows())
                .any(|row| row[..window.columns()].iter().any(|&c| c != ' '));
            if !has_text {
                continue;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            let mut first_row = true;
            for row in window.text.iter().take(window.rows()) {
                let Some(last) = row[..window.columns()].iter().rposition(|&c| c != ' ') else {
                    continue;
                };
                if !first_row {
                    out.push('\n');
                }
                out.extend(row[..=last].iter());
                first_row = false;
            }
        }
    }
}

/// Counters exposed for diagnostics and tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct Cea708Stats {
    pub packets: u64,
    pub sequence_errors: u64,
    pub service_blocks: u64,
    pub commands: u64,
}

/// CEA-708 decoder for one caption service.
pub struct Cea708Decoder {
    service_number: u8,
    packet: [u8; MAX_PACKET],
    packet_len: usize,
    expected: usize,
    last_seq: Option<u8>,
    service: Service,
    last_pts: i64,
    stats: Cea708Stats,
}

impl Default for Cea708Decoder {
    fn default() -> Self {
        Self::new(1)
    }
}

impl Cea708Decoder {
    /// `service_number` is 1–63; 1 is the primary caption service.
    pub fn new(service_number: u8) -> Self {
        Self {
            service_number: service_number.clamp(1, 63),
            packet: [0; MAX_PACKET],
            packet_len: 0,
            expected: 0,
            last_seq: None,
            service: Service::default(),
            last_pts: 0,
            stats: Cea708Stats::default(),
        }
    }

    pub fn stats(&self) -> Cea708Stats {
        self.stats
    }

    /// Extra ticks the active DLY command still defers later text by.
    pub fn delay_ticks(&self) -> i64 {
        self.service.delay_ticks(self.last_pts)
    }

    /// The visible text of the configured service.
    pub fn visible_text(&self) -> String {
        self.service.visible_text()
    }

    /// The visible text if it changed since the last call, in a reused buffer.
    pub fn take_dirty_text(&mut self) -> Option<&str> {
        if !std::mem::take(&mut self.service.dirty) {
            return None;
        }
        let mut buf = std::mem::take(&mut self.service.text_buf);
        buf.clear();
        self.service.write_visible_text(&mut buf);
        self.service.text_buf = buf;
        Some(&self.service.text_buf)
    }

    /// One caption per visible window if anything changed since the last call,
    /// in window-id order, each with its own text and position.
    pub fn take_dirty_captions(&mut self) -> Option<&[VisibleCaption]> {
        if !std::mem::take(&mut self.service.dirty) {
            return None;
        }
        self.service.collect_visible_captions();
        Some(&self.service.captions)
    }

    /// Drops all decode state, keeping counters. Used after a stream
    /// discontinuity.
    pub fn reset(&mut self) {
        self.service.reset();
        self.packet_len = 0;
        self.expected = 0;
        self.last_seq = None;
    }

    /// Feeds two bytes of DTVCC data at caption time `now` (90 kHz ticks).
    /// `packet_start` marks the triplet that carries the DTVCC packet header.
    pub fn push(&mut self, data: [u8; 2], packet_start: bool, now: i64) {
        self.last_pts = now;
        if packet_start {
            if self.packet_len > 0 {
                // The previous packet never completed.
                self.stats.sequence_errors += 1;
            }
            self.packet_len = 0;
            self.expected = 0;
            let header = data[0];
            let seq = header >> 6;
            let size_code = (header & 0x3F) as usize;
            let size = if size_code == 0 {
                127
            } else {
                size_code * 2 - 1
            };
            if let Some(last) = self.last_seq
                && seq != (last + 1) & 0x03
            {
                self.stats.sequence_errors += 1;
            }
            self.last_seq = Some(seq);
            self.packet[0] = header;
            self.packet_len = 1;
            self.expected = (1 + size).min(MAX_PACKET);
            self.append(&data[1..]);
        } else {
            self.append(&data);
        }
        if self.expected > 0 && self.packet_len == self.expected {
            self.process_packet();
            self.packet_len = 0;
            self.expected = 0;
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.packet_len < self.expected {
                self.packet[self.packet_len] = b;
                self.packet_len += 1;
            }
        }
    }

    fn process_packet(&mut self) {
        self.stats.packets += 1;
        let mut i = 1;
        while i < self.packet_len {
            let header = self.packet[i];
            i += 1;
            if header == 0 {
                break;
            }
            let mut service_number = (header >> 5) as usize;
            let block_size = (header & 0x1F) as usize;
            if service_number == 7 {
                if i >= self.packet_len {
                    break;
                }
                service_number = (self.packet[i] & 0x3F) as usize;
                i += 1;
            }
            let end = (i + block_size).min(self.packet_len);
            if service_number == self.service_number as usize {
                self.process_service_block(i, end);
            }
            i = end;
        }
    }

    fn process_service_block(&mut self, start: usize, end: usize) {
        let service = &mut self.service;
        let packet = &self.packet;
        let stats = &mut self.stats;
        let now = self.last_pts;
        let mut i = start;
        while i < end {
            let b = packet[i];
            match b {
                0x00..=0x1F => i += handle_c0(service, packet, i, end, stats),
                0x20..=0x7F => {
                    service.write_char(g0_char(b));
                    i += 1;
                }
                0x80..=0x9F => i += handle_c1(service, packet, i, end, now, stats),
                0xA0..=0xFF => {
                    service.write_char(g1_char(b));
                    i += 1;
                }
            }
        }
        stats.service_blocks += 1;
        service.dirty = true;
    }
}

fn handle_c0(
    service: &mut Service,
    packet: &[u8],
    i: usize,
    end: usize,
    stats: &mut Cea708Stats,
) -> usize {
    match packet[i] {
        0x03 => 1, // ETX
        0x08 => {
            if let Some(w) = service.current_mut() {
                w.backspace();
            }
            1
        }
        0x0C => {
            if let Some(w) = service.current_mut() {
                w.clear();
            }
            1
        }
        0x0D => {
            if let Some(w) = service.current_mut() {
                w.carriage_return();
            }
            1
        }
        0x0E => {
            if let Some(w) = service.current_mut() {
                w.pen_column = 0;
            }
            1
        }
        0x10 => {
            // EXT1: the next byte selects a C2/G2/C3/G3 code.
            if i + 1 >= end {
                return end - i;
            }
            let b = packet[i + 1];
            stats.commands += 1;
            match b {
                0x00..=0x1F => match b {
                    0x08 | 0x09 => service.write_char(' '),
                    _ => {}
                },
                0x20..=0x7F => service.write_char(g2_char(b)),
                0x80..=0x9F => {} // C3 commands are reserved
                0xA0..=0xFF => service.write_char(g3_char(b)),
            }
            2
        }
        0x18 => {
            // P16: two-byte character.
            if i + 2 >= end {
                return end - i;
            }
            let code = ((packet[i + 1] as u32) << 8) | packet[i + 2] as u32;
            service.write_char(char::from_u32(code).unwrap_or('\u{FFFD}'));
            3
        }
        _ => 1,
    }
}

fn handle_c1(
    service: &mut Service,
    packet: &[u8],
    i: usize,
    end: usize,
    now: i64,
    stats: &mut Cea708Stats,
) -> usize {
    let op = packet[i];
    let available = end - i;
    stats.commands += 1;
    match op {
        0x80..=0x87 => {
            let id = (op - 0x80) as usize;
            // Per 708, selecting an undefined window leaves the current
            // window undefined: following text is discarded.
            service.current = service.windows[id].defined.then_some(id);
            1
        }
        0x88..=0x8C => {
            if available < 2 {
                return available;
            }
            let map = packet[i + 1];
            match op {
                0x88 => service.clear_windows(map),
                0x89 => service.set_visible(map, true),
                0x8A => service.set_visible(map, false),
                0x8B => service.toggle_windows(map),
                _ => service.delete_windows(map),
            }
            2
        }
        0x8D => {
            // DLY: tenths of a second, one-shot.
            if available < 2 {
                return available;
            }
            service.delay_until = Some(now + packet[i + 1] as i64 * 9_000);
            2
        }
        0x8E => {
            // DLC: cancel delay.
            service.delay_until = None;
            1
        }
        0x8F => {
            service.reset();
            1
        }
        0x90 => {
            // SPA: 2 parameter bytes.
            if available < 3 {
                return available;
            }
            if let Some(w) = service.current_mut() {
                w.pen_attributes = PenAttributes {
                    text_tag: packet[i + 1] >> 4,
                    pen_size: (packet[i + 1] >> 2) & 0x03,
                    pen_offset: packet[i + 1] & 0x03,
                    font_tag: packet[i + 2] >> 5,
                    edge_type: (packet[i + 2] >> 2) & 0x07,
                    underline: packet[i + 2] & 0x02 != 0,
                    italics: packet[i + 2] & 0x01 != 0,
                };
            }
            3
        }
        0x91 => {
            // SPC: 3 parameter bytes, 6-bit colour components.
            if available < 4 {
                return available;
            }
            if let Some(w) = service.current_mut() {
                // Each parameter byte is a 6-bit colour plus 2 opacity bits.
                w.pen_color = PenColor {
                    foreground: (packet[i + 1] >> 2) & 0x3F,
                    background: (packet[i + 2] >> 2) & 0x3F,
                    edge: (packet[i + 3] >> 2) & 0x3F,
                };
            }
            4
        }
        0x92 => {
            // SPL: row and column.
            if available < 3 {
                return available;
            }
            if let Some(w) = service.current_mut() {
                let rows = w.rows();
                let cols = w.columns();
                w.pen_row = ((packet[i + 1] & 0x0F) as usize).min(rows - 1) as u8;
                w.pen_column = ((packet[i + 2] & 0x3F) as usize).min(cols - 1) as u8;
            }
            3
        }
        0x97 => {
            // SWA: 4 parameter bytes.
            if available < 5 {
                return available;
            }
            if let Some(w) = service.current_mut() {
                w.justify = packet[i + 3] & 0x03;
                w.print_direction = (packet[i + 3] >> 2) & 0x03;
                w.scroll_direction = (packet[i + 3] >> 4) & 0x03;
                w.word_wrap = packet[i + 3] & 0x40 != 0;
            }
            5
        }
        0x98..=0x9F => {
            // DF0–DF7: six parameter bytes.
            if available < 7 {
                return available;
            }
            let id = (op - 0x98) as usize;
            let w = &mut service.windows[id];
            w.defined = true;
            w.visible = packet[i + 1] & 0x20 != 0;
            w.priority = packet[i + 1] & 0x07;
            w.anchor_vertical = packet[i + 2] & 0x7F;
            w.anchor_horizontal = packet[i + 3];
            w.anchor_point = (packet[i + 4] >> 4) & 0x0F;
            w.row_count = ((packet[i + 4] & 0x0F) + 1).min(MAX_ROWS as u8);
            w.column_count = ((packet[i + 5] & 0x3F) + 1).min(MAX_COLS as u8);
            service.current = Some(id);
            7
        }
        _ => 1,
    }
}

fn g0_char(b: u8) -> char {
    match b {
        0x7F => '\u{266A}', // ♪
        _ => char::from(b),
    }
}

fn g1_char(b: u8) -> char {
    match b {
        0xA0 => ' ',
        _ => char::from(b), // Latin-1
    }
}

fn g2_char(b: u8) -> char {
    match b {
        0x20 => ' ',
        0x21 => '\u{00A0}',
        0x25 => '\u{2026}',
        0x2A => '\u{0160}',
        0x2C => '\u{0152}',
        0x30 => '\u{2588}',
        0x31 => '\u{2018}',
        0x32 => '\u{2019}',
        0x33 => '\u{201C}',
        0x34 => '\u{201D}',
        0x35 => '\u{2022}',
        0x39 => '\u{2122}',
        0x3A => '\u{0161}',
        0x3C => '\u{0153}',
        0x3D => '\u{2120}',
        0x3F => '\u{0178}',
        _ => ' ',
    }
}

fn g3_char(b: u8) -> char {
    match b {
        0xA0 => '\u{00A0}',
        // CEA-708 G3 is the "future" set; map the few defined punctuation
        // slots and fall back to nothing for the rest.
        0xA1 => '\u{00A1}',
        0xA2 => '\u{00A2}',
        0xA3 => '\u{00A3}',
        0xA4 => '\u{2044}',
        0xA5 => '\u{00A5}',
        0xA6 => '\u{2020}',
        0xA7 => '\u{00A7}',
        0xA8 => '\u{00A4}',
        0xA9 => '\u{2032}',
        0xAA => '\u{201C}',
        0xAB => '\u{00AB}',
        0xAC => '\u{2039}',
        0xAD => '\u{203A}',
        0xAE => '\u{FB01}',
        0xAF => '\u{FB02}',
        0xB0 => '\u{2013}',
        0xB1 => '\u{2014}',
        0xB2 => '\u{02DD}',
        0xB3 => '\u{2122}',
        0xB4 => '\u{2120}',
        0xB5 => '\u{2022}',
        0xB6 => '\u{2018}',
        0xB7 => '\u{2019}',
        0xB8 => '\u{00AE}',
        0xB9 => '\u{00A9}',
        0xBA => '\u{2122}',
        0xBB => '\u{203C}',
        0xBC => '\u{00B6}',
        0xBD => '\u{204B}',
        0xBE => '\u{204C}',
        0xBF => '\u{204D}',
        _ => ' ',
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a DTVCC packet for one service block and feeds it as triplets.
    fn feed_block(dec: &mut Cea708Decoder, seq: u8, block: &[u8]) {
        feed_block_at(dec, seq, block, 0);
    }

    fn feed_block_at(dec: &mut Cea708Decoder, seq: u8, block: &[u8], now: i64) {
        let mut payload = vec![(1 << 5) | (block.len() as u8 & 0x1F)];
        payload.extend_from_slice(block);
        if payload.len() % 2 == 0 {
            payload.push(0x00); // DTVCC payload is always odd-sized
        }
        let size_code = payload.len().div_ceil(2) as u8;
        let mut bytes = vec![(seq << 6) | size_code];
        bytes.extend_from_slice(&payload);
        for (n, pair) in bytes.chunks(2).enumerate() {
            dec.push([pair[0], pair[1]], n == 0, now);
        }
    }

    fn window_text(dec: &Cea708Decoder, id: usize) -> String {
        dec.service.windows[id].text()
    }

    #[test]
    fn define_window_and_print_text() {
        let mut dec = Cea708Decoder::new(1);
        // DF0: visible, priority 3, anchor 10/20, 2 rows x 20 cols.
        feed_block(
            &mut dec,
            0,
            &[
                0x98, 0x23, 0x0A, 0x14, 0x01, 0x13, 0x00, b'H', b'I', 0x0D, b'Y', b'O',
            ],
        );
        assert_eq!(window_text(&dec, 0), "HI\nYO");
        assert_eq!(dec.visible_text(), "HI\nYO");
        assert!(dec.service.windows[0].visible);
        assert_eq!(dec.service.windows[0].row_count, 2);
        assert_eq!(dec.service.windows[0].column_count, 20);
    }

    #[test]
    fn hidden_window_is_not_visible_until_dsw() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(
            &mut dec,
            0,
            &[0x98, 0x03, 0x00, 0x00, 0x00, 0x0F, 0x00, b'X', b'Y'],
        );
        assert_eq!(dec.visible_text(), "");
        feed_block(&mut dec, 1, &[0x89, 0x01]); // DSW window 0
        assert_eq!(dec.visible_text(), "XY");
        feed_block(&mut dec, 2, &[0x8A, 0x01]); // HDW window 0
        assert_eq!(dec.visible_text(), "");
    }

    #[test]
    fn toggle_and_clear() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(
            &mut dec,
            0,
            &[0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, b'A', b'B'],
        );
        feed_block(&mut dec, 1, &[0x8B, 0x01]); // TGW
        assert_eq!(dec.visible_text(), "");
        feed_block(&mut dec, 2, &[0x8B, 0x01]); // TGW
        assert_eq!(dec.visible_text(), "AB");
        feed_block(&mut dec, 3, &[0x88, 0x01]); // CLW
        assert_eq!(dec.visible_text(), "");
    }

    #[test]
    fn delete_window_removes_it() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(
            &mut dec,
            0,
            &[
                0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, b'A', b'B', 0x8C, 0x01,
            ],
        );
        assert_eq!(dec.visible_text(), "");
        assert!(!dec.service.windows[0].defined);
    }

    #[test]
    fn pen_attributes_and_color() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(
            &mut dec,
            0,
            &[
                0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, // DF0
                0x90, 0x51, 0x1F, // SPA
                0x91, 0x3F, 0xF0, 0x0A, // SPC
            ],
        );
        let w = &dec.service.windows[0];
        assert_eq!(w.pen_attributes.text_tag, 5);
        assert_eq!(w.pen_attributes.pen_size, 0);
        assert_eq!(w.pen_attributes.font_tag, 0);
        assert_eq!(w.pen_attributes.edge_type, 7);
        assert!(w.pen_attributes.underline);
        assert!(w.pen_attributes.italics);
        assert_eq!(w.pen_color.foreground, 0x0F);
        assert_eq!(w.pen_color.background, 0x3C);
        assert_eq!(w.pen_color.edge, 0x02);
    }

    #[test]
    fn pen_location_overwrites() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(
            &mut dec,
            0,
            &[
                0x98, 0x23, 0x00, 0x00, 0x01, 0x0F, 0x00, // DF0, 2 rows
                b'A', b'B', 0x92, 0x01, 0x00, // SPL row 1, col 0
                b'C',
            ],
        );
        assert_eq!(window_text(&dec, 0), "AB\nC");
    }

    #[test]
    fn multi_service_only_the_selected_one_is_decoded() {
        let mut dec = Cea708Decoder::new(2);
        let s1: &[u8] = &[0x98, 0x23, 0, 0, 0, 0x0F, 0, b'O', b'N', b'E'];
        let s2: &[u8] = &[0x98, 0x23, 0, 0, 0, 0x0F, 0, b'T', b'W', b'O'];
        let mut payload = vec![(1 << 5) | (s1.len() as u8)];
        payload.extend_from_slice(s1);
        payload.push((2 << 5) | (s2.len() as u8));
        payload.extend_from_slice(s2);
        if payload.len() % 2 == 0 {
            payload.push(0x00);
        }
        let size_code = payload.len().div_ceil(2) as u8;
        let mut bytes = vec![size_code];
        bytes.extend_from_slice(&payload);
        for (n, pair) in bytes.chunks(2).enumerate() {
            dec.push([pair[0], pair[1]], n == 0, 0);
        }
        assert_eq!(dec.visible_text(), "TWO");
    }

    #[test]
    fn truncated_commands_do_not_panic() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(&mut dec, 0, &[0x98, 0x23]); // DF0 without parameters
        feed_block(&mut dec, 1, &[0x90]); // SPA without parameters
        feed_block(&mut dec, 2, &[0x10]); // EXT1 at end of block
        feed_block(&mut dec, 3, &[0x18, 0x00]); // P16 truncated
    }

    #[test]
    fn sequence_discontinuity_is_counted() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(&mut dec, 0, b"A ");
        feed_block(&mut dec, 2, b"B ");
        assert_eq!(dec.stats().sequence_errors, 1);
    }

    #[test]
    fn word_wrap_moves_to_the_next_row() {
        let mut dec = Cea708Decoder::new(1);
        // DF0: 2 rows x 2 cols, word wrap on via SWA.
        feed_block(
            &mut dec,
            0,
            &[
                0x98, 0x23, 0x00, 0x00, 0x01, 0x01, 0x00, // 2 rows, 2 cols
                0x97, 0x00, 0x00, 0x40, 0x00, // SWA word wrap
                b'A', b'B', b'C',
            ],
        );
        assert_eq!(window_text(&dec, 0), "AB\nC");
    }

    #[test]
    fn reset_clears_windows() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(
            &mut dec,
            0,
            &[0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, b'A', b'B'],
        );
        feed_block(&mut dec, 1, &[0x8F]); // RST
        assert_eq!(dec.visible_text(), "");
    }

    #[test]
    fn delay_is_tracked_expires_and_cancels() {
        let mut dec = Cea708Decoder::new(1);
        feed_block_at(&mut dec, 0, &[0x8D, 0x0A], 0); // DLY 1s at t=0
        assert_eq!(dec.delay_ticks(), 90_000);
        feed_block_at(&mut dec, 1, &[0x00], 45_000);
        assert_eq!(dec.delay_ticks(), 45_000);
        feed_block_at(&mut dec, 2, &[0x00], 90_000);
        assert_eq!(dec.delay_ticks(), 0, "DLY is one-shot");
        feed_block_at(&mut dec, 3, &[0x8D, 0x0A], 100_000);
        assert_eq!(dec.delay_ticks(), 90_000);
        feed_block_at(&mut dec, 4, &[0x8E], 100_000); // DLC
        assert_eq!(dec.delay_ticks(), 0);
    }

    /// C1 CWx to an undefined window leaves the current window undefined, so
    /// following text is discarded instead of landing in the previous window.
    #[test]
    fn selecting_an_undefined_window_discards_text() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(
            &mut dec,
            0,
            &[0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, b'A', 0x81, b'B'],
        );
        assert_eq!(window_text(&dec, 0), "A");
    }

    /// A DTVCC packet arrives one triplet at a time; text appears only once
    /// the last triplet has completed the packet.
    #[test]
    fn packet_across_triplets_is_only_decoded_at_the_end() {
        let mut dec = Cea708Decoder::new(1);
        let packet = [
            0x46, 0x29, 0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, 0x48, 0x49, 0x00,
        ];
        for (n, pair) in packet.chunks(2).enumerate() {
            dec.push([pair[0], pair[1]], n == 0, 0);
            if n + 1 < packet.len() / 2 {
                assert_eq!(dec.visible_text(), "", "after triplet {n}");
            }
        }
        assert_eq!(dec.visible_text(), "HI");
    }

    /// SPL may carry row 15 / column 63 while the grid is 15x42; a backspace
    /// after it must not index out of bounds.
    #[test]
    fn out_of_range_pen_location_is_clamped() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(
            &mut dec,
            0,
            &[
                0x98, 0x23, 0x00, 0x00, 0x00, 0x00, 0x00, 0x92, 0x0F, 0x3F, 0x08,
            ],
        );
        assert!(dec.visible_text().is_empty());
    }

    #[test]
    fn window_position_uses_anchor_and_justification() {
        let mut window = Window {
            defined: true,
            visible: true,
            row_count: 2,
            column_count: 21,
            ..Window::default()
        };
        let position = window.position().unwrap();
        assert_eq!((position.line_pct, position.column_pct), (0, 0));
        assert_eq!(position.align, CaptionAlign::Start);
        assert_eq!(position.width_pct, 50, "21 of 42 columns");

        window.anchor_vertical = 8;
        window.anchor_horizontal = 4;
        let position = window.position().unwrap();
        assert_eq!((position.line_pct, position.column_pct), (8, 4));

        window.justify = 1;
        assert_eq!(window.position().unwrap().align, CaptionAlign::Center);
        window.justify = 2;
        assert_eq!(window.position().unwrap().align, CaptionAlign::End);
        window.justify = 3;
        let position = window.position().unwrap();
        assert_eq!(position.align, CaptionAlign::Start);
        assert_eq!(position.width_pct, 96, "full justification spans the width");

        // Out-of-range anchors carry no usable position.
        window.anchor_horizontal = 200;
        assert_eq!(window.position(), None);
    }

    #[test]
    fn pen_location_refines_the_column() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(
            &mut dec,
            0,
            &[
                0x98, 0x23, 0x00, 0x04, 0x00, 0x29, 0x00, // DF0 anchor 0,4, 42 cols
                0x92, 0x00, 0x15, // SPL row 0, column 21
                b'C',
            ],
        );
        let captions = dec.take_dirty_captions().unwrap();
        let position = captions[0].position.unwrap();
        assert_eq!(position.column_pct, 54, "4 + 21 of 42 columns");
        assert_eq!(position.width_pct, 46, "clamped so 54 + 46 == 100");
    }

    #[test]
    fn hidden_window_reports_its_text_gone() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(
            &mut dec,
            0,
            &[0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, b'H', b'I'],
        );
        assert_eq!(dec.take_dirty_captions().unwrap()[0].text, "HI");
        // HDW window 0: the text is no longer displayed, and the empty entry is
        // how a consumer keyed on the window id learns to end its cue.
        feed_block_at(&mut dec, 1, &[0x8A, 0x01], 90_000);
        let captions = dec.take_dirty_captions().unwrap();
        assert_eq!(captions[0].text, "");
        assert_eq!(captions[0].window, 0);
    }

    #[test]
    fn two_visible_windows_are_two_captions_with_their_own_positions() {
        let mut dec = Cea708Decoder::new(1);
        feed_block(
            &mut dec,
            0,
            &[
                0x98, 0x23, 0x00, 0x00, 0x00, 0x0F, 0x00, b'A', b'A', // DF0 at 0,0
                0x99, 0x23, 0x0A, 0x14, 0x00, 0x0F, 0x00, b'B', b'B', // DF1 at 10,20
            ],
        );
        let captions = dec.take_dirty_captions().unwrap();
        assert_eq!(captions.len(), WINDOWS, "one slot per window");
        assert_eq!((captions[0].window, captions[0].text.as_str()), (0, "AA"));
        assert_eq!((captions[1].window, captions[1].text.as_str()), (1, "BB"));
        assert!(
            captions[2..].iter().all(|caption| caption.text.is_empty()),
            "undefined windows report empty text"
        );
        let first = captions[0].position.unwrap();
        let second = captions[1].position.unwrap();
        assert_eq!((second.line_pct, second.column_pct), (10, 20));
        assert_ne!(first, second);
    }
}
