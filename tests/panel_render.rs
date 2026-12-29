use cmdq::queue;
use queue::Queue;

#[allow(dead_code)]
#[path = "../src/panel.rs"]
mod panel;

fn running(queue: &Queue) -> panel::PanelState<'_> {
    panel::PanelState {
        queue,
        running: true,
        force_queue: false,
        passthrough_to_child: false,
        child_input_prompt: false,
        input_buffer: "",
        input_cursor: 0,
        editing_index: None,
        conditional: false,
        shell_input: false,
        activity: None,
        can_recover: false,
        status: "",
        status_kind: panel::StatusKind::Notice,
        pending_quit: false,
        pending_clear: false,
        show_help: false,
        max_queue_visible: 8,
    }
}

fn render(view: &panel::PanelState<'_>, cols: u16) -> String {
    crossterm::style::force_color_output(true);
    let mut out = Vec::new();
    panel::paint(
        &mut out,
        view,
        panel::panel_height(view, 40),
        40,
        cols,
        true,
        (0, 0),
    )
    .unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn commands_and_placeholders_follow_terminal_foreground() {
    let mut queue = Queue::new();
    queue.push("./test", false);
    let output = render(&running(&queue), 100);
    assert!(output.contains("\x1b[39m\x1b[1m ›  ./test"));
    assert!(output.contains("\x1b[2mNext command…"));
    assert!(output.contains("\x1b[2m──"));
}

#[test]
fn only_primary_shortcut_is_bold() {
    let mut queue = Queue::new();
    queue.push("./test", false);
    let output = render(&running(&queue), 100);
    assert!(output.contains("\x1b[1mCtrl-X"));
    assert!(output.contains("\x1b[39mF2"));
    assert!(output.contains("\x1b[39mF1"));
    assert!(output.contains("\x1b[2m Help"));
}

#[test]
fn conditional_commands_align_while_editing() {
    let mut queue = Queue::new();
    queue.push("test", true);
    let mut view = running(&queue);
    view.editing_index = Some(0);
    view.input_buffer = "test";
    view.conditional = true;
    for (cols, prefix) in [(23, " ✎  if success "), (22, " ✎  if ✓ "), (15, "✎ if ✓ ")] {
        let output = render(&view, cols);
        assert_eq!(output.matches(prefix).count(), 2, "{output:?}");
    }
}

#[test]
fn help_reserves_and_reflows_only_painted_rows() {
    let queue = Queue::new();
    let mut view = running(&queue);
    view.show_help = true;
    assert_eq!(panel::panel_height(&view, 40), 21);
    assert_eq!(panel::panel_height(&view, 10), 8);
    assert_eq!(panel::reflowed_panel_height(&view, 21, 100, 80), 22);
}

#[test]
fn conditional_wide_draft_leaves_cursor_after_last_character() {
    let mut queue = Queue::new();
    let draft = "echo漢字漢字";
    queue.push(draft, true);
    let mut view = running(&queue);
    view.editing_index = Some(0);
    view.input_buffer = draft;
    view.input_cursor = draft.len();
    view.conditional = true;
    let output = render(&view, 21);
    assert_eq!(output.matches(" ✎  if ✓ ").count(), 2);
    assert!(output.contains("…ho漢字漢字"), "{output:?}");
    assert!(output.ends_with("\x1b[40;21H\x1b[?25h"), "{output:?}");
}

#[test]
fn conditional_wide_draft_fits_with_cursor_inside() {
    let queue = Queue::new();
    let mut view = running(&queue);
    view.input_buffer = "echo漢字";
    view.conditional = true;
    for (width, cursor, column) in [
        (23, 0, 16),
        (23, "echo漢".len(), 22),
        (22, 0, 10),
        (22, "echo漢".len(), 16),
    ] {
        view.input_cursor = cursor;
        let output = render(&view, width);
        assert!(output.contains("echo漢字"), "{output:?}");
        assert!(
            output.ends_with(&format!("\x1b[40;{column}H\x1b[?25h")),
            "{output:?}"
        );
    }
}

#[test]
fn conditional_draft_scrolls_by_whole_emoji_after_resize() {
    let queue = Queue::new();
    let mut view = running(&queue);
    view.input_buffer = "abcdef👩‍💻";
    view.input_cursor = view.input_buffer.len();
    view.conditional = true;
    for (cols, text) in [(24, "abcdef👩‍💻"), (23, "…cdef👩‍💻")] {
        let output = render(&view, cols);
        assert!(output.contains(text), "{output:?}");
        assert!(
            output.ends_with(&format!("\x1b[40;{cols}H\x1b[?25h")),
            "{output:?}"
        );
    }
}
