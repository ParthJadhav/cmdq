//! Path A architecture tests: cmdq is *not* a terminal emulator.
//!
//! These tests boot the real `cmdq` binary inside a portable-pty and assert
//! on its output bytes — the only way to verify the architecture's actual
//! invariants (DECSTBM scrolling region, no alt-screen, escape-sequence
//! passthrough). Each test owns its full PTY setup so they can run in
//! parallel without sharing state.

mod common;

use std::io::{Read, Write};
use std::process::Command;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

const SHELL_INTEGRATION_BASH: &str = include_str!("../shell/integration.bash");

/// macOS can fail `openpty` with error -6 when two processes claim the same
/// new terminal. Every test opens one here and another inside cmdq, so only
/// one test at a time may do so.
static OPENING_PTYS: Mutex<()> = Mutex::new(());

fn cmdq_binary_path() -> std::path::PathBuf {
    common::cmdq_binary().into()
}

/// Spawn `cmdq` under bash with the project's OSC 133 integration sourced
/// from a custom HOME (so the inner shell emits prompt markers reliably).
/// Returns master PTY, child handle, and a recv stream of bytes.
struct Harness {
    home: tempfile::TempDir,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
}

impl Harness {
    fn spawn(suffix: &str) -> Self {
        Self::spawn_with_size(suffix, 30, 100)
    }

    fn spawn_with_size(suffix: &str, rows: u16, cols: u16) -> Self {
        Self::spawn_configured(suffix, rows, cols, None)
    }

    fn spawn_configured(suffix: &str, rows: u16, cols: u16, delay_ms: Option<u64>) -> Self {
        Self::spawn_terminal(suffix, rows, cols, delay_ms, "")
    }

    /// `version` is the terminal's `XTERM_VERSION`, or `tmux` or `kitty`.
    fn spawn_terminal(
        suffix: &str,
        rows: u16,
        cols: u16,
        delay_ms: Option<u64>,
        version: &str,
    ) -> Self {
        let bin = cmdq_binary_path();
        let home = tempfile::Builder::new().prefix(suffix).tempdir().unwrap();
        let tmp = home.path();
        let int_path = tmp.join("integration.bash");
        std::fs::write(&int_path, SHELL_INTEGRATION_BASH).unwrap();
        let bashrc = tmp.join(".bashrc");
        std::fs::write(
            &bashrc,
            format!("PS1='$ '\nsource \"{}\"\n", int_path.display()),
        )
        .unwrap();

        let opening = OPENING_PTYS.lock().unwrap_or_else(PoisonError::into_inner);
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();

        let mut cmd = CommandBuilder::new(bin.as_os_str());
        cmd.arg("--shell");
        cmd.arg("/bin/bash");
        cmd.env("TERM", "xterm-256color");
        // Apple's Bash otherwise prints a notice above the first prompt.
        cmd.env("BASH_SILENCE_DEPRECATION_WARNING", "1");
        cmd.env_remove("TMUX");
        cmd.env_remove("ALACRITTY_WINDOW_ID");
        cmd.env_remove("KITTY_WINDOW_ID");
        cmd.env_remove("XTERM_VERSION");
        if version == "tmux" {
            cmd.env("TMUX", "/nonexistent/tmux,1,0");
        } else if version == "kitty" {
            cmd.env("KITTY_WINDOW_ID", "1");
        } else if !version.is_empty() {
            cmd.env("XTERM_VERSION", version);
        }
        cmd.env("HOME", tmp);
        if let Some(delay) = delay_ms {
            cmd.env("CMDQ_PANEL_DELAY_MS", delay.to_string());
        }
        cmd.env("XDG_DATA_HOME", tmp.join("data"));

        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let mut buf = [0u8; 4096];
        // cmdq prints nothing until the shell's PTY is open.
        let n = reader.read(&mut buf).unwrap_or(0);
        drop(opening);
        tx.send(buf[..n].to_vec()).unwrap();
        std::thread::spawn(move || {
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });

        Self {
            home,
            master: pair.master,
            child,
            rx,
        }
    }

    /// Run the payload only after seeing the panel reservation. Keeping the
    /// script off the command line also prevents matching the shell's echo.
    fn run_after_reserve(
        &self,
        writer: &mut impl Write,
        output: &mut Vec<u8>,
        script: &str,
    ) -> usize {
        std::fs::write(self.home.path().join("payload"), script).unwrap();
        assert!(self.wait_for(output, Duration::from_secs(5), |s| s.contains(&b'$')));
        let start = output.len();
        writer
            .write_all(b"while [ ! -f \"$HOME/go\" ]; do sleep 0.02; done; . \"$HOME/payload\"\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(
            self.wait_for(output, Duration::from_secs(5), |s| {
                contains(&s[start..], b"\x1b[1;27r")
            }),
            "panel never reserved: {:?}",
            String::from_utf8_lossy(output)
        );
        std::fs::write(self.home.path().join("go"), b"").unwrap();
        start
    }

    fn writer(&self) -> Box<dyn Write + Send> {
        self.master.take_writer().unwrap()
    }

    /// Drain the byte stream until either `predicate(accum)` returns true or
    /// the deadline passes.
    fn wait_for(
        &self,
        accum: &mut Vec<u8>,
        timeout: Duration,
        mut predicate: impl FnMut(&[u8]) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match self
                .rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(b) => accum.extend_from_slice(&b),
                Err(_) => break,
            }
            if predicate(accum) {
                return true;
            }
        }
        predicate(accum)
    }

    fn drain_for(&self, accum: &mut Vec<u8>, dur: Duration) {
        let deadline = Instant::now() + dur;
        while Instant::now() < deadline {
            let chunk =
                Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now()));
            if let Ok(b) = self.rx.recv_timeout(chunk) {
                accum.extend_from_slice(&b);
            }
        }
    }

    fn shutdown(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Only judge startup once the shell is live. An empty capture would pass
/// the negative alt-screen assertions on its own.
#[test]
fn startup_preserves_scrollback_and_configures_input() {
    let h = Harness::spawn("setup");
    let mut accum = Vec::new();
    assert!(h.wait_for(&mut accum, Duration::from_secs(5), |s| {
        contains(s, b"\x1b]133;B;cmdq=1")
    }));

    // Forbidden: the three sequences that switch the outer terminal into
    // alt-screen — `?1049h`, `?1047h`, `?47h`. cmdq passes the *inner*
    // shell's bytes through, but the inner shell here (bash --rcfile)
    // never enters alt-screen on its own.
    let bad: &[&[u8]] = &[b"\x1b[?1049h", b"\x1b[?1047h", b"\x1b[?47h"];
    for needle in bad {
        assert!(
            !contains(&accum, needle),
            "cmdq output contains alt-screen-enter sequence {:?}\nfull output: {:?}",
            String::from_utf8_lossy(needle),
            String::from_utf8_lossy(&accum)
        );
    }

    assert!(
        contains(&accum, b"\x1b[?2004h"),
        "bracketed-paste enable not seen; output: {:?}",
        String::from_utf8_lossy(&accum)
    );
    // Save the outer mode with a neutral base. The child, rather than cmdq,
    // negotiates any enhanced keyboard encoding it wants to receive.
    assert!(
        contains(&accum, b"\x1b[>0u"),
        "keyboard-enhancement push not seen; output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    h.shutdown();
}

/// **Invariant 3: shell escape sequences pass through verbatim.**
/// We type `printf` into the shell so the inner bash actually emits SGR red
/// text. cmdq must forward those bytes byte-for-byte — that's what makes
/// colors / hyperlinks / images / OSC 52 "just work" under Path A.
#[test]
fn shell_sgr_passes_through_verbatim() {
    let h = Harness::spawn("sgr");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    // Wait for the shell prompt.
    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));

    // Send a printf that emits SGR red text. Single quotes keep `\033`
    // literal; bash's printf then converts octal escapes to bytes. Use
    // `\r` to submit. (cmdq is in raw mode + key passthrough at the prompt,
    // so per-character keystrokes flow into the shell.)
    let cmd = b"printf 'CMDQ_SGR_TEST_\\033[31mRED\\033[0m_END\\n'\r";
    writer.write_all(cmd).unwrap();
    writer.flush().unwrap();

    // Wait for the *executed* printf output, not the typed echo. The typed
    // echo contains literal `\033` bytes; the executed output contains a
    // real ESC (0x1B). We require both the leading marker AND a real ESC
    // byte adjacent to `[31m` to be sure we're past the echo.
    let ok = h.wait_for(&mut accum, Duration::from_secs(5), |s| {
        contains(s, b"CMDQ_SGR_TEST_\x1b[31m")
    });
    assert!(
        ok,
        "executed printf output never appeared; full output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    // The interesting assertion: the SGR escape bytes themselves are in the
    // output. (vt100 would have absorbed them into its grid model.)
    assert!(
        contains(&accum, b"\x1b[31m") || contains(&accum, b"\x1b[31;"),
        "expected SGR red `\\x1b[31m` to pass through; output: {:?}",
        String::from_utf8_lossy(&accum)
    );
    assert!(
        contains(&accum, b"\x1b[0m") || contains(&accum, b"\x1b[m"),
        "expected SGR reset `\\x1b[0m` to pass through; output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

/// **Invariant 4: OSC 8 hyperlinks pass through verbatim.**
/// vt100 0.16 didn't support OSC 8 at all; previously `gh`/`cargo`/`eza
/// --hyperlink` produced uncliсkable text in cmdq. Under Path A, the bytes
/// reach the user's terminal unmodified.
#[test]
fn osc8_hyperlink_passes_through_verbatim() {
    let h = Harness::spawn("osc8");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));

    // Emit an OSC 8 hyperlink: `ESC ] 8 ; ; https://example.com ESC \ link
    // ESC ] 8 ; ; ESC \`. Use `\033` (ESC) and `\033\\` (ST = ESC + literal
    // backslash). Single-quoted printf preserves the backslashes for printf
    // to interpret as octal escapes.
    let cmd =
        b"printf 'CMDQ_OSC8_\\033]8;;https://example.com\\033\\\\link\\033]8;;\\033\\\\_END\\n'\r";
    writer.write_all(cmd).unwrap();
    writer.flush().unwrap();

    // Wait for the *executed* output (contains a real ESC byte adjacent to
    // `]8;;`), not the typed echo (which has literal backslash-zero-three-three).
    let ok = h.wait_for(&mut accum, Duration::from_secs(5), |s| {
        contains(s, b"\x1b]8;;https://example.com")
    });
    assert!(
        ok,
        "executed printf output never appeared; full output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    // The OSC 8 prefix must be there byte-for-byte.
    assert!(
        contains(&accum, b"\x1b]8;;https://example.com"),
        "OSC 8 prefix missing; output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

/// **Invariant 5: OSC 52 clipboard sequences pass through verbatim.**
/// Terminal emulators use OSC 52 for clipboard operations; cmdq should not
/// parse, strip, or reinterpret them.
#[test]
fn osc52_clipboard_passes_through_verbatim() {
    let h = Harness::spawn("osc52");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));

    writer
        .write_all(b"printf 'CMDQ_OSC52_\\033]52;c;SGVsbG8=\\007_END\\n'\r")
        .unwrap();
    writer.flush().unwrap();

    let ok = h.wait_for(&mut accum, Duration::from_secs(5), |s| {
        contains(s, b"\x1b]52;c;SGVsbG8=\x07")
    });
    assert!(
        ok,
        "OSC 52 bytes did not pass through; output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

/// **Invariant 6: DECSTBM scrolling region is set when the panel reserves
/// rows, and reset when cmdq exits.** This is the architectural mechanism
/// that lets the shell scroll within the upper region while the panel sits
/// untouched at the bottom.
#[test]
fn decstbm_set_when_panel_reserves_and_reset_on_exit() {
    let h = Harness::spawn("decstbm");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));

    // Press Ctrl-Q to force the queue panel open even at the prompt.
    let start = accum.len();
    writer.write_all(&[0x11]).unwrap();
    writer.flush().unwrap();
    assert!(
        h.wait_for(&mut accum, Duration::from_secs(3), |s| reserves_panel(
            &s[start..],
            30
        )),
        "expected a panel scrolling region `\\x1b[1;Nr` (N < 30) after Ctrl-Q; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    // Toggle off — cmdq should reset the scrolling region to the full screen.
    let start = accum.len();
    writer.write_all(&[0x11]).unwrap(); // Ctrl-Q again
    writer.flush().unwrap();
    assert!(
        h.wait_for(&mut accum, Duration::from_secs(3), |s| decstbm_was_reset(
            &s[start..],
            30
        )),
        "expected DECSTBM reset (`\\x1b[r` or `\\x1b[1;<rows>r`) after panel hidden; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.drain_for(&mut accum, Duration::from_millis(500));
    h.shutdown();
}

#[test]
#[cfg(unix)]
fn sigterm_restores_terminal_state_when_panel_reserved() {
    let mut h = Harness::spawn("sigterm-cleanup");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    writer.write_all(&[0x11]).unwrap();
    writer.flush().unwrap();
    assert!(
        h.wait_for(&mut accum, Duration::from_secs(3), |s| reserves_panel(
            s, 30
        )),
        "panel never reserved before SIGTERM"
    );

    let before_sigterm = accum.len();
    let pid = h.child.process_id().expect("cmdq child pid");
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .unwrap();
    assert!(status.success(), "kill -TERM failed: {status}");
    h.drain_for(&mut accum, Duration::from_secs(1));
    drop(writer);

    let mut exited = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if h.child.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !exited {
        let _ = h.child.kill();
        let _ = h.child.wait();
    }
    assert!(exited, "cmdq did not exit after SIGTERM");

    let after_sigterm = &accum[before_sigterm..];
    assert!(
        decstbm_was_reset(after_sigterm, 30),
        "SIGTERM cleanup should reset DECSTBM; output: {:?}",
        String::from_utf8_lossy(after_sigterm)
    );
    assert!(
        contains(after_sigterm, b"\x1b[?2004l"),
        "SIGTERM cleanup should disable bracketed paste; output: {:?}",
        String::from_utf8_lossy(after_sigterm)
    );
}

#[test]
fn child_exit_while_in_alt_screen_restores_outer_terminal() {
    let mut h = Harness::spawn("alt-exit-cleanup");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    let start = accum.len();
    writer.write_all(b"printf '\\033[?1049h'; exit\r").unwrap();
    writer.flush().unwrap();
    drop(writer);

    let mut exited = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        h.drain_for(&mut accum, Duration::from_millis(100));
        if h.child.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
    }
    if !exited {
        let _ = h.child.kill();
        let _ = h.child.wait();
    }
    assert!(exited, "cmdq did not exit after inner shell exit");

    let tail = &accum[start..];
    assert!(
        contains(tail, b"\x1b[?1049h"),
        "test command never entered alt-screen; output: {:?}",
        String::from_utf8_lossy(tail)
    );
    assert!(
        contains(tail, b"\x1b[?1049l"),
        "cleanup should leave alt-screen after child exits; output: {:?}",
        String::from_utf8_lossy(tail)
    );
    assert!(
        decstbm_was_reset(tail, 30),
        "cleanup should reset DECSTBM after child exits; output: {:?}",
        String::from_utf8_lossy(tail)
    );
}

#[test]
#[cfg(unix)]
fn sigterm_while_in_alt_screen_restores_outer_terminal() {
    let mut h = Harness::spawn("sigterm-alt-cleanup");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    writer
        .write_all(b"printf '\\033[?1049h'; sleep 10\r")
        .unwrap();
    writer.flush().unwrap();

    assert!(
        h.wait_for(&mut accum, Duration::from_secs(5), |s| {
            contains(s, b"\x1b[?1049h")
        }),
        "test command never entered alt-screen; output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    let before_sigterm = accum.len();
    let pid = h.child.process_id().expect("cmdq child pid");
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .unwrap();
    assert!(status.success(), "kill -TERM failed: {status}");
    h.drain_for(&mut accum, Duration::from_secs(1));
    drop(writer);

    let mut exited = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if h.child.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !exited {
        let _ = h.child.kill();
        let _ = h.child.wait();
    }
    assert!(exited, "cmdq did not exit after SIGTERM");

    let after_sigterm = &accum[before_sigterm..];
    assert!(
        contains(after_sigterm, b"\x1b[?1049l"),
        "SIGTERM cleanup should leave alt-screen; output: {:?}",
        String::from_utf8_lossy(after_sigterm)
    );
    assert!(
        contains(after_sigterm, b"\x1b[?2004l"),
        "SIGTERM cleanup should disable bracketed paste; output: {:?}",
        String::from_utf8_lossy(after_sigterm)
    );
}

#[test]
#[cfg(unix)]
fn sigterm_while_mouse_and_focus_modes_enabled_restores_outer_terminal() {
    let mut h = Harness::spawn("sigterm-mouse-focus-cleanup");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    writer
        .write_all(b"printf '\\033[?1006h\\033[?1004h'; sleep 10\r")
        .unwrap();
    writer.flush().unwrap();

    assert!(
        h.wait_for(&mut accum, Duration::from_secs(5), |s| {
            contains(s, b"\x1b[?1006h") && contains(s, b"\x1b[?1004h")
        }),
        "test command never enabled mouse/focus modes; output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    let before_sigterm = accum.len();
    let pid = h.child.process_id().expect("cmdq child pid");
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .unwrap();
    assert!(status.success(), "kill -TERM failed: {status}");
    h.drain_for(&mut accum, Duration::from_secs(1));
    drop(writer);

    let mut exited = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if h.child.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !exited {
        let _ = h.child.kill();
        let _ = h.child.wait();
    }
    assert!(exited, "cmdq did not exit after SIGTERM");

    let after_sigterm = &accum[before_sigterm..];
    assert!(
        contains(after_sigterm, b"\x1b[?1006l") && contains(after_sigterm, b"\x1b[?1000l"),
        "SIGTERM cleanup should disable mouse capture modes; output: {:?}",
        String::from_utf8_lossy(after_sigterm)
    );
    assert!(
        contains(after_sigterm, b"\x1b[?1004l"),
        "SIGTERM cleanup should disable focus events; output: {:?}",
        String::from_utf8_lossy(after_sigterm)
    );
    assert!(
        contains(after_sigterm, b"\x1b[?2004l"),
        "SIGTERM cleanup should disable bracketed paste; output: {:?}",
        String::from_utf8_lossy(after_sigterm)
    );
}

#[test]
fn tiny_terminal_does_not_reserve_invisible_panel() {
    let h = Harness::spawn_with_size("tiny", 4, 10);
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    let before = accum.len();
    writer.write_all(&[0x11]).unwrap(); // Ctrl-Q would normally force the panel.
    writer.flush().unwrap();
    h.drain_for(&mut accum, Duration::from_millis(500));
    let after_ctrl_q = &accum[before..];

    assert!(
        !find_decstbm(after_ctrl_q),
        "tiny terminal should not reserve a panel; output after Ctrl-Q: {:?}",
        String::from_utf8_lossy(after_ctrl_q)
    );

    let before_resize = accum.len();
    h.master
        .resize(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    h.drain_for(&mut accum, Duration::from_millis(500));
    let after_resize = &accum[before_resize..];
    assert!(
        !find_decstbm(after_resize),
        "Ctrl-Q on a tiny terminal should not arm a sticky panel after resize: {:?}",
        String::from_utf8_lossy(after_resize)
    );

    let before_second_ctrl_q = accum.len();
    writer.write_all(&[0x11]).unwrap();
    writer.flush().unwrap();
    assert!(
        h.wait_for(&mut accum, Duration::from_secs(3), |s| reserves_panel(
            &s[before_second_ctrl_q..],
            30
        )),
        "Ctrl-Q after resizing to usable size should reserve the panel: {:?}",
        String::from_utf8_lossy(&accum[before_second_ctrl_q..])
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn resize_hidden_layout_updates_child_pty_size() {
    let h = Harness::spawn("resize-hidden");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    h.master
        .resize(PtySize {
            rows: 16,
            cols: 70,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    h.drain_for(&mut accum, Duration::from_millis(500));

    writer
        .write_all(b"printf 'SIZE:'; stty size; echo RESIZE_HIDDEN_DONE\r")
        .unwrap();
    writer.flush().unwrap();

    assert!(
        h.wait_for(&mut accum, Duration::from_secs(5), |s| {
            // Bash can print a transient job-control diagnostic between the
            // marker and `stty` output on macOS, so do not require adjacency.
            contains(s, b"SIZE:") && contains(s, b"16 70") && contains(s, b"RESIZE_HIDDEN_DONE")
        }),
        "child PTY did not see hidden-layout resize; output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn resize_storm_keeps_shell_usable() {
    let h = Harness::spawn("resize");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    writer.write_all(&[0x11]).unwrap(); // force panel
    writer.flush().unwrap();
    assert!(
        h.wait_for(&mut accum, Duration::from_secs(2), |s| reserves_panel(
            s, 30
        )),
        "panel did not reserve before resize storm; output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    for (rows, cols) in [(40, 120), (12, 50), (4, 10), (30, 100), (18, 70), (30, 100)] {
        h.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        h.drain_for(&mut accum, Duration::from_millis(120));
    }

    writer.write_all(&[0x11]).unwrap(); // release force panel
    writer.flush().unwrap();
    h.drain_for(&mut accum, Duration::from_millis(300));
    writer.write_all(b"echo RESIZE_STORM_OK\r").unwrap();
    writer.flush().unwrap();

    assert!(
        h.wait_for(&mut accum, Duration::from_secs(5), |s| {
            contains(s, b"RESIZE_STORM_OK")
        }),
        "shell was not usable after resize storm; output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn resize_from_reserved_panel_resets_scroll_region_to_new_height() {
    let h = Harness::spawn("resize-reset-new-height");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    writer.write_all(&[0x11]).unwrap(); // force panel
    writer.flush().unwrap();
    assert!(
        h.wait_for(&mut accum, Duration::from_secs(2), |s| {
            contains(s, b"\x1b[1;27r")
        }),
        "panel did not reserve before resize; output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    let start = accum.len();
    h.master
        .resize(PtySize {
            rows: 4,
            cols: 40,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    h.drain_for(&mut accum, Duration::from_millis(500));

    let tail = &accum[start..];
    assert!(
        contains(tail, b"\x1b[1;4r"),
        "resize should reset DECSTBM to the new terminal height, not only the stale old height; tail: {:?}",
        String::from_utf8_lossy(tail)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

/// **Invariant 7: alt-screen sniffer detects an inner-program flip, releases
/// cmdq's panel *before* forwarding `?1049h`, and restores the panel after
/// `?1049l` if the command is still running.**
///
/// This matters for real apps like vim/fzf: their first full-screen draw
/// must see the full terminal height, not cmdq's shrunken shell PTY.
#[test]
fn alt_screen_releases_panel_before_forwarding_and_restores_after_exit() {
    let h = Harness::spawn_configured("altorder", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut accum = Vec::new();
    let start = h.run_after_reserve(
        &mut writer,
        &mut accum,
        r#"printf '\033[?1049h'; sleep 0.2; printf '\033[?1049l'; sleep 2"#,
    );
    let ok = h.wait_for(&mut accum, Duration::from_secs(7), |s| {
        let tail = &s[start..];
        contains(tail, b"\x1b[?1049h")
            && contains(tail, b"\x1b[?1049l")
            && count_occurrences(tail, b"\x1b[1;27r") >= 2
            && contains(tail, b"\x1b[1;30r")
    });
    assert!(
        ok,
        "alt-screen lifecycle sequences not observed; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    let tail = &accum[start..];
    let first_reserve = find_bytes(tail, b"\x1b[1;27r").expect("panel reserve");
    let reset = find_bytes(tail, b"\x1b[1;30r").expect("full-height reset");
    let enter = find_bytes(tail, b"\x1b[?1049h").expect("inner alt-screen enter");
    let exit = find_bytes(tail, b"\x1b[?1049l").expect("inner alt-screen exit");
    let restore = find_bytes_after(tail, b"\x1b[1;27r", exit).expect("panel restore");

    assert!(
        first_reserve < reset,
        "panel should be reserved before alt-screen app starts; output: {:?}",
        String::from_utf8_lossy(tail)
    );
    assert!(
        reset < enter,
        "panel must be released before forwarding `?1049h`; output: {:?}",
        String::from_utf8_lossy(tail)
    );
    assert!(
        exit < restore,
        "panel should be restored after `?1049l` while command is still running; output: {:?}",
        String::from_utf8_lossy(tail)
    );
    assert_eq!(
        count_occurrences(tail, b"\x1b[?1049h"),
        1,
        "cmdq must not amplify alt-screen enter; output: {:?}",
        String::from_utf8_lossy(tail)
    );
    assert_eq!(
        count_occurrences(tail, b"\x1b[?1049l"),
        1,
        "cmdq must not amplify alt-screen exit; output: {:?}",
        String::from_utf8_lossy(tail)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn combined_alt_screen_and_bracketed_paste_mode_wraps_child_paste() {
    let h = Harness::spawn("altpaste-combined");
    let mut writer = h.writer();
    let mut accum = Vec::new();
    let paste_file =
        std::env::temp_dir().join(format!("cmdq-combined-paste-{}", std::process::id()));
    let _ = std::fs::remove_file(&paste_file);

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    writer
        .write_all(
            format!(
                "printf '\\033[?1049;2004h'; cat > {}\r",
                shell_quote(&paste_file.to_string_lossy())
            )
            .as_bytes(),
        )
        .unwrap();
    writer.flush().unwrap();

    assert!(
        h.wait_for(&mut accum, Duration::from_secs(5), |s| {
            contains(s, b"\x1b[?1049;2004h")
        }),
        "combined alt-screen/bracketed-paste mode was not observed; output: {:?}",
        String::from_utf8_lossy(&accum)
    );

    writer.write_all(b"\x1b[200~hello\x1b[201~").unwrap();
    writer.flush().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    writer.write_all(&[0x04, 0x04]).unwrap();
    writer.flush().unwrap();

    let wrapped = h.wait_for(&mut accum, Duration::from_secs(5), |_| {
        std::fs::read(&paste_file)
            .map(|bytes| contains(&bytes, b"\x1b[200~hello\x1b[201~"))
            .unwrap_or(false)
    });

    let _ = writer.write_all(&[0x03]);
    let _ = writer.flush();
    h.shutdown();
    let file_bytes = std::fs::read(&paste_file).unwrap_or_default();
    let _ = std::fs::remove_file(&paste_file);

    assert!(
        wrapped,
        "child paste should be wrapped after combined mode set; file={:?}; output={:?}",
        String::from_utf8_lossy(&file_bytes),
        String::from_utf8_lossy(&accum)
    );
}

#[test]
fn alt_screen_exit_restores_panel_before_trailing_same_chunk_output() {
    let h = Harness::spawn_configured("alttrail", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut accum = Vec::new();
    let start = h.run_after_reserve(
        &mut writer,
        &mut accum,
        r#"printf '\033[?1049hALT\033[?1049lAFTER_EXIT'; sleep 2"#,
    );

    let ok = h.wait_for(&mut accum, Duration::from_secs(7), |s| {
        let tail = &s[start..];
        let Some(exit) = find_bytes(tail, b"\x1b[?1049l") else {
            return false;
        };
        contains(tail, b"\x1b[?1049h")
            && find_bytes_after(tail, b"AFTER_EXIT", exit).is_some()
            && count_occurrences(tail, b"\x1b[1;27r") >= 2
    });
    assert!(
        ok,
        "alt-screen trailing-output lifecycle not observed; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    let tail = &accum[start..];
    let enter = find_bytes(tail, b"\x1b[?1049h").expect("inner alt-screen enter");
    let exit = find_bytes(tail, b"\x1b[?1049l").expect("inner alt-screen exit");
    let restore = find_bytes_after(tail, b"\x1b[1;27r", exit).expect("panel restore");
    let trailing = find_bytes_after(tail, b"AFTER_EXIT", exit).expect("trailing output");

    assert!(
        enter < exit && exit < restore && restore < trailing,
        "panel must restore before bytes after `?1049l`; output: {:?}",
        String::from_utf8_lossy(tail)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn mouse_capture_releases_panel_and_forwards_mouse_events() {
    // Configure input before announcing readiness. Bash's read -s -n can
    // otherwise flush a mouse reply arriving before it changes terminal mode.
    let h = Harness::spawn_configured("mouse-capture", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut accum = Vec::new();
    let start = h.run_after_reserve(&mut writer, &mut accum, r#"stty -icanon -echo; printf '\033[?1006h'; dd bs=1 count=11 of="$HOME/mouse" 2>/dev/null; stty sane; printf '\033[?1006l'; sleep 2"#);

    assert!(
        h.wait_for(&mut accum, Duration::from_secs(6), |s| {
            contains(&s[start..], b"\x1b[?1006h")
        }),
        "mouse-capture command never enabled SGR mouse mode; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );
    writer.write_all(b"\x1b[<20;10;5M").unwrap();
    writer.flush().unwrap();

    let ok = h.wait_for(&mut accum, Duration::from_secs(5), |s| {
        let tail = &s[start..];
        contains(tail, b"\x1b[?1006l")
            && count_occurrences(tail, b"\x1b[1;27r") >= 2
            && contains(tail, b"\x1b[1;30r")
    });
    assert!(
        ok,
        "mouse event was not forwarded through cmdq; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    // Shell job-control diagnostics may interleave with terminal output.
    assert_eq!(
        std::fs::read(h.home.path().join("mouse")).unwrap(),
        b"\x1b[<20;10;5M"
    );
    let tail = &accum[start..];
    let first_reserve = find_bytes(tail, b"\x1b[1;27r").expect("panel reserve");
    let reset = find_bytes(tail, b"\x1b[1;30r").expect("full-height reset");
    let mouse_on = find_bytes(tail, b"\x1b[?1006h").expect("mouse enable");
    let mouse_off = find_bytes(tail, b"\x1b[?1006l").expect("mouse disable");
    let restore = find_bytes_after(tail, b"\x1b[1;27r", mouse_off).expect("panel restore");

    assert!(
        first_reserve < reset && reset < mouse_on,
        "panel must be released before forwarding mouse enable; output: {:?}",
        String::from_utf8_lossy(tail)
    );
    assert!(
        mouse_off < restore,
        "panel should be restored after mouse mode exits; output: {:?}",
        String::from_utf8_lossy(tail)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn focus_events_are_forwarded_when_child_enables_focus_reporting() {
    let h = Harness::spawn("focus-events");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    let start = accum.len();
    writer
        .write_all(
            b"stty -icanon -echo; printf '\\033[?1004h'; focus=$(dd bs=1 count=3 2>/dev/null); printf '\\nFOCUS_HEX:'; printf '%s' \"$focus\" | od -An -tx1 | tr -d ' \\n'; printf '\\n'; stty sane; printf '\\033[?1004l'\r",
        )
        .unwrap();
    writer.flush().unwrap();

    assert!(
        h.wait_for(&mut accum, Duration::from_secs(3), |s| {
            contains(&s[start..], b"\x1b[?1004h")
        }),
        "focus-reporting command never enabled focus events; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );
    writer.write_all(b"\x1b[I").unwrap();
    writer.flush().unwrap();

    assert!(
        h.wait_for(&mut accum, Duration::from_secs(3), |s| {
            let tail = &s[start..];
            contains(tail, b"FOCUS_HEX:1b5b49") && contains(tail, b"\x1b[?1004l")
        }),
        "focus event was not forwarded through cmdq; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn command_end_repairs_child_left_mouse_and_focus_modes() {
    let h = Harness::spawn("mode-leak-command-end");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    let start = accum.len();
    writer
        .write_all(b"printf '\\033[?1006h\\033[?1004hMODE_LEAK_DONE\\n'\r")
        .unwrap();
    writer.flush().unwrap();

    assert!(
        h.wait_for(&mut accum, Duration::from_secs(3), |s| {
            let tail = &s[start..];
            contains(tail, b"MODE_LEAK_DONE")
                && contains(tail, b"\x1b[?1006h")
                && contains(tail, b"\x1b[?1004h")
                && contains(tail, b"\x1b[?1006l")
                && contains(tail, b"\x1b[?1004l")
        }),
        "cmdq did not repair child-left mouse/focus modes after command end; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    let tail = &accum[start..];
    let done = find_bytes(tail, b"MODE_LEAK_DONE").expect("command output");
    let mouse_off = find_bytes_after(tail, b"\x1b[?1006l", done).expect("mouse disable");
    let focus_off = find_bytes_after(tail, b"\x1b[?1004l", done).expect("focus disable");

    assert!(
        done < mouse_off && done < focus_off,
        "terminal mode repair should happen after command output and before the next prompt; output: {:?}",
        String::from_utf8_lossy(tail)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn command_end_repairs_child_left_alt_screen() {
    let h = Harness::spawn("alt-leak-command-end");
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    let start = accum.len();
    writer
        .write_all(b"printf '\\033[?1049hALT_LEAK_DONE\\n'\r")
        .unwrap();
    writer.flush().unwrap();

    assert!(
        h.wait_for(&mut accum, Duration::from_secs(3), |s| {
            let tail = &s[start..];
            contains(tail, b"ALT_LEAK_DONE")
                && contains(tail, b"\x1b[?1049h")
                && contains(tail, b"\x1b[?1049l")
        }),
        "cmdq did not leave child-left alt-screen after command end; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    let tail = &accum[start..];
    let done = find_bytes(tail, b"ALT_LEAK_DONE").expect("command output");
    let alt_off = find_bytes_after(tail, b"\x1b[?1049l", done).expect("alt-screen disable");
    assert!(
        done < alt_off,
        "alt-screen repair should happen after command output; output: {:?}",
        String::from_utf8_lossy(tail)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn delayed_split_alt_screen_enter_stays_contiguous() {
    let h = Harness::spawn_configured("altdelayed", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut accum = Vec::new();
    let start = h.run_after_reserve(
        &mut writer,
        &mut accum,
        r#"printf '\033'; sleep 0.45; printf '[?1049hDELAYED_ALT\033[?1049l'; sleep 2"#,
    );

    let ok = h.wait_for(&mut accum, Duration::from_secs(7), |s| {
        let tail = &s[start..];
        contains(tail, b"\x1b[?1049hDELAYED_ALT")
            && contains(tail, b"\x1b[?1049l")
            && contains(tail, b"\x1b[1;30r")
    });
    assert!(
        ok,
        "delayed split alt-screen enter was not forwarded contiguously; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    let tail = &accum[start..];
    let reset = find_bytes(tail, b"\x1b[1;30r").expect("full-height reset");
    let enter = find_bytes(tail, b"\x1b[?1049h").expect("inner alt-screen enter");
    assert!(
        reset < enter,
        "panel release must happen before the complete delayed alt-screen enter sequence; output: {:?}",
        String::from_utf8_lossy(tail)
    );

    assert_eq!(count_occurrences(tail, b"\x1b[?1049h"), 1);

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn slow_progress_split_alt_screen_enter_stays_contiguous() {
    let h = Harness::spawn_configured("altslowprogress", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut accum = Vec::new();
    let start = h.run_after_reserve(&mut writer, &mut accum, r#"printf '\033'; sleep 0.9; printf '[?104'; sleep 0.8; printf '9hSLOW_ALT\033[?1049l'; sleep 2"#);

    let ok = h.wait_for(&mut accum, Duration::from_secs(8), |s| {
        let tail = &s[start..];
        contains(tail, b"\x1b[?1049hSLOW_ALT")
            && contains(tail, b"\x1b[?1049l")
            && contains(tail, b"\x1b[1;30r")
    });
    assert!(
        ok,
        "slow-progress alt-screen enter was not forwarded contiguously; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    let tail = &accum[start..];
    let reset = find_bytes(tail, b"\x1b[1;30r").expect("full-height reset");
    let enter = find_bytes(tail, b"\x1b[?1049h").expect("inner alt-screen enter");
    assert!(
        reset < enter,
        "panel release must happen before the complete slow-progress alt-screen enter sequence; output: {:?}",
        String::from_utf8_lossy(tail)
    );
    assert_eq!(
        count_occurrences(tail, b"\x1b[?1049h"),
        1,
        "slow-progress alt-screen enter should remain one contiguous sequence"
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn incomplete_escape_fragment_waits_for_completion() {
    // A panel repaint also starts with ESC. Keep it outside this test's
    // observation window so it cannot be confused with the pending byte.
    let h = Harness::spawn_configured("escpending", 30, 100, Some(30_000));
    let mut writer = h.writer();
    let mut accum = Vec::new();

    h.wait_for(&mut accum, Duration::from_secs(3), |s| s.contains(&b'$'));
    let start = accum.len();

    writer
        .write_all(b"printf 'PENDING_ESC:\\033'; while [ ! -f \"$HOME/continue\" ]; do sleep 0.1; done; printf ':AFTER\\n'\r")
        .unwrap();
    writer.flush().unwrap();

    assert!(h.wait_for(&mut accum, Duration::from_secs(3), |s| {
        let tail = &s[start..];
        find_bytes(tail, b"\x1b]133;C;cmdq=1")
            .is_some_and(|index| contains(&tail[index..], b"PENDING_ESC:"))
    }));
    h.drain_for(&mut accum, Duration::from_millis(700));
    assert!(
        !contains(&accum[start..], b"PENDING_ESC:\x1b"),
        "an incomplete escape must not reach the terminal before its continuation"
    );
    std::fs::write(h.home.path().join("continue"), b"ready").unwrap();
    assert!(
        h.wait_for(&mut accum, Duration::from_secs(3), |s| {
            contains(&s[start..], b"\x1b:AFTER")
        }),
        "completed escape was not forwarded: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    h.shutdown();
}

#[test]
fn panel_paint_does_not_clobber_child_cursor_save_restore_slot() {
    let h = Harness::spawn_configured("cursorsave", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut accum = Vec::new();
    let start = h.run_after_reserve(
        &mut writer,
        &mut accum,
        r#"printf '\0337SAVED\0338RESTORED'; sleep 1"#,
    );

    let ok = h.wait_for(&mut accum, Duration::from_secs(6), |s| {
        let tail = &s[start..];
        contains(tail, b"\x1b7SAVED")
            && contains(tail, b"\x1b8RESTORED")
            && reserves_panel(tail, 30)
    });
    assert!(
        ok,
        "cursor save/restore smoke did not observe expected output; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    let tail = &accum[start..];
    assert_eq!(
        count_occurrences(tail, b"\x1b7"),
        1,
        "cmdq panel paint must not emit ESC 7 and clobber child cursor save slot; output: {:?}",
        String::from_utf8_lossy(tail)
    );
    assert_eq!(
        count_occurrences(tail, b"\x1b8"),
        1,
        "cmdq panel paint must not emit ESC 8 and clobber child cursor save slot; output: {:?}",
        String::from_utf8_lossy(tail)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn panel_restore_tracks_wide_child_output_cursor_width() {
    let h = Harness::spawn_configured("widecursor", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut accum = Vec::new();
    let start = h.run_after_reserve(
        &mut writer,
        &mut accum,
        r#"printf '\347\225\214\360\237\231\202'; sleep 2"#,
    );

    let ok = h.wait_for(&mut accum, Duration::from_secs(6), |s| {
        let tail = &s[start..];
        contains(tail, "界🙂".as_bytes()) && contains(tail, b"\x1b[27;5H")
    });
    assert!(
        ok,
        "panel did not restore cursor after wide child output; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    let tail = &accum[start..];
    let wide = find_bytes(tail, "界🙂".as_bytes()).expect("wide child output");
    let restore = find_bytes_after(tail, b"\x1b[27;5H", wide)
        .expect("cursor restore after wide child output");
    assert!(
        wide < restore,
        "cursor restore should happen after child wide output; output: {:?}",
        String::from_utf8_lossy(tail)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn panel_restore_ignores_osc_payload_width_for_child_cursor() {
    let h = Harness::spawn_configured("osccursor", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut accum = Vec::new();
    let start = h.run_after_reserve(
        &mut writer,
        &mut accum,
        r#"printf '\033]8;;https://example.com/a/very/long/url\033\\link\033]8;;\033\\'; sleep 2"#,
    );

    let ok = h.wait_for(&mut accum, Duration::from_secs(6), |s| {
        let tail = &s[start..];
        contains(
            tail,
            b"\x1b]8;;https://example.com/a/very/long/url\x1b\\link",
        ) && contains(tail, b"\x1b[27;5H")
    });
    assert!(
        ok,
        "panel did not restore cursor after OSC hyperlink by visible width; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    let tail = &accum[start..];
    let link = find_bytes(tail, b"link").expect("visible OSC 8 label");
    let restore =
        find_bytes_after(tail, b"\x1b[27;5H", link).expect("cursor restore after OSC label");
    assert!(
        link < restore,
        "cursor restore should follow visible OSC label at width 4; output: {:?}",
        String::from_utf8_lossy(tail)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

#[test]
fn panel_restore_ignores_dcs_payload_width_for_child_cursor() {
    let h = Harness::spawn_configured("dcscursor", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut accum = Vec::new();
    let start = h.run_after_reserve(
        &mut writer,
        &mut accum,
        r#"printf '\033P1;1;AAAAA\033\\ok'; sleep 2"#,
    );

    let ok = h.wait_for(&mut accum, Duration::from_secs(6), |s| {
        let tail = &s[start..];
        contains(tail, b"\x1bP1;1;AAAAA\x1b\\ok") && contains(tail, b"\x1b[27;3H")
    });
    assert!(
        ok,
        "panel did not restore cursor after DCS payload by visible width; output: {:?}",
        String::from_utf8_lossy(&accum[start..])
    );

    let tail = &accum[start..];
    let visible = find_bytes(tail, b"ok").expect("visible text after DCS");
    let restore =
        find_bytes_after(tail, b"\x1b[27;3H", visible).expect("cursor restore after visible text");
    assert!(
        visible < restore,
        "cursor restore should ignore DCS payload and follow only visible text; output: {:?}",
        String::from_utf8_lossy(tail)
    );

    let _ = writer.write_all(b"exit\r");
    let _ = writer.flush();
    h.shutdown();
}

// ---- helpers ----

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn count_occurrences(haystack: &[u8], needle: &[u8]) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i + needle.len() <= haystack.len() {
        if &haystack[i..i + needle.len()] == needle {
            count += 1;
            i += needle.len();
        } else {
            i += 1;
        }
    }
    count
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_bytes_after(haystack: &[u8], needle: &[u8], offset: usize) -> Option<usize> {
    let start = offset.saturating_add(1).min(haystack.len());
    find_bytes(&haystack[start..], needle).map(|pos| start + pos)
}

/// Look for a complete DECSTBM `CSI 1 ; <digits> r` sequence somewhere in
/// the stream. (We don't pin the row count, just the shape.)
/// Bottom rows of every `\x1b[1;Nr` scrolling region set in `haystack`.
fn scroll_region_bottoms(haystack: &[u8]) -> Vec<u16> {
    let prefix = b"\x1b[1;";
    let mut bottoms = Vec::new();
    let mut i = 0;
    while let Some(at) = find(&haystack[i..], prefix) {
        let digits_start = i + at + prefix.len();
        let digits_end = haystack[digits_start..]
            .iter()
            .position(|b| !b.is_ascii_digit())
            .map_or(haystack.len(), |n| digits_start + n);
        if haystack.get(digits_end) == Some(&b'r')
            && let Ok(n) = std::str::from_utf8(&haystack[digits_start..digits_end])
                .unwrap()
                .parse()
        {
            bottoms.push(n);
        }
        i = digits_start;
    }
    bottoms
}

/// A scrolling region that leaves rows below it for the panel, as opposed
/// to the full-screen reset `\x1b[1;<rows>r`.
fn reserves_panel(haystack: &[u8], rows: u16) -> bool {
    scroll_region_bottoms(haystack)
        .iter()
        .any(|&bottom| bottom < rows)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Any scrolling-region change at all, reserve or reset.
fn find_decstbm(haystack: &[u8]) -> bool {
    let prefix = b"\x1b[1;";
    let mut i = 0;
    while i + prefix.len() <= haystack.len() {
        if &haystack[i..i + prefix.len()] == prefix {
            // Skip digits.
            let mut j = i + prefix.len();
            while j < haystack.len() && haystack[j].is_ascii_digit() {
                j += 1;
            }
            if j < haystack.len() && haystack[j] == b'r' {
                return true;
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    false
}

/// Detect a DECSTBM *reset* — either the empty-params `\x1b[r` form, or the
/// explicit `\x1b[1;<rows>r` form covering the full screen. The latter is
/// what cmdq emits today (more portable), but accepting both keeps the test
/// resilient if the implementation switches back to the bare form.
fn decstbm_was_reset(haystack: &[u8], rows: u16) -> bool {
    contains(haystack, b"\x1b[r") || contains(haystack, format!("\x1b[1;{rows}r").as_bytes())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[test]
fn panel_repaint_preserves_shell_color_between_writes() {
    check_repaint_color(r"\033[31m", b"\x1b[31mfirst", true);
}

#[test]
fn panel_repaint_respects_cursor_style_restore() {
    check_repaint_color(r"\0337\033[31m\0338", b"\x1b8first", false);
    check_repaint_color(r"\033[31m\0337\033[0m\0338", b"\x1b8first", true);
    check_repaint_color(
        r"\033[?1048h\033[31m\033[?1048l",
        b"\x1b[?1048lfirst",
        false,
    );
}

#[test]
fn panel_repaint_csi_restore_moves_cursor_without_changing_color() {
    check_repaint_color(r"\033[31m\033[s\033[0m\033[u", b"\x1b[ufirst", false);
    let repaint =
        repaint_before_second_write(r"\033[31m\033[3;4H\033[s\033[7;2H\033[u", b"\x1b[ufirst");
    let restored = repaint.rsplit_once("\x1b[0m").unwrap().1;
    assert!(restored.contains("\x1b[3;9H"), "{repaint:?}");
    assert!(restored.contains("\x1b[31m"), "{repaint:?}");
    check_terminal_color(
        r"\033[31m\033[s\033[0m\033[u",
        b"\x1b[ufirst",
        true,
        "XTerm(390)",
    );
}

#[test]
fn panel_repaint_never_replays_an_ambiguous_restore() {
    // Terminals disagree on whether CSI u restores the rendition, and replaying
    // it would also reset the character set.
    for (prefix, first) in [
        (r"\033[0m\033[s\033[31m\033[u", &b"\x1b[ufirst"[..]),
        (r"\033[31m\0337\033[0m\033[s\0338", &b"\x1b8first"[..]),
    ] {
        let repaint = repaint_before_second_write(prefix, first);
        assert!(!repaint.contains("\x1b[31m"), "{repaint:?}");
        assert!(!repaint.contains("\x1b[u"), "{repaint:?}");
    }
}

#[test]
fn panel_repaint_tracks_line_moves_during_mouse_capture() {
    for (movement, position) in [
        (r"\033[4F", "\x1b[1;6H"),
        (r"\033[E", "\x1b[6;6H"),
        (r"\033[0F", "\x1b[4;6H"),
        // The terminal line discipline adds a carriage return to the newline.
        (r"\n\033M", "\x1b[5;6H"),
    ] {
        let repaint = repaint_before_second_write(
            &format!(r"\033[H\033[?1000h\033[5;4H{movement}\033[?1000l"),
            b"first",
        );
        assert!(repaint.ends_with(position), "{movement}: {repaint:?}");
    }
}

#[test]
fn panel_repaint_homes_after_origin_mode_during_mouse_capture() {
    let repaint = repaint_before_second_write(
        r"\033[H\033[?1000h\033[5;4H\033[?6h\033[?6l\033[?1000l",
        b"first",
    );
    assert!(repaint.ends_with("\x1b[1;6H"), "{repaint:?}");
}

#[test]
fn panel_repaint_follows_clipped_lines_during_mouse_capture() {
    let line = "x".repeat(120);
    let repaint = repaint_before_second_write(
        &format!(r"\033[H\033[?1000h\033[?7l{line}\033[?7h\r\033[?1000l"),
        b"first",
    );
    assert!(repaint.ends_with("\x1b[1;6H"), "{repaint:?}");
}

#[test]
fn panel_repaint_keeps_cursor_after_repeated_alternate_screen_exit() {
    let repaint = repaint_before_second_write(
        r"\033[H\033[?1049h\033[?1049lpanic\nlast\n\033[?1049l",
        b"first",
    );
    assert!(repaint.ends_with("\x1b[3;6H"), "{repaint:?}");
}

#[test]
fn panel_repaint_respects_passthrough_style_reset() {
    check_repaint_color(r"\033[31m\033[?1000h\033[?1000l", b"first", true);
    check_repaint_color(r"\033[31m\033[?1000h\033[0m\033[?1000l", b"first", false);
}

fn check_repaint_color(prefix: &str, first: &[u8], red: bool) {
    check_terminal_color(prefix, first, red, "");
}

fn check_terminal_color(prefix: &str, first: &[u8], red: bool, version: &str) {
    let repaint = terminal_repaint(prefix, first, version);
    assert_eq!(
        repaint
            .rsplit_once("\x1b[0m")
            .unwrap()
            .1
            .contains("\x1b[31m"),
        red,
        "{repaint:?}"
    );
}

#[test]
fn panel_repaint_ignores_charset_designation_during_mouse_capture() {
    let repaint = repaint_before_second_write(r"\033[H\033[?1000h\033(B\033[?1000l", b"first");
    assert!(repaint.ends_with("\x1b[1;6H"), "{repaint:?}");

    let repaint = repaint_before_second_write(
        r"\033[H\033[?1000h\033[3;4H\033[31m\033(B\033[?1000l",
        b"first",
    );
    let restored = repaint.rsplit_once("\x1b[0m").unwrap().1;
    assert!(restored.contains("\x1b[3;9H"), "{repaint:?}");
    assert!(restored.contains("\x1b[31m"), "{repaint:?}");
}

#[test]
fn panel_repaint_homes_after_scroll_region_change_during_mouse_capture() {
    for region in [r"\033[1;30r", r"\033[r", r"\033[2;20r", r"\033[1;999r"] {
        let repaint = repaint_before_second_write(
            &format!(r"\033[H\033[?1000h\033[5;4H{region}\033[?1000l"),
            b"first",
        );
        assert!(repaint.ends_with("\x1b[1;6H"), "{region}: {repaint:?}");
    }

    // A reversed region and a private mode restore must leave the cursor alone.
    let repaint = repaint_before_second_write(
        r"\033[H\033[?1000h\033[5;4H\033[9;2r\033[?1r\033[?1000l",
        b"first",
    );
    assert!(repaint.ends_with("\x1b[5;9H"), "{repaint:?}");
}

#[test]
fn panel_repaint_restores_cursor_saved_during_mouse_capture() {
    let repaint = repaint_before_second_write(
        r"\033[5;1H\0337\033[H\033[?1000h\033[3;4H\033[?1048h\033[7;2H\033[?1000l\033[?1048l",
        b"\x1b[?1048lfirst",
    );
    assert!(repaint.ends_with("\x1b[3;9H"), "{repaint:?}");
}

fn repaint_before_second_write(prefix: &str, first: &[u8]) -> String {
    terminal_repaint(prefix, first, "")
}

fn terminal_repaint(prefix: &str, first: &[u8], version: &str) -> String {
    let h = Harness::spawn_terminal("shellcolor", 30, 100, Some(150), version);
    let mut writer = h.writer();
    let mut output = Vec::new();
    h.run_after_reserve(
        &mut writer,
        &mut output,
        &format!(r#"printf '{prefix}first'; while [ ! -f "$HOME/resume" ]; do sleep 0.02; done; printf 'second\033[0m'"#),
    );
    let timeout = Duration::from_secs(5);
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, first)));
    let start = output.len();
    writer.write_all(b"draft").unwrap();
    writer.flush().unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(&s[start..], b"draft")));
    std::fs::write(h.home.path().join("resume"), b"").unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"second\x1b[0m")));
    let end = find_bytes(&output, b"second\x1b[0m").unwrap();
    let repaint = String::from_utf8_lossy(&output[start..end]);
    h.shutdown();
    repaint.into_owned()
}

#[test]
fn panel_repaint_respects_terminal_reset() {
    check_repaint_color(r"\033[32m\033[999;0;31m", b"\x1b[999;0;31mfirst", true);
    check_repaint_color(r"\033[31m\033[999;0m", b"\x1b[999;0mfirst", false);
    check_repaint_color(r"\033[31m\033[!p", b"\x1b[!pfirst", false);
    check_repaint_color(r"\033[31m\033c", b"\x1bcfirst", false);
}

#[test]
fn panel_help_clears_rows_without_shell_background() {
    let h = Harness::spawn_configured("helpcolor", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut output = Vec::new();
    h.run_after_reserve(
        &mut writer,
        &mut output,
        r#"printf '\033[41mfirst'; while [ ! -f "$HOME/resume" ]; do sleep 0.02; done; printf 'second\033[0m'"#,
    );
    let timeout = Duration::from_secs(5);
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"\x1b[41mfirst")));
    writer.write_all(b"\x1bOP").unwrap();
    writer.flush().unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"close help")));
    let start = output.len();
    writer.write_all(b"\x1bOP").unwrap();
    writer.flush().unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(
        &s[start..],
        b"Type above"
    )));
    std::fs::write(h.home.path().join("resume"), b"").unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"second\x1b[0m")));
    h.shutdown();
    let end = find_bytes(&output, b"second\x1b[0m").unwrap();
    let stream = String::from_utf8_lossy(&output[..end]);
    let mut background = false;
    let mut erased = 0;
    for seq in stream.split("\x1b[").skip(1) {
        if seq.starts_with("41m") {
            background = true;
        } else if seq.starts_with("0m") || seq.starts_with("49m") {
            background = false;
        } else if seq.starts_with("2K") {
            assert!(!background, "panel erased with shell background");
            erased += 1;
        }
    }
    assert!(erased >= 21);
    assert!(background, "shell background was not restored");
}

#[test]
fn help_releases_clean_rows_when_mouse_capture_starts() {
    let h = Harness::spawn_configured("helpmouse", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut output = Vec::new();
    // Keep Bash out of prompt input mode until cmdq processes mouse capture.
    // Otherwise the prompt's termios change can release Help before the printf.
    h.run_after_reserve(
        &mut writer,
        &mut output,
        r#"while [ ! -f "$HOME/resume" ]; do sleep 0.02; done
           printf '\033[41mactive\033[?1000h\033[?1000l\033[0m'
           while [ ! -f "$HOME/finish" ]; do sleep 0.02; done"#,
    );
    let timeout = Duration::from_secs(5);
    writer.write_all(b"\x1bOP").unwrap();
    writer.flush().unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"close help")));

    // Mouse capture closes Help before a normal repaint can reset the color.
    std::fs::write(h.home.path().join("resume"), b"").unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"\x1b[?1000h")));
    std::fs::write(h.home.path().join("finish"), b"").unwrap();
    h.shutdown();
    let start = find_bytes(&output, b"\x1b[41mactive").unwrap();
    let mouse_on = find_bytes(&output, b"\x1b[?1000h").unwrap();
    let release = &output[start..mouse_on];
    let erase = find_bytes(release, b"\x1b[2K").expect("Help must clear before mouse capture");
    assert!(
        contains(&release[..erase], b"\x1b[0m") || contains(&release[..erase], b"\x1b[49m"),
        "Help rows erased with the child's red background"
    );
}

/// A busy terminal can answer the startup cursor query after cmdq stopped
/// waiting. The rows above the panel must not scroll away because of it.
#[test]
fn late_cursor_report_keeps_the_command_line_in_place() {
    let h = Harness::spawn_configured("latecursor", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut output = Vec::new();
    let timeout = Duration::from_secs(5);
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"\x1b[6n")));
    std::thread::sleep(Duration::from_millis(400));
    writer.write_all(b"\x1b[1;1R").unwrap();
    writer.flush().unwrap();
    h.run_after_reserve(
        &mut writer,
        &mut output,
        r#"while [ ! -f "$HOME/resume" ]; do sleep 0.02; done
           printf 'active\033[?1000h\033[?1000l'
           while [ ! -f "$HOME/finish" ]; do sleep 0.02; done"#,
    );
    writer.write_all(b"\x1bOP").unwrap();
    writer.flush().unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"close help")));
    std::fs::write(h.home.path().join("resume"), b"").unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"\x1b[?1000l")));
    std::fs::write(h.home.path().join("finish"), b"").unwrap();
    h.shutdown();

    let stream = String::from_utf8_lossy(&output);
    assert!(
        !stream.contains("\x1b[30;1H\n"),
        "opening the panel scrolled the command away: {stream:?}"
    );
    assert!(
        stream.contains("\x1b[2;1Hactive"),
        "output left the row below its command: {stream:?}"
    );
    assert!(
        !stream.contains(";1R"),
        "the shell received cmdq's own cursor report: {stream:?}"
    );
}

#[test]
fn confirmed_quit_resets_background_after_hiding_panel() {
    let h = Harness::spawn_configured("quitcolor", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut output = Vec::new();
    h.run_after_reserve(
        &mut writer,
        &mut output,
        r"printf '\033[41mactive'; sleep 10",
    );
    let timeout = Duration::from_secs(5);
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"\x1b[41mactive")));
    writer.write_all(b"\x04").unwrap();
    writer.flush().unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"Quit (press again)")));
    let start = output.len();
    writer.write_all(b"\x04").unwrap();
    writer.flush().unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(
        &s[start..],
        b"\x1b[?2004l"
    )));
    h.shutdown();
    let tail = String::from_utf8_lossy(&output[start..]);
    assert!(
        tail.rsplit("\x1b[41m").next().unwrap().contains("\x1b[0m"),
        "{tail:?}"
    );
}

#[test]
fn panel_repaint_respects_controls_inside_sgr() {
    check_repaint_color(r"\033[31m\033[0\007m", b"\x1b[0\x07mfirst", false);
    check_repaint_color(r"\033[3\0071m", b"\x1b[3\x071mfirst", true);
}

#[test]
fn panel_repaint_distinguishes_alternate_screen_styles() {
    for mode in [47, 1047, 1049] {
        check_repaint_color(
            &format!(r"\033[31m\033[?{mode}h\033[0m\033[?{mode}l"),
            b"first",
            mode == 1049,
        );
    }
}

#[test]
fn panel_repaint_respects_popped_rendition() {
    check_terminal_color(
        r"\033[#{\033[31m\033[#}",
        b"\x1b[#}first",
        false,
        "XTerm(390)",
    );
    check_terminal_color(
        r"\033[31m\033[#{\033[0m\033[#}",
        b"\x1b[#}first",
        true,
        "XTerm(390)",
    );
}

#[test]
fn panel_repaint_never_replays_an_ambiguous_pop() {
    // An xterm that is too old or reached over SSH may or may not pop.
    for version in ["", "XTerm(379)"] {
        for (prefix, red) in [
            (r"\033[31m\033[#{\033[0m\033[#}", false),
            (r"\033[#{\033[31m\033[#}", false),
            (r"\033[31m\033[#{\033[1m\033[#}", true),
        ] {
            check_terminal_color(prefix, b"\x1b[#}first", red, version);
        }
    }
}

#[test]
fn panel_repaint_ignores_escapes_inside_kitty_titles() {
    let repaint = terminal_repaint(
        r"\033[H\033]0;\033[31mfoo\007",
        b"\x1b[31mfoo\x07first",
        "kitty",
    );
    let restored = repaint.rsplit_once("\x1b[0m").unwrap().1;
    assert!(restored.ends_with("\x1b[1;6H"), "{repaint:?}");
    assert!(!restored.contains("\x1b[31m"), "{repaint:?}");
}

#[test]
fn panel_repaint_keeps_saved_rendition_per_buffer() {
    check_repaint_color(
        r"\0337\033[?47h\033[31m\0337\033[0m\033[?47l\0338",
        b"\x1b8first",
        false,
    );
    check_repaint_color(
        r"\033[31m\0337\033[?1047h\033[0m\0337\033[?1047l\0338",
        b"\x1b8first",
        true,
    );
}

#[test]
fn panel_repaint_preserves_split_sgr_reset() {
    let h = Harness::spawn_configured("splitcolor", 30, 100, Some(150));
    let mut writer = h.writer();
    let mut output = Vec::new();
    h.run_after_reserve(
        &mut writer,
        &mut output,
        r#"printf '\033[31mfirst\033[0'; while [ ! -f "$HOME/resume" ]; do sleep 0.02; done; printf 'msecond\033[0m'"#,
    );
    let timeout = Duration::from_secs(5);
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"\x1b[31mfirst")));
    let start = output.len();
    writer.write_all(b"draft").unwrap();
    writer.flush().unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(&s[start..], b"draft")));
    std::fs::write(h.home.path().join("resume"), b"").unwrap();
    assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"second\x1b[0m")));
    h.shutdown();
    assert!(contains(&output[start..], b"\x1b[0msecond"));
}

#[test]
fn panel_repaint_1049_replaces_normal_cursor_save() {
    check_repaint_color(
        r"\033[31m\0337\033[0m\033[?1049h\033[?1049l\0338",
        b"\x1b8first",
        false,
    );
    check_repaint_color(
        r"\033[0m\0337\033[31m\033[?1049h\033[?1049l\033[0m\0338",
        b"\x1b8first",
        true,
    );
}

#[test]
fn panel_repaint_handles_embedded_control_in_1049() {
    check_repaint_color(r"\033[?10\00049h\033[31m\033[?1049l", b"first", false);
    check_repaint_color(r"\033[31m\033[?10\00049h\033[0m\033[?1049l", b"first", true);
}

#[test]
fn panel_repaint_handles_zero_padded_1049() {
    check_repaint_color(r"\033[?01049h\033[31m\033[?01049l", b"first", false);
    check_repaint_color(r"\033[31m\033[?01049h\033[0m\033[?01049l", b"first", true);
}

#[test]
fn panel_repaint_tracks_alternate_saves_during_1049() {
    for (old, new) in [(31, 0), (0, 31)] {
        check_repaint_color(
            &format!(
                r"\033[?47h\033[{old}m\0337\033[0m\033[?47l\033[?1049h\033[{new}m\0337\033[?1049l\033[?47h\0338\033[?47l"
            ),
            b"first",
            new == 31,
        );
    }
}

#[test]
fn panel_repaint_uses_alternate_exit_mode_for_restore() {
    for (normal, alternate) in [(31, 0), (0, 31)] {
        check_repaint_color(
            &format!(r"\033[{normal}m\033[?1049h\033[{alternate}m\033[?47l"),
            b"first",
            alternate == 31,
        );
    }
}

#[test]
fn panel_repaint_saves_in_private_mode_order() {
    for (modes, red) in [("1048;47", false), ("47;1048", true)] {
        check_repaint_color(
            &format!(r"\033[31m\0337\033[0m\033[?{modes}h\033[?47l\0338"),
            b"\x1b8first",
            red,
        );
    }
}

/// Growing after an extreme shrink pulls scrollback in above the shell. Its
/// cursor moves down with it, also while a full-screen program hides it.
#[test]
fn growing_under_a_full_screen_program_moves_the_shell_cursor() {
    for (version, mode) in [("", 1049), ("tmux", 1049), ("", 47)] {
        let h = Harness::spawn_terminal("altgrow", 30, 100, Some(150), version);
        let mut writer = h.writer();
        let mut output = Vec::new();
        h.run_after_reserve(
            &mut writer,
            &mut output,
            &format!(
                r#"wait_for() {{ while [ ! -f "$HOME/$1" ]; do sleep 0.02; done; }}
                printf '\033[Hfirst'; wait_for enter
                printf '\033[?{mode}h\033[3;3Hfull'; wait_for leave
                printf '\033[?{mode}lsecond'; wait_for finish"#
            ),
        );
        let timeout = Duration::from_secs(5);
        let resize = |rows, cols| {
            h.master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
        };
        let signal = |name| std::fs::write(h.home.path().join(name), b"").unwrap();
        assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"\x1b[Hfirst")));

        let start = output.len();
        resize(6, 40);
        assert!(h.wait_for(&mut output, timeout, |s| contains(
            &s[start..],
            b"\x1b[1;6r"
        )));
        signal("enter");
        assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"full")));

        let start = output.len();
        resize(30, 100);
        assert!(h.wait_for(&mut output, timeout, |s| contains(
            &s[start..],
            b"\x1b[1;30r"
        )));
        signal("leave");
        assert!(h.wait_for(&mut output, timeout, |s| contains(s, b"second")));
        h.shutdown();

        let end = find_bytes(&output, b"second").unwrap();
        let resumed = String::from_utf8_lossy(&output[start..end]);
        assert!(
            resumed.ends_with("\x1b[25;6H"),
            "{version} {mode}: {resumed:?}"
        );
    }
}
