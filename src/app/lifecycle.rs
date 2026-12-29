//! The shell's command lifecycle as reported by OSC 133 markers, and running
//! the next queued command when one ends.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::queue_sync::{
    current_shell_cwd, dispatch_cwd_warning_for_item, resume_cwd_warning_for_current_shell,
    save_queue_if_dirty,
};
use super::screen::Screen;
use super::status::truncate_for_status;
use super::{AppState, ChildModes, ShellState};
use crate::osc133;
use crate::queue;
use crate::shell_integration::{ShellKind, encode_queued_command};

/// Ctrl-C means the user changed their mind, so a command ending within this
/// window of a forwarded `0x03` (or with exit code 130) pauses the queue.
const SIGINT_AUTO_PAUSE_WINDOW: Duration = Duration::from_secs(3);
const SIGINT_EXIT_CODE: i32 = 130;

/// How long after a command starts its terminal mode is trusted: shells keep
/// their line editor's raw mode for a moment while handing over the tty.
const TTY_CHECK_SETTLE_DELAY: Duration = Duration::from_millis(100);

/// Bytes for the shell. Queued commands go through
/// [`ShellInput::send_command`], which first gives the panel's rows back: the
/// shell must read a command at the size it runs at, not have readline
/// redraw it mid-read.
pub(super) struct ShellInput<'a> {
    writer: &'a mut dyn Write,
    screen: Option<&'a mut Screen>,
}

impl<'a> ShellInput<'a> {
    pub(super) fn new(writer: &'a mut dyn Write, screen: &'a mut Screen) -> Self {
        Self {
            writer,
            screen: Some(screen),
        }
    }

    /// Without a terminal: unit tests drive the app state directly.
    #[cfg(test)]
    pub(super) fn detached(writer: &'a mut dyn Write) -> Self {
        Self {
            writer,
            screen: None,
        }
    }

    /// Forward input typed for the shell or the running program. A closed
    /// PTY shows up as the child exiting, so write errors are not reported.
    pub(super) fn send(&mut self, bytes: &[u8]) {
        let _ = self.writer.write_all(bytes);
        let _ = self.writer.flush();
    }

    fn send_command(&mut self, command: &str, shell: ShellKind) -> io::Result<()> {
        let encoded = encode_queued_command(command, shell)?;
        if let Some(screen) = self.screen.as_deref_mut() {
            screen.hide_panel().map_err(io::Error::other)?;
        }
        self.writer.write_all(encoded.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()
    }
}

pub(super) fn handle_osc_event(
    event: osc133::Event,
    state: &mut AppState,
    screen: &mut Screen,
    shell: &mut dyn Write,
) -> Result<()> {
    if !state.queue_supported {
        return Ok(());
    }
    let bash_prompt_ready = state.wait_for_bash_prompt && matches!(event, osc133::Event::PromptEnd);
    if (bash_prompt_ready || event == osc133::Event::PromptStart)
        && std::mem::take(&mut state.unconfirmed_bash_start)
    {
        // Bash still draws its prompt, so no submitted line is running.
        state.shell_state = ShellState::AtPrompt;
        state.command_started_at = None;
        state.command_tty_check_after = None;
    }
    let event = if bash_prompt_ready {
        let Some(exit_code) = state.pending_bash_exit.take() else {
            // Resize redraws can repeat B; only a preceding D may dispatch.
            return Ok(());
        };
        osc133::Event::CommandEnd { exit_code }
    } else {
        event
    };
    if event == osc133::Event::PromptStart && !std::mem::take(&mut state.prompt_follows_command_end)
    {
        // The shell read a line but ran nothing, as for a syntax error, so
        // the queue no longer directly follows a command with a known result.
        state.queue_predecessor_exit = None;
    }
    match event {
        // Bash's D already reset the mirror. Input forwarded while the
        // prompt is being drawn belongs to this new line. Ctrl-C in a prompt
        // hook makes Bash draw the prompt again, still for the same D.
        osc133::Event::PromptStart
            if state.pending_bash_exit.is_some() && !state.bash_prompt_started =>
        {
            state.bash_prompt_started = true;
        }
        osc133::Event::PromptStart | osc133::Event::PromptEnd => {
            // A prompt tool can replace PS1 and drop B. The next prompt then
            // ends the wait for it.
            state.pending_bash_exit = std::mem::take(&mut state.bash_line_pending).then_some(None);
            state.shell_state = ShellState::AtPrompt;
            // Enter only assumed that a command started. Zsh reports no start
            // or end for a line it rejects, just the next prompt.
            state.command_started_at = None;
            state.command_tty_check_after = None;
            state.prompt.new_prompt();
        }
        osc133::Event::CommandStart => {
            // Keep the short settling delay set by `mark_command_started`.
            // Some shells (fish 4.x) fire their preexec hook while their line
            // editor still owns the tty in a raw/no-echo mode, then restore a
            // cooked mode a moment later when they exec the command. Checking
            // the tty discipline immediately would misread that transient raw
            // mode as the child requesting direct input and route the next
            // queued keystrokes to the shell instead of the panel.
            let unconfirmed =
                state.pending_bash_exit.is_some() && state.shell_state == ShellState::AtPrompt;
            let prompt = std::mem::take(&mut state.prompt);
            mark_command_started(state);
            if unconfirmed {
                // B may yet show that this was a hook. Keep the typed text.
                state.prompt = prompt;
                state.unconfirmed_bash_start = true;
            }
        }
        osc133::Event::CommandEnd { exit_code } => {
            // Bash's deferred end is handled after its prompt has started.
            state.prompt_follows_command_end = !bash_prompt_ready;
            if !bash_prompt_ready {
                let child = command_ended(state, exit_code);
                screen.end_child_modes(
                    child.alt_screen,
                    child.mouse_capture,
                    child.focus_events,
                )?;
                if state.wait_for_bash_prompt {
                    state.pending_bash_exit = Some(exit_code);
                    state.bash_prompt_started = false;
                    state.bash_line_pending = false;
                    return Ok(());
                }
            }
            let dispatched =
                handle_command_end(state, exit_code, &mut ShellInput::new(shell, screen));
            if bash_prompt_ready {
                // Reassert even if the layout is unchanged: readline's
                // get/set-winsize pair can overwrite an earlier resize. B
                // follows that pair.
                screen.resize_pty();
                state.bash_line_pending = !dispatched && state.command_started_at.is_some();
            }
            if !dispatched
                && state.shell_state == ShellState::AtPrompt
                && !state.queue.paused
                && !state.force_queue
                && state.editor.editing_index.is_none()
                && !state.editor.buffer.is_empty()
            {
                state.set_status("draft kept — Enter runs it now, Esc discards it");
            }
        }
        osc133::Event::CurrentDir(path) => {
            state.shell_cwd = Some(path);
        }
    }
    Ok(())
}

pub(super) fn update_child_input_detection(state: &mut AppState, bytes: &[u8]) {
    // The tail only matters while a command runs; it is cleared on every
    // command start, so prompt-time output never needs to be scanned.
    if !matches!(state.shell_state, ShellState::Running) {
        return;
    }
    let saw_line_break = bytes.iter().any(|b| matches!(b, b'\r' | b'\n'));
    state.running_output_tail.feed(bytes);
    let looks_like_prompt = state.running_output_tail.looks_like_input_prompt();
    if state.child_input_active && saw_line_break && !looks_like_prompt {
        state.child_input_active = false;
    }
    if looks_like_prompt && !state.force_queue && !state.effective_passthrough() {
        state.child_input_active = true;
    }
}

/// Recompute whether the running program owns the whole terminal, and give
/// it the panel rows when that changes. `status` announces the change.
pub(super) fn refresh_auto_passthrough_for_child_modes(
    state: &mut AppState,
    screen: &mut Screen,
    status: Option<&'static str>,
) -> Result<()> {
    let was_passthrough = state.auto_passthrough;
    state.auto_passthrough = !state.queue_supported
        || state.child.alt_screen
        || state.child.mouse_capture
        || state.child.tty_input;
    screen.record_alt_screen(state.child.alt_screen);
    if was_passthrough == state.auto_passthrough {
        return Ok(());
    }
    if state.auto_passthrough {
        state.show_help = false;
    }
    if let Some(status) = status {
        state.set_status_as(crate::panel::StatusKind::Routine, status);
    }
    state.apply_desired_layout(screen)
}

pub(super) fn mark_command_started(state: &mut AppState) {
    state.shell_state = ShellState::Running;
    state.queue_predecessor_exit = None;
    let now = Instant::now();
    state.command_started_at = Some(now);
    state.command_tty_check_after = Some(now + TTY_CHECK_SETTLE_DELAY);
    reset_command_tracking(state);
}

/// Back at the prompt. Returns the modes the finished program left on, for
/// the terminal to turn off.
pub(super) fn command_ended(state: &mut AppState, exit_code: Option<i32>) -> ChildModes {
    let child = state.child;
    state.shell_state = ShellState::AtPrompt;
    state.command_started_at = None;
    state.last_exit_code = exit_code;
    reset_command_tracking(state);
    child
}

/// Forget what was learned about the previous command line and program.
fn reset_command_tracking(state: &mut AppState) {
    state.unconfirmed_bash_start = false;
    state.prompt.reset();
    state.running_output_tail.clear();
    state.child_input_active = false;
    state.reset_child_modes();
}

/// Ctrl-C was sent. If Bash still draws its prompt, it starts over without a
/// new D, and the terminal discards any line that was submitted meanwhile.
pub(super) fn note_interrupt(state: &mut AppState) {
    state.last_sigint_at = Some(Instant::now());
    if state.pending_bash_exit.is_some() {
        state.bash_prompt_started = false;
        state.unconfirmed_bash_start = state.shell_state == ShellState::Running;
    }
}

/// Run the next queued command, unless the one that just ended was
/// interrupted (pause instead) or an item is being edited.
pub(super) fn handle_command_end(
    state: &mut AppState,
    exit_code: Option<i32>,
    shell: &mut ShellInput<'_>,
) -> bool {
    let recent_sigint = state
        .last_sigint_at
        .is_some_and(|t| t.elapsed() <= SIGINT_AUTO_PAUSE_WINDOW);
    // Clearing the idle line must leave F2 pointing back to the queue.
    if !std::mem::take(&mut state.interrupted_prompt) || !recent_sigint {
        state.manual_passthrough = false;
    }
    state.last_sigint_at = None;
    // If nothing was waiting for this command, a queue built or restored
    // later must not treat it as its predecessor.
    let was_awaited = !state.queue.is_empty() || state.draft_pending();
    state.queue_predecessor_exit = exit_code.filter(|_| was_awaited);

    if (recent_sigint || exit_code == Some(SIGINT_EXIT_CODE)) && !state.queue.is_empty() {
        state.queue.paused = true;
        state.queue_dirty = true;
        state.activity = Some("Paused after interruption — Ctrl-X resumes the queue".into());
        state.set_status("Ctrl-C detected — queue paused. Ctrl-X to resume, Ctrl-K to clear.");
        return false;
    }
    if state.queue.paused || state.queue.is_empty() {
        return false;
    }
    if state.editor.editing_index.is_some() {
        state.queue.paused = true;
        state.queue_dirty = true;
        state.activity =
            Some("Queue paused while editing — save or cancel, then Ctrl-X resumes".into());
        state.set_status("queue paused while editing — Enter save, Esc cancel, Ctrl-X resume");
        return false;
    }
    dispatch_next_eligible(state, exit_code, shell)
}

/// Writing into an occupied line would append the command to the user's input.
pub(super) fn pause_if_prompt_occupied(state: &mut AppState, prev_exit: Option<i32>) -> bool {
    if state.shell_state != ShellState::AtPrompt || state.prompt.ready_for_dispatch() {
        return false;
    }
    // Fish keeps a rejected line for editing. The others return to an empty
    // prompt, and if every command would be skipped, nothing is written.
    let mut items = state.queue.items().iter();
    if state.prompt.awaits_rejection()
        && state.shell_kind != ShellKind::Fish
        && items.all(|item| item.skipped_after(prev_exit))
    {
        return false;
    }
    if !state.queue.paused || state.restored_queue_paused_locally {
        state.restored_queue_paused_locally = false;
        state.queue.paused = true;
        state.queue_dirty = true;
    }
    state.set_status("Can't run: shell line is unfinished · finish it or Ctrl-C to clear");
    save_queue_if_dirty(state);
    true
}

/// Send the next runnable queued command to the shell and mark it running.
/// Chained items whose predecessor failed are skipped into the recovery
/// batch. The claim goes through the queue file, so only one session runs
/// each item. Returns whether a command was sent.
pub(super) fn dispatch_next_eligible(
    state: &mut AppState,
    prev_exit: Option<i32>,
    shell: &mut ShellInput<'_>,
) -> bool {
    if state.pending_bash_exit.is_some() || pause_if_prompt_occupied(state, prev_exit) {
        return false;
    }
    if state.queue_dirty {
        save_queue_if_dirty(state);
        if state.queue_dirty || state.queue.paused {
            return false;
        }
    }

    let skipped = skip_failed_chain(state, prev_exit);
    // A line submitted before Bash finished its prompt runs first. The queue
    // continues when that command ends, or at the next prompt.
    let submitted = state.command_started_at.is_some();
    let Some(item) = state.queue.front().filter(|_| !submitted).cloned() else {
        if skipped {
            state.queue_dirty = true;
            state.forget_resume_cwd_warning_if_empty();
            state.set_status("skipped chained item: previous command did not succeed");
            save_queue_if_dirty(state);
        }
        return false;
    };

    let queue_path = state.queue_path.clone();
    let current_cwd = current_shell_cwd(state).cloned();
    let claim = state.queue.claim_next_eligible_if_current(
        &queue_path,
        item.id,
        prev_exit,
        current_cwd.as_deref(),
        &mut state.queue_known_items,
        &mut state.queue_known_paused,
    );
    match claim {
        Ok(queue::QueueClaim::Claimed(item)) => {
            if let Err(e) = shell.send_command(&item.command, state.shell_kind) {
                let rollback = state.queue.restore_claimed_front(
                    &queue_path,
                    item,
                    &mut state.queue_known_items,
                    &mut state.queue_known_paused,
                );
                state.queue_dirty = rollback.is_err();
                state.set_status(format!(
                    "dispatch failed; queue paused: {}",
                    truncate_for_status(&e.to_string())
                ));
                return false;
            }
            state.queue_dirty = false;
            state.forget_resume_cwd_warning_if_empty();
            state.set_status_as(
                crate::panel::StatusKind::Routine,
                format!("dispatched: {}", truncate_for_status(&item.command)),
            );
            mark_command_started(state);
            true
        }
        Ok(queue::QueueClaim::BlockedByCwd(item)) => {
            state.queue_dirty = false;
            state.resume_cwd_warning = resume_cwd_warning_for_current_shell(state);
            state.resume_cwd_confirmation_started_at = Some(Instant::now());
            if let Some(current) = current_shell_cwd(state)
                && let Some(warning) = dispatch_cwd_warning_for_item(&state.queue, &item, current)
            {
                state.set_status(warning);
            }
            false
        }
        Ok(queue::QueueClaim::Stale) => {
            state.queue_dirty = false;
            state.set_status("queue changed in another session");
            false
        }
        Err(e) => {
            state.queue.paused = true;
            state.queue_dirty = true;
            state.set_status(format!("queue dispatch sync failed: {e}"));
            false
        }
    }
}

/// Move leading chained items that may not run after `prev_exit` into a
/// fresh recovery batch. Returns whether any were skipped.
fn skip_failed_chain(state: &mut AppState, prev_exit: Option<i32>) -> bool {
    let mut skipped = false;
    while let Some(item) = state.queue.front().cloned() {
        if !item.skipped_after(prev_exit) {
            break;
        }
        let _ = state.queue.remove(item.id);
        if !skipped {
            state.recovery.clear();
        }
        state.recovery.push((state.recovery.len(), item));
        state.activity = Some(format!(
            "{} skipped — previous command did not succeed",
            state.recovery.len()
        ));
        skipped = true;
    }
    skipped
}
