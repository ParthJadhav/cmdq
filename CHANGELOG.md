# Changelog

## 0.5.0 - 2026-12-30

### Fixed

- Zsh on macOS keeps its history when `.zshrc` does not set `HISTFILE`. Earlier
  commands were missing, and the session's own were deleted on exit.
- Bash integration works when an existing `PROMPT_COMMAND` ends in `;`. It used
  to cause a syntax error at each prompt that disabled the queue and the user's
  own hook.
- Pasting several lines at a Bash 5.1+ prompt waits for Enter after a command
  has run, not only at the first prompt. The lines used to run at once.
- The queue panel stays closed after zsh rejects a line such as `echo )`. It
  used to open with nothing running and take the keys meant for the shell.
- Answers to `(y/n)` prompts, such as `overwrite b? (y/n [n])` from `cp -i` on
  macOS, reach the program. They used to be queued and later run as commands.
- Ctrl-D on an empty draft asks for a second press while a command is running,
  even with nothing queued. One press used to quit and stop the command. The
  panel now also says what the second press will stop or discard.
- Resuming a paused queue uses the previous command's real exit status, so an
  "only if previous succeeds" command runs after a success. It used to be
  skipped.
- Ctrl-X reaches the shell after history navigation or completion, so Up then
  Ctrl-X Ctrl-E edits the recalled command. It used to be absorbed as if the
  prompt were empty.
- Command output keeps its colour when the queue panel repaints. The rest of a
  coloured line used to lose it.
- Opening the panel no longer scrolls the command line away when the terminal
  is slow to report its cursor position at startup.
- Zsh loads your startup files in programs that outlive cmdq, such as tmux, and
  after `exec zsh` in a session more than a day old. `ZDOTDIR` used to name a
  session folder that was later deleted.
- `cmdq --install-integration` run inside a zsh session edits your own `.zshrc`
  instead of a temporary copy.
- Loops typed at a Bash prompt run much faster. A hook used to run in full for
  every command inside the loop.
- An idle session writes its lease file every 20 seconds, not every second, so
  a busy disk is less likely to delay typing.
- Bash's prompt-size reassert after a command runs after dispatch, so the shell
  never sees an extra panel-height resize while it reads a queued command.
- Session-lease peer counting ignores other sessions' in-flight temp files, so
  a session is no longer counted twice or has its temp file removed as stale.

### Changed

- Queue text uses the terminal's own foreground colour, so it is readable on
  light backgrounds. The next command is bold and secondary shortcuts are dim.
- Commands set to run only after a success stay aligned while you edit them.
- Help takes only the rows it needs, up to eight fewer than before.
- The `cmdq` binary is about a third smaller. The corrupt-queue warning on
  stderr no longer has a timestamp or colour, and a text filter in `RUST_LOG`
  (after `/`) matches plain text instead of a regular expression.

### Library API

This release breaks the `cmdq` library crate. The CLI is unchanged.

- Removed `app::run`, `app::run_with_exit_status`, `queue::default_path` and
  `Queue::pop_next_eligible`; removed `SessionLease::path`.
- `cursor_tracker`, `input`, `mode_detect`, `panel` and `pty` are no longer
  public, and neither are `shell_integration::{rc_file_for,
  integration_script_path}`, `config::default_path`, `app::Terminal` or
  `Queue::item_ids`.

## 0.4.1

### Fixed

- Multiline queue items execute as one shell evaluation, so conditional commands
  use the whole item's final exit status. Literal tabs and other control bytes
  are preserved, and commands containing NUL stay paused without partial input.
- Submitting or editing a command preserves significant leading and trailing
  whitespace. Shell integration paths preserve quotes and backslashes in Bash,
  Zsh, and Fish.
- Dispatch and persistence failures pause the queue and keep the error visible.
  Failed claim rollback retains the command in memory, including when another
  command has reused its ID.
- Queue IDs remain unique when counters wrap; snapshots with duplicate IDs are
  backed up as corrupt input. New snapshot files are readable only by their
  owner, and startup cleanup gives new sessions time to create their leases.
- Oversized terminal sequences cannot produce truncated mode or lifecycle
  events. Startup cursor queries preserve cursor-report-shaped pasted text.
- Large queues and maximum-width terminals no longer overflow panel or cursor
  calculations.
- Pin the Homebrew setup action to a valid release for installation checks.

### Changed

- Multiline and control-containing queued commands use the shell's builtin
  `eval`, preserving shell state. Command history may show their encoded form.

## 0.4.0

### Added

- TOML configuration at `~/.config/cmdq/config.toml`, with environment
  overrides for the panel delay, maximum visible queue rows, and Ctrl-X
  forwarding behavior.
- `cmdq config --print` and `--config <path>` for inspecting effective
  settings and their sources.
- Queue overflow summaries that report how many commands are visible or
  hidden, plus ellipses for clipped commands and notices.

### Changed

- Ctrl-X at an empty idle prompt is absorbed by default instead of arming a
  readline chord that consumes the next typed character. Readline chords are
  still preserved after prompt text is entered, and the old behavior remains
  available through configuration.
- The queue editor's Tab notice no longer advertises an unrelated shortcut.

### Fixed

- Empty per-session queue directories are removed after clean exits and
  SIGTERM. Startup also removes empty orphan directories and queue snapshots
  older than seven days while preserving active sessions and recent non-empty
  recovery data.

## 0.3.3

Includes the unreleased 0.3.0–0.3.2 changes. Those candidates were not published.

### Added

- Independent queues for each terminal session. New sessions start empty and
  leave previous snapshots and the legacy shared queue untouched.
- Recover the last deleted, cleared, or skipped batch with Alt-U. Recovery keeps
  command order, working directories, and conditions, and pauses for review.
- F2 switches between typing into a running program and the queue while keeping
  the draft and cursor. F3 dismisses persistent outcome notices.
- Clearer panel states, contextual shortcuts, overflow indicators, and visible
  execution conditions.

### Changed

- Alt-S controls conditional execution. Tab shows a completion notice instead
  of silently changing whether a command runs.
- Editing, canceling, deleting, and navigating queued items preserve the draft.
  Unsaved edits must be saved or canceled before switching items.
- Ctrl-X starts a queue built at the shell prompt with one press.
- Condensed installation and shell-setup documentation.
- Updated Rust dependencies and GitHub Actions, retaining Rust 1.88 support.

### Fixed

- Release the panel before manual queue starts and idle-draft execution, keeping
  terminal resizing ahead of command input on every dispatch path.
- Wait for Bash to finish drawing its prompt before dispatching queued commands,
  preventing readline from restoring a stale, reduced terminal height.

- Split terminal control sequences remain intact even when a program or network
  pauses between fragments; panel rendering no longer corrupts delayed sequences.

- Starting an idle draft captures immediately typed follow-up characters before
  the shell's command-start marker arrives.
- Terminal mode checks remain compatible with the updated nix dependency and
  portable-pty's separately versioned terminal flags.

### Release verification

- Bound PTY test capture and apply backpressure so continuous-output stress
  tests check interruption without overwhelming their own output parser.

- Publishing requires CI and native archive tests on macOS and Linux, both
  x64/Intel and ARM64. Rust 1.88 is tested separately.
- Real-PTY regression coverage includes editing, recovery, paste, interruption,
  resizing, direct input, interactive programs, and independent sessions.
- Generated installers are checked before publication; published shell,
  Homebrew, and crates.io installations are tested afterward on all four targets.
