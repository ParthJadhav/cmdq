use std::io;
use std::path::Path;
use std::sync::Mutex;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::keys::ESC_DOUBLE_TAP_WINDOW;
use super::lifecycle::handle_osc_event;
use super::lifecycle::mark_command_started;
use super::lifecycle::update_child_input_detection;
use super::queue_actions::{clear_queue, restore_removed_commands};
use super::queue_sync::{QUEUE_SYNC_INTERVAL, RestoredQueue, sync_queue_from_disk_if_due};
use super::shell_syntax::is_likely_complete_shell_command;
use super::status::{RESUME_CWD_CONFIRM_WINDOW, STATUS_TTL, truncate_for_status};
use super::*;
use crate::osc133;

const ETX: u8 = 0x03;
const FS: u8 = 0x1c;

/// Capture-into-Vec writer for unit tests of dispatch logic.
pub struct VecWriter(pub Arc<Mutex<Vec<u8>>>);
impl Write for VecWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FailingWriter;
impl Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "child closed"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type Shell = Box<dyn Write + Send>;

fn panel_delay() -> Duration {
    Duration::from_millis(Config::default().panel.delay_ms)
}

fn handle_key(key: KeyEvent, state: &mut AppState, shell: &mut Shell) -> KeyOutcome {
    keys::handle_key(key, state, &mut ShellInput::detached(shell.as_mut()), None)
}

fn handle_paste(text: String, state: &mut AppState, shell: &mut Shell) {
    keys::handle_paste(text, state, &mut ShellInput::detached(shell.as_mut()));
}

fn handle_command_end(state: &mut AppState, exit_code: Option<i32>, shell: &mut Shell) -> bool {
    lifecycle::handle_command_end(state, exit_code, &mut ShellInput::detached(shell.as_mut()))
}

fn dispatch_next_eligible(state: &mut AppState, prev_exit: Option<i32>, shell: &mut Shell) -> bool {
    lifecycle::dispatch_next_eligible(state, prev_exit, &mut ShellInput::detached(shell.as_mut()))
}

fn toggle_queue_pause(state: &mut AppState, shell: &mut Shell) {
    queue_actions::toggle_queue_pause(state, &mut ShellInput::detached(shell.as_mut()));
}

fn test_queue_path() -> PathBuf {
    static DIR: std::sync::LazyLock<tempfile::TempDir> =
        std::sync::LazyLock::new(|| tempfile::tempdir().unwrap());
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    DIR.path().join(n.to_string()).join("queue.json")
}

fn make_state() -> AppState {
    AppState {
        config: Config::default(),
        shell_kind: crate::shell_integration::ShellKind::Bash,
        queue_supported: true,
        wait_for_bash_prompt: false,
        pending_bash_exit: None,
        queue: Queue::new(),
        editor: LineEditor::new(),
        shell_state: ShellState::Running,
        manual_passthrough: false,
        auto_passthrough: false,
        child: ChildModes::default(),
        force_queue: false,
        show_help: false,
        terminal_allows_panel: true,
        last_sigint_at: None,
        command_started_at: None,
        command_tty_check_after: None,
        prompt: PromptMirror::default(),
        running_output_tail: OutputTail::default(),
        child_input_active: false,
        pending_quit_at: None,
        pending_clear_at: None,
        last_exit_code: None,
        queue_predecessor_exit: None,
        prompt_follows_command_end: false,
        dispatched_from: None,
        line_awaits_start: false,
        output_since_line: false,
        typed_ahead: false,
        prompt_since: None,
        last_esc_at: None,
        activity: None,
        recovery: Vec::new(),
        status: String::new(),
        status_kind: StatusKind::Notice,
        status_set_at: None,
        queue_dirty: false,
        queue_save_error: None,
        queue_path: test_queue_path(),
        queue_known_items: Vec::new(),
        queue_known_paused: false,
        queue_external_change_pending: false,
        restored_queue_paused_locally: false,
        session_cwd: Some(PathBuf::from("/tmp/cmdq-test")),
        shell_cwd: Some(PathBuf::from("/tmp/cmdq-test")),
        resume_cwd_warning: None,
        resume_cwd_confirmation_started_at: None,
    }
}

#[test]
fn mouse_capture_keeps_running_app_in_passthrough() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay());
    assert!(s.panel_should_be_visible());
    assert!(s.editor_owns_input());

    s.child.mouse_capture = true;
    s.auto_passthrough = true;

    assert!(!s.panel_should_be_visible());
    assert!(!s.editor_owns_input());
}

#[test]
fn child_input_prompt_keeps_plain_keys_with_running_child() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay() - Duration::from_millis(50));
    s.running_output_tail.feed(b"name? ");
    s.child_input_active = true;
    assert!(s.panel_should_be_visible());
    assert!(!s.editor_owns_input());

    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    for c in "alice".chars() {
        let _ = handle_key(
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            &mut s,
            &mut w,
        );
    }
    let _ = handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert!(s.editor.buffer.is_empty());
    assert_eq!(&*buf.lock().unwrap(), b"alice\r");
    assert!(!s.child_input_active);
}

#[test]
fn parenthesized_yes_no_prompts_are_child_input() {
    for (output, is_prompt) in [
        ("overwrite b? (y/n [n]) ", true),
        ("Proceed (Y/n) ", true),
        ("copied (3/10) ", false),
    ] {
        let mut s = make_state();
        s.running_output_tail.feed(output.as_bytes());
        assert_eq!(
            s.running_output_tail.looks_like_input_prompt(),
            is_prompt,
            "{output:?}"
        );
    }
}

#[test]
fn any_key_prompt_releases_after_one_key_answer() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay() - Duration::from_millis(50));
    s.running_output_tail.feed(b"Press any key to continue");
    assert!(s.child_input_prompt_active());
    assert!(!s.editor_owns_input());

    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert_eq!(&*buf.lock().unwrap(), b"x");
    assert!(!s.child_input_active);
    assert!(!s.child_input_prompt_active());

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert_eq!(&*buf.lock().unwrap(), b"x");
    assert_eq!(s.editor.buffer, "q");
}

#[test]
fn child_input_prompt_clears_after_fresh_output_line() {
    let mut s = make_state();
    s.child_input_active = true;
    s.running_output_tail.feed(b"continue? ");

    update_child_input_detection(&mut s, b"y\r\ncontinuing\r\n");

    assert!(
        !s.child_input_active,
        "single-key prompts should release key routing once the child prints a fresh non-prompt line"
    );
}

#[test]
fn ctrl_c_interrupts_running_child_even_with_dirty_queue_input() {
    let mut s = make_state();
    s.force_queue = true;
    s.editor.insert_str("echo draft");
    assert!(s.editor_owns_input());

    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert_eq!(&*buf.lock().unwrap(), &[ETX]);
    assert_eq!(s.editor.buffer, "echo draft");
    assert!(s.last_sigint_at.is_some());
}

#[test]
fn ctrl_z_reaches_running_child_even_when_panel_owns_input() {
    let mut s = make_state();
    s.force_queue = true;
    s.editor.insert_str("echo draft");
    assert!(s.editor_owns_input());

    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert_eq!(&*buf.lock().unwrap(), &[0x1a]);
    assert_eq!(s.editor.buffer, "echo draft");
    assert!(s.status.contains("Ctrl-Z"));
}

#[test]
fn sigint_recently_forwarded_pauses_queue_on_command_end() {
    let mut state = make_state();
    state.queue.push("echo a", false);
    state.last_sigint_at = Some(Instant::now());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_command_end(&mut state, Some(130), &mut w);
    assert!(state.queue.paused);
    assert_eq!(state.queue.len(), 1, "queued items kept, just paused");
    assert!(buf.lock().unwrap().is_empty(), "no command dispatched");
    assert!(state.status.contains("Ctrl-C"));
}

#[test]
fn exit_130_pauses_even_without_recent_sigint() {
    let mut state = make_state();
    state.queue.push("echo a", false);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_command_end(&mut state, Some(130), &mut w);
    assert!(state.queue.paused);
    assert!(buf.lock().unwrap().is_empty());
}

#[test]
fn normal_exit_dispatches_next() {
    let mut state = make_state();
    state.queue.push("echo a", false);
    state.queue_dirty = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    assert!(handle_command_end(&mut state, Some(0), &mut w));
    assert!(!state.queue.paused);
    assert!(state.queue.is_empty(), "front item dispatched");
    assert!(matches!(state.shell_state, ShellState::Running));
    assert!(state.command_started_at.is_some());
    let written = buf.lock().unwrap();
    let s = String::from_utf8_lossy(&written);
    assert!(s.contains("echo a"));
}

#[test]
fn concurrent_command_end_only_one_session_claims_item() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");
    let mut base = Queue::new();
    base.push("echo once", false);
    base.save(&queue_path).unwrap();

    let mut first = make_state();
    first.queue_path = queue_path.clone();
    first.queue = Queue::load_or_default(&queue_path);
    first.queue_known_items = first.queue.item_snapshot();
    first.queue_known_paused = first.queue.paused;

    let mut second = make_state();
    second.queue_path = queue_path.clone();
    second.queue = Queue::load_or_default(&queue_path);
    second.queue_known_items = second.queue.item_snapshot();
    second.queue_known_paused = second.queue.paused;

    let first_buf = Arc::new(Mutex::new(Vec::new()));
    let second_buf = Arc::new(Mutex::new(Vec::new()));
    let mut first_writer: Box<dyn Write + Send> = Box::new(VecWriter(first_buf.clone()));
    let mut second_writer: Box<dyn Write + Send> = Box::new(VecWriter(second_buf.clone()));

    assert!(handle_command_end(&mut first, Some(0), &mut first_writer));
    assert!(!handle_command_end(
        &mut second,
        Some(0),
        &mut second_writer
    ));

    assert_eq!(&*first_buf.lock().unwrap(), b"echo once\n");
    assert!(second_buf.lock().unwrap().is_empty());
    assert!(Queue::load_or_default(&queue_path).is_empty());
    assert!(second.status.contains("another session"));
}

#[test]
fn command_end_does_not_dispatch_item_cleared_by_another_session() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");
    let mut base = Queue::new();
    base.push("echo stale", false);
    base.save(&queue_path).unwrap();

    let mut state = make_state();
    state.queue_path = queue_path.clone();
    state.queue = Queue::load_or_default(&queue_path);
    state.queue_known_items = state.queue.item_snapshot();
    state.queue_known_paused = state.queue.paused;

    let mut external = Queue::load_or_default(&queue_path);
    external.clear();
    external.save(&queue_path).unwrap();

    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    assert!(!handle_command_end(&mut state, Some(0), &mut w));

    assert!(buf.lock().unwrap().is_empty());
    assert!(state.queue.is_empty());
    assert!(state.status.contains("another session"));
}

#[test]
fn dispatch_failure_rolls_claim_back_to_disk_paused() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");
    let mut base = Queue::new();
    base.push("echo keep-me", false);
    base.save(&queue_path).unwrap();

    let mut state = make_state();
    state.queue_path = queue_path.clone();
    state.queue = Queue::load_or_default(&queue_path);
    state.queue_known_items = state.queue.item_snapshot();
    state.queue_known_paused = state.queue.paused;
    let mut w: Box<dyn Write + Send> = Box::new(FailingWriter);

    assert!(!handle_command_end(&mut state, Some(0), &mut w));

    let loaded = Queue::load_or_default(&queue_path);
    assert!(loaded.paused);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded.items()[0].command, "echo keep-me");
    assert!(state.status.contains("dispatch failed"));
}

#[test]
fn resume_keeps_dispatch_failure_visible_and_paused() {
    let mut state = make_state();
    state.shell_state = ShellState::AtPrompt;
    state.queue.push("echo keep", false);
    state.queue.paused = true;
    let mut writer: Box<dyn Write + Send> = Box::new(FailingWriter);
    toggle_queue_pause(&mut state, &mut writer);
    assert!(state.queue.paused);
    assert_eq!(state.queue.len(), 1);
    assert!(state.status.contains("dispatch failed"));
}

#[test]
fn claim_io_failure_pauses_without_writing_to_the_shell() {
    let temp = tempfile::tempdir().unwrap();
    let mut state = make_state();
    let path = temp.path().join("queue.json");
    std::fs::create_dir(&path).unwrap();
    state.queue_path = path;
    state.queue.push("echo keep", false);
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let mut writer: Box<dyn Write + Send> = Box::new(VecWriter(bytes.clone()));
    assert!(!dispatch_next_eligible(&mut state, Some(0), &mut writer));
    assert!(state.queue.paused);
    assert!(state.queue_dirty);
    assert_eq!(state.queue.len(), 1);
    assert!(bytes.lock().unwrap().is_empty());
    assert!(state.status.contains("queue dispatch sync failed"));
}

#[test]
fn invalid_command_is_kept_paused_without_partial_input() {
    let mut state = make_state();
    state.shell_state = ShellState::AtPrompt;
    state.queue.push("printf before\0after", false);
    state.queue.paused = true;
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let mut writer: Box<dyn Write + Send> = Box::new(VecWriter(bytes.clone()));
    toggle_queue_pause(&mut state, &mut writer);
    assert!(state.queue.paused);
    assert_eq!(state.queue.len(), 1);
    assert!(bytes.lock().unwrap().is_empty());
    assert!(state.status.contains("NUL bytes"));
}

#[test]
fn command_end_pauses_queue_while_editing() {
    let mut state = make_state();
    state.queue.push("echo old", false);
    state.queue.push("echo next", false);
    state.editor.load_for_edit(0, "echo edited", false);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    assert!(!handle_command_end(&mut state, Some(0), &mut w));

    assert!(state.queue.paused);
    assert!(state.queue_dirty);
    assert_eq!(state.queue.len(), 2);
    assert_eq!(state.queue.items()[0].command, "echo old");
    assert_eq!(state.editor.editing_index, Some(0));
    assert!(buf.lock().unwrap().is_empty());
    assert!(state.status.contains("paused while editing"));
}

#[test]
fn command_end_pauses_before_dispatch_when_shell_cwd_changed() {
    let mut state = make_state();
    state.shell_state = ShellState::AtPrompt;
    state.shell_cwd = Some(PathBuf::from("/tmp/current"));
    state.queue.set_origin_cwd("/tmp/original");
    state.queue.push("echo keep-me", false);
    state.queue_dirty = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    assert!(!handle_command_end(&mut state, Some(0), &mut w));

    assert!(state.queue.paused);
    assert!(Queue::load_or_default(&state.queue_path).paused);
    assert!(state.status.contains("Ctrl-X to run here"));
    assert!(state.resume_cwd_confirmation_started_at.is_some());
    assert!(buf.lock().unwrap().is_empty());

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut state,
        &mut w,
    );
    assert!(!state.queue.paused);
    assert!(state.queue.is_empty());
    assert_eq!(&*buf.lock().unwrap(), b"echo keep-me\n");
}

/// A state whose queue just sent `cd /tmp/next` from `/tmp/start`, with
/// `waiting` (command, origin) items saved behind it.
fn state_after_dispatching_cd(waiting: &[(&str, &str)]) -> (AppState, Shell) {
    let mut s = make_state();
    s.shell_cwd = Some(PathBuf::from("/tmp/start"));
    s.queue.set_origin_cwd("/tmp/start");
    s.queue.push("cd /tmp/next", false);
    for (command, origin) in waiting {
        s.queue
            .push_with_origin(*command, false, Some(PathBuf::from(origin)));
    }
    s.queue_dirty = true;
    let mut w: Shell = Box::new(std::io::sink());
    assert!(handle_command_end(&mut s, Some(0), &mut w));
    (s, w)
}

#[test]
fn queued_cd_moves_only_items_from_its_starting_directory() {
    let (mut s, mut w) = state_after_dispatching_cd(&[
        ("echo moved", "/tmp/start"),
        ("echo foreign", "/tmp/elsewhere"),
    ]);
    // Pausing while the `cd` runs does not stop the items from moving.
    s.queue.paused = true;
    s.queue_dirty = true;
    s.shell_cwd = Some(PathBuf::from("/tmp/next"));
    assert!(!handle_command_end(&mut s, Some(0), &mut w));
    assert!(s.queue.paused);
    let saved = Queue::load_or_default(&s.queue_path);
    assert_eq!(saved.items(), s.queue.items());
    assert_eq!(saved.origin_cwd(), Some(Path::new("/tmp/next")));

    s.queue.paused = false;
    s.queue_dirty = true;
    assert!(dispatch_next_eligible(&mut s, Some(0), &mut w));
    assert!(!handle_command_end(&mut s, Some(0), &mut w));
    assert!(s.queue.paused);
    assert_eq!(s.queue.front().unwrap().command, "echo foreign");
    assert!(s.status.contains("/tmp/elsewhere"), "{}", s.status);
}

#[test]
fn queued_cd_does_not_revive_items_removed_by_another_session() {
    let (mut s, mut w) =
        state_after_dispatching_cd(&[("echo removed", "/tmp/start"), ("echo kept", "/tmp/start")]);
    let mut other = Queue::load_or_default(&s.queue_path);
    let removed = other.front().unwrap().id;
    other.remove(removed);
    other.save(&s.queue_path).unwrap();

    s.shell_cwd = Some(PathBuf::from("/tmp/next"));
    assert!(handle_command_end(&mut s, Some(0), &mut w));
    assert!(s.status.contains("echo kept"), "{}", s.status);
    assert!(s.queue.is_empty());
}

#[test]
fn queued_cd_leaves_an_open_edit_on_its_item() {
    // Another session removes the item before the edited one, or that item.
    for (removed, expected) in [
        (0, vec!["echo edited", "echo last"]),
        (1, vec!["echo first", "echo edited", "echo last"]),
    ] {
        let (mut s, mut w) = state_after_dispatching_cd(&[
            ("echo first", "/tmp/start"),
            ("echo second", "/tmp/start"),
            ("echo last", "/tmp/start"),
        ]);
        s.force_queue = true;
        s.queue.paused = true;
        s.queue_dirty = true;
        save_queue_if_dirty(&mut s);
        s.editor.load_for_edit(1, "echo edited", false);
        let mut other = Queue::load_or_default(&s.queue_path);
        other.remove(other.items()[removed].id);
        other.save(&s.queue_path).unwrap();

        s.shell_cwd = Some(PathBuf::from("/tmp/next"));
        assert!(!handle_command_end(&mut s, Some(0), &mut w));
        save_queue_if_dirty(&mut s);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        handle_key(enter, &mut s, &mut w);
        save_queue_if_dirty(&mut s);

        let saved = Queue::load_or_default(&s.queue_path);
        let mut commands: Vec<_> = saved.items().iter().map(|it| &*it.command).collect();
        commands.sort_by_key(|command| expected.iter().position(|it| it == command));
        assert_eq!(commands, expected);
        for item in saved.items() {
            assert_eq!(item.origin_cwd.as_deref(), Some(Path::new("/tmp/next")));
        }
    }
}

#[test]
fn queued_cd_pauses_when_the_move_cannot_be_saved() {
    let (mut s, mut w) = state_after_dispatching_cd(&[("echo waiting", "/tmp/start")]);
    let saved_path = s.queue_path.clone();
    let blocker = tempfile::NamedTempFile::new().unwrap();
    s.queue_path = blocker.path().join("queue.json");
    s.shell_cwd = Some(PathBuf::from("/tmp/next"));
    assert!(!handle_command_end(&mut s, Some(0), &mut w));
    assert!(s.queue.paused);
    assert!(s.queue_dirty);
    assert_eq!(s.queue.len(), 1);
    assert!(
        s.status.contains("queue sync failed; queue paused"),
        "{}",
        s.status
    );

    // The items did not move, so resuming asks before it runs them.
    s.queue_path = saved_path;
    s.shell_state = ShellState::AtPrompt;
    toggle_queue_pause(&mut s, &mut w);
    assert!(s.queue.paused);
    toggle_queue_pause(&mut s, &mut w);
    assert!(s.queue.is_empty());
}

#[test]
fn cd_after_a_rejected_queued_line_still_pauses() {
    let (mut s, mut w) = state_after_dispatching_cd(&[("echo waiting", "/tmp/start")]);
    let (_, mut screen) = bash_state_and_screen();
    s.shell_kind = ShellKind::Zsh;
    // The prompt that follows the end of the command before the queued one,
    // then the prompt that shows the shell rejected the queued line.
    s.prompt_follows_command_end = true;
    let prompt = osc133::Event::PromptStart;
    handle_osc_event(prompt.clone(), &mut s, &mut screen, &mut w).unwrap();
    assert!(s.dispatched_from.is_some());
    handle_osc_event(prompt, &mut s, &mut screen, &mut w).unwrap();

    s.shell_cwd = Some(PathBuf::from("/tmp/next"));
    assert!(!handle_command_end(&mut s, Some(0), &mut w));
    assert!(s.queue.paused);
    assert!(s.status.contains("Ctrl-X to run here"), "{}", s.status);
}

/// Fish stays in its line editor after a syntax error: no marker follows.
#[test]
fn cd_after_a_queued_line_fish_rejected_silently_still_pauses() {
    // Sent as a command ended, the prompt marker for that end came after it.
    // Sent with Ctrl-X at an idle prompt, no marker came at all.
    for shell_state in [ShellState::AtPrompt, ShellState::Running] {
        for pasted in [false, true] {
            let (mut s, mut w) = state_after_dispatching_cd(&[("echo waiting", "/tmp/start")]);
            s.shell_kind = ShellKind::Fish;
            s.shell_state = shell_state;
            // Fish's raw mode sends keys straight to it, even when cmdq
            // still believes the queued line is running.
            s.auto_passthrough = true;
            if pasted {
                handle_paste("cd /tmp/next\n".into(), &mut s, &mut w);
            } else {
                for code in "cd /tmp/next"
                    .chars()
                    .map(KeyCode::Char)
                    .chain([KeyCode::Enter])
                {
                    handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut s, &mut w);
                }
            }

            s.shell_cwd = Some(PathBuf::from("/tmp/next"));
            assert!(!handle_command_end(&mut s, Some(0), &mut w));
            assert!(s.queue.paused);
            assert_eq!(s.queue.len(), 1);
            assert!(s.status.contains("Ctrl-X to run here"), "{}", s.status);
        }
    }
}

#[test]
fn answering_a_queued_command_does_not_stop_items_from_following_it() {
    let (mut s, mut w) = state_after_dispatching_cd(&[("echo waiting", "/tmp/start")]);
    let (_, mut screen) = bash_state_and_screen();
    handle_osc_event(osc133::Event::CommandStart, &mut s, &mut screen, &mut w).unwrap();
    s.auto_passthrough = true;
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    handle_key(enter, &mut s, &mut w);

    s.shell_cwd = Some(PathBuf::from("/tmp/next"));
    assert!(handle_command_end(&mut s, Some(0), &mut w));
    assert!(s.queue.is_empty());
}

/// Report that the shell ran one command and is now in `cwd`.
fn shell_runs_a_command(s: &mut AppState, screen: &mut Screen, w: &mut Shell, cwd: &str) {
    use osc133::Event;
    for event in [
        Event::CommandStart,
        Event::CurrentDir(PathBuf::from(cwd)),
        Event::CommandEnd { exit_code: Some(0) },
        Event::PromptStart,
    ] {
        handle_osc_event(event, s, screen, w).unwrap();
    }
}

/// An idle shell in /tmp/start with two commands queued from there.
fn state_with_two_waiting_items() -> (AppState, Screen, Shell) {
    let (mut s, screen) = bash_state_and_screen();
    s.shell_kind = ShellKind::Zsh;
    s.wait_for_bash_prompt = false;
    s.shell_state = ShellState::AtPrompt;
    s.shell_cwd = Some(PathBuf::from("/tmp/start"));
    s.queue.set_origin_cwd("/tmp/start");
    s.queue.push("cd /tmp/next", false);
    s.queue.push("echo waiting", false);
    s.queue_dirty = true;
    (s, screen, Box::new(std::io::sink()))
}

#[test]
fn cd_pasted_ahead_of_the_queue_still_pauses() {
    let (mut s, mut screen, mut w) = state_with_two_waiting_items();
    handle_paste("true\ncd /tmp/other\n".into(), &mut s, &mut w);
    shell_runs_a_command(&mut s, &mut screen, &mut w, "/tmp/start");
    assert_eq!(s.queue.len(), 1, "the first item was sent");

    // The shell reads the pasted `cd` before the line the queue sent.
    shell_runs_a_command(&mut s, &mut screen, &mut w, "/tmp/other");
    assert!(s.queue.paused);
    assert_eq!(s.queue.len(), 1);
    assert!(s.status.contains("Ctrl-X to run here"), "{}", s.status);
}

/// Nobody knows whether the program read the line, even if it seemed to ask for
/// one. A shell that has sat at its prompt since then has nothing left to read.
#[test]
fn a_line_typed_into_a_program_counts_as_unread_until_the_shell_is_idle() {
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    for idle in [false, true] {
        let mut s = make_state();
        let mut w: Shell = Box::new(std::io::sink());
        s.shell_cwd = Some(PathBuf::from("/tmp/start"));
        s.queue.set_origin_cwd("/tmp/start");
        s.queue.push("echo first", false);
        s.queue.push("echo waiting", false);
        s.queue.paused = idle;
        s.queue_dirty = true;
        s.running_output_tail.feed(b"Port: ");
        s.child_input_active = true;
        handle_key(enter, &mut s, &mut w);
        lifecycle::command_ended(&mut s, Some(0));
        handle_command_end(&mut s, Some(0), &mut w);
        if idle {
            s.prompt_since = Some(Instant::now() - Duration::from_secs(5));
            toggle_queue_pause(&mut s, &mut w);
        }
        assert_eq!(s.queue.len(), 1, "the first item was sent");

        s.shell_cwd = Some(PathBuf::from("/tmp/next"));
        handle_command_end(&mut s, Some(0), &mut w);
        assert_eq!(s.queue.is_empty(), idle, "{}", s.status);
        assert_eq!(s.queue.paused, !idle, "{}", s.status);
    }
}

#[test]
fn failed_command_skips_foreign_conditional_before_cwd_warning() {
    let mut state = make_state();
    state.shell_cwd = Some(PathBuf::from("/tmp/current"));
    state
        .queue
        .push_with_origin("echo should-skip", true, Some(PathBuf::from("/tmp/other")));
    state.queue.push_with_origin(
        "echo should-run",
        false,
        Some(PathBuf::from("/tmp/current")),
    );
    state.queue_dirty = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    assert!(handle_command_end(&mut state, Some(1), &mut w));

    assert!(!state.queue.paused);
    assert!(state.queue.is_empty());
    assert_eq!(&*buf.lock().unwrap(), b"echo should-run\n");
    assert!(
        !state.status.contains("/tmp/other"),
        "skipped chained item should not trigger cwd warning"
    );
}

#[test]
fn dispatch_failure_keeps_command_and_pauses_queue() {
    let mut state = make_state();
    state.queue.push("echo keep-me", false);
    state.queue_dirty = true;
    let mut w: Box<dyn Write + Send> = Box::new(FailingWriter);

    assert!(!dispatch_next_eligible(&mut state, Some(0), &mut w));

    assert_eq!(state.queue.len(), 1);
    assert_eq!(state.queue.front().unwrap().command, "echo keep-me");
    assert!(state.queue.paused);
    let disk = Queue::load_or_default(&state.queue_path);
    assert!(disk.paused);
    assert_eq!(disk.front().unwrap().command, "echo keep-me");
    assert!(state.status.contains("dispatch failed"));
}

#[test]
fn dispatch_failure_after_conditional_skip_preserves_next_command() {
    let mut state = make_state();
    state.queue.push("echo skipped", true);
    state.queue.push("echo keep-me", false);
    state.queue_dirty = true;
    let mut w: Box<dyn Write + Send> = Box::new(FailingWriter);

    assert!(!dispatch_next_eligible(&mut state, Some(1), &mut w));

    assert_eq!(state.queue.len(), 1);
    assert_eq!(state.queue.front().unwrap().command, "echo keep-me");
    assert!(state.queue.paused);
    let disk = Queue::load_or_default(&state.queue_path);
    assert!(disk.paused);
    assert_eq!(disk.front().unwrap().command, "echo keep-me");
}

#[test]
fn dispatch_persists_removed_item_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");
    let mut state = make_state();
    state.queue.push("echo once", false);
    state.queue.save(&queue_path).unwrap();
    state.queue_known_items = state.queue.item_snapshot();
    state.queue_path = queue_path.clone();
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    assert!(dispatch_next_eligible(&mut state, Some(0), &mut w));

    assert_eq!(&*buf.lock().unwrap(), b"echo once\n");
    assert!(state.queue.is_empty());
    assert!(!state.queue_dirty);
    assert!(Queue::load_or_default(&queue_path).is_empty());
}

#[test]
fn resume_paused_queue_at_prompt_dispatches_immediately() {
    let mut state = make_state();
    state.shell_state = ShellState::AtPrompt;
    state.queue.paused = true;
    state.force_queue = true;
    state.queue.push("echo resumed", false);
    state.queue_dirty = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut state,
        &mut w,
    );

    assert!(!state.queue.paused);
    assert!(state.queue.is_empty());
    assert_eq!(&*buf.lock().unwrap(), b"echo resumed\n");
    assert!(Queue::load_or_default(&state.queue_path).is_empty());
}

#[test]
fn resume_paused_queue_at_prompt_waits_for_edit_to_finish() {
    let mut state = make_state();
    state.shell_state = ShellState::AtPrompt;
    state.queue.paused = true;
    state.force_queue = true;
    state.queue.push("echo old", false);
    state.editor.load_for_edit(0, "echo edited", false);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut state,
        &mut w,
    );

    assert!(state.queue.paused);
    assert_eq!(state.queue.len(), 1);
    assert!(buf.lock().unwrap().is_empty());
    assert!(state.status.contains("finish or cancel"));
}

fn resume_conditional_after_pause(exit: i32, editing: bool) -> (AppState, Vec<u8>) {
    let mut state = make_state();
    state.command_started_at = Some(Instant::now() - panel_delay());
    state.queue.push("echo done", true);
    state.queue_dirty = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut writer: Shell = Box::new(VecWriter(buf.clone()));
    let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    if editing {
        state.editor.load_for_edit(0, "echo done", true);
    } else {
        handle_key(ctrl_x, &mut state, &mut writer);
        assert!(state.queue.paused);
    }

    lifecycle::command_ended(&mut state, Some(exit));
    assert!(!handle_command_end(&mut state, Some(exit), &mut writer));
    assert!(state.queue.paused);
    assert_eq!(state.queue.len(), 1);
    assert!(buf.lock().unwrap().is_empty());
    if editing {
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &mut writer,
        );
        assert!(state.editor.editing_index.is_none());
    }

    handle_key(ctrl_x, &mut state, &mut writer);
    assert!(!state.queue.paused);
    assert!(state.queue.is_empty());
    assert!(Queue::load_or_default(&state.queue_path).is_empty());
    (state, buf.lock().unwrap().clone())
}

#[test]
fn resume_conditional_after_manual_pause_uses_success() {
    let (_, output) = resume_conditional_after_pause(0, false);
    assert_eq!(output, b"echo done\n");
}

#[test]
fn resume_conditional_after_edit_pause_uses_success() {
    let (_, output) = resume_conditional_after_pause(0, true);
    assert_eq!(output, b"echo done\n");
}

#[test]
fn resume_conditional_after_failure_skips_command() {
    let (state, output) = resume_conditional_after_pause(1, false);
    assert!(output.is_empty());
    assert!(state.status.contains("skipped chained item"));
}

#[test]
fn resume_paused_queue_at_prompt_does_not_fake_success_for_conditional() {
    let mut state = make_state();
    state.shell_state = ShellState::AtPrompt;
    state.queue.paused = true;
    state.force_queue = true;
    state.queue.push("echo should-skip", true);
    state.queue_dirty = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut state,
        &mut w,
    );

    assert!(!state.queue.paused);
    assert!(
        state.queue.is_empty(),
        "unknown previous exit skips conditional"
    );
    assert!(buf.lock().unwrap().is_empty());
    assert!(state.status.contains("skipped chained item"));
    assert!(Queue::load_or_default(&state.queue_path).is_empty());
}

#[test]
fn old_sigint_does_not_pause() {
    let mut state = make_state();
    state.queue.push("echo a", false);
    state.last_sigint_at = Some(Instant::now() - Duration::from_secs(10));
    state.queue_dirty = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_command_end(&mut state, Some(0), &mut w);
    assert!(!state.queue.paused);
    assert!(!buf.lock().unwrap().is_empty(), "stale sigint ignored");
}

#[test]
fn empty_queue_with_sigint_does_not_pause() {
    let mut state = make_state();
    state.last_sigint_at = Some(Instant::now());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_command_end(&mut state, Some(130), &mut w);
    assert!(
        !state.queue.paused,
        "no queued items → no need to auto-pause"
    );
}

#[test]
fn command_start_clears_stale_prompt_bracketed_paste_mode() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    for c in "echo hi".chars() {
        s.prompt
            .on_key(&KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    s.child.bracketed_paste = true;
    s.child_input_active = true;

    mark_command_started(&mut s);

    assert!(matches!(s.shell_state, ShellState::Running));
    assert!(s.command_started_at.is_some());
    assert!(s.prompt.is_empty());
    assert!(!s.child_input_active);
    assert!(
        !s.child.bracketed_paste,
        "paste mode requested by the shell prompt must not leak into the child command"
    );
}

#[test]
fn command_end_clears_child_bracketed_paste_mode() {
    let mut s = make_state();
    s.child.bracketed_paste = true;

    lifecycle::command_ended(&mut s, Some(0));

    assert!(
        !s.child.bracketed_paste,
        "paste mode requested by a child command must not leak back to the shell prompt"
    );
}

/// Bash at its first prompt, with a real screen and PTY so the whole marker
/// handler runs. Nothing is written to the test's own terminal.
fn bash_state_and_screen() -> (AppState, Screen) {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    s.wait_for_bash_prompt = true;
    let (cols, rows) = (80, 24);
    let (pty, _io) = ShellPty::spawn(
        "/bin/sh",
        crate::shell_integration::ShellKind::Sh,
        cols,
        rows,
    )
    .unwrap();
    let screen = Screen::new(pty, screen::shared_restore_state(rows), cols, rows);
    (s, screen)
}

fn send_markers(
    events: impl IntoIterator<Item = crate::osc133::Event>,
    state: &mut AppState,
    screen: &mut Screen,
    shell: &mut Shell,
) {
    for event in events {
        lifecycle::handle_osc_event(event, state, screen, shell.as_mut()).unwrap();
    }
}

#[test]
fn bash_prompt_end_keeps_bracketed_paste_enabled_after_command_end() {
    use crate::osc133::Event;
    let (mut s, mut screen) = bash_state_and_screen();
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let command_end = Event::CommandEnd { exit_code: Some(0) };
    send_markers(
        [Event::CommandStart, command_end],
        &mut s,
        &mut screen,
        &mut w,
    );
    // Readline turns paste mode on just before it draws the prompt.
    s.child.bracketed_paste = true;
    send_markers([Event::PromptEnd], &mut s, &mut screen, &mut w);
    handle_paste("echo one\necho two\n".into(), &mut s, &mut w);

    assert_eq!(
        String::from_utf8_lossy(&buf.lock().unwrap()),
        "\x1b[200~echo one\necho two\n\x1b[201~"
    );
    assert_eq!(s.shell_state, ShellState::AtPrompt);
}

#[test]
fn bash_prompt_end_does_not_revive_paste_mode_left_on_by_a_command() {
    use crate::osc133::Event;
    let (mut s, mut screen) = bash_state_and_screen();
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    send_markers([Event::CommandStart], &mut s, &mut screen, &mut w);
    s.child.bracketed_paste = true;
    let command_end = Event::CommandEnd { exit_code: Some(0) };
    send_markers([command_end, Event::PromptEnd], &mut s, &mut screen, &mut w);
    handle_paste("echo one\necho two\n".into(), &mut s, &mut w);

    assert_eq!(
        String::from_utf8_lossy(&buf.lock().unwrap()),
        "echo one\necho two\n"
    );
}

#[test]
fn command_end_clears_manual_passthrough_so_prompt_controls_return() {
    let mut s = make_state();
    s.manual_passthrough = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_command_end(&mut s, Some(0), &mut w);
    s.shell_state = ShellState::AtPrompt;
    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(!s.manual_passthrough);
    assert!(s.force_queue, "Ctrl-Q should work again at the next prompt");
    assert!(buf.lock().unwrap().is_empty());
}

#[test]
fn quick_command_does_not_show_panel() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now());
    assert!(!s.panel_should_be_visible());
}

#[test]
fn first_typed_key_during_delay_opens_queue_instead_of_forwarding() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now());
    assert!(!s.editor_owns_input());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert!(s.editor_owns_input(), "queue editor should take focus");
    assert_eq!(s.editor.buffer, "e");
    assert!(
        buf.lock().unwrap().is_empty(),
        "first queue key must not leak to running command"
    );
}

#[test]
fn enter_at_prompt_optimistically_starts_command_for_fast_followup_typing() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    for c in "sleep 5".chars() {
        let _ = handle_key(
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            &mut s,
            &mut w,
        );
    }
    let _ = handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    assert!(matches!(s.shell_state, ShellState::Running));
    assert!(!s.editor_owns_input(), "delay should still suppress flash");

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert_eq!(s.editor.buffer, "e");
    assert_eq!(&*buf.lock().unwrap(), b"sleep 5\r");
}

#[test]
fn history_navigation_invalidates_prompt_tracker_for_fast_followup_capture() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    for c in "echo stale".chars() {
        let _ = handle_key(
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            &mut s,
            &mut w,
        );
    }
    let _ = handle_key(
        KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    let _ = handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert!(matches!(s.shell_state, ShellState::AtPrompt));
    assert_eq!(&*buf.lock().unwrap(), b"echo stale\x1b[A\r");
}

#[test]
fn heredoc_prompt_line_does_not_trigger_fast_followup_capture() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    for c in "cat <<EOF".chars() {
        let _ = handle_key(
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            &mut s,
            &mut w,
        );
    }
    let _ = handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    assert!(matches!(s.shell_state, ShellState::AtPrompt));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert!(s.editor.buffer.is_empty());
    assert_eq!(&*buf.lock().unwrap(), b"cat <<EOF\rh");
}

#[test]
fn multiline_if_continuation_lines_do_not_trigger_fast_followup_capture() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    for line in ["if true", "then", "echo body", "fi"] {
        for c in line.chars() {
            let _ = handle_key(
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
                &mut s,
                &mut w,
            );
        }
        let _ = handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut s,
            &mut w,
        );
        assert!(
            s.editor.buffer.is_empty(),
            "{line:?} leaked into queue editor"
        );
    }

    assert!(matches!(s.shell_state, ShellState::AtPrompt));
    assert_eq!(&*buf.lock().unwrap(), b"if true\rthen\recho body\rfi\r");
}

#[test]
fn incomplete_shell_lines_are_not_optimistically_marked_running() {
    assert!(!is_likely_complete_shell_command("echo 'unterminated"));
    assert!(!is_likely_complete_shell_command("for f in *; do"));
    assert!(!is_likely_complete_shell_command("for f in"));
    assert!(!is_likely_complete_shell_command("if true"));
    assert!(!is_likely_complete_shell_command("if true; then"));
    assert!(!is_likely_complete_shell_command("while true"));
    assert!(!is_likely_complete_shell_command("case \"$x\" in"));
    assert!(!is_likely_complete_shell_command("foo() {"));
    assert!(!is_likely_complete_shell_command("echo one |"));
    assert!(!is_likely_complete_shell_command("echo $(printf hi"));
    assert!(!is_likely_complete_shell_command("echo $((1 +"));
    assert!(!is_likely_complete_shell_command("(echo hi"));
    assert!(is_likely_complete_shell_command("sleep 5"));
    assert!(is_likely_complete_shell_command("printf 'ok\\n'"));
    assert!(is_likely_complete_shell_command("echo $(printf hi)"));
    assert!(is_likely_complete_shell_command("echo $((1 + 2))"));
    assert!(is_likely_complete_shell_command("(echo hi)"));
    assert!(is_likely_complete_shell_command(
        "if true; then echo ok; fi"
    ));
    assert!(is_likely_complete_shell_command(
        "for f in *; do echo \"$f\"; done"
    ));
}

#[test]
fn ctrl_c_during_delay_still_forwards_sigint() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(!s.editor_owns_input());
    assert_eq!(&*buf.lock().unwrap(), &[ETX]);
    assert!(s.last_sigint_at.is_some());
}

#[test]
fn help_ctrl_c_still_interrupts_running_child() {
    let mut s = make_state();
    s.show_help = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(!s.show_help);
    assert_eq!(&*buf.lock().unwrap(), &[ETX]);
    assert!(s.last_sigint_at.is_some());
}

#[test]
fn help_ctrl_c_at_prompt_only_dismisses_help() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    s.show_help = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(!s.show_help);
    assert!(buf.lock().unwrap().is_empty());
    assert!(s.last_sigint_at.is_none());
}

#[test]
fn paste_dismisses_help_then_queues_normally() {
    let mut s = make_state();
    s.force_queue = true;
    s.show_help = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_paste("echo after-help".to_string(), &mut s, &mut w);

    assert!(!s.show_help);
    assert_eq!(s.editor.buffer, "echo after-help");
}

#[test]
fn paste_cancels_pending_quit_confirmation() {
    let mut s = make_state();
    s.force_queue = true;
    s.pending_quit_at = Some(Instant::now());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_paste("echo not-discarding".to_string(), &mut s, &mut w);

    assert!(s.pending_quit_at.is_none());
    assert_eq!(s.editor.buffer, "echo not-discarding");
}

#[test]
fn paste_at_prompt_updates_tracker_for_fast_followup_capture() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_paste("sleep 5".to_string(), &mut s, &mut w);
    assert_eq!(&*buf.lock().unwrap(), b"sleep 5");

    let _ = handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    assert!(matches!(s.shell_state, ShellState::Running));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert_eq!(&*buf.lock().unwrap(), b"sleep 5\r");
    assert_eq!(s.editor.buffer, "e");
}

#[test]
fn newline_paste_at_prompt_optimistically_starts_command_for_fast_followup() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_paste("sleep 5\n".to_string(), &mut s, &mut w);
    assert!(matches!(s.shell_state, ShellState::Running));
    assert!(s.command_started_at.is_some());

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert_eq!(&*buf.lock().unwrap(), b"sleep 5\n");
    assert_eq!(s.editor.buffer, "e");
}

#[test]
fn resume_after_rejected_line_does_not_reuse_earlier_success() {
    let mut s = make_state();
    s.shell_kind = ShellKind::Zsh;
    let (pty, _io) = ShellPty::spawn("/bin/sh", ShellKind::Sh, 80, 24).unwrap();
    let mut screen = Screen::new(pty, shared_restore_state(24), 80, 24);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Shell = Box::new(VecWriter(buf.clone()));
    lifecycle::command_ended(&mut s, Some(0));
    for code in "echo )".chars().map(KeyCode::Char).chain([KeyCode::Enter]) {
        handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut s, &mut w);
    }
    assert!(matches!(s.shell_state, ShellState::Running));
    buf.lock().unwrap().clear();
    s.command_started_at = Some(Instant::now() - panel_delay());
    s.queue.push("echo done", true);
    s.queue_dirty = true;
    let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    handle_key(ctrl_x, &mut s, &mut w);

    // Zsh reports a prompt without a command-end marker for a syntax error.
    handle_osc_event(osc133::Event::PromptStart, &mut s, &mut screen, &mut w).unwrap();
    assert!(s.queue.paused);
    assert_eq!(s.queue.len(), 1);
    assert!(buf.lock().unwrap().is_empty());

    handle_key(ctrl_x, &mut s, &mut w);
    assert!(!s.queue.paused);
    assert!(s.queue.is_empty());
    assert!(buf.lock().unwrap().is_empty());
    assert!(s.status.contains("skipped chained item"));
}

#[test]
fn prompt_after_a_rejected_line_forgets_the_assumed_command() {
    let mut s = make_state();
    s.shell_kind = ShellKind::Zsh;
    s.shell_state = ShellState::AtPrompt;
    let (cols, rows) = (80, 24);
    let (pty, _io) = ShellPty::spawn("/bin/sh", ShellKind::Sh, cols, rows).unwrap();
    let mut screen = Screen::new(pty, shared_restore_state(rows), cols, rows);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    for code in "echo )".chars().map(KeyCode::Char).chain([KeyCode::Enter]) {
        handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut s, &mut w);
    }
    assert!(matches!(s.shell_state, ShellState::Running));
    assert!(s.command_tty_check_after.is_some());
    s.command_started_at = Some(Instant::now() - panel_delay());
    assert!(s.editor_owns_input());

    // Zsh never ran the line, so only the next prompt is reported.
    handle_osc_event(osc133::Event::PromptStart, &mut s, &mut screen, &mut w).unwrap();
    assert!(matches!(s.shell_state, ShellState::AtPrompt));
    assert!(s.command_started_at.is_none());
    assert!(s.command_tty_check_after.is_none());
    assert!(!s.panel_should_be_visible());
    assert!(!s.editor_owns_input());

    // A queued command is dispatched before the prompt marker and timed from
    // its own start marker.
    handle_osc_event(osc133::Event::CommandStart, &mut s, &mut screen, &mut w).unwrap();
    assert!(matches!(s.shell_state, ShellState::Running));
    assert!(s.command_started_at.is_some());
    assert!(s.command_tty_check_after.is_some());
}

#[test]
fn bracketed_newline_paste_waits_for_shell_confirmation() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    s.child.bracketed_paste = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_paste("sleep 5\n".to_string(), &mut s, &mut w);

    assert!(matches!(s.shell_state, ShellState::AtPrompt));
    assert!(s.command_started_at.is_none());
    assert_eq!(&*buf.lock().unwrap(), b"\x1b[200~sleep 5\n\x1b[201~");

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert!(s.editor.buffer.is_empty());
    assert_eq!(&*buf.lock().unwrap(), b"\x1b[200~sleep 5\n\x1b[201~e");
}

#[test]
fn leading_blank_paste_line_still_detects_later_submitted_command() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_paste("\nsleep 5\n".to_string(), &mut s, &mut w);
    assert!(matches!(s.shell_state, ShellState::Running));
    assert!(s.command_started_at.is_some());

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert_eq!(&*buf.lock().unwrap(), b"\nsleep 5\n");
    assert_eq!(s.editor.buffer, "e");
}

#[test]
fn leading_comment_paste_line_still_detects_later_submitted_command() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_paste("# setup\nsleep 5\n".to_string(), &mut s, &mut w);
    assert!(matches!(s.shell_state, ShellState::Running));
    assert!(s.command_started_at.is_some());

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert_eq!(&*buf.lock().unwrap(), b"# setup\nsleep 5\n");
    assert_eq!(s.editor.buffer, "e");
}

#[test]
fn leading_noop_paste_before_heredoc_keeps_continuation_passthrough() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_paste("\n# setup\ncat <<EOF\n".to_string(), &mut s, &mut w);
    assert!(matches!(s.shell_state, ShellState::AtPrompt));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert!(s.editor.buffer.is_empty());
    assert_eq!(&*buf.lock().unwrap(), b"\n# setup\ncat <<EOF\nh");
}

#[test]
fn incomplete_newline_paste_at_prompt_does_not_capture_continuation() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_paste("cat <<EOF\n".to_string(), &mut s, &mut w);
    assert!(matches!(s.shell_state, ShellState::AtPrompt));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert!(s.editor.buffer.is_empty());
    assert_eq!(&*buf.lock().unwrap(), b"cat <<EOF\nh");
}

#[test]
fn paste_during_delay_opens_queue_instead_of_forwarding() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_paste("echo pasted\n".to_string(), &mut s, &mut w);

    assert!(s.editor_owns_input(), "paste should reveal queue editor");
    assert_eq!(s.editor.buffer, "echo pasted");
    assert!(buf.lock().unwrap().is_empty());
}

#[test]
fn long_running_command_shows_panel() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay() - Duration::from_millis(50));
    assert!(s.panel_should_be_visible());
}

#[test]
fn force_queue_bypasses_delay() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now()); // just started
    s.force_queue = true;
    assert!(s.panel_should_be_visible());
}

#[test]
fn tiny_terminal_disables_panel_capture() {
    let mut s = make_state();
    s.force_queue = true;
    s.terminal_allows_panel = false;
    assert!(!s.panel_should_be_visible());
    assert!(!s.editor_owns_input());
}

#[test]
fn ctrl_q_does_not_arm_invisible_force_queue_on_tiny_terminal() {
    let mut s = make_state();
    s.terminal_allows_panel = false;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(!s.force_queue);
    assert!(s.status.contains("too small"));
    assert!(buf.lock().unwrap().is_empty());
}

#[test]
fn tiny_terminal_ctrl_x_can_resume_paused_queue() {
    let mut s = make_state();
    s.terminal_allows_panel = false;
    s.shell_state = ShellState::AtPrompt;
    s.queue.push("echo tiny", false);
    s.queue.paused = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(!s.queue.paused);
    assert!(s.queue.is_empty());
    assert_eq!(&*buf.lock().unwrap(), b"echo tiny\n");
}

#[test]
fn tiny_terminal_ctrl_k_can_clear_paused_queue() {
    let mut s = make_state();
    s.terminal_allows_panel = false;
    s.queue.push("echo tiny", false);
    s.queue.paused = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    for _ in 0..2 {
        let _ = handle_key(
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
            &mut s,
            &mut w,
        );
    }

    assert!(s.queue.is_empty());
    assert!(!s.queue.paused);
    assert!(s.status.contains("queue cleared"));
    assert!(buf.lock().unwrap().is_empty());
}

#[test]
fn auto_passthrough_hides_panel_even_when_force_queue() {
    // alt-screen always wins — vim/htop expect the whole screen.
    let mut s = make_state();
    s.force_queue = true;
    s.auto_passthrough = true;
    assert!(!s.panel_should_be_visible());
}

#[test]
fn manual_passthrough_keeps_panel_but_releases_keys() {
    // raw input mode: panel still drawn, but keystrokes go to the PTY.
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay() - Duration::from_millis(50));
    s.manual_passthrough = true;
    assert!(s.panel_should_be_visible());
    assert!(!s.editor_owns_input());
}

#[test]
fn ctrl_backslash_exits_manual_passthrough() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay() - Duration::from_millis(50));
    s.manual_passthrough = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(!s.manual_passthrough);
    assert!(
        buf.lock().unwrap().is_empty(),
        "exit chord should not leak to the child process"
    );
}

#[test]
fn ctrl_backslash_reaches_running_child_when_panel_owns_input() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay() - Duration::from_millis(50));
    assert!(s.editor_owns_input());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert_eq!(&*buf.lock().unwrap(), &[FS]);
    assert!(!s.manual_passthrough);
    assert!(s.status.contains("Ctrl-\\"));
}

#[test]
fn raw_passthrough_sends_ctrl_q_to_child() {
    let mut s = make_state();
    s.force_queue = true;
    s.manual_passthrough = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(s.force_queue, "Ctrl-Q must not toggle cmdq while raw");
    assert_eq!(&*buf.lock().unwrap(), &[0x11]);
}

#[test]
fn auto_passthrough_sends_f1_to_child() {
    let mut s = make_state();
    s.auto_passthrough = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert!(!s.show_help, "F1 belongs to the alt-screen app");
    assert_eq!(&*buf.lock().unwrap(), b"\x1bOP");
}

#[test]
fn pending_quit_active_within_window() {
    let mut s = make_state();
    assert!(!s.pending_quit_active());
    s.pending_quit_at = Some(Instant::now());
    assert!(s.pending_quit_active());
    s.pending_quit_at = Some(Instant::now() - QUIT_CONFIRM_WINDOW - Duration::from_secs(1));
    assert!(!s.pending_quit_active());
}

#[test]
fn ctrl_k_clear_resets_pause_and_edit_state() {
    let mut s = make_state();
    let id = s.queue.push("echo doomed", false);
    s.queue.paused = true;
    s.force_queue = true;
    s.editor.load_for_edit(0, "echo doomed", false);
    assert_eq!(s.queue.items()[0].id, id);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    for _ in 0..2 {
        let _ = handle_key(
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
            &mut s,
            &mut w,
        );
    }

    assert!(s.queue.is_empty());
    assert!(!s.queue.paused);
    assert!(s.editor.editing_index.is_none());
    assert!(s.editor.buffer.is_empty());
}

#[test]
fn truncate_for_status_long_command() {
    let long: String = "x".repeat(200);
    let t = truncate_for_status(&long);
    assert!(t.chars().count() <= 61);
    assert!(t.ends_with('…'));
}

#[test]
fn truncate_for_status_short_command() {
    assert_eq!(truncate_for_status("ls -la"), "ls -la");
}

fn esc_press() -> KeyEvent {
    let mut k = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    k.kind = KeyEventKind::Press;
    k
}

#[test]
fn double_esc_toggles_passthrough() {
    let mut s = make_state();
    // Force queue mode so the editor has focus.
    s.force_queue = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    assert!(!s.manual_passthrough);
    let _ = handle_key(esc_press(), &mut s, &mut w);
    assert!(!s.manual_passthrough, "single Esc must not toggle");
    assert!(s.last_esc_at.is_some());

    let _ = handle_key(esc_press(), &mut s, &mut w);
    assert!(s.manual_passthrough, "second Esc within window toggles");
    assert!(
        s.last_esc_at.is_none(),
        "timestamp cleared so a 3rd quick Esc starts a fresh window"
    );

    let _ = handle_key(esc_press(), &mut s, &mut w);
    let _ = handle_key(esc_press(), &mut s, &mut w);
    assert!(
        !s.manual_passthrough,
        "double-Esc again returns to queue mode"
    );
}

#[test]
fn double_esc_at_plain_prompt_does_not_enter_invisible_passthrough() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(esc_press(), &mut s, &mut w);
    let _ = handle_key(esc_press(), &mut s, &mut w);

    assert!(!s.manual_passthrough);
    assert_eq!(&*buf.lock().unwrap(), b"\x1b\x1b");
}

#[test]
fn double_esc_passes_through_in_auto_passthrough() {
    let mut s = make_state();
    s.auto_passthrough = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(esc_press(), &mut s, &mut w);
    let _ = handle_key(esc_press(), &mut s, &mut w);

    assert!(!s.manual_passthrough);
    assert_eq!(&*buf.lock().unwrap(), b"\x1b\x1b");
}

#[test]
fn esc_outside_window_does_not_toggle() {
    let mut s = make_state();
    s.force_queue = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(esc_press(), &mut s, &mut w);
    s.last_esc_at = Some(Instant::now() - ESC_DOUBLE_TAP_WINDOW - Duration::from_millis(50));
    let _ = handle_key(esc_press(), &mut s, &mut w);
    assert!(
        !s.manual_passthrough,
        "second Esc outside window must not toggle"
    );
}

#[test]
fn non_esc_key_disarms_double_esc_passthrough() {
    let mut s = make_state();
    s.force_queue = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(esc_press(), &mut s, &mut w);
    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    let _ = handle_key(esc_press(), &mut s, &mut w);

    assert!(
        !s.manual_passthrough,
        "Esc, another key, Esc should not count as double-Esc raw input"
    );
    assert!(
        s.editor.buffer.is_empty(),
        "final Esc should clear editor input"
    );
    assert!(
        buf.lock().unwrap().is_empty(),
        "editor-owned keys should not leak"
    );
}

#[test]
fn esc_that_clears_input_does_not_arm_double_esc_passthrough() {
    let mut s = make_state();
    s.force_queue = true;
    s.editor.insert_str("draft");
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(esc_press(), &mut s, &mut w);
    assert!(s.editor.buffer.is_empty());
    assert!(s.last_esc_at.is_none());

    let _ = handle_key(esc_press(), &mut s, &mut w);
    assert!(
        !s.manual_passthrough,
        "Esc after clearing input should start a fresh double-Esc window"
    );
    assert!(s.last_esc_at.is_some());
    assert!(buf.lock().unwrap().is_empty());
}

#[test]
fn esc_that_cancels_edit_does_not_arm_double_esc_passthrough() {
    let mut s = make_state();
    s.force_queue = true;
    s.queue.push("echo queued", false);
    s.editor.load_for_edit(0, "echo queued", false);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(esc_press(), &mut s, &mut w);
    assert!(s.editor.editing_index.is_none());
    assert!(s.last_esc_at.is_none());

    let _ = handle_key(esc_press(), &mut s, &mut w);
    assert!(
        !s.manual_passthrough,
        "Esc after canceling edit should start a fresh double-Esc window"
    );
    assert!(s.last_esc_at.is_some());
    assert!(buf.lock().unwrap().is_empty());
}

#[test]
fn startup_restores_non_empty_queue_paused_and_visible() {
    let mut q = Queue::new();
    q.push("echo keep-me", false);

    let RestoredQueue {
        status,
        resume_cwd_warning: warning,
        paused_locally: local_pause,
    } = prepare_queue_for_startup(&mut q, Some(Path::new("/tmp/cmdq-test")), 0);

    assert!(q.paused);
    assert!(local_pause);
    assert!(status.unwrap().contains("restored 1 command"));
    assert!(warning.is_none());

    let mut s = make_state();
    s.queue = q;
    assert!(
        s.panel_should_be_visible(),
        "restored queues should be visible instead of silently waiting"
    );
}

#[test]
fn startup_status_mentions_active_peer_session() {
    let mut q = Queue::new();
    q.push("echo keep-me", false);

    let RestoredQueue {
        status,
        resume_cwd_warning: warning,
        paused_locally: local_pause,
    } = prepare_queue_for_startup(&mut q, Some(Path::new("/tmp/cmdq-test")), 1);

    assert!(q.paused);
    assert!(local_pause);
    assert!(warning.is_none());
    assert!(status.unwrap().contains("another session active"));
}

#[test]
fn startup_local_pause_does_not_persist_over_live_unpaused_queue() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");
    let mut live = Queue::new();
    live.push("echo live", false);
    live.save(&queue_path).unwrap();

    let mut restored = Queue::load_or_default(&queue_path);
    let known_paused = restored.paused;
    let RestoredQueue {
        paused_locally: local_pause,
        ..
    } = prepare_queue_for_startup(&mut restored, Some(Path::new("/tmp/cmdq-test")), 0);

    let mut state = make_state();
    state.queue_path = queue_path.clone();
    state.queue = restored;
    state.queue_known_items = state.queue.item_snapshot();
    state.queue_known_paused = known_paused;
    state.restored_queue_paused_locally = local_pause;

    assert!(state.queue.paused);
    assert!(!state.queue_dirty);
    save_queue_if_dirty(&mut state);
    assert!(
        !Queue::load_or_default(&queue_path).paused,
        "opening a second cmdq should not persist a pause over an active unpaused queue"
    );

    let mut last_sync = Instant::now() - QUEUE_SYNC_INTERVAL - Duration::from_millis(1);
    sync_queue_from_disk_if_due(&mut state, &mut last_sync);
    assert!(
        state.queue.paused,
        "the restored session still keeps its own safety pause"
    );
    assert_eq!(state.queue_known_paused, known_paused);

    let mut last_sync = Instant::now() - QUEUE_SYNC_INTERVAL - Duration::from_millis(1);
    sync_queue_from_disk_if_due(&mut state, &mut last_sync);
    assert!(
        state.queue.paused,
        "repeated syncs should not turn a session-local restore pause into a resume"
    );
}

#[test]
fn startup_restored_queue_from_different_cwd_requires_resume_confirmation() {
    let mut q = Queue::new();
    q.set_origin_cwd("/tmp/original");
    q.push("echo keep-me", false);

    let RestoredQueue {
        status,
        resume_cwd_warning: warning,
        paused_locally: local_pause,
    } = prepare_queue_for_startup(&mut q, Some(Path::new("/tmp/current")), 0);

    assert!(q.paused);
    assert!(local_pause);
    assert!(status.unwrap().contains("saved in /tmp/original"));
    assert!(warning.unwrap().contains("press Ctrl-X again"));

    let mut state = make_state();
    state.shell_state = ShellState::AtPrompt;
    state.shell_cwd = Some(PathBuf::from("/tmp/current"));
    state.session_cwd = Some(PathBuf::from("/tmp/current"));
    state.queue = q;
    state.resume_cwd_warning = Some("cwd mismatch; press Ctrl-X again".to_string());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut state,
        &mut w,
    );
    assert!(state.queue.paused);
    assert!(buf.lock().unwrap().is_empty());
    assert!(state.status.contains("/tmp/original"));
    assert!(state.status.contains("/tmp/current"));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut state,
        &mut w,
    );
    assert!(!state.queue.paused);
    assert!(state.queue.is_empty());
    assert_eq!(&*buf.lock().unwrap(), b"echo keep-me\n");
}

#[test]
fn startup_restored_mixed_cwd_queue_requires_resume_confirmation() {
    let mut q = Queue::new();
    q.push_with_origin("echo local", false, Some(PathBuf::from("/tmp/current")));
    q.push_with_origin("echo remote", false, Some(PathBuf::from("/tmp/remote")));

    let RestoredQueue {
        status,
        resume_cwd_warning: warning,
        paused_locally: local_pause,
    } = prepare_queue_for_startup(&mut q, Some(Path::new("/tmp/current")), 0);

    assert!(q.paused);
    assert!(local_pause);
    assert!(status.unwrap().contains("/tmp/remote"));
    assert!(warning.unwrap().contains("/tmp/remote"));
}

#[test]
fn startup_restored_multiple_foreign_origins_mentions_other_dirs() {
    let mut q = Queue::new();
    q.push_with_origin("echo one", false, Some(PathBuf::from("/tmp/one")));
    q.push_with_origin("echo two", false, Some(PathBuf::from("/tmp/two")));

    let RestoredQueue {
        status,
        resume_cwd_warning: warning,
        ..
    } = prepare_queue_for_startup(&mut q, Some(Path::new("/tmp/current")), 0);

    assert!(status.unwrap().contains("1 other dirs"));
    assert!(warning.unwrap().contains("1 other dirs"));
}

#[test]
fn resume_cwd_confirmation_cancels_on_other_key() {
    let mut state = make_state();
    state.shell_state = ShellState::AtPrompt;
    state.shell_cwd = Some(PathBuf::from("/tmp/current"));
    state.queue.paused = true;
    state.queue.set_origin_cwd("/tmp/original");
    state.queue.push("echo keep-me", false);
    state.resume_cwd_warning = Some("cwd mismatch; press Ctrl-X again".to_string());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut state,
        &mut w,
    );
    assert!(state.queue.paused);
    assert!(state.resume_cwd_confirmation_started_at.is_some());

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        &mut state,
        &mut w,
    );
    assert!(state.resume_cwd_confirmation_started_at.is_none());

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut state,
        &mut w,
    );
    assert!(state.queue.paused);
    assert!(
        state.resume_cwd_confirmation_started_at.is_some(),
        "Ctrl-X after another key should warn again, not resume"
    );
    assert!(buf.lock().unwrap().is_empty());
}

#[test]
fn resume_cwd_confirmation_expires() {
    let mut state = make_state();
    state.shell_state = ShellState::AtPrompt;
    state.shell_cwd = Some(PathBuf::from("/tmp/current"));
    state.queue.paused = true;
    state.queue.set_origin_cwd("/tmp/original");
    state.queue.push("echo keep-me", false);
    state.resume_cwd_warning = Some("cwd mismatch; press Ctrl-X again".to_string());
    state.resume_cwd_confirmation_started_at =
        Some(Instant::now() - RESUME_CWD_CONFIRM_WINDOW - Duration::from_millis(1));
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut state,
        &mut w,
    );

    assert!(state.queue.paused);
    assert!(state.resume_cwd_confirmation_started_at.is_some());
    assert!(buf.lock().unwrap().is_empty());
}

#[test]
fn resume_rechecks_latest_shell_cwd_before_dispatch() {
    let mut state = make_state();
    state.shell_state = ShellState::AtPrompt;
    state.session_cwd = Some(PathBuf::from("/tmp/original"));
    state.shell_cwd = Some(PathBuf::from("/tmp/after-rc"));
    state.queue.paused = true;
    state.queue.set_origin_cwd("/tmp/original");
    state.queue.push("echo keep-me", false);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut state,
        &mut w,
    );
    assert!(state.queue.paused);
    assert!(state.status.contains("/tmp/original"));
    assert!(state.status.contains("/tmp/after-rc"));
    assert!(buf.lock().unwrap().is_empty());

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut state,
        &mut w,
    );
    assert!(!state.queue.paused);
    assert_eq!(&*buf.lock().unwrap(), b"echo keep-me\n");
}

#[test]
fn stale_resume_cwd_warning_clears_when_shell_returns_to_origin() {
    let mut state = make_state();
    state.shell_state = ShellState::AtPrompt;
    state.session_cwd = Some(PathBuf::from("/tmp/current"));
    state.shell_cwd = Some(PathBuf::from("/tmp/original"));
    state.queue.paused = true;
    state.queue.set_origin_cwd("/tmp/original");
    state.queue.push("echo keep-me", false);
    state.resume_cwd_warning = Some(
        "queue was saved in /tmp/original; press Ctrl-X again to run here (/tmp/current)"
            .to_string(),
    );
    state.resume_cwd_confirmation_started_at = Some(Instant::now());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut state,
        &mut w,
    );

    assert!(!state.queue.paused);
    assert!(state.resume_cwd_warning.is_none());
    assert!(state.resume_cwd_confirmation_started_at.is_none());
    assert_eq!(&*buf.lock().unwrap(), b"echo keep-me\n");
}

#[test]
fn queued_item_origin_uses_latest_shell_cwd() {
    let mut state = make_state();
    state.force_queue = true;
    state.shell_cwd = Some(PathBuf::from("/tmp/inner-shell"));
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    for c in "echo here".chars() {
        let _ = handle_key(
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            &mut state,
            &mut w,
        );
    }
    let _ = handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
        &mut w,
    );

    assert_eq!(
        state.queue.origin_cwd(),
        Some(Path::new("/tmp/inner-shell"))
    );
    assert_eq!(state.queue.front().unwrap().command, "echo here");
    assert_eq!(
        state.queue.front().unwrap().origin_cwd.as_deref(),
        Some(Path::new("/tmp/inner-shell"))
    );
    assert!(buf.lock().unwrap().is_empty());
}

#[test]
fn queue_save_failure_keeps_dirty_and_surfaces_status() {
    let temp = tempfile::tempdir().unwrap();
    let not_a_dir = temp.path().join("not-a-dir");
    std::fs::write(&not_a_dir, b"file").unwrap();
    let queue_path = not_a_dir.join("queue.json");

    let mut s = make_state();
    s.queue_path = queue_path;
    s.queue.push("echo persist-me", false);
    s.queue_dirty = true;

    save_queue_if_dirty(&mut s);

    assert!(s.queue_dirty);
    assert!(s.status.contains("queue save failed"));
    assert!(s.queue_save_error.is_some());
}

#[test]
fn queue_save_merges_unseen_external_items() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");
    let mut external = Queue::new();
    external.push("echo external", false);
    external.save(&queue_path).unwrap();

    let mut s = make_state();
    s.queue_path = queue_path.clone();
    s.queue.push("echo local", false);
    s.queue_dirty = true;

    save_queue_if_dirty(&mut s);

    let loaded = Queue::load_or_default(&queue_path);
    let commands: Vec<_> = loaded
        .items()
        .iter()
        .map(|it| it.command.as_str())
        .collect();
    assert!(
        s.queue_dirty,
        "external merge should schedule a follow-up save for the paused state"
    );
    assert!(s.status.contains("merged 1 queued item"));
    assert!(s.status.contains("queue paused"));
    assert_eq!(loaded.len(), 2);
    assert!(commands.contains(&"echo external"));
    assert!(commands.contains(&"echo local"));

    save_queue_if_dirty(&mut s);
    assert!(!s.queue_dirty);
}

#[test]
fn queue_save_reports_corrupt_disk_backup() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");
    std::fs::write(&queue_path, b"{broken queue").unwrap();

    let mut s = make_state();
    s.queue_path = queue_path.clone();
    s.queue.push("echo local", false);
    s.queue_dirty = true;

    save_queue_if_dirty(&mut s);

    assert!(!s.queue_dirty);
    assert!(s.status.contains("ignored corrupt queue file"));
    assert_eq!(
        Queue::load_or_default(&queue_path).front().unwrap().command,
        "echo local"
    );
}

#[test]
fn queue_save_pauses_after_merging_unseen_external_items() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");
    let mut external = Queue::new();
    external.push("echo external", false);
    external.save(&queue_path).unwrap();

    let mut s = make_state();
    s.queue_path = queue_path.clone();
    s.queue.push("echo local", false);
    s.queue_dirty = true;

    save_queue_if_dirty(&mut s);

    assert!(s.queue.paused);
    assert!(
        s.queue_dirty,
        "pause state should be persisted on the next save"
    );
    assert!(s.status.contains("queue paused"));

    save_queue_if_dirty(&mut s);
    assert!(!s.queue_dirty);
    assert!(Queue::load_or_default(&queue_path).paused);
}

#[test]
fn saved_edit_is_not_lost_when_another_session_deletes_item() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");
    let mut base = Queue::new();
    let shared_id = base.push("echo original", false);
    base.save(&queue_path).unwrap();

    let mut s = make_state();
    s.queue_path = queue_path.clone();
    s.queue = Queue::load_or_default(&queue_path);
    s.queue_known_items = s.queue.item_snapshot();
    s.queue_known_paused = s.queue.paused;
    s.editor
        .load_for_edit(0, s.queue.items()[0].command.as_str(), false);

    let mut external = Queue::load_or_default(&queue_path);
    assert!(external.remove(shared_id).is_some());
    external.save(&queue_path).unwrap();

    s.editor.buffer = "echo local edit".to_string();
    s.editor.cursor = s.editor.buffer.len();
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf));

    let outcome = handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    assert!(matches!(outcome, KeyOutcome::Continue));
    save_queue_if_dirty(&mut s);

    let loaded = Queue::load_or_default(&queue_path);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded.items()[0].command, "echo local edit");
    assert!(s.status.contains("kept local edits"));
}

#[test]
fn idle_queue_sync_merges_external_items_and_pauses() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");

    let mut s = make_state();
    s.queue_path = queue_path.clone();
    s.queue.push("echo local", false);
    s.queue.save(&queue_path).unwrap();
    s.queue_known_items = s.queue.item_snapshot();
    s.queue_known_paused = s.queue.paused;

    let mut external = Queue::load_or_default(&queue_path);
    external.push("echo external", false);
    external.save(&queue_path).unwrap();

    let mut last_sync = Instant::now() - QUEUE_SYNC_INTERVAL - Duration::from_millis(1);
    sync_queue_from_disk_if_due(&mut s, &mut last_sync);

    let commands: Vec<_> = s
        .queue
        .items()
        .iter()
        .map(|it| it.command.as_str())
        .collect();
    assert_eq!(commands, vec!["echo local", "echo external"]);
    assert!(s.queue.paused);
    assert!(s.queue_dirty, "auto-pause should be persisted");
    assert!(s.status.contains("merged 1 queued item"));
    assert!(s.status.contains("queue paused"));

    save_queue_if_dirty(&mut s);
    assert!(!s.queue_dirty);
    assert!(Queue::load_or_default(&queue_path).paused);
}

#[test]
fn idle_queue_sync_reports_external_change_during_draft_without_clobbering_input() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");

    let mut s = make_state();
    s.queue_path = queue_path.clone();
    s.force_queue = true;
    s.queue.push("echo local", false);
    s.queue.save(&queue_path).unwrap();
    s.queue_known_items = s.queue.item_snapshot();
    s.queue_known_paused = s.queue.paused;
    s.editor.insert_str("echo draft");

    let mut external = Queue::load_or_default(&queue_path);
    external.push("echo external", false);
    external.save(&queue_path).unwrap();

    let mut last_sync = Instant::now() - QUEUE_SYNC_INTERVAL - Duration::from_millis(1);
    sync_queue_from_disk_if_due(&mut s, &mut last_sync);

    assert_eq!(s.editor.buffer, "echo draft");
    assert_eq!(s.queue.len(), 1);
    assert!(!s.queue_dirty);
    assert!(s.queue_external_change_pending);
    assert!(s.status.contains("finish or cancel edit to merge"));

    s.editor.reset();
    let mut last_sync = Instant::now() - QUEUE_SYNC_INTERVAL - Duration::from_millis(1);
    sync_queue_from_disk_if_due(&mut s, &mut last_sync);

    let commands: Vec<_> = s
        .queue
        .items()
        .iter()
        .map(|it| it.command.as_str())
        .collect();
    assert_eq!(commands, vec!["echo local", "echo external"]);
    assert!(!s.queue_external_change_pending);
}

#[test]
fn deferred_external_change_warning_persists_until_edit_can_merge() {
    let mut s = make_state();
    s.queue_external_change_pending = true;
    s.set_status(queue_sync::DEFERRED_QUEUE_CHANGE_STATUS);
    s.status_set_at = Some(Instant::now() - STATUS_TTL - Duration::from_millis(1));

    s.tick_status();

    assert_eq!(s.status, queue_sync::DEFERRED_QUEUE_CHANGE_STATUS);
    assert!(s.status_set_at.is_some());

    s.set_status("temporary note");
    s.status_set_at = Some(Instant::now() - STATUS_TTL - Duration::from_millis(1));
    s.tick_status();

    assert_eq!(s.status, queue_sync::DEFERRED_QUEUE_CHANGE_STATUS);

    s.queue_external_change_pending = false;
    s.status_set_at = Some(Instant::now() - STATUS_TTL - Duration::from_millis(1));
    s.tick_status();

    assert!(s.status.is_empty());
    assert!(s.status_set_at.is_none());
}

#[test]
fn deferred_external_change_warning_clears_when_disk_returns_to_known_state() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");

    let mut s = make_state();
    s.queue_path = queue_path.clone();
    s.force_queue = true;
    s.queue.push("echo local", false);
    s.queue.save(&queue_path).unwrap();
    s.queue_known_items = s.queue.item_snapshot();
    s.queue_known_paused = s.queue.paused;
    s.editor.insert_str("echo draft");

    let mut external = Queue::load_or_default(&queue_path);
    external.push("echo external", false);
    external.save(&queue_path).unwrap();

    let mut last_sync = Instant::now() - QUEUE_SYNC_INTERVAL - Duration::from_millis(1);
    sync_queue_from_disk_if_due(&mut s, &mut last_sync);
    assert!(s.queue_external_change_pending);
    assert_eq!(s.status, queue_sync::DEFERRED_QUEUE_CHANGE_STATUS);

    s.queue.save(&queue_path).unwrap();
    let mut last_sync = Instant::now() - QUEUE_SYNC_INTERVAL - Duration::from_millis(1);
    sync_queue_from_disk_if_due(&mut s, &mut last_sync);

    assert!(!s.queue_external_change_pending);
    assert!(s.status.is_empty());
    assert!(s.status_set_at.is_none());
    assert_eq!(s.editor.buffer, "echo draft");
}

#[test]
fn idle_queue_sync_reports_external_change_during_item_edit_without_clobbering_edit() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");

    let mut s = make_state();
    s.queue_path = queue_path.clone();
    s.queue.push("echo local", false);
    s.queue.save(&queue_path).unwrap();
    s.queue_known_items = s.queue.item_snapshot();
    s.queue_known_paused = s.queue.paused;
    s.editor.load_for_edit(0, "echo local changed", false);

    let mut external = Queue::load_or_default(&queue_path);
    external.push("echo external", false);
    external.save(&queue_path).unwrap();

    let mut last_sync = Instant::now() - QUEUE_SYNC_INTERVAL - Duration::from_millis(1);
    sync_queue_from_disk_if_due(&mut s, &mut last_sync);

    assert_eq!(s.editor.buffer, "echo local changed");
    assert_eq!(s.editor.editing_index, Some(0));
    assert_eq!(s.queue.len(), 1);
    assert!(s.queue_external_change_pending);
    assert!(s.status.contains("finish or cancel edit to merge"));
}

#[test]
fn idle_queue_sync_adopts_external_clear() {
    let temp = tempfile::tempdir().unwrap();
    let queue_path = temp.path().join("queue.json");

    let mut s = make_state();
    s.queue_path = queue_path.clone();
    s.queue.push("echo clear me", false);
    s.queue.save(&queue_path).unwrap();
    s.queue_known_items = s.queue.item_snapshot();
    s.queue_known_paused = s.queue.paused;
    std::fs::remove_file(&queue_path).unwrap();

    let mut last_sync = Instant::now() - QUEUE_SYNC_INTERVAL - Duration::from_millis(1);
    sync_queue_from_disk_if_due(&mut s, &mut last_sync);

    assert!(s.queue.is_empty());
    assert!(!s.queue_dirty);
    assert_eq!(s.status, "queue cleared by another session");
    assert!(s.queue_known_items.is_empty());
}

#[test]
fn confirmed_ctrl_d_discards_queue_before_quit() {
    let mut s = make_state();
    s.force_queue = true;
    s.queue.push("echo discard", false);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let first = handle_key(
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );
    assert!(matches!(first, KeyOutcome::Continue));
    assert_eq!(s.queue.len(), 1);

    let second = handle_key(
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(matches!(second, KeyOutcome::Quit));
    assert!(s.queue.is_empty());
    assert!(!s.queue.paused);
    assert!(s.queue_dirty);
}

#[test]
fn ctrl_d_with_an_empty_queue_confirms_while_a_command_runs() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay());
    assert!(s.editor_owns_input());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);

    let first = handle_key(ctrl_d, &mut s, &mut w);
    assert!(
        matches!(first, KeyOutcome::Continue),
        "one Ctrl-D must not stop the running command"
    );
    assert!(s.pending_quit_active());

    let second = handle_key(ctrl_d, &mut s, &mut w);
    assert!(matches!(second, KeyOutcome::Quit));
    assert!(!s.queue_dirty, "there was no queue to discard");
    assert!(
        buf.lock().unwrap().is_empty(),
        "Ctrl-D must not reach the child"
    );
}

#[test]
fn ctrl_d_with_an_empty_queue_quits_at_once_when_idle() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    s.force_queue = true;
    let mut w: Box<dyn Write + Send> = Box::new(io::sink());

    let outcome = handle_key(
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(matches!(outcome, KeyOutcome::Quit));
}

#[test]
fn expired_ctrl_d_confirmation_asks_again_while_a_command_runs() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay());
    s.pending_quit_at = Some(Instant::now() - QUIT_CONFIRM_WINDOW - Duration::from_secs(1));
    let mut w: Box<dyn Write + Send> = Box::new(io::sink());

    let outcome = handle_key(
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(matches!(outcome, KeyOutcome::Continue));
    assert!(s.pending_quit_active());
}

#[test]
fn typing_or_pasting_withdraws_the_ctrl_d_confirmation() {
    for paste in [false, true] {
        let mut s = make_state();
        s.command_started_at = Some(Instant::now() - panel_delay());
        let mut w: Box<dyn Write + Send> = Box::new(io::sink());
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);

        let first = handle_key(ctrl_d, &mut s, &mut w);
        assert!(matches!(first, KeyOutcome::Continue));
        assert!(s.status.contains("press ^D again"), "status: {}", s.status);

        if paste {
            handle_paste("x".to_string(), &mut s, &mut w);
        } else {
            handle_key(
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
                &mut s,
                &mut w,
            );
        }
        assert_eq!(s.editor.buffer, "x");
        assert!(!s.pending_quit_active());
        assert_eq!(s.status, "", "withdrawn prompt must go");

        handle_key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            &mut s,
            &mut w,
        );
        let next = handle_key(ctrl_d, &mut s, &mut w);
        assert!(
            matches!(next, KeyOutcome::Continue),
            "a withdrawn confirmation must not carry over"
        );
    }
}

fn paint_panel_at_80_columns(state: &AppState) -> String {
    let view = state.panel_view();
    let mut out = Vec::new();
    let height = panel::panel_height(&view, 24);
    panel::paint(&mut out, &view, height, 24, 80, true, (0, 0)).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn panel_explains_what_a_second_ctrl_d_will_do() {
    for (queued, message) in [
        (
            false,
            "a command is still running — press ^D again to stop it and quit",
        ),
        (
            true,
            "queue has 1 pending — press ^D again to discard and quit",
        ),
    ] {
        let mut s = make_state();
        s.command_started_at = Some(Instant::now() - panel_delay());
        if queued {
            s.queue.push("echo next", false);
        }
        let mut w: Box<dyn Write + Send> = Box::new(io::sink());

        handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &mut s,
            &mut w,
        );

        let painted = paint_panel_at_80_columns(&s);
        assert!(painted.contains(message), "{painted:?}");
        assert!(painted.contains("Quit (press again)"), "{painted:?}");
    }
}

#[test]
fn help_says_when_ctrl_d_needs_a_second_press() {
    let mut s = make_state();
    s.show_help = true;

    let painted = paint_panel_at_80_columns(&s);

    assert!(
        painted.contains("quit; twice if running or queued; delete if draft has text"),
        "{painted:?}"
    );
}

#[test]
fn paste_in_passthrough_is_plain_until_child_enables_bracketed_paste() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    // Ensure editor doesn't own input → paste goes to PTY.
    assert!(!s.editor_owns_input());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_paste("hello".to_string(), &mut s, &mut w);
    assert_eq!(&*buf.lock().unwrap(), b"hello");
}

#[test]
fn paste_in_passthrough_wraps_when_child_enabled_bracketed_paste() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    s.child.bracketed_paste = true;
    assert!(!s.editor_owns_input());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_paste("hello".to_string(), &mut s, &mut w);
    let written = buf.lock().unwrap().clone();
    assert!(written.starts_with(b"\x1b[200~"));
    assert!(written.ends_with(b"\x1b[201~"));
    assert!(
        String::from_utf8_lossy(&written).contains("hello"),
        "payload preserved"
    );
}

#[test]
fn paste_to_child_input_prompt_does_not_open_queue() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay() - Duration::from_millis(50));
    s.running_output_tail.feed(b"name? ");
    s.child_input_active = true;
    assert!(s.panel_should_be_visible());
    assert!(!s.editor_owns_input());

    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_paste("alice\n".to_string(), &mut s, &mut w);

    assert!(s.editor.buffer.is_empty());
    assert_eq!(&*buf.lock().unwrap(), b"alice\n");
    assert!(!s.child_input_active);
}

#[test]
fn paste_in_queue_mode_inserts_into_editor() {
    let mut s = make_state();
    s.force_queue = true;
    // editor owns input now (force_queue + not auto_passthrough +
    // not manual_passthrough)
    assert!(s.editor_owns_input());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_paste("ls -la".to_string(), &mut s, &mut w);
    assert_eq!(s.editor.buffer, "ls -la");
    assert!(buf.lock().unwrap().is_empty(), "PTY must not see paste");
}

#[test]
fn multiline_paste_in_queue_mode_preserves_block_shape() {
    let mut s = make_state();
    s.force_queue = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_paste("cat <<'EOF'\r\nhello\nEOF\n".to_string(), &mut s, &mut w);

    assert_eq!(s.editor.buffer, "cat <<'EOF'\nhello\nEOF");
    assert!(buf.lock().unwrap().is_empty(), "PTY must not see paste");
}
#[test]
fn ctrl_k_requires_a_second_press_before_clearing_the_queue() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay());
    s.queue.push("echo a", false);
    s.queue.push("echo b", false);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    let ctrl_k = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);

    let _ = handle_key(ctrl_k, &mut s, &mut w);
    assert_eq!(s.queue.len(), 2, "first Ctrl-K must only ask");
    assert!(s.pending_clear_active());
    assert!(s.status.contains("again"), "status: {}", s.status);

    // Any other key withdraws the confirmation.
    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    assert!(!s.pending_clear_active());
    assert!(
        !s.status.contains("again"),
        "withdrawn prompt must go: {}",
        s.status
    );
    let _ = handle_key(ctrl_k, &mut s, &mut w);
    assert_eq!(
        s.queue.len(),
        2,
        "a withdrawn confirmation must not carry over"
    );

    let _ = handle_key(ctrl_k, &mut s, &mut w);
    assert!(s.queue.is_empty());
    assert!(!s.pending_clear_active());
    assert!(s.status.contains("queue cleared"));
    assert!(
        buf.lock().unwrap().is_empty(),
        "Ctrl-K must not reach the child"
    );
}

#[test]
fn ctrl_k_on_empty_queue_does_not_arm_a_confirmation() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    let _ = handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(!s.pending_clear_active());
    assert!(s.status.contains("already empty"), "status: {}", s.status);
}

#[test]
fn pending_draft_keeps_panel_open_and_enter_runs_it_at_prompt() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    for c in "echo draft".chars() {
        let _ = handle_key(
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            &mut s,
            &mut w,
        );
    }
    assert_eq!(s.editor.buffer, "echo draft");

    // The running command finishes before Enter.
    s.shell_state = ShellState::AtPrompt;
    s.command_started_at = None;
    s.last_exit_code = Some(0);
    assert!(
        s.panel_should_be_visible(),
        "draft must keep the panel open"
    );
    assert!(s.editor_owns_input(), "keys must keep going to the draft");

    let _ = handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert!(
        s.queue.is_empty(),
        "idle shell should run the draft immediately"
    );
    assert_eq!(&*buf.lock().unwrap(), b"echo draft\n");
    assert!(s.editor.buffer.is_empty());
    assert!(!s.panel_should_be_visible());
}

#[test]
fn esc_discards_pending_draft_and_releases_panel() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    s.editor.insert_str("echo draft");
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    assert!(s.panel_should_be_visible());

    let _ = handle_key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut s,
        &mut w,
    );

    assert!(s.editor.buffer.is_empty());
    assert!(!s.panel_should_be_visible());
    assert!(
        buf.lock().unwrap().is_empty(),
        "Esc must not leak to the shell"
    );
}

#[test]
fn enter_at_prompt_does_not_dispatch_into_a_paused_or_forced_queue() {
    for (paused, force) in [(true, false), (false, true)] {
        let mut s = make_state();
        s.shell_state = ShellState::AtPrompt;
        s.queue.paused = paused;
        s.force_queue = force;
        if paused {
            s.queue.push("echo earlier", false);
        }
        s.editor.insert_str("echo later");
        let buf = Arc::new(Mutex::new(Vec::new()));
        let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

        let _ = handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut s,
            &mut w,
        );

        assert!(
            buf.lock().unwrap().is_empty(),
            "paused={paused} force={force}"
        );
        assert!(s.queue.items().iter().any(|it| it.command == "echo later"));
    }
}
#[test]
fn f2_preserves_draft_and_routes_input_to_program_then_queue() {
    let mut s = make_state();
    s.command_started_at = Some(Instant::now() - panel_delay());
    s.editor.insert_str("echo later");
    s.editor.cursor = 5;
    s.editor.conditional = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_key(
        KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    handle_key(
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    assert_eq!(&*buf.lock().unwrap(), b"y");
    handle_key(
        KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    assert!(s.editor_owns_input());
    assert_eq!(s.editor.buffer, "echo later");
    assert_eq!(s.editor.cursor, 5);
    assert!(s.editor.conditional);
}

#[test]
fn f2_belongs_to_fullscreen_programs() {
    let mut s = make_state();
    s.auto_passthrough = true;
    s.child.alt_screen = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_key(
        KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    assert!(!s.manual_passthrough);
    assert!(!buf.lock().unwrap().is_empty());
}

#[test]
fn recovery_notice_does_not_capture_shell_typing_or_paste() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    s.queue.push("echo later", false);
    clear_queue(&mut s);
    clear_queue(&mut s);
    s.status_set_at = Some(Instant::now() - STATUS_TTL);
    s.tick_status();
    assert!(s.panel_should_be_visible());
    assert!(!s.editor_owns_input());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_key(
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    handle_paste("cho hello".into(), &mut s, &mut w);
    assert_eq!(&*buf.lock().unwrap(), b"echo hello");
    assert!(s.editor.buffer.is_empty());
    assert!(s.activity.is_some());
}

#[test]
fn restore_deleted_item_preserves_position_origin_condition_and_draft() {
    let mut s = make_state();
    s.force_queue = true;
    s.queue.push("first", false);
    s.queue
        .push_with_origin("second", true, Some(PathBuf::from("/tmp/elsewhere")));
    s.queue.push("third", false);
    s.editor.insert_str("my draft");
    s.editor.load_for_edit(1, "second", true);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_key(
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );
    assert_eq!(s.editor.buffer, "my draft");
    restore_removed_commands(&mut s);
    assert!(s.queue.paused);
    assert_eq!(
        s.queue
            .items()
            .iter()
            .map(|i| i.command.as_str())
            .collect::<Vec<_>>(),
        ["first", "second", "third"]
    );
    assert!(s.queue.items()[1].conditional);
    assert_eq!(
        s.queue.items()[1].origin_cwd.as_deref(),
        Some(std::path::Path::new("/tmp/elsewhere"))
    );
    assert!(
        s.resume_cwd_warning.is_some(),
        "recovery must retain the foreign-directory warning"
    );
    assert!(
        buf.lock().unwrap().is_empty(),
        "recovery must not execute anything"
    );
    restore_removed_commands(&mut s);
    assert_eq!(s.queue.len(), 3, "undo is consumed exactly once");
}

#[test]
fn skipped_batch_remains_recoverable_after_later_command_dispatches() {
    let mut s = make_state();
    s.queue.push("skip one", true);
    s.queue.push("skip two", true);
    s.queue.push("echo run", false);
    s.queue_dirty = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    assert!(dispatch_next_eligible(&mut s, Some(7), &mut w));
    assert_eq!(&*buf.lock().unwrap(), b"echo run\n");
    assert_eq!(s.recovery.len(), 2);
    s.status_set_at = Some(Instant::now() - STATUS_TTL);
    s.tick_status();
    assert!(s.activity.as_deref().unwrap().contains("2 skipped"));
    restore_removed_commands(&mut s);
    assert_eq!(s.queue.len(), 2);
    assert!(s.queue.paused);
    assert_eq!(&*buf.lock().unwrap(), b"echo run\n");
}

/// Ctrl-Q opens a new queue at the prompt, then one conditional command is added.
fn build_conditional_queue(s: &mut AppState, w: &mut Shell) {
    let ctrl_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL);
    let alt_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT);
    let typed = "echo done"
        .chars()
        .map(|c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    for key in std::iter::once(ctrl_q).chain(typed).chain([alt_s, enter]) {
        handle_key(key, s, w);
    }
    assert_eq!(s.queue.len(), 1);
    assert!(s.queue.items()[0].conditional);
}

fn clear_and_restore(s: &mut AppState, w: &mut Shell) {
    let ctrl_k = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);
    handle_key(ctrl_k, s, w);
    handle_key(ctrl_k, s, w);
    assert!(s.queue.is_empty());
    handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::ALT), s, w);
    assert!(s.queue.paused);
    assert_eq!(s.queue.len(), 1);
}

fn resume_skips_conditional(s: &mut AppState, w: &mut Shell, buf: &Mutex<Vec<u8>>) {
    let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    handle_key(ctrl_x, s, w);
    assert!(s.queue.is_empty());
    assert_eq!(&*buf.lock().unwrap(), b"");
    assert!(s.status.contains("skipped chained item"));
}

#[test]
fn new_queue_has_no_predecessor_when_skipped_and_restored() {
    let mut s = make_state();
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Shell = Box::new(VecWriter(buf.clone()));
    lifecycle::command_ended(&mut s, Some(0));
    handle_command_end(&mut s, Some(0), &mut w);
    build_conditional_queue(&mut s, &mut w);
    resume_skips_conditional(&mut s, &mut w, &buf);

    let alt_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::ALT);
    handle_key(alt_u, &mut s, &mut w);
    assert!(s.queue.paused);
    resume_skips_conditional(&mut s, &mut w, &buf);
}

#[test]
fn new_queue_has_no_predecessor_when_cleared_and_restored() {
    let mut s = make_state();
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Shell = Box::new(VecWriter(buf.clone()));
    lifecycle::command_ended(&mut s, Some(0));
    handle_command_end(&mut s, Some(0), &mut w);
    build_conditional_queue(&mut s, &mut w);
    clear_and_restore(&mut s, &mut w);
    resume_skips_conditional(&mut s, &mut w, &buf);
}

/// `echo old` waits, paused, behind a command that then succeeds.
fn pause_behind_successful_command(s: &mut AppState, w: &mut Shell) {
    s.command_started_at = Some(Instant::now() - panel_delay());
    s.queue.push("echo old", true);
    s.queue_dirty = true;
    handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        s,
        w,
    );
    lifecycle::command_ended(s, Some(0));
    assert!(!handle_command_end(s, Some(0), w));
}

#[test]
fn new_queue_does_not_inherit_the_predecessor_of_a_cleared_one() {
    let mut s = make_state();
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Shell = Box::new(VecWriter(buf.clone()));
    pause_behind_successful_command(&mut s, &mut w);
    let ctrl_k = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);
    handle_key(ctrl_k, &mut s, &mut w);
    handle_key(ctrl_k, &mut s, &mut w);

    build_conditional_queue(&mut s, &mut w);
    clear_and_restore(&mut s, &mut w);
    resume_skips_conditional(&mut s, &mut w, &buf);
}

/// Pause behind a success, use the shell directly through F2, then resume.
/// No command-end marker follows the input, as when the shell rejects a line.
fn resume_after_shell_input(input: impl FnOnce(&mut AppState, &mut Shell)) -> (AppState, Vec<u8>) {
    let mut s = make_state();
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Shell = Box::new(VecWriter(buf.clone()));
    pause_behind_successful_command(&mut s, &mut w);

    let f2 = KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE);
    handle_key(f2, &mut s, &mut w);
    assert!(s.manual_passthrough);
    input(&mut s, &mut w);
    handle_key(f2, &mut s, &mut w);
    assert!(!s.manual_passthrough);
    assert!(s.queue.paused);
    assert_eq!(s.queue.len(), 1);

    buf.lock().unwrap().clear();
    let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    handle_key(ctrl_x, &mut s, &mut w);
    assert!(s.queue.is_empty());
    let output = buf.lock().unwrap().clone();
    (s, output)
}

#[test]
fn resume_after_line_typed_in_passthrough_does_not_reuse_earlier_success() {
    let (s, output) = resume_after_shell_input(|s, w| {
        for code in "echo )".chars().map(KeyCode::Char).chain([KeyCode::Enter]) {
            handle_key(KeyEvent::new(code, KeyModifiers::NONE), s, w);
        }
    });
    assert_eq!(output, b"");
    assert!(s.status.contains("skipped chained item"));
}

#[test]
fn resume_after_line_pasted_in_passthrough_does_not_reuse_earlier_success() {
    let (s, output) = resume_after_shell_input(|s, w| handle_paste("echo )\n".into(), s, w));
    assert_eq!(output, b"");
    assert!(s.status.contains("skipped chained item"));
}

#[test]
fn resume_after_prompt_without_command_end_does_not_reuse_earlier_success() {
    use crate::osc133::Event;
    for (shell, rejected_line) in [
        (ShellKind::Bash, true),
        (ShellKind::Bash, false),
        (ShellKind::Zsh, true),
        (ShellKind::Zsh, false),
    ] {
        let (mut s, mut screen) = bash_state_and_screen();
        s.shell_kind = shell;
        s.wait_for_bash_prompt = shell == ShellKind::Bash;
        let buf = Arc::new(Mutex::new(Vec::new()));
        let mut w: Shell = Box::new(VecWriter(buf.clone()));
        s.queue.push("echo done", true);
        s.queue.paused = true;
        s.queue_dirty = true;
        // Only Bash also marks the end of its prompt.
        let prompt = || {
            let end = (shell == ShellKind::Bash).then_some(Event::PromptEnd);
            std::iter::once(Event::PromptStart).chain(end)
        };
        let finished = [
            Event::CommandStart,
            Event::CommandEnd { exit_code: Some(0) },
        ];
        send_markers(
            finished.into_iter().chain(prompt()),
            &mut s,
            &mut screen,
            &mut w,
        );

        let f2 = KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE);
        handle_key(f2, &mut s, &mut w);
        if rejected_line {
            // Bash and Zsh can both submit a line with Ctrl-O.
            handle_paste("echo )".into(), &mut s, &mut w);
            let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
            handle_key(ctrl_o, &mut s, &mut w);
            send_markers(prompt(), &mut s, &mut screen, &mut w);
        }
        handle_key(f2, &mut s, &mut w);
        buf.lock().unwrap().clear();
        let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        handle_key(ctrl_x, &mut s, &mut w);

        assert!(s.queue.is_empty());
        let ran = !buf.lock().unwrap().is_empty();
        assert_eq!(ran, !rejected_line, "{shell:?}");
    }
}

#[test]
fn idle_conditional_draft_follows_the_last_command() {
    for (exit, expected) in [(0, "echo done\n"), (1, "")] {
        let mut s = make_state();
        let buf = Arc::new(Mutex::new(Vec::new()));
        let mut w: Shell = Box::new(VecWriter(buf.clone()));
        lifecycle::command_ended(&mut s, Some(exit));
        handle_command_end(&mut s, Some(exit), &mut w);

        let ctrl_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL);
        handle_key(ctrl_q, &mut s, &mut w);
        handle_paste("echo done".into(), &mut s, &mut w);
        for key in [
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT),
            ctrl_q,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        ] {
            handle_key(key, &mut s, &mut w);
        }
        assert!(s.queue.is_empty());
        assert_eq!(String::from_utf8_lossy(&buf.lock().unwrap()), expected);
    }
}

#[test]
fn resume_after_passthrough_without_a_submitted_line_keeps_success() {
    let (_, output) = resume_after_shell_input(|s, w| {
        for code in [KeyCode::Char('l'), KeyCode::Backspace] {
            handle_key(KeyEvent::new(code, KeyModifiers::NONE), s, w);
        }
    });
    assert_eq!(output, b"echo old\n");
}

#[test]
fn paused_queue_keeps_its_predecessor_when_cleared_and_restored() {
    let mut s = make_state();
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Shell = Box::new(VecWriter(buf.clone()));
    pause_behind_successful_command(&mut s, &mut w);
    clear_and_restore(&mut s, &mut w);
    handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );
    assert_eq!(&*buf.lock().unwrap(), b"echo old\n");
}

#[test]
fn ctrl_x_starts_built_queue_without_extra_toggle() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    s.force_queue = true;
    s.queue.push("echo start", false);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    toggle_queue_pause(&mut s, &mut w);
    assert_eq!(&*buf.lock().unwrap(), b"echo start\n");
    assert!(!s.force_queue);
    assert!(!s.queue.paused);
    assert!(matches!(s.shell_state, ShellState::Running));
}

#[test]
fn ctrl_x_at_an_empty_prompt_is_absorbed() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    s.command_started_at = None;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

    handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );

    assert!(buf.lock().unwrap().is_empty());
    assert_eq!(s.status, "Nothing queued · Ctrl-Q opens the queue");
}

#[test]
fn ctrl_x_forwarding_can_be_configured_or_preserved_for_a_prompt_chord() {
    for configure_forwarding in [false, true] {
        let mut s = make_state();
        s.shell_state = ShellState::AtPrompt;
        s.command_started_at = None;
        s.config.keys.forward_ctrl_x = configure_forwarding;
        if !configure_forwarding {
            for c in "echo ".chars() {
                s.prompt
                    .on_key(&KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            }
        }
        let buf = Arc::new(Mutex::new(Vec::new()));
        let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));

        handle_key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            &mut s,
            &mut w,
        );

        assert_eq!(&*buf.lock().unwrap(), b"\x18");
    }
}

#[test]
fn ctrl_x_reaches_the_shell_while_the_prompt_contents_are_uncertain() {
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn plain(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    let (up, tab, f2) = (
        plain(KeyCode::Up),
        plain(KeyCode::Tab),
        plain(KeyCode::F(2)),
    );
    let cases: [(&str, &[KeyEvent], &[u8]); 5] = [
        ("history", &[up], b"\x1b[A\x18\x05"),
        ("completion", &[tab], b"\t\x18\x05"),
        // Ctrl-U at the start of a recalled line erases nothing.
        (
            "kill at line start",
            &[up, ctrl('a'), ctrl('u')],
            b"\x1b[A\x01\x15\x18\x05",
        ),
        (
            "typed past the open queue",
            &[ctrl('q'), f2, plain(KeyCode::Char('l')), f2, ctrl('q')],
            b"l\x18\x05",
        ),
        // Ctrl-C leaves a fresh line, so only Ctrl-E gets through.
        ("cancelled", &[up, ctrl('c')], b"\x1b[A\x03\x05"),
    ];
    for (name, keys, forwarded) in cases {
        let mut s = make_state();
        s.shell_state = ShellState::AtPrompt;
        let buf = Arc::new(Mutex::new(Vec::new()));
        let mut w: Shell = Box::new(VecWriter(buf.clone()));
        for key in keys.iter().copied().chain([ctrl('x'), ctrl('e')]) {
            handle_key(key, &mut s, &mut w);
        }
        assert_eq!(&*buf.lock().unwrap(), forwarded, "{name}");

        s.prompt.new_prompt();
        buf.lock().unwrap().clear();
        handle_key(ctrl('x'), &mut s, &mut w);
        assert!(buf.lock().unwrap().is_empty(), "{name}: new prompt");
    }
}

#[test]
fn ctrl_x_reaches_the_shell_after_a_paste_past_the_open_queue() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    s.manual_passthrough = true;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Shell = Box::new(VecWriter(buf.clone()));
    handle_paste("ls".into(), &mut s, &mut w);
    s.manual_passthrough = false;
    handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &mut s,
        &mut w,
    );
    assert_eq!(&*buf.lock().unwrap(), b"ls\x18");
}

#[test]
fn running_an_idle_draft_captures_immediate_followup_typing() {
    let mut s = make_state();
    s.shell_state = ShellState::AtPrompt;
    s.command_started_at = None;
    s.editor.insert_str("sleep 2");
    let buf = Arc::new(Mutex::new(Vec::new()));
    let mut w: Box<dyn Write + Send> = Box::new(VecWriter(buf.clone()));
    handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    handle_key(
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        &mut s,
        &mut w,
    );
    assert_eq!(&*buf.lock().unwrap(), b"sleep 2\n");
    assert_eq!(s.editor.buffer, "e");
}

#[test]
fn terminal_reset_anchors_following_output_at_home() {
    let mut cursor = crate::cursor_tracker::CursorTracker::new(80, 10);
    cursor.feed(b"\x1b[4;7H\x1bcfirst");
    assert_eq!(cursor.position(), (5, 0));
}

#[test]
fn unknown_sgr_codes_allow_following_resets_and_colors() {
    let mut cursor = crate::cursor_tracker::CursorTracker::new(80, 10);
    cursor.feed(b"\x1b[31m\x1b[999;0mfirst");
    assert_eq!(cursor.shell_style().next(), None);
    cursor.feed(b"\x1b[999;32msecond");
    assert_eq!(cursor.shell_style().collect::<Vec<_>>(), [b"\x1b[32m"]);
}

#[test]
fn private_cursor_restore_recovers_position_and_rendition() {
    let mut cursor = crate::cursor_tracker::CursorTracker::new(80, 10);
    cursor.feed(b"\x1b[3;4H\x1b[?1048h\x1b[31m\x1b[H");
    cursor.feed(b"\x1b[?1048lfirst");
    assert_eq!(cursor.shell_style().next(), None);
    assert_eq!(cursor.position(), (8, 2));
    cursor.feed(b"\x1b[32m\x1b[?1048h\x1b[0m\x1b[?1048l");
    assert_eq!(cursor.shell_style().collect::<Vec<_>>(), [b"\x1b[32m"]);
}

#[test]
fn padded_color_selectors_preserve_trailing_style_reset() {
    for color in ["38;05;196", "48;02;255;0;0", "58;005;42"] {
        let mut cursor = crate::cursor_tracker::CursorTracker::new(80, 10);
        cursor.feed(format!("\x1b[31m\x1b[{color};0mfirst").as_bytes());
        assert_eq!(cursor.shell_style().next(), None, "{color}");
    }
}

#[test]
fn long_sgr_keeps_trailing_resets_and_colors() {
    let mut cursor = crate::cursor_tracker::CursorTracker::new(80, 10);
    cursor.feed(format!("\x1b[{}31", "0".repeat(62)).as_bytes());
    cursor.feed(b";0mfirst");
    assert_eq!(cursor.shell_style().next(), None);
    cursor.feed(format!("\x1b[{}32m", "31;".repeat(24)).as_bytes());
    assert_eq!(cursor.shell_style().collect::<Vec<_>>(), [b"\x1b[32m"]);
}

#[test]
fn csi_restore_recovers_position_and_rendition() {
    let mut cursor = crate::cursor_tracker::CursorTracker::new(80, 10);
    cursor.feed(b"\x1b[3;4H\x1b[s\x1b[31m\x1b[H\x1b[ufirst");
    assert_eq!(cursor.shell_style().next(), None);
    assert_eq!(cursor.position(), (8, 2));
    cursor.feed(b"\x1b[32m\x1b[s\x1b[0m\x1b[u");
    assert_eq!(cursor.shell_style().collect::<Vec<_>>(), [b"\x1b[32m"]);
}

#[test]
fn nul_inside_csi_preserves_colors_and_resets() {
    let mut cursor = crate::cursor_tracker::CursorTracker::new(80, 10);
    cursor.feed(b"\x1b[31m\x1b[0\x00mfirst");
    assert_eq!(cursor.shell_style().next(), None);
    cursor.feed(b"\x1b[3\x002msecond");
    assert_eq!(cursor.shell_style().collect::<Vec<_>>(), [b"\x1b[32m"]);
}

#[test]
fn shell_escape_controls_keep_cursor_and_color_in_sync() {
    let mut cursor = crate::cursor_tracker::CursorTracker::new(80, 10);
    cursor.feed(b"\x1b[31m\x1b");
    cursor.feed(b"\x00[0mfirst");
    assert_eq!(cursor.shell_style().next(), None);
    assert_eq!(cursor.position(), (5, 9));
    cursor.feed(b"\x1b\x07[32msecond");
    assert_eq!(cursor.shell_style().collect::<Vec<_>>(), [b"\x1b[32m"]);
    assert_eq!(cursor.position(), (11, 9));
}

#[test]
fn shell_escape_cancellation_resumes_after_control_strings() {
    for string in ["\x1b]0;title", "\x1bPdata", "\x1b_hidden"] {
        for cancel in [0x18, 0x1a] {
            let mut cursor = crate::cursor_tracker::CursorTracker::new(80, 10);
            cursor.feed(b"\x1b[31m");
            cursor.feed(string.as_bytes());
            cursor.feed(&[cancel]);
            cursor.feed(b"\x1b[0mfirst");
            assert_eq!(cursor.shell_style().next(), None);
            assert_eq!(cursor.position(), (5, 9));
            cursor.feed(b"\x1b[32msecond");
            assert_eq!(cursor.shell_style().collect::<Vec<_>>(), [b"\x1b[32m"]);
        }
    }
}

#[test]
fn nested_rendition_pops_restore_only_selected_colors() {
    let mut cursor =
        crate::cursor_tracker::CursorTracker::new(80, 10).with_xterm_version("XTerm(390)");
    cursor.feed(b"\x1b[31;44m\x1b[30#");
    cursor.feed(b"{\x1b[32;45m\x1b[#p\x1b[0m\x1b[#q");
    assert_eq!(
        cursor.shell_style().collect::<Vec<_>>(),
        [b"\x1b[32m", b"\x1b[45m"]
    );
    cursor.feed(b"\x1b[#}\x1b[#}");
    assert_eq!(
        cursor.shell_style().collect::<Vec<_>>(),
        [b"\x1b[45m", b"\x1b[31m"]
    );
}

#[test]
fn selective_pop_keeps_cancelled_attributes_off() {
    for (attribute, reset) in [
        (1, 22),
        (2, 22),
        (3, 23),
        (4, 24),
        (5, 25),
        (7, 27),
        (8, 28),
        (9, 29),
        (21, 24),
    ] {
        let mut cursor =
            crate::cursor_tracker::CursorTracker::new(80, 10).with_xterm_version("XTerm(390)");
        cursor.feed(
            format!("\x1b[{attribute};{reset}m\x1b[{attribute}#{{\x1b[0m\x1b[#}}first").as_bytes(),
        );
        assert_eq!(cursor.shell_style().next(), None, "attribute {attribute}");
    }
}

fn terminal_cursor() -> crate::cursor_tracker::CursorTracker {
    crate::cursor_tracker::CursorTracker::new(100, 30).with_xterm_version("")
}

#[test]
fn oversized_scroll_region_homes_the_cursor() {
    for (region, position) in [("1;999", (0, 0)), ("40;999", (3, 4))] {
        let mut cursor = terminal_cursor();
        cursor.feed(format!("\x1b[5;4H\x1b[{region}r").as_bytes());
        assert_eq!(cursor.position(), position, "{region}");
    }
}

#[test]
fn escape_line_moves_and_back_tabs_are_followed() {
    for (movement, position) in [
        ("\n\x1bM", (3, 4)),
        ("\x1bD", (3, 5)),
        ("\x1bE", (0, 5)),
        ("\t\x1b[Z", (0, 4)),
        ("\t\t\x1b[Z", (8, 4)),
        ("\t\t\x1b[9Z", (0, 4)),
        ("\x1b[20`", (19, 4)),
    ] {
        let mut cursor = terminal_cursor();
        cursor.feed(format!("\x1b[5;4H{movement}").as_bytes());
        assert_eq!(cursor.position(), position, "{movement:?}");
    }
}

#[test]
fn line_moves_stop_at_the_scroll_region() {
    for (row, movement, end) in [
        (6, "\n", 6),
        (6, "\x1bD", 6),
        (6, "\x1b[9B", 6),
        (3, "\x1bM", 3),
        (3, "\x1b[9A", 3),
        (2, "\x1bM", 1),
        (7, "\n", 8),
        (30, "\n", 30),
    ] {
        let mut cursor = terminal_cursor();
        cursor.feed(format!("\x1b[3;6r\x1b[{row};1H{movement}").as_bytes());
        assert_eq!(cursor.position(), (0, end - 1), "{row} {movement:?}");
    }

    let mut cursor = terminal_cursor();
    cursor.feed(b"\x1b[3;6r\x1b[5;1H");
    cursor.feed(&[b'x'; 350]);
    assert_eq!(cursor.position(), (50, 5));
}

#[test]
fn ambiguous_cursor_restore_replays_only_certain_colors() {
    let red: &[&[u8]] = &[b"\x1b[31m"];
    for (sequence, expected) in [
        // One slot replaces red, separate slots keep it.
        ("\x1b[31m\x1b7\x1b[0m\x1b[s\x1b8", &[][..]),
        ("\x1b7\x1b[31m\x1b[s\x1b8", &[]),
        ("\x1b[31m\x1b7\x1b[1m\x1b[s\x1b8", red),
        // Terminals disagree on whether CSI u restores the rendition.
        ("\x1b[s\x1b[31m\x1b[u", &[]),
        ("\x1b[31m\x1b[s\x1b[0m\x1b[u", &[]),
        ("\x1b[31m\x1b[s\x1b[1m\x1b[u", red),
        // The child's restore itself is never replayed.
        ("\x1b[s\x1b[u\x1b(0", &[]),
    ] {
        let mut cursor = terminal_cursor();
        cursor.feed(sequence.as_bytes());
        assert_eq!(
            cursor.shell_style().collect::<Vec<_>>(),
            expected,
            "{sequence:?}"
        );
    }
}

#[test]
fn tmux_keeps_the_1049_cursor_apart_from_the_saved_cursor() {
    let sequence = b"\x1b[5;1H\x1b[31m\x1b7\x1b[10;1H\x1b[32m\x1b[?1049h\x1b[H\x1b[0m\x1b[?1049l";
    for (term, in_tmux, row, color) in [
        ("tmux-256color", false, 4, b"\x1b[31m"),
        ("screen", false, 4, b"\x1b[31m"),
        ("xterm-256color", true, 4, b"\x1b[31m"),
        ("xterm-256color", false, 9, b"\x1b[32m"),
    ] {
        let mut cursor = terminal_cursor().with_multiplexer(term, in_tmux);
        cursor.feed(sequence);
        assert_eq!(cursor.position(), (0, 9), "{term}");
        assert_eq!(cursor.shell_style().collect::<Vec<_>>(), [b"\x1b[32m"]);
        cursor.feed(b"\x1b8");
        assert_eq!(cursor.position(), (0, row), "{term}");
        assert_eq!(cursor.shell_style().collect::<Vec<_>>(), [color]);
    }
}

#[test]
fn tmux_shares_one_saved_cursor_between_buffers() {
    let mut cursor = terminal_cursor().with_multiplexer("tmux-256color", false);
    cursor.feed(b"\x1b[5;1H\x1b7\x1b[?1049h\x1b[7;3H\x1b[31m\x1b7\x1b[?1049l\x1b8");
    assert_eq!(cursor.position(), (2, 6));
    assert_eq!(cursor.shell_style().collect::<Vec<_>>(), [b"\x1b[31m"]);
}

#[test]
fn repeated_1049_exit_leaves_the_shell_cursor_alone() {
    let red = b"\x1b[31m\x1b[5;1H\x1b[?1049h\x1b[?1049l\x1b[0mfirst\r\nlast\r\n\x1b[?1049l";
    // xterm and tmux restore even outside the alternate screen. Others ignore
    // it, so a terminal we cannot identify must not move or gain a color.
    for (version, term, in_tmux, row, restored) in [
        ("", "xterm-256color", false, 6, false),
        ("", "alacritty", false, 6, false),
        ("", "screen", false, 6, false),
        ("XTerm(390)", "xterm-256color", false, 4, true),
        ("", "tmux-256color", false, 4, true),
        ("", "screen", true, 4, true),
    ] {
        let mut cursor = crate::cursor_tracker::CursorTracker::new(100, 30)
            .with_xterm_version(version)
            .with_multiplexer(term, in_tmux);
        cursor.feed(red);
        assert_eq!(cursor.position(), (0, row), "{version} {term}");
        assert_eq!(cursor.shell_style().next().is_some(), restored, "{term}");
    }
}

#[test]
fn private_cursor_save_is_ignored_where_alacritty_ignores_it() {
    let sequence = b"\x1b[5;1H\x1b[31m\x1b[?1048h\x1b[0m\x1b[10;1H\x1b[?1048lfirst";
    for (term, row) in [("xterm-256color", 4), ("alacritty", 9)] {
        let mut cursor = terminal_cursor().with_multiplexer(term, false);
        cursor.feed(sequence);
        assert_eq!(cursor.position(), (5, row), "{term}");
        assert_eq!(cursor.shell_style().next(), None, "{term}");
    }
}

#[test]
fn origin_mode_homes_and_offsets_the_cursor() {
    for (sequence, position) in [
        ("\x1b[?6h\x1b[?6l", (0, 0)),
        ("\x1b[3;6r\x1b[?6h", (0, 2)),
        ("\x1b[3;6r\x1b[?6h\x1b[2;4H", (3, 3)),
        ("\x1b[3;6r\x1b[?6h\x1b[20d", (0, 5)),
        ("\x1b[3;6r\x1b[?6h\x1b[4;7r", (0, 3)),
        ("\x1b[3;6r\x1b[?6h\x1b7\x1b[?6l\x1b8\x1b[2H", (0, 3)),
        ("\x1b[3;6r\x1b[?6h\x1b[!p\x1b[2H", (0, 1)),
        ("\x1b[3;6r\x1b[?6h\x1b[?6l\x1b[2H", (0, 1)),
    ] {
        let mut cursor = terminal_cursor();
        cursor.feed(format!("\x1b[5;4H{sequence}").as_bytes());
        assert_eq!(cursor.position(), position, "{sequence:?}");
    }
}

#[test]
fn tabs_repeats_and_alignment_move_the_cursor() {
    for (movement, position) in [
        ("\x1b[I", (8, 4)),
        ("\x1b[2I", (16, 4)),
        ("\x1b[99I", (99, 4)),
        ("\x1b[3a", (6, 4)),
        ("\x1b[3e", (3, 7)),
        ("x\x1b[3b", (7, 4)),
        ("漢\x1b[3b", (11, 4)),
        ("x\x1b[100b", (4, 5)),
        ("\x1b#8", (0, 0)),
        ("\x1b#6", (3, 4)),
        ("\x1b(8", (3, 4)),
    ] {
        let mut cursor = terminal_cursor();
        cursor.feed(format!("\x1b[5;4H{movement}").as_bytes());
        assert_eq!(cursor.position(), position, "{movement:?}");
    }
}

#[test]
fn multiplexer_passthrough_never_moves_or_colors_the_shell() {
    for (term, in_tmux) in [
        ("tmux-256color", false),
        ("xterm-256color", true),
        ("screen", false),
    ] {
        for payload in [
            "\x1bPtmux;\x1b\x1b[5;4H\x1b\x1b[31m\x1b\\",
            // Neither multiplexer lets CAN or SUB cancel the payload.
            "\x1bPtmux;\x18\x1b[5;4H\x1a\x1b[31m\x1b\\",
        ] {
            let mut cursor = terminal_cursor().with_multiplexer(term, in_tmux);
            cursor.feed(format!("\x1b[H{payload}first").as_bytes());
            assert_eq!(cursor.position(), (5, 0), "{term} {payload:?}");
            assert_eq!(cursor.shell_style().next(), None, "{term} {payload:?}");
        }
    }
}

#[test]
fn tmux_passthrough_ends_only_at_an_undoubled_terminator() {
    for (payload, position) in [
        // A nested string arrives with its own terminator's ESC doubled.
        ("\x1bPtmux;\x1b\x1bPq\x1b\x1b\\hidden\x1b\\", (5, 0)),
        // Before the payload starts, ESC still cancels the string.
        ("\x1bP\x1b[5;4H", (8, 4)),
    ] {
        let mut cursor = terminal_cursor().with_multiplexer("tmux-256color", false);
        cursor.feed(format!("\x1b[H{payload}first").as_bytes());
        assert_eq!(cursor.position(), position, "{payload:?}");
    }
}

#[test]
fn multiplexer_window_titles_do_not_move_the_cursor() {
    for term in ["tmux-256color", "screen"] {
        let mut cursor = terminal_cursor().with_multiplexer(term, false);
        cursor.feed(b"\x1b[H\x1bktitle\x1b\\first");
        assert_eq!(cursor.position(), (5, 0), "{term}");
    }
    // screen reads a stray escape inside a title as part of it.
    let mut cursor = terminal_cursor().with_multiplexer("screen", false);
    cursor.feed(b"\x1b[H\x1b]0;a\x1b[5;4Hb\x07first");
    assert_eq!(cursor.position(), (5, 0));
}

#[test]
fn kitty_strings_end_only_at_a_terminator() {
    for string in [
        "\x1b]0;a\x1b[5;4H\x1b[31mb\x07",
        "\x1b]0;a\x1b[31mb\x1b\\",
        "\x1b]0;a\x1b\x07",
        "\x1bPa\x1b[31mb\x1b\\",
        "\x1b_a\x1b[31mb\x1b\x1b\\",
        "\x1b_a\x18\x1b[31mb\x07",
    ] {
        let mut cursor = terminal_cursor().with_multiplexer("xterm-kitty", false);
        cursor.feed(format!("\x1b[H{string}first").as_bytes());
        assert_eq!(cursor.position(), (5, 0), "{string:?}");
        assert_eq!(cursor.shell_style().next(), None, "{string:?}");
    }
}

#[test]
fn uncertain_rendition_pops_keep_only_certain_colors() {
    let red: &[&[u8]] = &[b"\x1b[31m"];
    for (sequence, term, expected) in [
        ("\x1b[#{\x1b[31m\x1b[#}", "xterm-256color", &[][..]),
        ("\x1b[31m\x1b[#{\x1b[0m\x1b[#}", "xterm-256color", &[]),
        ("\x1b[31m\x1b[#{\x1b[1m\x1b[#}", "xterm-256color", red),
        ("\x1b[31m\x1b[#p\x1b[32m\x1b[#q", "xterm-256color", &[]),
        // A selective pop leaves the other attributes alone everywhere.
        ("\x1b[31#{\x1b[31;44m\x1b[#}", "xterm-256color", red),
        // Nothing was pushed, so there is nothing to disagree about.
        ("\x1b[31m\x1b[#}", "xterm-256color", red),
        // These are known to ignore the stack.
        ("\x1b[#{\x1b[31m\x1b[#}", "alacritty", red),
        ("\x1b[#{\x1b[31m\x1b[#}", "tmux-256color", red),
        ("\x1b[#{\x1b[31m\x1b[#}", "screen", red),
    ] {
        let mut cursor = terminal_cursor().with_multiplexer(term, false);
        cursor.feed(sequence.as_bytes());
        assert_eq!(
            cursor.shell_style().collect::<Vec<_>>(),
            expected,
            "{term} {sequence:?}"
        );
    }
}

#[test]
fn tmux_repeats_only_directly_after_a_character() {
    for (sequence, col) in [
        ("x\x1b[3b", 4),
        ("x\r\x1b[3b", 0),
        ("x\x18\x1b[3b", 1),
        ("x\x1b[0m\x1b[3b", 1),
        ("x\x1b(B\x1b[3b", 1),
        ("x\x1b[3b\x1b[3b", 4),
        // A title ended by BEL keeps the character, one ended by ESC \ does not.
        ("x\x1b]0;title\x07\x1b[3b", 4),
        ("x\x1b]0;title\x1b\\\x1b[3b", 1),
    ] {
        let mut cursor = terminal_cursor().with_multiplexer("tmux-256color", false);
        cursor.feed(format!("\x1b[H{sequence}").as_bytes());
        assert_eq!(cursor.position(), (col, 0), "{sequence:?}");
    }
}

#[test]
fn lines_are_clipped_while_autowrap_is_off() {
    let line = "x".repeat(120);
    for (sequence, position) in [
        (format!("\x1b[?7l{line}"), (99, 0)),
        (format!("\x1b[?7l{line}\x1b[?7h\rfirst"), (5, 0)),
        ("\x1b[?7l\x1b[1;99Hx\x1b[50b".into(), (99, 0)),
        ("\x1b[?7l\x1b[1;100H漢漢".into(), (99, 0)),
        // Only the wrap is lost, line feeds still move down.
        (format!("\x1b[?7l{line}\r\n{line}\r\n"), (0, 2)),
        // The mode survives a cursor restore, but not a reset.
        (format!("\x1b7\x1b[?7l\x1b8{line}"), (99, 0)),
        (format!("\x1b[?7l\x1bc{line}"), (20, 1)),
        (format!("\x1b[?7l\x1b[!p{line}"), (20, 1)),
    ] {
        let mut cursor = terminal_cursor();
        cursor.feed(format!("\x1b[H{sequence}").as_bytes());
        assert_eq!(cursor.position(), position, "{sequence:?}");
    }
}

#[test]
fn clipped_line_wraps_again_once_autowrap_returns() {
    // Multiplexers stay on the last cell, others wait beyond it to wrap.
    for (term, position) in [
        ("xterm-256color", (1, 1)),
        ("tmux-256color", (99, 0)),
        ("screen", (99, 0)),
    ] {
        let mut cursor = terminal_cursor().with_multiplexer(term, false);
        cursor.feed(format!("\x1b[H\x1b[?7l{}\x1b[?7hy", "x".repeat(120)).as_bytes());
        assert_eq!(cursor.position(), position, "{term}");
    }
}
