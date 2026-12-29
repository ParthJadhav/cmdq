//! Following what the user types at the shell prompt, to tell when Enter
//! starts a command.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::shell_syntax::{
    first_meaningful_submitted_paste_line, is_certain_syntax_error,
    is_likely_complete_shell_command, line_may_start_shell_continuation,
};
use crate::text_edit;

/// A guess at the line the user is typing at the shell prompt, rebuilt from
/// the keys cmdq forwards. It decides whether Enter plausibly started a
/// command before the shell's preexec marker arrives, so typing right after
/// Enter can be queued. Keys outside the readline subset it models make it
/// unreliable until the next prompt. Queued commands are only written while
/// the guess is also `verified` and no submitted line is `unanswered`.
#[derive(Debug)]
pub(super) struct PromptMirror {
    line: String,
    cursor: usize,
    reliable: bool,
    /// The shell's line may hold text the mirror cannot see, such as a recalled
    /// or completed command. Unlike `reliable`, Ctrl-U and Enter leave this
    /// set: Ctrl-U erases only what is before the cursor.
    maybe_unseen_text: bool,
    /// Every key since the prompt edits the line the same way in all shells,
    /// so an empty `line` proves the shell's line is empty. Stricter than
    /// `!maybe_unseen_text`, which only decides who gets Ctrl-X: a wrong guess
    /// here would run a queued command as part of the user's own text.
    verified: bool,
    /// The shell has not reported a command or prompt since a line was
    /// submitted. It may want more, as after `echo hi; if true`, and it does
    /// not say so.
    unanswered: bool,
    /// The only `unanswered` line is a syntax error, so it opened nothing.
    rejected: bool,
    /// Submitted blank or comment lines the shell has yet to answer with a
    /// prompt. Input sent after them is already on that prompt's line.
    prompts_due: usize,
    /// Ctrl-V or a lone Escape can change what the next key does, even Ctrl-C.
    quoting: bool,
    /// The user submitted an incomplete construct (`if true`, `cat <<EOF`,
    /// `echo one |`). The shell is showing a continuation prompt, so the next
    /// Enter does not start a command.
    continuation: bool,
}

impl Default for PromptMirror {
    fn default() -> Self {
        Self {
            line: String::new(),
            cursor: 0,
            reliable: true,
            maybe_unseen_text: false,
            verified: true,
            unanswered: false,
            rejected: false,
            prompts_due: 0,
            quoting: false,
            continuation: false,
        }
    }
}

impl PromptMirror {
    /// The shell started or finished running a command.
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    /// The shell drew a fresh prompt.
    pub(super) fn new_prompt(&mut self) {
        match self.prompts_due.checked_sub(1) {
            Some(left) => self.prompts_due = left,
            None => self.reset(),
        }
    }

    /// Whether the shell's line is known to be empty.
    pub(super) fn is_empty(&self) -> bool {
        self.line.is_empty() && !self.maybe_unseen_text
    }

    /// Whether the line holds, or may hold, text the user has not finished.
    fn is_occupied(&self) -> bool {
        !self.verified || !self.line.is_empty() || self.continuation
    }

    /// Whether a queued command can be written without joining other text.
    pub(super) fn ready_for_dispatch(&self) -> bool {
        !self.is_occupied() && !self.unanswered
    }

    /// Whether the shell is only about to report a syntax error.
    pub(super) fn awaits_rejection(&self) -> bool {
        !self.is_occupied() && self.rejected
    }

    pub(super) fn cancel_continuation(&mut self) {
        self.continuation = false;
    }

    /// A held-back Escape was sent. It can turn the next key into a different
    /// command, so the shell's line is no longer certain.
    pub(super) fn on_held_escape(&mut self) {
        self.verified = false;
        self.quoting = true;
    }

    /// Whether forwarding this key at the prompt should count as the shell
    /// starting a command.
    pub(super) fn starts_command(&self, key: &KeyEvent, submitted: Option<&str>) -> bool {
        key.code == KeyCode::Enter
            && !self.continuation
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && submitted.is_some_and(is_likely_complete_shell_command)
    }

    /// Apply a key forwarded to the shell prompt. Returns the submitted line
    /// when the key is Enter and the mirror is still reliable.
    pub(super) fn on_key(&mut self, key: &KeyEvent) -> Option<String> {
        type Edit = fn(&mut String, &mut usize);
        let word_left: Edit =
            |line, cursor| *cursor = text_edit::previous_word_start(line, *cursor);
        let word_right: Edit = |line, cursor| *cursor = text_edit::next_word_end(line, *cursor);
        let left: Edit = |line, cursor| *cursor = text_edit::prev_boundary(line, *cursor);
        let right: Edit = |line, cursor| *cursor = text_edit::next_boundary(line, *cursor);
        let home: Edit = |_, cursor| *cursor = 0;
        let end: Edit = |line, cursor| *cursor = line.len();
        let delete: Edit = |line, cursor| text_edit::delete_at_cursor(line, *cursor);

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let quoted = std::mem::take(&mut self.quoting);
        self.verified &= self.edits_alike_in_all_shells(key);
        let edit: Edit = match key.code {
            KeyCode::Char(c) if !ctrl && !alt => {
                if self.reliable {
                    text_edit::insert_char(&mut self.line, &mut self.cursor, c);
                }
                return None;
            }
            KeyCode::Backspace => text_edit::backspace,
            KeyCode::Delete => delete,
            KeyCode::Left if alt => word_left,
            KeyCode::Right if alt => word_right,
            KeyCode::Left => left,
            KeyCode::Right => right,
            KeyCode::Home => home,
            KeyCode::End => end,
            KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
                'a' => home,
                'e' => end,
                'b' => left,
                'f' => right,
                'h' => text_edit::backspace,
                'd' => delete,
                'k' => |line, cursor| line.truncate(*cursor),
                // Typically clears a recalled history line, whose cursor sits
                // at the end, so the line is known to be empty afterwards.
                'u' if !self.reliable => {
                    self.line.clear();
                    self.cursor = 0;
                    self.reliable = true;
                    return None;
                }
                'u' => text_edit::kill_to_start,
                'w' => text_edit::delete_previous_word,
                'l' => return None,
                'c' => {
                    *self = Self {
                        verified: !quoted && !alt,
                        ..Self::default()
                    };
                    return None;
                }
                _ => {
                    self.quoting = c.eq_ignore_ascii_case(&'v');
                    self.invalidate();
                    return None;
                }
            },
            KeyCode::Char('b' | 'B') if alt => word_left,
            KeyCode::Char('f' | 'F') if alt => word_right,
            KeyCode::Enter => {
                let submitted = self.reliable.then(|| self.line.clone());
                let blank = submitted.as_deref().is_some_and(|l| l.trim().is_empty());
                self.submit(blank.into(), submitted.as_deref().filter(|_| !blank));
                return submitted;
            }
            _ => {
                self.invalidate();
                return None;
            }
        };
        if self.reliable {
            edit(&mut self.line, &mut self.cursor);
        }
        None
    }

    fn edits_alike_in_all_shells(&self, key: &KeyEvent) -> bool {
        // Past the end of the text, zsh and fish can accept a suggestion.
        let at_end = !self.line.is_empty() && self.cursor == self.line.len();
        let plain = key.modifiers.is_empty();
        match key.code {
            KeyCode::Char(c) if key.modifiers == KeyModifiers::CONTROL => {
                match c.to_ascii_lowercase() {
                    'a' | 'b' | 'c' | 'd' | 'h' | 'k' | 'l' | 'u' => true,
                    'e' | 'f' => !at_end,
                    // Shells disagree on which punctuation ends a word.
                    'w' => self
                        .line
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b' '),
                    _ => false,
                }
            }
            KeyCode::Char(_) => (key.modifiers - KeyModifiers::SHIFT).is_empty(),
            KeyCode::Right | KeyCode::End => plain && !at_end,
            KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::Left
            | KeyCode::Home
            | KeyCode::Enter => plain,
            _ => false,
        }
    }

    /// Apply a paste forwarded to the shell prompt. Returns the first line the
    /// paste submits, if any.
    pub(super) fn on_paste(&mut self, text: &str, bracketed: bool) -> Option<String> {
        self.quoting = false;
        if !self.reliable {
            return None;
        }
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        if !normalized.contains('\n') {
            text_edit::insert_str(&mut self.line, &mut self.cursor, &normalized);
            return None;
        }
        // Readline's bracketed-paste mode inserts line breaks into the edit
        // buffer without submitting it. Multiline buffers are outside this
        // model, so wait for the shell's own marker instead.
        if bracketed {
            self.invalidate();
            return None;
        }
        let (noop_lines, submitted) =
            first_meaningful_submitted_paste_line(&normalized, &self.line, self.cursor);
        self.submit(noop_lines, submitted.as_deref());
        // Lines after the first submitted one are not checked.
        self.rejected &= normalized.find('\n') == Some(normalized.len() - 1);
        // Blank or comment lines can precede text that is still unsubmitted.
        if submitted.is_none()
            && let Some((_, tail)) = normalized.rsplit_once('\n')
        {
            text_edit::insert_str(&mut self.line, &mut self.cursor, tail);
        }
        submitted
    }

    /// `noop_lines` only lead to another prompt. `submitted` comes after them.
    fn submit(&mut self, noop_lines: usize, submitted: Option<&str>) {
        self.cursor = 0;
        self.line.clear();
        self.reliable = true;
        if self.ready_for_dispatch() {
            self.prompts_due += noop_lines;
        }
        if let Some(line) = submitted {
            self.rejected = self.ready_for_dispatch() && is_certain_syntax_error(line);
            self.unanswered = true;
            self.continuation |= line_may_start_shell_continuation(line);
        }
    }

    /// The shell got input the mirror does not follow.
    pub(super) fn invalidate(&mut self) {
        self.line.clear();
        self.cursor = 0;
        self.reliable = false;
        self.maybe_unseen_text = true;
        self.verified = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> Vec<KeyEvent> {
        text.chars()
            .map(|c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
            .collect()
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Vec<KeyEvent> {
        vec![KeyEvent::new(code, modifiers)]
    }

    fn submitted(keys: Vec<Vec<KeyEvent>>) -> Option<String> {
        let mut mirror = PromptMirror::default();
        for key in keys.concat() {
            assert_eq!(mirror.on_key(&key), None, "{key:?} submitted early");
        }
        mirror.on_key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
    }

    #[test]
    fn follows_midline_readline_edits() {
        let left = key(KeyCode::Left, KeyModifiers::NONE);
        let line = submitted(vec![
            typed("echo wrld"),
            left.clone(),
            left.clone(),
            left,
            typed("o"),
        ]);
        assert_eq!(line.as_deref(), Some("echo world"));
    }

    #[test]
    fn follows_ctrl_w_word_kill() {
        let line = submitted(vec![
            typed("sleep 5"),
            key(KeyCode::Char('w'), KeyModifiers::CONTROL),
            typed("10"),
        ]);
        assert_eq!(line.as_deref(), Some("sleep 10"));
    }

    #[test]
    fn follows_alt_word_movement() {
        let line = submitted(vec![
            typed("echo one three"),
            key(KeyCode::Char('b'), KeyModifiers::ALT),
            typed("two "),
            key(KeyCode::Char('f'), KeyModifiers::ALT),
            typed("!"),
        ]);
        assert_eq!(line.as_deref(), Some("echo one two three!"));

        let line = submitted(vec![
            typed("echo alph beta"),
            key(KeyCode::Left, KeyModifiers::ALT),
            key(KeyCode::Left, KeyModifiers::NONE),
            typed("a"),
            key(KeyCode::Right, KeyModifiers::ALT),
            typed("!"),
        ]);
        assert_eq!(line.as_deref(), Some("echo alpha beta!"));
    }

    #[test]
    fn unmodelled_keys_make_the_line_unknown_until_cleared() {
        let up = key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(submitted(vec![typed("echo stale"), up.clone()]), None);
        let line = submitted(vec![
            up,
            key(KeyCode::Char('u'), KeyModifiers::CONTROL),
            typed("ls"),
        ]);
        assert_eq!(line.as_deref(), Some("ls"));
    }

    #[test]
    fn incomplete_lines_hold_off_command_start_until_next_prompt() {
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let mut mirror = PromptMirror::default();
        for key in typed("if true") {
            mirror.on_key(&key);
        }
        let line = mirror.on_key(&enter);
        assert!(!mirror.starts_command(&enter, line.as_deref()));
        for key in typed("then echo hi; fi") {
            mirror.on_key(&key);
        }
        let line = mirror.on_key(&enter);
        assert!(!mirror.starts_command(&enter, line.as_deref()));

        mirror.new_prompt();
        for key in typed("echo hi") {
            mirror.on_key(&key);
        }
        let line = mirror.on_key(&enter);
        assert!(mirror.starts_command(&enter, line.as_deref()));
    }
}
