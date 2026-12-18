//! CEA-608 (line 21) caption decoder.
//!
//! Implements the data-channel state machine of ANSI/CTA-608-E: four channels
//! (CC1–CC4 across two fields), pop-on / paint-on / roll-up / text modes, PAC
//! and mid-row codes, the special and extended Western-European character
//! sets, backspace / erase / delete-to-end-of-row, the doubled-control-code
//! rule, odd parity, and XDS skipping on field 2. Styling (colour, underline,
//! italics) is parsed but not kept: the output is plain timed text.
//!
//! Every screen is a fixed 15×32 grid, so the memory use is constant no matter
//! what the stream sends.

use crate::{CaptionAlign, CaptionPosition};

/// Caption rows on a line-21 screen.
pub const ROWS: usize = 15;
/// Caption columns on a line-21 screen.
pub const COLS: usize = 32;

type Screen = [[char; COLS]; ROWS];

fn blank_screen() -> Screen {
    [[' '; COLS]; ROWS]
}

/// One of the four caption channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Channel {
    #[default]
    Cc1,
    Cc2,
    Cc3,
    Cc4,
}

impl Channel {
    pub const ALL: [Channel; 4] = [Channel::Cc1, Channel::Cc2, Channel::Cc3, Channel::Cc4];

    pub fn index(self) -> usize {
        match self {
            Channel::Cc1 => 0,
            Channel::Cc2 => 1,
            Channel::Cc3 => 2,
            Channel::Cc4 => 3,
        }
    }

    pub fn number(self) -> u8 {
        self.index() as u8 + 1
    }

    fn from_field_channel(field2: bool, c2: bool) -> Self {
        match (field2, c2) {
            (false, false) => Channel::Cc1,
            (false, true) => Channel::Cc2,
            (true, false) => Channel::Cc3,
            (true, true) => Channel::Cc4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Off,
    PopOn,
    PaintOn,
    RollUp(u8),
    Text,
}

struct ChannelState {
    displayed: Screen,
    nondisplayed: Screen,
    mode: Mode,
    cursor_row: usize,
    cursor_col: usize,
    /// Cursor position right after the last written cell, so an extended
    /// character only replaces a real fallback character.
    last_write: Option<(usize, usize)>,
    /// Whether `displayed` changed since the text was last read.
    dirty: bool,
    /// Reused buffer for the displayed text.
    text_buf: String,
}

impl Default for ChannelState {
    fn default() -> Self {
        Self {
            displayed: blank_screen(),
            nondisplayed: blank_screen(),
            mode: Mode::Off,
            cursor_row: 0,
            cursor_col: 0,
            last_write: None,
            dirty: false,
            text_buf: String::new(),
        }
    }
}

impl ChannelState {
    fn active_mut(&mut self) -> Option<&mut Screen> {
        match self.mode {
            Mode::PopOn => Some(&mut self.nondisplayed),
            Mode::Text => None,
            _ => Some(&mut self.displayed),
        }
    }
}

/// Counters exposed for diagnostics and tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct Cea608Stats {
    pub parity_errors: u64,
    pub pairs: u64,
    pub control_codes: u64,
}

/// CEA-608 decoder.
pub struct Cea608Decoder {
    channels: [ChannelState; 4],
    last_control: [Option<(u8, u8)>; 2],
    /// Caption channel the last control code on each field addressed. Field 1
    /// starts on CC1 by convention; field 2 has none until a CC3/CC4 control
    /// code appears, so XDS bytes are never written as caption text.
    last_channel: [Option<usize>; 2],
    /// XDS sub-packet open on each field (it only exists on field 2).
    xds_active: [bool; 2],
    stats: Cea608Stats,
}

impl Default for Cea608Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Cea608Decoder {
    pub fn new() -> Self {
        Self {
            channels: std::array::from_fn(|_| ChannelState::default()),
            last_control: [None; 2],
            last_channel: [Some(0), None],
            xds_active: [false; 2],
            stats: Cea608Stats::default(),
        }
    }

    pub fn stats(&self) -> Cea608Stats {
        self.stats
    }

    /// Feeds one byte pair. `field` is 1 or 2; bytes carry the wire's odd
    /// parity in bit 7 and are discarded (counted) when parity is wrong.
    pub fn push_pair(&mut self, field: u8, b1: u8, b2: u8) {
        self.stats.pairs += 1;
        let field2 = field == 2;
        let field_idx = usize::from(field2);
        let v1 = b1 & 0x7F;
        let v2 = b2 & 0x7F;
        if v1 == 0 && v2 == 0 {
            // Null padding separates control codes: the next one is not doubled.
            self.last_control[field_idx] = None;
            return;
        }
        if !odd_parity(b1) || !odd_parity(b2) {
            self.stats.parity_errors += 1;
            self.last_control[field_idx] = None;
            return;
        }

        // XDS (field 2 only): first byte 0x01–0x0F starts, continues or ends an
        // XDS sub-packet. 0x0F is the End code; the rest of the packet is data
        // we never render as captions.
        if field2 && (0x01..=0x0F).contains(&v1) {
            self.xds_active[field_idx] = v1 != 0x0F;
            self.last_control[field_idx] = None;
            return;
        }

        if (0x10..=0x1F).contains(&v1) {
            if self.last_control[field_idx] == Some((v1, v2)) {
                // A doubled control pair is one command.
                self.last_control[field_idx] = None;
                return;
            }
            self.last_control[field_idx] = Some((v1, v2));
            // Caption control codes may interrupt an XDS sub-packet.
            self.xds_active[field_idx] = false;
            self.stats.control_codes += 1;
            self.handle_control(field2, v1, v2);
            return;
        }
        if self.xds_active[field_idx] {
            return;
        }
        if (0x01..=0x0F).contains(&v1) {
            // Reserved for XDS on field 2, invalid on field 1.
            self.last_control[field_idx] = None;
            return;
        }
        self.last_control[field_idx] = None;
        self.xds_active[field_idx] = false;
        let Some(channel) = self.last_channel[field_idx] else {
            return;
        };
        if v1 >= 0x20 {
            self.put_char(channel, standard_char(v1));
        }
        if v2 >= 0x20 {
            self.put_char(channel, standard_char(v2));
        }
    }

    /// The displayed text of one channel; non-empty rows joined with `\n`.
    pub fn channel_text(&self, channel: Channel) -> String {
        let mut out = String::new();
        write_screen_text(&self.channels[channel.index()].displayed, &mut out);
        out
    }

    /// The displayed text of one channel if it changed since the last call,
    /// written into a reused buffer, with the screen position it occupies.
    /// The hot path never allocates twice for unchanged captions.
    pub fn take_display(&mut self, channel: Channel) -> Option<(&str, Option<CaptionPosition>)> {
        let state = &mut self.channels[channel.index()];
        if !std::mem::take(&mut state.dirty) {
            return None;
        }
        let position = screen_position(&state.displayed);
        let mut buf = std::mem::take(&mut state.text_buf);
        buf.clear();
        write_screen_text(&state.displayed, &mut buf);
        state.text_buf = buf;
        Some((&state.text_buf, position))
    }

    /// The displayed text of one channel if it changed, without its position.
    pub fn take_display_text(&mut self, channel: Channel) -> Option<&str> {
        self.take_display(channel).map(|(text, _)| text)
    }

    /// Drops all decode state, keeping counters. Used after a stream
    /// discontinuity.
    pub fn reset(&mut self) {
        self.channels = std::array::from_fn(|_| ChannelState::default());
        self.last_control = [None; 2];
        self.last_channel = [Some(0), None];
        self.xds_active = [false; 2];
    }

    pub fn mode(&self, channel: Channel) -> Mode {
        self.channels[channel.index()].mode
    }

    fn handle_control(&mut self, field2: bool, b1: u8, b2: u8) {
        // Field 2 uses 0x15/0x1D for the misc-control range (0x20–0x2F); every
        // other category keeps the ordinary C1/C2 first-byte split.
        let field2_misc = field2 && (0x20..=0x2F).contains(&b2) && matches!(b1, 0x15 | 0x1D);
        let c2 = if field2_misc { b1 == 0x1D } else { b1 >= 0x18 };
        let base1 = if field2_misc {
            0x14
        } else if c2 {
            b1 - 0x08
        } else {
            b1
        };
        let channel = Channel::from_field_channel(field2, c2);
        self.last_channel[usize::from(field2)] = Some(channel.index());

        if base1 == 0x14 && (0x20..=0x2F).contains(&b2) {
            self.misc_control(channel, b2);
            return;
        }
        if matches!(b1, 0x17 | 0x1F) && (0x21..=0x23).contains(&b2) {
            let state = &mut self.channels[channel.index()];
            let n = (b2 - 0x20) as usize;
            state.cursor_col = (state.cursor_col + n).min(COLS - 1);
            return;
        }
        if base1 == 0x11 && (0x20..=0x2F).contains(&b2) {
            // Mid-row: attribute change only; plain text output ignores it.
            return;
        }
        if base1 == 0x11 && (0x30..=0x3F).contains(&b2) {
            self.put_char(channel.index(), special_char(b2));
            return;
        }
        if base1 == 0x12 && (0x20..=0x3F).contains(&b2) {
            self.put_extended(channel.index(), extended_block1(b2));
            return;
        }
        if base1 == 0x13 && (0x20..=0x3F).contains(&b2) {
            self.put_extended(channel.index(), extended_block2(b2));
            return;
        }
        if (0x40..=0x7F).contains(&b2) {
            self.pac(channel, b1, b2);
        }
    }

    fn misc_control(&mut self, channel: Channel, code: u8) {
        let idx = channel.index();
        match code {
            0x20 => {
                // RCL: pop-on. Does not erase the non-displayed memory.
                let state = &mut self.channels[idx];
                state.mode = Mode::PopOn;
                state.cursor_row = 0;
                state.cursor_col = 0;
            }
            0x21 => {
                // Backspace.
                let state = &mut self.channels[idx];
                if state.cursor_col > 0 {
                    state.cursor_col -= 1;
                    let (row, col) = (state.cursor_row.min(ROWS - 1), state.cursor_col);
                    let displayed = !matches!(state.mode, Mode::PopOn | Mode::Text);
                    if let Some(screen) = state.active_mut() {
                        screen[row][col] = ' ';
                    }
                    if displayed {
                        state.dirty = true;
                    }
                }
            }
            0x22 | 0x23 => {
                // AOF / AON: reserved for alarms, nothing to render.
            }
            0x24 => {
                // DER: delete to end of row.
                let state = &mut self.channels[idx];
                let (row, col) = (state.cursor_row.min(ROWS - 1), state.cursor_col);
                let displayed = !matches!(state.mode, Mode::PopOn | Mode::Text);
                if let Some(screen) = state.active_mut() {
                    for cell in &mut screen[row][col..] {
                        *cell = ' ';
                    }
                }
                if displayed {
                    state.dirty = true;
                }
            }
            0x25..=0x27 => {
                // RU2 / RU3 / RU4.
                let rows = code - 0x23;
                let state = &mut self.channels[idx];
                if matches!(state.mode, Mode::PopOn | Mode::PaintOn) {
                    state.displayed = blank_screen();
                    state.nondisplayed = blank_screen();
                }
                let keep_base = matches!(state.mode, Mode::RollUp(_));
                state.mode = Mode::RollUp(rows);
                if !keep_base {
                    state.cursor_row = ROWS - 1;
                }
                if state.cursor_row + 1 < rows as usize {
                    state.cursor_row = rows as usize - 1;
                }
                state.cursor_col = 0;
                state.dirty = true;
                Self::clear_outside_rollup_window(state);
            }
            0x28 => {
                // FON: flash on, no text effect.
            }
            0x29 => {
                // RDC: paint-on.
                self.channels[idx].mode = Mode::PaintOn;
            }
            0x2A => {
                // TR: text restart.
                let state = &mut self.channels[idx];
                state.mode = Mode::Text;
                state.cursor_row = 0;
                state.cursor_col = 0;
            }
            0x2B => {
                // RTD: resume text display.
                self.channels[idx].mode = Mode::Text;
            }
            0x2C => {
                // EDM: erase displayed memory.
                let state = &mut self.channels[idx];
                state.displayed = blank_screen();
                state.dirty = true;
            }
            0x2D => {
                // CR: roll-up carriage return.
                self.carriage_return(channel);
            }
            0x2E => {
                // ENM: erase non-displayed memory.
                self.channels[idx].nondisplayed = blank_screen();
            }
            0x2F => {
                // EOC: end of caption, flip memories.
                let state = &mut self.channels[idx];
                std::mem::swap(&mut state.displayed, &mut state.nondisplayed);
                state.mode = Mode::PopOn;
                state.dirty = true;
            }
            _ => {}
        }
    }

    fn carriage_return(&mut self, channel: Channel) {
        let state = &mut self.channels[channel.index()];
        if let Mode::RollUp(rows) = state.mode {
            let base = state.cursor_row.min(ROWS - 1);
            let rows = rows.max(1) as usize;
            let top = base.saturating_sub(rows - 1);
            for row in top..base {
                state.displayed[row] = state.displayed[row + 1];
            }
            state.displayed[base] = [' '; COLS];
            state.cursor_col = 0;
            // Rows above the window scrolled out for good: dropping them keeps
            // a moved base row from leaving stale lines in every later cue.
            for row in state.displayed.iter_mut().take(top) {
                *row = [' '; COLS];
            }
            state.dirty = true;
        } else if matches!(state.mode, Mode::Text) {
            // Text mode has its own screen, which this decoder does not
            // render; only the cursor would move.
            if state.cursor_row + 1 < ROWS {
                state.cursor_row += 1;
            }
            state.cursor_col = 0;
        }
        // CR does nothing in pop-on and paint-on captions.
    }

    /// Drops everything outside the roll-up window: only the last `depth` rows
    /// ending at the base row are part of a roll-up caption.
    fn clear_outside_rollup_window(state: &mut ChannelState) {
        let Mode::RollUp(depth) = state.mode else {
            return;
        };
        let base = state.cursor_row.min(ROWS - 1);
        let top = base.saturating_sub(depth.max(1) as usize - 1);
        for (row, line) in state.displayed.iter_mut().enumerate() {
            if row < top || row > base {
                *line = [' '; COLS];
            }
        }
    }

    fn pac(&mut self, channel: Channel, b1: u8, b2: u8) {
        let folded = if b1 >= 0x18 { b1 - 0x08 } else { b1 };
        let row_pair = match folded {
            0x11 => 1,
            0x12 => 3,
            0x15 => 5,
            0x16 => 7,
            0x17 => 9,
            0x10 => 11,
            0x13 => 12,
            0x14 => 14,
            _ => 1,
        };
        let row = if folded == 0x10 {
            11
        } else if b2 >= 0x60 {
            row_pair + 1
        } else {
            row_pair
        };
        let attr = b2 & 0x1F;
        // Indent codes 0x10..=0x1F are 4 columns per step; the rest are colour
        // and underline codes that do not move the cursor horizontally.
        let indent = if attr >= 0x10 {
            ((attr - 0x10) as usize / 2) * 4
        } else {
            0
        };
        let state = &mut self.channels[channel.index()];
        let row = match state.mode {
            Mode::RollUp(depth) if row < depth as usize => depth as usize,
            _ => row,
        };
        state.cursor_row = row.saturating_sub(1).min(ROWS - 1);
        state.cursor_col = indent.min(COLS - 1);
        Self::clear_outside_rollup_window(state);
    }

    fn put_char(&mut self, channel: usize, c: char) {
        let state = &mut self.channels[channel];
        let row = state.cursor_row.min(ROWS - 1);
        let col = state.cursor_col;
        if col >= COLS {
            return;
        }
        let displayed = !matches!(state.mode, Mode::PopOn | Mode::Text);
        if let Some(screen) = state.active_mut() {
            screen[row][col] = c;
        }
        if displayed {
            state.dirty = true;
        }
        if state.cursor_col < COLS {
            state.cursor_col += 1;
        }
        state.last_write = Some((row, state.cursor_col));
    }

    fn put_extended(&mut self, channel: usize, c: char) {
        {
            let state = &mut self.channels[channel];
            let row = state.cursor_row.min(ROWS - 1);
            // Only step back over a cell this decoder just wrote: a stray
            // extended code must not erase real text.
            if state.cursor_col > 0 && state.last_write == Some((row, state.cursor_col)) {
                state.cursor_col -= 1;
                let col = state.cursor_col;
                let displayed = !matches!(state.mode, Mode::PopOn | Mode::Text);
                if let Some(screen) = state.active_mut() {
                    screen[row][col] = ' ';
                }
                if displayed {
                    state.dirty = true;
                }
            }
        }
        self.put_char(channel, c);
    }
}

/// Where a caption sits on a screen, in WebVTT cue-setting terms.
///
/// The line is the top of the first visible row as a percentage of the screen
/// height: WebVTT's default `lineAlign:start` places the top of the cue box at
/// `line`, so a bottom-row caption must report the top of that row, not its
/// bottom, or the box starts at 100% and is clipped.
///
/// The horizontal extent is the union of every visible row (leftmost first
/// cell to rightmost last cell). `position` is the anchor `align` refers to:
/// the left edge for start, the centre for a centred row, the right edge for a
/// row flush with the right margin. 608 has no explicit alignment code, so a
/// row whose left and right margins match (within one cell) is reported as
/// centred, and one that reaches the right edge as end-aligned; everything
/// else is left-aligned.
fn screen_position(screen: &Screen) -> Option<CaptionPosition> {
    let mut top_row = None;
    let mut first = COLS;
    let mut last = 0;
    for (row_idx, row) in screen.iter().enumerate() {
        let Some(row_first) = row.iter().position(|&c| c != ' ') else {
            continue;
        };
        let row_last = row
            .iter()
            .rposition(|&c| c != ' ')
            .expect("a row with a non-space cell has a last one");
        top_row.get_or_insert(row_idx);
        first = first.min(row_first);
        last = last.max(row_last);
    }
    let top_row = top_row?;
    let line_pct = (top_row * 100 / ROWS) as u8;
    let width_pct = ((last - first + 1) * 100 / COLS) as u8;
    let left_margin = first;
    let right_margin = COLS - 1 - last;
    let (column_pct, align) = if left_margin > 0 && left_margin.abs_diff(right_margin) <= 1 {
        // Centred text: `position` is the centre of the box, not its left
        // edge, so a centred cue renders symmetrically instead of half
        // off-screen.
        (
            ((first + last + 1) * 100 / (2 * COLS)) as u8,
            CaptionAlign::Center,
        )
    } else if right_margin == 0 && left_margin > 0 {
        // Text flush with the right edge: anchor at the right edge.
        (((last + 1) * 100 / COLS) as u8, CaptionAlign::End)
    } else {
        ((first * 100 / COLS) as u8, CaptionAlign::Start)
    };
    Some(CaptionPosition::new(line_pct, column_pct, width_pct, align))
}

/// Appends the visible rows of a screen: each row trimmed at its last
/// non-space cell, empty rows skipped, joined with `\n`.
fn write_screen_text(screen: &Screen, out: &mut String) {
    for row in screen {
        let Some(last) = row.iter().rposition(|&c| c != ' ') else {
            continue;
        };
        if !out.is_empty() {
            out.push('\n');
        }
        out.extend(row[..=last].iter());
    }
}

/// Odd parity over all eight bits.
pub fn odd_parity(b: u8) -> bool {
    b.count_ones() % 2 == 1
}

/// Sets odd parity on a 7-bit value (test and encoder helper).
pub fn with_parity(b: u8) -> u8 {
    let b = b & 0x7F;
    if b.count_ones().is_multiple_of(2) {
        b | 0x80
    } else {
        b
    }
}

fn standard_char(b: u8) -> char {
    match b {
        0x2A => '\u{00E1}', // á
        0x5C => '\u{00E9}', // é
        0x5E => '\u{00ED}', // í
        0x5F => '\u{00F3}', // ó
        0x60 => '\u{00FA}', // ú
        0x7B => '\u{00E7}', // ç
        0x7C => '\u{00F7}', // ÷
        0x7D => '\u{00D1}', // Ñ
        0x7E => '\u{00F1}', // ñ
        0x7F => '\u{25A0}', // ■
        _ => char::from(b),
    }
}

fn special_char(b: u8) -> char {
    match b {
        0x30 => '\u{00AE}', // ®
        0x31 => '\u{00B0}', // °
        0x32 => '\u{00BD}', // ½
        0x33 => '\u{00BF}', // ¿
        0x34 => '\u{2122}', // ™
        0x35 => '\u{00A2}', // ¢
        0x36 => '\u{00A3}', // £
        0x37 => '\u{266A}', // ♪
        0x38 => '\u{00E0}', // à
        0x39 => ' ',        // transparent space
        0x3A => '\u{00E8}', // è
        0x3B => '\u{00E2}', // â
        0x3C => '\u{00EA}', // ê
        0x3D => '\u{00EE}', // î
        0x3E => '\u{00F4}', // ô
        0x3F => '\u{00FB}', // û
        _ => '?',
    }
}

fn extended_block1(b: u8) -> char {
    match b {
        // Spanish
        0x20 => '\u{00C1}', // Á
        0x21 => '\u{00C9}', // É
        0x22 => '\u{00D3}', // Ó
        0x23 => '\u{00DA}', // Ú
        0x24 => '\u{00DC}', // Ü
        0x25 => '\u{00FC}', // ü
        0x26 => '\u{2018}', // ‘
        0x27 => '\u{00A1}', // ¡
        // Misc
        0x28 => '*',
        0x29 => '\'',
        0x2A => '\u{2014}', // —
        0x2B => '\u{00A9}', // ©
        0x2C => '\u{2120}', // ℠
        0x2D => '\u{2022}', // •
        0x2E => '\u{201C}', // “
        0x2F => '\u{201D}', // ”
        // French
        0x30 => '\u{00C0}', // À
        0x31 => '\u{00C2}', // Â
        0x32 => '\u{00C7}', // Ç
        0x33 => '\u{00C8}', // È
        0x34 => '\u{00CA}', // Ê
        0x35 => '\u{00CB}', // Ë
        0x36 => '\u{00EB}', // ë
        0x37 => '\u{00CE}', // Î
        0x38 => '\u{00CF}', // Ï
        0x39 => '\u{00EF}', // ï
        0x3A => '\u{00D4}', // Ô
        0x3B => '\u{00D9}', // Ù
        0x3C => '\u{00F9}', // ù
        0x3D => '\u{00DB}', // Û
        0x3E => '\u{00AB}', // «
        0x3F => '\u{00BB}', // »
        _ => '?',
    }
}

fn extended_block2(b: u8) -> char {
    match b {
        // Portuguese
        0x20 => '\u{00C3}', // Ã
        0x21 => '\u{00E3}', // ã
        0x22 => '\u{00CD}', // Í
        0x23 => '\u{00CC}', // Ì
        0x24 => '\u{00EC}', // ì
        0x25 => '\u{00D2}', // Ò
        0x26 => '\u{00F2}', // ò
        0x27 => '\u{00D5}', // Õ
        0x28 => '\u{00F5}', // õ
        0x29 => '{',
        0x2A => '}',
        0x2B => '\\',
        0x2C => '^',
        0x2D => '_',
        0x2E => '|',
        0x2F => '~',
        // German
        0x30 => '\u{00C4}', // Ä
        0x31 => '\u{00E4}', // ä
        0x32 => '\u{00D6}', // Ö
        0x33 => '\u{00F6}', // ö
        0x34 => '\u{00DF}', // ß
        0x35 => '\u{00A5}', // ¥
        0x36 => '\u{00A4}', // ¤
        0x37 => '|',
        // Danish
        0x38 => '\u{00C5}', // Å
        0x39 => '\u{00E5}', // å
        0x3A => '\u{00D8}', // Ø
        0x3B => '\u{00F8}', // ø
        0x3C => '\u{231C}', // ⌜
        0x3D => '\u{231D}', // ⌝
        0x3E => '\u{231E}', // ⌞
        0x3F => '\u{231F}', // ⌟
        _ => '?',
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends a pair with odd parity, as the wire does.
    fn pair(dec: &mut Cea608Decoder, field: u8, b1: u8, b2: u8) {
        dec.push_pair(field, with_parity(b1), with_parity(b2));
    }

    #[test]
    fn pop_on_caption_appears_on_eoc() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x20); // RCL
        pair(&mut dec, 1, 0x14, 0x70); // PAC row 15
        pair(&mut dec, 1, b'H', b'I');
        assert_eq!(dec.channel_text(Channel::Cc1), "");
        pair(&mut dec, 1, 0x14, 0x2F); // EOC
        assert_eq!(dec.channel_text(Channel::Cc1), "HI");
        assert_eq!(dec.mode(Channel::Cc1), Mode::PopOn);
    }

    #[test]
    fn paint_on_writes_directly() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29); // RDC
        pair(&mut dec, 1, 0x14, 0x70); // PAC row 15
        pair(&mut dec, 1, b'O', b'K');
        assert_eq!(dec.channel_text(Channel::Cc1), "OK");
    }

    #[test]
    fn roll_up_two_rows_scrolls_on_carriage_return() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x25); // RU2
        pair(&mut dec, 1, 0x14, 0x70); // PAC row 15
        pair(&mut dec, 1, b'A', b'B');
        pair(&mut dec, 1, 0x14, 0x2D); // CR
        pair(&mut dec, 1, b'C', b'D');
        assert_eq!(dec.channel_text(Channel::Cc1), "AB\nCD");
    }

    #[test]
    fn roll_up_erasure_clears_the_displayed_memory() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x25); // RU2
        pair(&mut dec, 1, 0x14, 0x70);
        pair(&mut dec, 1, b'A', b'B');
        pair(&mut dec, 1, 0x14, 0x2C); // EDM
        assert_eq!(dec.channel_text(Channel::Cc1), "");
    }

    #[test]
    fn roll_up_base_move_drops_lines_outside_the_window() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x25); // RU2
        pair(&mut dec, 1, 0x14, 0x70); // PAC row 15
        pair(&mut dec, 1, b'A', b'B');
        pair(&mut dec, 1, 0x14, 0x2D); // CR
        pair(&mut dec, 1, b'C', b'D');
        assert_eq!(dec.channel_text(Channel::Cc1), "AB\nCD");
        // Move the base up to row 13: rows 14 and 15 are no longer part of
        // the roll-up window and must not linger in every later cue.
        pair(&mut dec, 1, 0x13, 0x60); // PAC row 13
        assert_eq!(dec.channel_text(Channel::Cc1), "");
        pair(&mut dec, 1, b'E', b'F');
        assert_eq!(dec.channel_text(Channel::Cc1), "EF");
    }

    #[test]
    fn carriage_return_does_nothing_in_pop_on() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x20); // RCL
        pair(&mut dec, 1, 0x14, 0x70); // PAC row 15
        pair(&mut dec, 1, b'A', b'B');
        pair(&mut dec, 1, 0x14, 0x2D); // CR
        pair(&mut dec, 1, b'C', b'D');
        pair(&mut dec, 1, 0x14, 0x2F); // EOC
        assert_eq!(dec.channel_text(Channel::Cc1), "ABCD");
    }

    #[test]
    fn cc2_control_codes_route_to_the_second_channel() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x1C, 0x29); // RDC on data channel 2
        pair(&mut dec, 1, 0x1C, 0x70); // PAC
        pair(&mut dec, 1, b'C', b'D');
        assert_eq!(dec.channel_text(Channel::Cc2), "CD");
        assert_eq!(dec.channel_text(Channel::Cc1), "");
        assert_eq!(dec.mode(Channel::Cc2), Mode::PaintOn);
    }

    /// Plain character pairs are untagged: they follow the channel of the
    /// last control code seen on their field.
    #[test]
    fn plain_text_follows_the_last_control_channel() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29); // RDC → CC1
        pair(&mut dec, 1, 0x14, 0x70); // PAC → CC1
        pair(&mut dec, 1, b'A', 0x00);
        pair(&mut dec, 1, 0x1C, 0x29); // RDC → CC2
        pair(&mut dec, 1, 0x1C, 0x70); // PAC → CC2
        pair(&mut dec, 1, b'B', b'C');
        pair(&mut dec, 1, b'D', 0x00); // untagged: still CC2
        assert_eq!(dec.channel_text(Channel::Cc1), "A");
        assert_eq!(dec.channel_text(Channel::Cc2), "BCD");
    }

    #[test]
    fn field_two_misc_control_uses_0x15() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 2, 0x15, 0x29); // RDC on CC3
        pair(&mut dec, 2, 0x15, 0x70); // PAC
        pair(&mut dec, 2, b'E', b'F');
        assert_eq!(dec.channel_text(Channel::Cc3), "EF");
    }

    #[test]
    fn special_characters() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29); // RDC
        pair(&mut dec, 1, 0x14, 0x70); // PAC
        pair(&mut dec, 1, 0x11, 0x37); // ♪
        assert_eq!(dec.channel_text(Channel::Cc1), "♪");
    }

    #[test]
    fn extended_character_backspaces_the_fallback() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29); // RDC
        pair(&mut dec, 1, 0x14, 0x70); // PAC
        pair(&mut dec, 1, b'A', 0x00);
        pair(&mut dec, 1, 0x12, 0x20); // Á replaces the fallback A
        assert_eq!(dec.channel_text(Channel::Cc1), "Á");
    }

    #[test]
    fn extended_character_after_backspace_keeps_real_text() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29); // RDC
        pair(&mut dec, 1, 0x14, 0x70); // PAC
        pair(&mut dec, 1, b'A', b'B');
        pair(&mut dec, 1, 0x14, 0x21); // BS: removes B, A is real text
        pair(&mut dec, 1, 0x12, 0x20); // extended char must not erase A
        assert_eq!(dec.channel_text(Channel::Cc1), "AÁ");
    }

    #[test]
    fn parity_error_drops_the_pair() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29); // RDC (valid)
        pair(&mut dec, 1, 0x14, 0x70); // PAC (valid)
        // 'A' with deliberately wrong (even) parity.
        dec.push_pair(1, b'A' & 0x7F, with_parity(b'B'));
        assert_eq!(dec.channel_text(Channel::Cc1), "");
        assert_eq!(dec.stats().parity_errors, 1);
    }

    #[test]
    fn backspace_removes_the_last_cell() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29);
        pair(&mut dec, 1, 0x14, 0x70);
        pair(&mut dec, 1, b'A', b'B');
        pair(&mut dec, 1, 0x14, 0x21); // BS
        assert_eq!(dec.channel_text(Channel::Cc1), "A");
    }

    #[test]
    fn delete_to_end_of_row_keeps_the_prefix() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29);
        pair(&mut dec, 1, 0x14, 0x70);
        pair(&mut dec, 1, b'A', b'B');
        pair(&mut dec, 1, b'C', b'D');
        pair(&mut dec, 1, 0x14, 0x24); // DER at column 4
        assert_eq!(dec.channel_text(Channel::Cc1), "ABCD");
        pair(&mut dec, 1, 0x14, 0x21); // BS to column 3
        pair(&mut dec, 1, 0x14, 0x24); // DER
        assert_eq!(dec.channel_text(Channel::Cc1), "ABC");
    }

    #[test]
    fn doubled_control_code_applies_once() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29); // RDC
        pair(&mut dec, 1, 0x14, 0x29); // doubled
        pair(&mut dec, 1, 0x14, 0x70);
        pair(&mut dec, 1, b'A', b' ');
        assert_eq!(dec.channel_text(Channel::Cc1), "A");
    }

    #[test]
    fn xds_on_field_two_is_skipped() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 2, 0x15, 0x29); // RDC on CC3
        pair(&mut dec, 2, 0x15, 0x70); // PAC
        pair(&mut dec, 2, 0x01, 0x02); // XDS start
        pair(&mut dec, 2, 0x20, 0x21); // XDS payload, looks printable
        pair(&mut dec, 2, 0x0F, 0x40); // XDS end + checksum
        pair(&mut dec, 2, b'Z', b'Z');
        assert_eq!(dec.channel_text(Channel::Cc3), "ZZ");
    }

    /// Field 2 carries XDS, not captions, until a CC3/CC4 control code says
    /// otherwise. XDS bytes (observed live: "Fox", "H@", the end code and
    /// data that follows it) must never land in CC1's screen.
    #[test]
    fn xds_bytes_never_reach_a_caption_channel() {
        let mut dec = Cea608Decoder::new();
        for (b1, b2) in [
            (0x8F, 0x57), // XDS end from an earlier packet
            (0x01, 0x08), // XDS start
            (0xD0, 0xC1), // data
            (0xC8, 0x40), // data: "H@"
            (0x01, 0x85), // start
            (0x8F, 0xE3), // end
            (0xE6, 0xE5), // data delivered after the end (PTS reordering)
            (0x4C, 0xE9),
            (0x46, 0xEF), // "Fo"
            (0x8F, 0x3E), // end
        ] {
            pair(&mut dec, 2, b1, b2);
        }
        for channel in Channel::ALL {
            assert_eq!(dec.channel_text(channel), "", "{channel:?}");
        }
        // A real CC3 caption still decodes afterwards.
        pair(&mut dec, 2, 0x15, 0x29); // RDC
        pair(&mut dec, 2, 0x15, 0x70); // PAC
        pair(&mut dec, 2, b'O', b'K');
        assert_eq!(dec.channel_text(Channel::Cc3), "OK");
        assert_eq!(dec.channel_text(Channel::Cc1), "");
    }

    #[test]
    fn position_marks_the_bottom_and_top_rows() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29); // RDC
        pair(&mut dec, 1, 0x14, 0x70); // PAC row 15, indent 0
        pair(&mut dec, 1, b'H', b'I');
        let (text, position) = dec.take_display(Channel::Cc1).unwrap();
        assert_eq!(text, "HI");
        let position = position.unwrap();
        // WebVTT's default lineAlign:start puts the TOP of the box at `line`:
        // row 15 starts at 14/15 of the height, so a bottom-row caption is not
        // pushed off the bottom.
        assert_eq!(position.line_pct, 93, "row 15 starts at 93%");
        assert_eq!(position.column_pct, 0);
        assert_eq!(position.width_pct, 6, "HI is two of 32 columns");
        assert_eq!(position.align, CaptionAlign::Start);

        pair(&mut dec, 1, 0x14, 0x2C); // EDM
        pair(&mut dec, 1, 0x11, 0x40); // PAC row 1
        pair(&mut dec, 1, b'H', b'I');
        let (_, position) = dec.take_display(Channel::Cc1).unwrap();
        assert_eq!(position.unwrap().line_pct, 0, "row 1 is the top");
    }

    #[test]
    fn position_maps_indent_to_column() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29); // RDC
        pair(&mut dec, 1, 0x14, 0x70); // indent 0
        pair(&mut dec, 1, b'A', b'B');
        assert_eq!(
            dec.take_display(Channel::Cc1)
                .unwrap()
                .1
                .unwrap()
                .column_pct,
            0
        );

        pair(&mut dec, 1, 0x14, 0x2C); // EDM
        pair(&mut dec, 1, 0x14, 0x7E); // row 15, indent 28
        pair(&mut dec, 1, b'A', b'B');
        let position = dec.take_display(Channel::Cc1).unwrap().1.unwrap();
        assert_eq!(position.column_pct, 87, "28 of 32 columns");
    }

    #[test]
    fn position_keeps_a_right_edge_window_on_screen() {
        let mut screen = blank_screen();
        screen[14][31] = 'X';
        let position = screen_position(&screen).unwrap();
        assert_eq!(position.line_pct, 93);
        // Flush with the right edge: the anchor is that edge, the box extends
        // left from it, so it never leaves the screen.
        assert_eq!(position.align, CaptionAlign::End);
        assert_eq!(position.column_pct, 100);
        assert_eq!(position.width_pct, 3);
        assert!(
            position.column_pct as u16 >= position.width_pct as u16,
            "the box starts at or after 0"
        );
    }

    #[test]
    fn position_extends_over_every_visible_row() {
        let mut screen = blank_screen();
        screen[5][1..=3].fill('A'); // row 6: columns 1..=3
        screen[6][10..=20].fill('B'); // row 7: columns 10..=20
        let position = screen_position(&screen).unwrap();
        assert_eq!(position.line_pct, 33, "the first row is row 6");
        assert_eq!(position.width_pct, 62, "20 of 32 columns, 1..=20");
        assert_eq!(position.column_pct, 3, "anchored at the first column");
        assert_eq!(position.align, CaptionAlign::Start);
    }

    #[test]
    fn position_follows_the_roll_up_base_row() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x25); // RU2
        pair(&mut dec, 1, 0x14, 0x70); // PAC row 15
        pair(&mut dec, 1, b'A', b'B');
        let before = dec.take_display(Channel::Cc1).unwrap().1.unwrap();
        assert_eq!(before.line_pct, 93);
        pair(&mut dec, 1, 0x14, 0x2D); // CR: the window scrolls up
        pair(&mut dec, 1, b'C', b'D');
        let after = dec.take_display(Channel::Cc1).unwrap().1.unwrap();
        assert_eq!(after.line_pct, 86, "the top visible row is now row 14");
        assert!(after.line_pct < before.line_pct);
    }

    #[test]
    fn centred_pac_is_reported_as_centred() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29); // RDC
        pair(&mut dec, 1, 0x14, 0x72); // row 15, indent 4
        for _ in 0..12 {
            pair(&mut dec, 1, b'A', b'A'); // 24 columns: 4 ..= 27
        }
        let position = dec.take_display(Channel::Cc1).unwrap().1.unwrap();
        assert_eq!(position.align, CaptionAlign::Center);
        // `position` is the centre of a centred box, not its left edge.
        assert_eq!(position.column_pct, 50);
        assert_eq!(position.width_pct, 75, "24 of 32 columns");
        let left = position.column_pct as i16 - position.width_pct as i16 / 2;
        let right = left + position.width_pct as i16;
        assert!((0..=100).contains(&left), "box starts on screen: {left}");
        assert!(right <= 100, "box ends on screen: {right}");
    }

    #[test]
    fn right_flush_text_is_reported_as_end_aligned() {
        let mut screen = blank_screen();
        screen[14][26..=31].fill('X');
        let position = screen_position(&screen).unwrap();
        assert_eq!(position.align, CaptionAlign::End);
        assert_eq!(position.column_pct, 100, "the right edge");
        assert_eq!(position.width_pct, 18, "6 of 32 columns");
    }

    #[test]
    fn pac_sets_the_row() {
        let mut dec = Cea608Decoder::new();
        pair(&mut dec, 1, 0x14, 0x29); // RDC
        pair(&mut dec, 1, 0x11, 0x40); // PAC row 1
        pair(&mut dec, 1, b'T', b' ');
        pair(&mut dec, 1, 0x14, 0x60); // PAC row 15
        pair(&mut dec, 1, b'B', b' ');
        assert_eq!(dec.channel_text(Channel::Cc1), "T\nB");
    }
}
