//! Streaming detector for the few CSI private-mode sequences cmdq cares about.
//!
//! Path A architecture (cmdq-as-byte-forwarder, not terminal emulator) means
//! we never parse the full output stream — we just pass shell bytes through
//! to the user's real terminal and only watch for a tiny set of mode flips
//! that change cmdq's own behavior.
//!
//! We detect **alt-screen entry/exit**, **child bracketed-paste mode**,
//! **mouse tracking**, and **focus reporting**.
//! When the inner program (vim, htop, less, fzf, btop, …) flips on
//! `\x1b[?1049h` (or the legacy `\x1b[?47h` / `\x1b[?1047h`), it expects to
//! own the whole screen — so cmdq must tear down its bottom panel and stop
//! reserving rows until the program flips it back off.
//!
//! Bracketed paste is tracked separately because cmdq keeps the outer terminal
//! in paste-reporting mode for itself, then emulates the child's requested
//! paste mode when forwarding paste payloads.
//!
//! The detector is permissive: any non-CSI byte passes through untouched.
//! Sequences split across read chunks are handled (state is preserved).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    AltScreenEnter,
    AltScreenExit,
    BracketedPasteEnable,
    BracketedPasteDisable,
    MouseCaptureEnable,
    MouseCaptureDisable,
    FocusEventsEnable,
    FocusEventsDisable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocatedEvent {
    pub kind: Event,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Copy)]
enum State {
    Normal,
    AfterEsc,
    InCsi,
    InCsiParams,
    /// `?` seen as the first intermediate byte after `\x1b[`. We're now
    /// collecting digits up to the final byte (`h` or `l`).
    InCsiPrivate,
    InCsiDiscard,
}

#[derive(Debug, Clone)]
pub struct Detector {
    state: State,
    sequence_start: Option<usize>,
    /// Accumulated digits between `?` and the final `h`/`l`. Bounded so a
    /// pathological stream can't grow this without limit.
    params: heapless_digits::Buf,
}

impl Default for Detector {
    fn default() -> Self {
        Self::new()
    }
}

impl Detector {
    pub fn new() -> Self {
        Self {
            state: State::Normal,
            sequence_start: None,
            params: heapless_digits::Buf::new(),
        }
    }

    pub fn reset(&mut self) {
        self.state = State::Normal;
        self.sequence_start = None;
        self.params.clear();
    }

    /// Feed a chunk of bytes; returns detected events with byte offsets into
    /// the current chunk. `start` points to the ESC byte when the whole mode
    /// sequence appeared in this chunk; for sequences split across chunks it
    /// is clamped to 0 because earlier bytes have already been streamed.
    pub fn feed_with_offsets(&mut self, bytes: &[u8]) -> Vec<LocatedEvent> {
        let mut out = Vec::new();
        if !matches!(self.state, State::Normal) {
            self.sequence_start = None;
        }
        let mut idx = 0;
        while idx < bytes.len() {
            if matches!(self.state, State::Normal) {
                match bytes[idx..].iter().position(|&b| b == 0x1B) {
                    Some(offset) => idx += offset,
                    None => break,
                }
            }
            self.step(idx, bytes[idx], &mut out);
            idx += 1;
        }
        out
    }

    /// Number of trailing bytes in the most recently fed chunk that are part
    /// of an incomplete escape sequence.
    pub fn pending_len(&self, chunk_len: usize) -> usize {
        if matches!(self.state, State::Normal | State::InCsiDiscard) {
            0
        } else if let Some(start) = self.sequence_start {
            chunk_len.saturating_sub(start)
        } else {
            chunk_len
        }
    }

    fn step(&mut self, idx: usize, b: u8, out: &mut Vec<LocatedEvent>) {
        const ESC: u8 = 0x1B;
        // Keep ordinary CSI (including SGR) intact across repaints, up to
        // the cursor tracker's parameter limit plus the ESC [ introducer.
        if let Some(start) = self.sequence_start
            && idx - start >= crate::cursor_tracker::MAX_CSI_BYTES + 2
        {
            self.sequence_start = None;
            self.state = State::InCsiDiscard;
        }
        self.state = match self.state {
            State::Normal => {
                if b == ESC {
                    self.sequence_start = Some(idx);
                    State::AfterEsc
                } else {
                    State::Normal
                }
            }
            _ if matches!(b, 0x18 | 0x1a) => {
                self.sequence_start = None;
                State::Normal
            }
            // Embedded controls execute without terminating ESC or CSI.
            state if (b < 0x20 && b != ESC) || b == 0x7f => state,
            State::AfterEsc => match b {
                b'[' => State::InCsi,
                ESC => {
                    self.sequence_start = Some(idx);
                    State::AfterEsc
                }
                _ => {
                    self.sequence_start = None;
                    State::Normal
                }
            },
            State::InCsi | State::InCsiParams => match b {
                b'?' if matches!(self.state, State::InCsi) => {
                    self.params.clear();
                    State::InCsiPrivate
                }
                0x20..=0x3f => State::InCsiParams,
                ESC => {
                    self.sequence_start = Some(idx);
                    State::AfterEsc
                }
                _ => {
                    self.sequence_start = None;
                    State::Normal
                }
            },
            State::InCsiPrivate => match b {
                b'0'..=b'9' | b';' => {
                    if self.params.push(b) {
                        State::InCsiPrivate
                    } else {
                        self.sequence_start = None;
                        State::InCsiDiscard
                    }
                }
                b'h' => {
                    if self.is_alt_screen_mode() {
                        out.push(LocatedEvent {
                            kind: Event::AltScreenEnter,
                            start: self.sequence_start.unwrap_or(0),
                            end: idx + 1,
                        });
                    }
                    if self.is_bracketed_paste_mode() {
                        out.push(LocatedEvent {
                            kind: Event::BracketedPasteEnable,
                            start: self.sequence_start.unwrap_or(0),
                            end: idx + 1,
                        });
                    }
                    if self.is_mouse_capture_mode() {
                        out.push(LocatedEvent {
                            kind: Event::MouseCaptureEnable,
                            start: self.sequence_start.unwrap_or(0),
                            end: idx + 1,
                        });
                    }
                    if self.is_focus_events_mode() {
                        out.push(LocatedEvent {
                            kind: Event::FocusEventsEnable,
                            start: self.sequence_start.unwrap_or(0),
                            end: idx + 1,
                        });
                    }
                    self.params.clear();
                    self.sequence_start = None;
                    State::Normal
                }
                b'l' => {
                    if self.is_alt_screen_mode() {
                        out.push(LocatedEvent {
                            kind: Event::AltScreenExit,
                            start: self.sequence_start.unwrap_or(0),
                            end: idx + 1,
                        });
                    }
                    if self.is_bracketed_paste_mode() {
                        out.push(LocatedEvent {
                            kind: Event::BracketedPasteDisable,
                            start: self.sequence_start.unwrap_or(0),
                            end: idx + 1,
                        });
                    }
                    if self.is_mouse_capture_mode() {
                        out.push(LocatedEvent {
                            kind: Event::MouseCaptureDisable,
                            start: self.sequence_start.unwrap_or(0),
                            end: idx + 1,
                        });
                    }
                    if self.is_focus_events_mode() {
                        out.push(LocatedEvent {
                            kind: Event::FocusEventsDisable,
                            start: self.sequence_start.unwrap_or(0),
                            end: idx + 1,
                        });
                    }
                    self.params.clear();
                    self.sequence_start = None;
                    State::Normal
                }
                ESC => {
                    self.params.clear();
                    self.sequence_start = Some(idx);
                    State::AfterEsc
                }
                _ => {
                    self.params.clear();
                    self.sequence_start = None;
                    State::Normal
                }
            },
            State::InCsiDiscard => match b {
                ESC => {
                    self.sequence_start = Some(idx);
                    State::AfterEsc
                }
                0x40..=0x7e => State::Normal,
                _ => State::InCsiDiscard,
            },
        };
    }

    /// True if the accumulated params name an alt-screen mode: 47, 1047, or 1049.
    /// Multi-mode sequences like `\x1b[?1049;25h` are handled — any of the
    /// listed numbers anywhere in the param list counts.
    fn is_alt_screen_mode(&self) -> bool {
        private_modes(self.params.as_slice()).any(|mode| matches!(mode, 47 | 1047 | 1049))
    }

    fn is_bracketed_paste_mode(&self) -> bool {
        self.params
            .as_slice()
            .split(|&b| b == b';')
            .any(|n| n == b"2004")
    }

    fn is_mouse_capture_mode(&self) -> bool {
        self.params
            .as_slice()
            .split(|&b| b == b';')
            .any(|n| matches!(n, b"1000" | b"1002" | b"1003" | b"1006" | b"1015"))
    }

    fn is_focus_events_mode(&self) -> bool {
        self.params
            .as_slice()
            .split(|&b| b == b';')
            .any(|n| n == b"1004")
    }
}

/// Accept either the detector's parameters or the original private-mode CSI.
/// Embedded controls execute without separating the surrounding digits.
pub(crate) fn private_modes(bytes: &[u8]) -> impl Iterator<Item = u16> + '_ {
    bytes
        .split(|b| matches!(b, b'?' | b';' | b'h' | b'l'))
        .filter_map(|param| {
            param
                .iter()
                .filter(|b| !b.is_ascii_control())
                .try_fold(0u16, |value, &digit| {
                    let digit = char::from(digit).to_digit(10)? as u16;
                    value.checked_mul(10)?.checked_add(digit)
                })
        })
}

mod heapless_digits {
    /// Tiny fixed-size byte buffer for accumulating CSI parameter digits.
    /// Overflow discards the entire sequence, so truncated numeric tokens
    /// cannot be mistaken for valid modes and output buffering stays bounded.
    const CAP: usize = 32;

    #[derive(Debug, Clone)]
    pub struct Buf {
        data: [u8; CAP],
        len: usize,
    }

    impl Buf {
        pub const fn new() -> Self {
            Self {
                data: [0; CAP],
                len: 0,
            }
        }
        pub fn clear(&mut self) {
            self.len = 0;
        }
        pub fn push(&mut self, b: u8) -> bool {
            if self.len < CAP {
                self.data[self.len] = b;
                self.len += 1;
                true
            } else {
                false
            }
        }
        pub fn as_slice(&self) -> &[u8] {
            &self.data[..self.len]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Detector {
        fn feed(&mut self, bytes: &[u8]) -> Vec<Event> {
            self.feed_with_offsets(bytes)
                .into_iter()
                .map(|ev| ev.kind)
                .collect()
        }
    }

    #[test]
    fn oversized_modes_are_streamed_without_truncated_mode_events() {
        let mut detector = Detector::new();
        // At the old 32-byte limit this truncated the final number to 1049.
        let mut bytes = b"\x1b[?".to_vec();
        bytes.extend(std::iter::repeat_n(b';', 28));
        bytes.extend_from_slice(b"10490");
        assert!(detector.feed(&bytes).is_empty());
        assert_eq!(detector.pending_len(bytes.len()), 0);
        assert!(detector.feed(b"h").is_empty());
        assert_eq!(detector.feed(b"\x1b[?1049h"), vec![Event::AltScreenEnter]);
    }

    fn ev(bytes: &[u8]) -> Vec<Event> {
        let mut d = Detector::new();
        d.feed(bytes)
    }

    #[test]
    fn detects_alt_screen_modes() {
        for mode in [47, 1047, 1049] {
            assert_eq!(
                ev(format!("\x1b[?{mode}h").as_bytes()),
                vec![Event::AltScreenEnter],
                "{mode}"
            );
            assert_eq!(
                ev(format!("\x1b[?{mode}l").as_bytes()),
                vec![Event::AltScreenExit],
                "{mode}"
            );
        }
    }

    #[test]
    fn ignores_unrelated_private_modes() {
        assert!(ev(b"\x1b[?25h").is_empty(), "cursor show is not alt-screen");
        assert!(ev(b"\x1b[?25l").is_empty(), "cursor hide");
    }

    #[test]
    fn detects_bracketed_paste_mode() {
        assert_eq!(ev(b"\x1b[?2004h"), vec![Event::BracketedPasteEnable]);
        assert_eq!(ev(b"\x1b[?2004l"), vec![Event::BracketedPasteDisable]);
    }

    #[test]
    fn detects_bracketed_paste_inside_combined_mode_set() {
        assert_eq!(ev(b"\x1b[?25;2004h"), vec![Event::BracketedPasteEnable]);
        assert_eq!(ev(b"\x1b[?2004;25l"), vec![Event::BracketedPasteDisable]);
    }

    #[test]
    fn detects_mouse_capture_modes() {
        assert_eq!(ev(b"\x1b[?1000h"), vec![Event::MouseCaptureEnable]);
        assert_eq!(ev(b"\x1b[?1002h"), vec![Event::MouseCaptureEnable]);
        assert_eq!(ev(b"\x1b[?1003h"), vec![Event::MouseCaptureEnable]);
        assert_eq!(ev(b"\x1b[?1006h"), vec![Event::MouseCaptureEnable]);
        assert_eq!(ev(b"\x1b[?1015h"), vec![Event::MouseCaptureEnable]);
        assert_eq!(ev(b"\x1b[?1006l"), vec![Event::MouseCaptureDisable]);
    }

    #[test]
    fn detects_focus_event_mode() {
        assert_eq!(ev(b"\x1b[?1004h"), vec![Event::FocusEventsEnable]);
        assert_eq!(ev(b"\x1b[?1004l"), vec![Event::FocusEventsDisable]);
    }

    #[test]
    fn detects_multiple_interesting_modes_in_one_sequence() {
        assert_eq!(
            ev(b"\x1b[?1049;2004;1006;1004h"),
            vec![
                Event::AltScreenEnter,
                Event::BracketedPasteEnable,
                Event::MouseCaptureEnable,
                Event::FocusEventsEnable
            ]
        );
        assert_eq!(
            ev(b"\x1b[?1049;2004;1006;1004l"),
            vec![
                Event::AltScreenExit,
                Event::BracketedPasteDisable,
                Event::MouseCaptureDisable,
                Event::FocusEventsDisable
            ]
        );
    }

    #[test]
    fn ignores_unrelated_csi() {
        assert!(ev(b"\x1b[31m").is_empty(), "SGR red");
        assert!(ev(b"\x1b[2J").is_empty(), "clear screen");
        assert!(ev(b"\x1b[H").is_empty(), "cursor home");
    }

    #[test]
    fn handles_split_chunks() {
        let mut d = Detector::new();
        let mut all = vec![];
        all.extend(d.feed(b"\x1b"));
        all.extend(d.feed(b"["));
        all.extend(d.feed(b"?"));
        all.extend(d.feed(b"10"));
        all.extend(d.feed(b"49"));
        all.extend(d.feed(b"h"));
        assert_eq!(all, vec![Event::AltScreenEnter]);
    }

    #[test]
    fn reports_pending_incomplete_sequence_len() {
        let mut d = Detector::new();
        assert!(d.feed_with_offsets(b"abc\x1b[?10").is_empty());
        assert_eq!(d.pending_len(8), 5);

        let events = d.feed_with_offsets(b"49hxyz");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, Event::AltScreenEnter);
        assert_eq!(d.pending_len(6), 0);
    }

    #[test]
    fn detects_in_combined_mode_set() {
        // vim sometimes flips multiple modes in one CSI: `?1049;25h`.
        assert_eq!(ev(b"\x1b[?1049;25h"), vec![Event::AltScreenEnter]);
        assert_eq!(ev(b"\x1b[?25;1049l"), vec![Event::AltScreenExit]);
    }

    #[test]
    fn handles_real_world_vim_sequence() {
        // Approximate vim-like opening burst: clear screen + alt screen on +
        // hide cursor + a bit of SGR. Only the alt-screen flip should fire.
        let bytes = b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[1;1H\x1b[31m";
        assert_eq!(ev(bytes), vec![Event::AltScreenEnter]);
    }

    #[test]
    fn reports_offsets_for_same_chunk_events() {
        let mut d = Detector::new();
        let bytes = b"before\x1b[?1049hinside\x1b[?1049lafter";
        let events = d.feed_with_offsets(bytes);
        assert_eq!(
            events,
            vec![
                LocatedEvent {
                    kind: Event::AltScreenEnter,
                    start: 6,
                    end: 14,
                },
                LocatedEvent {
                    kind: Event::AltScreenExit,
                    start: 20,
                    end: 28,
                },
            ]
        );
    }

    #[test]
    fn malformed_sequences_do_not_change_modes() {
        assert!(ev(b"\x1b[?").is_empty());
        assert!(ev(b"\x1b[?;;;;;").is_empty());
        assert!(ev(b"\x1b[?abc").is_empty());
        assert!(ev(&[0xFF; 1024]).is_empty());
        assert_eq!(ev(b"\x1b\x1b\x1b[?1049h"), vec![Event::AltScreenEnter]);
    }

    #[test]
    fn esc_resyncs_in_csi_private() {
        // A bare ESC mid-CSI should reset to AfterEsc and let the next
        // sequence be detected.
        let bytes = b"\x1b[?123\x1b[?1049h";
        assert_eq!(ev(bytes), vec![Event::AltScreenEnter]);
    }
}
