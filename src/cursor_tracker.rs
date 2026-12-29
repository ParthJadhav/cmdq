//! Lightweight cursor-position tracker for direct PTY forwarding.
//!
//! This is intentionally not a terminal emulator. We track only enough cursor
//! movement to restore the shell cursor after repainting cmdq's bottom panel
//! without using terminal-global save/restore slots (`ESC 7` / `ESC 8`).

use unicode_width::UnicodeWidthChar;

pub(crate) const MAX_CSI_BYTES: usize = 4096;
type Rendition = Vec<(u8, String)>;

#[derive(Debug, Clone)]
struct SavedRendition {
    attributes: Vec<u8>,
    style: Rendition,
}

#[derive(Debug, Clone, Default)]
struct SavedCursor {
    position: Option<(u16, u16)>,
    origin: bool,
    /// What ESC 8 restores.
    sgr: Rendition,
    /// What CSI u restores where it carries the rendition.
    csi_sgr: Rendition,
}

/// The terminal around cmdq, as far as the environment tells. They disagree
/// about what saving and restoring the cursor does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Terminal {
    Unknown,
    Alacritty,
    Kitty,
    Screen,
    Tmux,
    Xterm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Esc,
    /// Holds the intermediate byte seen last.
    EscIntermediate(u8),
    Csi,
    Osc,
    String,
    /// A DCS string before its payload, which tmux treats differently.
    DcsHeader,
    /// A string that only ESC \ ends, or also BEL.
    Payload {
        bel: bool,
    },
    PayloadEsc {
        bel: bool,
    },
    Utf8,
}

#[derive(Debug, Clone)]
pub struct CursorTracker {
    col: u16,
    row: u16,
    cols: u16,
    rows: u16,
    /// First and last row of the scrolling region.
    margins: (u16, u16),
    /// Whether rows count from the top margin (DECOM).
    origin: bool,
    /// Whether text continues on the next row at the last column (DECAWM).
    autowrap: bool,
    /// Cells of the last printed character, which CSI b repeats.
    last_width: usize,
    saved: SavedCursor,
    other_saved: SavedCursor,
    state: State,
    csi: Vec<u8>,
    sgr: Rendition,
    normal_position: Option<(u16, u16)>,
    terminal: Terminal,
    sgr_stack: Vec<SavedRendition>,
    /// Whether the terminal is known to support that stack.
    sgr_stack_certain: bool,
    utf8: [u8; 4],
    utf8_len: usize,
    utf8_needed: usize,
}

impl CursorTracker {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            col: 0,
            row: rows.saturating_sub(1),
            cols: cols.max(1),
            rows: rows.max(1),
            margins: (0, rows.max(1) - 1),
            origin: false,
            autowrap: true,
            last_width: 0,
            saved: SavedCursor::default(),
            other_saved: SavedCursor::default(),
            state: State::Ground,
            csi: Vec::new(),
            sgr: Vec::new(),
            normal_position: None,
            terminal: Terminal::Xterm,
            sgr_stack: Vec::new(),
            sgr_stack_certain: false,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_needed: 0,
        }
    }

    // TERM=xterm-256color is also used by terminals that ignore XTPUSHSGR.
    // Only assume support for a conservative range of actual xterm releases.
    pub fn with_xterm_version(mut self, version: &str) -> Self {
        let release = version
            .strip_prefix("XTerm(")
            .and_then(|v| v.strip_suffix(')'))
            .and_then(|v| v.parse::<u16>().ok());
        self.terminal = if release.is_some() {
            Terminal::Xterm
        } else {
            Terminal::Unknown
        };
        self.sgr_stack_certain = release.is_some_and(|v| v >= 390);
        self
    }

    // TMUX does not cross SSH, and a custom default-terminal hides tmux from
    // TERM, so either one identifies a multiplexer. TERM also names Alacritty and
    // kitty.
    pub fn with_multiplexer(mut self, term: &str, in_tmux: bool) -> Self {
        self.terminal = if in_tmux || term.starts_with("tmux") {
            Terminal::Tmux
        } else if term.starts_with("screen") {
            Terminal::Screen
        } else if term.starts_with("alacritty") {
            Terminal::Alacritty
        } else if term.starts_with("xterm-kitty") {
            Terminal::Kitty
        } else {
            return self;
        };
        self.sgr_stack_certain = false;
        self
    }

    /// tmux and screen keep one ESC 7 slot for both buffers and store the
    /// 1049 cursor separately, here in `other_saved`.
    fn multiplexer(&self) -> bool {
        matches!(self.terminal, Terminal::Tmux | Terminal::Screen)
    }

    pub fn set_size(&mut self, cols: u16, rows: u16) {
        let (cols, rows) = (cols.max(1), rows.max(1));
        if (cols, rows) != (self.cols, self.rows) {
            self.margins = (0, rows - 1);
        }
        self.cols = cols;
        self.rows = rows;
        self.col = self.col.min(self.cols);
        self.row = self.row.min(self.rows.saturating_sub(1));
    }

    pub fn set_position(&mut self, col: u16, row: u16) {
        self.col = col.min(self.cols.saturating_sub(1));
        self.row = row.min(self.rows.saturating_sub(1));
        self.state = State::Ground;
        self.csi.clear();
        self.clear_utf8();
    }

    pub fn position(&self) -> (u16, u16) {
        (
            self.col.min(self.cols.saturating_sub(1)),
            self.row.min(self.rows.saturating_sub(1)),
        )
    }

    /// The terminal grew and pulled `added` rows of scrollback in above the
    /// shell. The alternate screen has none, so while it is active only the
    /// suspended shell cursor and the one a 1049 exit restores move.
    pub fn grow(&mut self, cols: u16, rows: u16, added: u16) {
        let (col, row) = self.position();
        self.set_size(cols, rows);
        if self.normal_position.is_none() {
            return self.set_position(col, row.saturating_add(added));
        }
        let suspended = [&mut self.normal_position, &mut self.other_saved.position];
        for (_, row) in suspended.into_iter().flatten() {
            *row = row.saturating_add(added).min(self.rows - 1);
        }
    }

    fn swap_saved(&mut self) {
        std::mem::swap(&mut self.saved, &mut self.other_saved);
    }

    // Outside multiplexers each buffer owns its ESC 7 slot, even when the
    // live style is shared.
    fn set_alt_screen(&mut self, alternate: bool) {
        if self.normal_position.is_some() == alternate {
            return;
        }
        if !self.multiplexer() {
            self.swap_saved();
        }
        // Only a buffer switch suspends the shell cursor. Mouse capture
        // still moves and saves the cursor on the current screen.
        if alternate {
            self.normal_position = Some((self.col, self.row));
        } else if let Some((col, row)) = self.normal_position.take() {
            self.col = col.min(self.cols);
            self.row = row.min(self.rows - 1);
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let mut idx = 0;
        while idx < bytes.len() {
            if matches!(self.state, State::Ground) {
                let run = bytes[idx..]
                    .iter()
                    .take_while(|&&b| (0x20..=0x7e).contains(&b))
                    .count();
                if run > 0 {
                    self.printable_run(run);
                    idx += run;
                    continue;
                }
            }
            self.step(bytes[idx]);
            idx += 1;
        }
    }

    /// Equivalent to `n` consecutive `printable_width(1)` calls.
    fn printable_run(&mut self, n: usize) {
        self.last_width = 1;
        if !self.autowrap {
            self.clip(n);
            return;
        }
        let cols = self.cols.max(1) as usize;
        let col = (self.col as usize).min(cols);
        if col + n <= cols {
            self.col = (col + n) as u16;
            return;
        }
        let rest = n - (cols - col);
        let full_lines = rest / cols;
        let remainder = rest % cols;
        self.move_down(full_lines.min(u16::MAX as usize) as u16);
        if remainder > 0 {
            self.linefeed();
            self.col = remainder as u16;
        } else {
            self.col = cols as u16;
        }
    }

    /// Print without autowrap, where the last column takes all excess text.
    fn clip(&mut self, width: usize) {
        // Multiplexers stay on that column. Others wait beyond it, so the next
        // character wraps if autowrap returns first.
        let last = self.cols - u16::from(self.multiplexer());
        let col = (self.col as usize).saturating_add(width);
        self.col = col.min(last.max(self.col) as usize) as u16;
    }

    fn step(&mut self, b: u8) {
        let before = self.state;
        self.advance(b);
        // tmux forgets the character CSI b repeats after any control or
        // finished escape sequence, but not after a control string.
        let control = b < 0x20 && b != 0x1b;
        if self.terminal == Terminal::Tmux
            && match before {
                State::Ground => control,
                State::Esc | State::EscIntermediate(_) | State::Csi => {
                    control || self.state == State::Ground
                }
                _ => false,
            }
        {
            self.last_width = 0;
        }
    }

    fn advance(&mut self, b: u8) {
        match self.state {
            State::Utf8 => self.continue_utf8(b),
            State::Payload { bel } => match b {
                0x1b => self.state = State::PayloadEsc { bel },
                0x07 if bel => self.state = State::Ground,
                _ => {}
            },
            State::PayloadEsc { bel } => match b {
                b'\\' => self.state = State::Ground,
                0x07 if self.terminal == Terminal::Kitty => self.state = State::Ground,
                // In tmux a doubled ESC is payload, even before a backslash.
                0x1b if self.terminal != Terminal::Tmux => {}
                _ => self.state = State::Payload { bel },
            },
            // CAN/SUB cancel any other sequence. ESC starts a fresh one even inside
            // a control string, so its usual ESC \ terminator also ends in Ground.
            _ if matches!(b, 0x18 | 0x1a) => self.state = State::Ground,
            _ if b == 0x1b => self.state = State::Esc,
            // Other controls execute without interrupting ESC or CSI.
            State::Ground | State::Esc | State::EscIntermediate(_) | State::Csi
                if b < 0x20 || b == 0x7f =>
            {
                match b {
                    b'\r' => self.col = 0,
                    b'\n'..=0x0c => self.linefeed(),
                    0x08 => self.col = self.col.saturating_sub(1),
                    b'\t' => self.tab_forward(1),
                    _ => {}
                }
            }
            State::Ground => match b {
                0x20..=0x7e => self.printable_width(1),
                0xc2..=0xf4 => self.start_utf8(b),
                _ => {}
            },
            // ESC intermediates form a sequence with the following final byte.
            // For example, ESC ( B selects ASCII without printing the B.
            State::Esc | State::EscIntermediate(_) if (0x20..=0x2f).contains(&b) => {
                self.state = State::EscIntermediate(b);
            }
            State::EscIntermediate(intermediate) => {
                // DECALN fills the screen and homes, except in Alacritty.
                if (intermediate, b) == (b'#', b'8') && self.terminal != Terminal::Alacritty {
                    self.margins = (0, self.rows - 1);
                    self.set_position(0, 0);
                }
                self.state = State::Ground;
            }
            State::Esc => match b {
                b'[' => {
                    self.csi.clear();
                    self.state = State::Csi;
                }
                // ESC k names the window in both multiplexers.
                b']' | b'P' | b'_' | b'^' | b'k' if self.terminal == Terminal::Screen => {
                    self.state = State::Payload { bel: b == b']' };
                }
                // kitty reads any string up to BEL or ESC \, whatever it holds.
                b']' | b'P' | b'_' | b'^' | b'X' if self.terminal == Terminal::Kitty => {
                    self.state = State::Payload { bel: true };
                }
                b'P' if self.terminal == Terminal::Tmux => self.state = State::DcsHeader,
                b'k' if self.terminal == Terminal::Tmux => self.state = State::String,
                b']' => {
                    self.state = State::Osc;
                }
                b'P' | b'_' | b'^' | b'X' => {
                    self.state = State::String;
                }
                b'c' => {
                    // RIS homes the cursor, unlike startup on the last shell row.
                    *self = Self {
                        row: 0,
                        terminal: self.terminal,
                        sgr_stack_certain: self.sgr_stack_certain,
                        ..Self::new(self.cols, self.rows)
                    };
                }
                b'D' | b'E' => {
                    if b == b'E' {
                        self.col = 0;
                    }
                    self.linefeed();
                    self.state = State::Ground;
                }
                b'M' => {
                    self.move_up(1);
                    self.state = State::Ground;
                }
                b'7' => {
                    self.save_cursor();
                    self.state = State::Ground;
                }
                b'8' => {
                    self.restore_cursor();
                    self.state = State::Ground;
                }
                _ => self.state = State::Ground,
            },
            State::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    if self.csi.len() <= MAX_CSI_BYTES {
                        self.finish_csi(b);
                    } else if b == b'm' {
                        // An omitted suffix may reset any previously active style.
                        self.sgr.clear();
                    }
                    self.csi.clear();
                    self.state = State::Ground;
                } else if self.csi.len() <= MAX_CSI_BYTES {
                    // One extra byte marks overflow. Never replay a partial CSI.
                    self.csi.push(b);
                }
            }
            State::Osc if b == 0x07 => self.state = State::Ground,
            State::DcsHeader if (0x40..=0x7e).contains(&b) => {
                self.state = State::Payload { bel: false };
            }
            State::Osc | State::String | State::DcsHeader => {}
        }
    }

    fn printable_width(&mut self, width: usize) {
        if width == 0 {
            return;
        }
        self.last_width = width;
        if !self.autowrap {
            self.clip(width);
            return;
        }
        let width = width.min(self.cols as usize) as u16;
        if self.col >= self.cols || self.col.saturating_add(width) > self.cols {
            self.linefeed();
            self.col = 0;
        }
        self.col = self.col.saturating_add(width).min(self.cols);
    }

    fn start_utf8(&mut self, b: u8) {
        let Some(needed) = utf8_expected_len(b) else {
            return;
        };
        self.utf8 = [0; 4];
        self.utf8[0] = b;
        self.utf8_len = 1;
        self.utf8_needed = needed;
        if needed == 1 {
            self.finish_utf8();
        } else {
            self.state = State::Utf8;
        }
    }

    fn continue_utf8(&mut self, b: u8) {
        if !is_utf8_continuation(b) {
            self.clear_utf8();
            self.state = State::Ground;
            self.step(b);
            return;
        }
        if self.utf8_len < self.utf8.len() {
            self.utf8[self.utf8_len] = b;
            self.utf8_len += 1;
        }
        if self.utf8_len == self.utf8_needed {
            self.finish_utf8();
            self.state = State::Ground;
        }
    }

    fn finish_utf8(&mut self) {
        if let Ok(text) = std::str::from_utf8(&self.utf8[..self.utf8_len])
            && let Some(ch) = text.chars().next()
        {
            self.printable_width(UnicodeWidthChar::width(ch).unwrap_or(0));
        }
        self.clear_utf8();
    }

    fn clear_utf8(&mut self) {
        self.utf8_len = 0;
        self.utf8_needed = 0;
    }

    fn linefeed(&mut self) {
        self.move_down(1);
    }

    // Vertical moves stop at the scrolling region's edge unless they started
    // beyond it.
    fn move_down(&mut self, rows: u16) {
        let last = if self.row <= self.margins.1 {
            self.margins.1
        } else {
            self.rows - 1
        };
        self.row = self.row.saturating_add(rows).min(last);
    }

    fn move_up(&mut self, rows: u16) {
        let first = if self.row >= self.margins.0 {
            self.margins.0
        } else {
            0
        };
        self.row = self.row.saturating_sub(rows).max(first);
    }

    /// Go to a one-based row, which origin mode confines to the margins.
    fn goto_row(&mut self, row: u16) {
        let (first, last) = if self.origin {
            self.margins
        } else {
            (0, self.rows - 1)
        };
        self.row = first.saturating_add(row - 1).min(last);
    }

    fn tab_forward(&mut self, stops: u16) {
        let next = (self.col / 8).saturating_add(stops).saturating_mul(8);
        self.col = next.min(self.cols - 1);
    }

    pub fn shell_style(&self) -> impl Iterator<Item = &[u8]> {
        self.sgr.iter().map(|(_, sequence)| sequence.as_bytes())
    }

    fn save_cursor(&mut self) {
        self.saved = SavedCursor {
            position: Some(self.position()),
            origin: self.origin,
            sgr: self.sgr.clone(),
            csi_sgr: self.sgr.clone(),
        };
    }

    fn restore_cursor(&mut self) {
        self.sgr.clone_from(&self.saved.sgr);
        self.restore_position();
    }

    fn restore_position(&mut self) {
        if let Some((col, row)) = self.saved.position {
            self.set_position(col, row);
            self.origin = self.saved.origin;
        }
    }

    // CSI s/u and mode 1048 are ESC 7/8 aliases in most terminals, but some
    // only save the position. Without a terminal identity, keep just the
    // attributes both would leave active, so a repaint never adds a wrong color.
    fn save_cursor_alias(&mut self) {
        if self.multiplexer() || self.terminal == Terminal::Xterm {
            return self.save_cursor();
        }
        self.saved.position = Some(self.position());
        self.saved.origin = self.origin;
        self.saved.csi_sgr.clone_from(&self.sgr);
        self.saved.sgr.retain(|style| self.sgr.contains(style));
    }

    fn restore_cursor_alias(&mut self) {
        if self.multiplexer() || self.terminal == Terminal::Xterm {
            return self.restore_cursor();
        }
        self.sgr.retain(|style| self.saved.csi_sgr.contains(style));
        self.restore_position();
    }

    // Keep only the latest setting per attribute so long-running commands
    // can change colors indefinitely without growing a replay log.
    fn record_style(&mut self) {
        if !self
            .csi
            .iter()
            .all(|b| matches!(b, b'0'..=b'9' | b';' | b':'))
        {
            return;
        }
        let mut params = std::str::from_utf8(&self.csi).unwrap().split(';');
        while let Some(param) = params.next() {
            let code = param.split(':').next().unwrap();
            let Ok(code) = (if code.is_empty() { "0" } else { code }).parse::<u8>() else {
                continue;
            };
            let key = match code {
                0 => {
                    self.sgr.clear();
                    continue;
                }
                // Selective saves copy individual attributes. Remove cancelled
                // settings now so a pop cannot replay an enable without its reset.
                22..=25 | 27..=29 => {
                    self.sgr.retain(|&(key, _)| match code {
                        22 => !matches!(key, 1 | 2),
                        23 => !matches!(key, 3 | 20),
                        24 => !matches!(key, 4 | 21),
                        25 => !matches!(key, 5 | 6),
                        _ => key != code - 20,
                    });
                    continue;
                }
                30..=39 | 90..=97 => 38,
                40..=49 | 100..=107 => 48,
                59 => 58,
                _ => code,
            };
            let mut sequence = format!("\x1b[{param}");
            // Semicolon RGB and palette components belong to the color,
            // including zero values that would otherwise reset all styles.
            if matches!(code, 38 | 48 | 58) && !param.contains(':') {
                let Some(mode) = params.next() else {
                    return;
                };
                let components = match mode.parse::<u8>() {
                    Ok(2) => 3,
                    Ok(5) => 1,
                    _ => return,
                };
                sequence.push(';');
                sequence.push_str(mode);
                for _ in 0..components {
                    let Some(component) = params.next() else {
                        return;
                    };
                    sequence.push(';');
                    sequence.push_str(component);
                }
            }
            self.sgr.retain(|(k, _)| *k != key);
            if !matches!(code, 39 | 49 | 59) {
                sequence.push('m');
                self.sgr.push((key, sequence));
            }
        }
    }

    fn finish_csi(&mut self, final_byte: u8) {
        // XTPUSHSGR / XTPOPSGR, including xterm's #p and #q aliases.
        if let Some(selection) = self.csi.strip_suffix(b"#") {
            if self.multiplexer() || self.terminal == Terminal::Alacritty {
                return; // These ignore the stack.
            }
            match final_byte {
                b'{' | b'p' if self.sgr_stack.len() < 10 => {
                    let attributes = parse_params(selection)
                        .into_iter()
                        .flatten()
                        .filter_map(|code| match code {
                            30 => Some(38), // foreground
                            31 => Some(48), // background
                            1..=5 | 7..=9 | 21 => Some(code as u8),
                            _ => None,
                        })
                        .collect();
                    self.sgr_stack.push(SavedRendition {
                        attributes,
                        style: self.sgr.clone(),
                    });
                }
                b'}' | b'q' if selection.is_empty() => {
                    if let Some(saved) = self.sgr_stack.pop() {
                        if !self.sgr_stack_certain {
                            // The pop may be ignored. As with CSI u, keep only
                            // what is active either way.
                            self.sgr.retain(|style| {
                                saved.style.contains(style)
                                    || !(saved.attributes.is_empty()
                                        || saved.attributes.contains(&style.0))
                            });
                        } else if saved.attributes.is_empty() {
                            self.sgr = saved.style;
                        } else {
                            self.sgr.retain(|(key, _)| !saved.attributes.contains(key));
                            self.sgr.extend(
                                saved
                                    .style
                                    .into_iter()
                                    .filter(|(key, _)| saved.attributes.contains(key)),
                            );
                        }
                    }
                }
                _ => {}
            }
            return;
        }
        if final_byte == b'p' && self.csi == b"!" {
            // DECSTR resets rendition and margins without moving the cursor.
            self.margins = (0, self.rows - 1);
            self.origin = false;
            // Alacritty and the multiplexers have no DECSTR.
            if !self.multiplexer() && self.terminal != Terminal::Alacritty {
                self.autowrap = true;
            }
            self.sgr.clear();
            self.saved.sgr.clear();
            self.saved.csi_sgr.clear();
            return;
        }
        if final_byte == b'm' {
            self.record_style();
            return;
        }
        let params = parse_params(&self.csi);
        let plain = self.csi.iter().all(|b| b.is_ascii_digit() || *b == b';');
        match final_byte {
            b'h' | b'l' if self.csi.starts_with(b"?") => {
                // Apply each mode in wire order. 1048 acts on the current
                // buffer's save slot, and only a 1049 exit restores it.
                let enable = final_byte == b'h';
                for mode in params.into_iter().flatten() {
                    match mode {
                        6 => {
                            self.origin = enable;
                            self.goto_row(1);
                            self.col = 0;
                        }
                        7 => self.autowrap = enable,
                        47 | 1047 => self.set_alt_screen(enable),
                        1048 if self.multiplexer() || self.terminal == Terminal::Alacritty => {}
                        1048 if enable => self.save_cursor_alias(),
                        1048 => self.restore_cursor_alias(),
                        // Without a buffer to switch, xterm and tmux still
                        // save or restore while most others ignore 1049. When
                        // unsure, stay put and keep only the certain colors.
                        1049 if self.normal_position.is_some() == enable
                            && !matches!(self.terminal, Terminal::Xterm | Terminal::Tmux) =>
                        {
                            if !enable && self.terminal != Terminal::Alacritty {
                                let slot = if self.multiplexer() {
                                    &self.other_saved
                                } else {
                                    &self.saved
                                };
                                self.sgr.retain(|style| slot.sgr.contains(style));
                            }
                        }
                        1049 if self.multiplexer() && enable => {
                            if self.normal_position.is_none() {
                                self.swap_saved();
                                self.save_cursor();
                                self.swap_saved();
                            }
                            self.set_alt_screen(true);
                        }
                        1049 if self.multiplexer() => {
                            self.set_alt_screen(false);
                            if self.other_saved.position.is_some() {
                                self.swap_saved();
                                self.restore_cursor();
                                self.swap_saved();
                            }
                        }
                        1049 if enable => {
                            self.save_cursor();
                            self.set_alt_screen(true);
                        }
                        1049 => {
                            self.set_alt_screen(false);
                            self.restore_cursor();
                        }
                        _ => {}
                    }
                }
            }
            // tmux and screen ignore CSI I, a and e.
            b'I' | b'a' | b'e' if !plain || self.multiplexer() => {}
            b'A' | b'F' => {
                self.move_up(param_or(&params, 0, 1));
                if final_byte == b'F' {
                    self.col = 0;
                }
            }
            b'B' | b'E' | b'e' => {
                if final_byte == b'E' {
                    self.col = 0;
                }
                self.move_down(param_or(&params, 0, 1));
            }
            b'C' | b'a' => {
                self.col = self
                    .col
                    .saturating_add(param_or(&params, 0, 1))
                    .min(self.cols - 1)
            }
            b'I' => self.tab_forward(param_or(&params, 0, 1)),
            b'b' if plain => {
                let mut count = param_or(&params, 0, 1);
                if self.terminal == Terminal::Tmux {
                    // tmux stops repeating at the end of the line.
                    count = count.min(self.cols.saturating_sub(self.col));
                }
                for _ in 0..count {
                    self.printable_width(self.last_width);
                }
            }
            b'D' => self.col = self.col.saturating_sub(param_or(&params, 0, 1)),
            b'Z' => {
                let stop = self.position().0.div_ceil(8);
                self.col = stop.saturating_sub(param_or(&params, 0, 1)) * 8;
            }
            b'G' | b'`' => self.col = param_or(&params, 0, 1).min(self.cols) - 1,
            b'H' | b'f' => {
                self.goto_row(param_or(&params, 0, 1));
                self.col = param_or(&params, 1, 1).min(self.cols) - 1;
            }
            b'd' => self.goto_row(param_or(&params, 0, 1)),
            // DECSTBM homes the cursor even when restoring the full screen.
            // Private mode restores (CSI ? ... r) share the final byte.
            b'r' if params.len() <= 2 && plain => {
                let top = param_or(&params, 0, 1);
                let bottom = match params.get(1) {
                    Some(Some(n)) if *n != 0 => (*n).min(self.rows),
                    _ => self.rows,
                };
                if top < bottom {
                    self.margins = (top - 1, bottom - 1);
                    self.goto_row(1);
                    self.col = 0;
                }
            }
            b's' if self.csi.is_empty() => self.save_cursor_alias(),
            b'u' if self.csi.is_empty() => self.restore_cursor_alias(),
            _ => {}
        }
    }
}

fn parse_params(bytes: &[u8]) -> Vec<Option<u16>> {
    let text = String::from_utf8_lossy(bytes);
    text.trim_start_matches('?')
        .split(';')
        .map(|part| {
            if part.is_empty() {
                None
            } else {
                part.parse::<u16>().ok()
            }
        })
        .collect()
}

fn param_or(params: &[Option<u16>], idx: usize, default: u16) -> u16 {
    params.get(idx).and_then(|v| *v).unwrap_or(default).max(1)
}

fn utf8_expected_len(b: u8) -> Option<usize> {
    match b {
        0x00..=0x7f => Some(1),
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

fn is_utf8_continuation(b: u8) -> bool {
    (0x80..=0xbf).contains(&b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_near_maximum_terminal_width_does_not_overflow() {
        let mut tracker = CursorTracker::new(u16::MAX, 24);
        tracker.set_position(u16::MAX - 1, 0);
        tracker.feed(b"\t");
        assert_eq!(tracker.position(), (u16::MAX - 1, 0));
    }

    #[test]
    fn bulk_feed_matches_byte_at_a_time_stepping() {
        let alphabet: &[&[u8]] = &[
            b"a",
            b"Z",
            b" ",
            b"~",
            b"\r",
            b"\n",
            b"\t",
            b"\x08",
            b"\x1b[3C",
            b"\x1b[2;5H",
            b"\x1b[K",
            b"\x1b7",
            b"\x1b8",
            b"\x1b[?7l",
            b"\x1b[?7h",
            b"\x1b]0;title\x07",
            "é".as_bytes(),
            "漢".as_bytes(),
            b"\xe6",
            b"\x1b",
            b"\x1bP1$r\x1b\\",
        ];
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for case in 0..400 {
            let (cols, rows) = ((next() % 40 + 1) as u16, (next() % 12 + 1) as u16);
            let mut input = Vec::new();
            for _ in 0..(next() % 300) {
                let piece = alphabet[(next() as usize) % alphabet.len()];
                let repeat = if piece.len() == 1 && piece[0].is_ascii_graphic() {
                    (next() % 90) as usize + 1
                } else {
                    1
                };
                for _ in 0..repeat {
                    input.extend_from_slice(piece);
                }
            }
            let mut bulk = CursorTracker::new(cols, rows);
            let mut single = CursorTracker::new(cols, rows);
            bulk.feed(&input);
            for &b in &input {
                single.step(b);
            }
            assert_eq!(
                (bulk.col, bulk.row, bulk.state),
                (single.col, single.row, single.state),
                "case {case}: cols={cols} rows={rows} input={input:?}"
            );
        }
    }

    #[test]
    fn tracks_basic_print_crlf_and_cursor_moves() {
        let mut t = CursorTracker::new(10, 5);
        t.feed(b"abc\r\nxy");
        assert_eq!(t.position(), (2, 4));
        t.feed(b"\x1b[2;4Hz");
        assert_eq!(t.position(), (4, 1));
        t.feed(b"\x1b[2D");
        assert_eq!(t.position(), (2, 1));
    }

    #[test]
    fn carriage_return_after_full_line_stays_on_same_row() {
        let mut t = CursorTracker::new(10, 5);
        t.feed(b"1234567890\rX");
        assert_eq!(t.position(), (1, 4));
    }

    #[test]
    fn tracks_child_save_restore_without_owning_terminal_slot() {
        let mut t = CursorTracker::new(20, 10);
        t.feed(b"\x1b[3;5H\x1b7hello\x1b[9;9H\x1b8!");
        assert_eq!(t.position(), (5, 2));
    }

    #[test]
    fn tracks_utf8_display_width_across_chunks() {
        let mut t = CursorTracker::new(10, 5);
        t.feed("a".as_bytes());
        let wide = "界".as_bytes();
        t.feed(&wide[..1]);
        assert_eq!(
            t.position(),
            (1, 4),
            "incomplete UTF-8 must not move cursor"
        );
        t.feed(&wide[1..]);
        t.feed("e\u{301}🙂".as_bytes());
        assert_eq!(t.position(), (6, 4));
    }

    #[test]
    fn osc_payloads_do_not_move_cursor() {
        let mut t = CursorTracker::new(80, 5);
        t.feed(b"before");
        t.feed(b"\x1b]8;;https://example.com/very/long/path\x07link\x1b]8;;\x07");
        assert_eq!(t.position(), (10, 4));

        t.feed(b"\x1b]52;c;SGVsbG8=\x07");
        assert_eq!(t.position(), (10, 4));
    }

    #[test]
    fn osc_st_terminated_payloads_do_not_move_cursor() {
        let mut t = CursorTracker::new(80, 5);
        t.feed(b"\x1b]8;;https://example.com\x1b\\click\x1b]8;;\x1b\\");
        assert_eq!(t.position(), (5, 4));
    }

    #[test]
    fn terminal_string_payloads_do_not_move_cursor() {
        let mut t = CursorTracker::new(80, 5);
        t.feed(b"before");
        t.feed(b"\x1bP1;1;AAAAA\x1b\\after");
        assert_eq!(t.position(), (11, 4));

        t.feed(b"\x1b_kitty-graphics-payload\x1b\\!");
        assert_eq!(t.position(), (12, 4));

        t.feed(b"\x1b^privacy-message\x1b\\\x1bXsos-payload\x1b\\?");
        assert_eq!(t.position(), (13, 4));
    }

    #[test]
    fn wide_char_exactly_filling_line_defers_wrap_until_next_printable() {
        let mut t = CursorTracker::new(10, 5);
        t.feed(b"\x1b[1;9H");
        t.feed("界".as_bytes());
        assert_eq!(t.position(), (9, 0));
        t.feed(b"x");
        assert_eq!(t.position(), (1, 1));
    }

    #[test]
    fn wide_char_with_insufficient_room_wraps_before_printing() {
        let mut t = CursorTracker::new(10, 5);
        t.feed(b"\x1b[1;10H");
        t.feed("界".as_bytes());
        assert_eq!(t.position(), (2, 1));
    }
}
