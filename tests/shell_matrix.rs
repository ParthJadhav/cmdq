//! Real shell and terminal-application tests with isolated homes.
#![cfg(unix)]

mod common;

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// Panel delay for tests that have to wait for the panel. `binary_smoke` and
/// `path_a_smoke` cover the 1500 ms default.
const SHORT_PANEL_DELAY_MS: u64 = 300;
/// Long enough for the panel to be up in a `with_short_panel_delay` session.
const PANEL_WAIT: Duration = Duration::from_millis(SHORT_PANEL_DELAY_MS + 250);
/// How long to watch a queue file that must not change. It has to exceed the
/// 500 ms interval at which a session syncs its queue file.
const UNCHANGED_WAIT: Duration = Duration::from_millis(700);

fn executable(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

struct Session {
    child: Box<dyn Child + Send + Sync>,
    _master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    rx: Receiver<Vec<u8>>,
    output: Vec<u8>,
    query_tail: Vec<u8>,
    dir: std::sync::Arc<tempfile::TempDir>,
}

impl Session {
    fn new(shell: &str) -> Option<Self> {
        Self::new_with_zshrc(shell, "PROMPT='MATRIX> '\n")
    }
    fn with_short_panel_delay(shell: &str) -> Option<Self> {
        Self::spawn(
            shell,
            "PROMPT='MATRIX> '\n",
            std::sync::Arc::new(tempfile::tempdir().unwrap()),
            &[("CMDQ_PANEL_DELAY_MS", &SHORT_PANEL_DELAY_MS.to_string())],
        )
    }
    fn new_with_zshrc(shell: &str, zshrc: &str) -> Option<Self> {
        Self::new_in(
            shell,
            zshrc,
            std::sync::Arc::new(tempfile::tempdir().unwrap()),
        )
    }
    fn new_in(shell: &str, zshrc: &str, dir: std::sync::Arc<tempfile::TempDir>) -> Option<Self> {
        Self::spawn(shell, zshrc, dir, &[])
    }
    fn spawn(
        shell: &str,
        zshrc: &str,
        dir: std::sync::Arc<tempfile::TempDir>,
        env: &[(&str, &str)],
    ) -> Option<Self> {
        let Some(shell_path) = executable(shell) else {
            assert!(
                std::env::var_os("CMDQ_REQUIRE_SHELL_MATRIX").is_none(),
                "required shell missing: {shell}"
            );
            eprintln!("skipping unavailable shell: {shell}");
            return None;
        };
        let home = dir.path().join("home");
        let config = dir.path().join("config");
        std::fs::create_dir_all(config.join("fish")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".bashrc"), "PS1='MATRIX> '\n").unwrap();
        std::fs::write(home.join(".zshrc"), zshrc).unwrap();
        std::fs::write(
            config.join("fish/config.fish"),
            "set -g fish_greeting\nfunction fish_prompt; printf 'MATRIX> '; end\n",
        )
        .unwrap();
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 30,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut cmd = CommandBuilder::new(common::cmdq_binary());
        cmd.args(["--shell", shell_path.to_str().unwrap()]);
        cmd.cwd(dir.path());
        for key in [
            "CMDQ_ACTIVE",
            "CMDQ_INTEGRATION_LOADED",
            "_CMDQ_SYNTHETIC_ZDOTDIR",
            "_CMDQ_LAUNCH_ZDOTDIR",
            "_CMDQ_USER_ZDOTDIR",
            "BASH_ENV",
            "ENV",
            "PROMPT_COMMAND",
            // Terminal.app's zsh startup file swaps in per-session history.
            "TERM_PROGRAM",
        ] {
            cmd.env_remove(key);
        }
        cmd.env("HOME", &home);
        cmd.env("ZDOTDIR", &home);
        cmd.env("XDG_CONFIG_HOME", &config);
        cmd.env("XDG_DATA_HOME", dir.path().join("data"));
        cmd.env("TERM", "xterm-256color");
        cmd.env("PS1", "MATRIX> ");
        for (key, value) in env {
            cmd.env(key, value);
        }
        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let writer = pair.master.take_writer().unwrap();
        // Model terminal backpressure instead of accumulating unlimited output
        // while the test is waiting or processing a previous PTY chunk.
        let (tx, rx) = mpsc::sync_channel(32);
        std::thread::spawn(move || {
            let mut bytes = [0; 8192];
            while let Ok(n) = reader.read(&mut bytes) {
                if n == 0 || tx.send(bytes[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut session = Self {
            child,
            _master: pair.master,
            writer,
            rx,
            output: Vec::new(),
            query_tail: Vec::new(),
            dir,
        };
        session.expect(b"MATRIX> ");
        session.drain(Duration::from_millis(150));
        Some(session)
    }
    fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).unwrap();
        self.writer.flush().unwrap();
    }
    fn absorb(&mut self, chunk: Vec<u8>) {
        // Model real terminal replies, including split queries. Modern Fish
        // asks again after drawing its prompt; older Fish may not query at all.
        self.output.extend_from_slice(&chunk);
        const MAX_CAPTURE_BYTES: usize = 64 * 1024;
        if self.output.len() > MAX_CAPTURE_BYTES {
            self.output.drain(..self.output.len() - MAX_CAPTURE_BYTES);
        }
        // Plain output is the hot path for `yes`. Avoid a per-byte query
        // parser when neither this chunk nor its predecessor contains ESC.
        if !chunk.contains(&0x1b) && !self.query_tail.contains(&0x1b) {
            self.query_tail.clear();
            return;
        }
        for byte in chunk {
            self.query_tail.push(byte);
            if self.query_tail.ends_with(b"\x1b[0c") {
                self.send(b"\x1b[?1;2c");
            } else if self.query_tail.ends_with(b"\x1b[6n") {
                self.send(b"\x1b[1;9R");
            } else if self.query_tail.ends_with(b"\x1b[?u") {
                self.send(b"\x1b[?0u");
            }
            if self.query_tail.len() > 8 {
                self.query_tail.remove(0);
            }
        }
    }
    fn command(&mut self, command: &str) {
        self.output.clear();
        self.send(format!("{command}\r").as_bytes());
    }
    fn expect(&mut self, bytes: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if self.output.windows(bytes.len()).any(|w| w == bytes) {
                return;
            }
            if let Ok(chunk) = self.rx.recv_timeout(Duration::from_millis(20)) {
                self.absorb(chunk);
            }
        }
        panic!(
            "missing {:?}; last 64 KiB of output: {}",
            String::from_utf8_lossy(bytes),
            String::from_utf8_lossy(&self.output)
        );
    }
    // The prompt can share a PTY read with the previous command's end.
    // Discard just the prefix so a redraw of the old prompt cannot match.
    fn expect_prompt_after(&mut self, end: &[u8]) {
        self.expect(end);
        let offset = self
            .output
            .windows(end.len())
            .position(|w| w == end)
            .unwrap();
        self.output.drain(..offset + end.len());
        self.expect(b"MATRIX> ");
    }
    fn drain(&mut self, duration: Duration) {
        let until = Instant::now() + duration;
        while Instant::now() < until {
            if let Ok(bytes) = self.rx.recv_timeout(Duration::from_millis(10)) {
                self.absorb(bytes);
            }
        }
    }
    /// Clear the shell's line. A busy shell can miss a Ctrl-C, for example
    /// during the resize from F2, so press it again like a user would. Only
    /// Bash reports that it worked; the others get every press.
    fn clear_line(&mut self) {
        let reported = b"\x1b]133;D;1";
        for _ in 0..3 {
            self.send(b"\x03");
            self.drain(Duration::from_millis(500));
            if self.output.windows(reported.len()).any(|w| w == reported) {
                break;
            }
        }
    }
    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
    fn queue_path(&self) -> PathBuf {
        let prefix = format!("{}-", self.child.process_id().unwrap());
        std::fs::read_dir(self.file("data/cmdq/queues"))
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .expect("session queue directory")
            .path()
            .join("queue.json")
    }
    /// Wait until the queue saved at `path` is in the expected state.
    fn expect_queue(&mut self, path: &Path, expected: impl Fn(&cmdq::queue::Queue) -> bool) {
        let until = Instant::now() + Duration::from_secs(8);
        while Instant::now() < until {
            if expected(&cmdq::queue::Queue::load_or_default(path)) {
                return;
            }
            self.drain(Duration::from_millis(20));
        }
        panic!(
            "unexpected saved queue: {:?}; output: {}",
            std::fs::read_to_string(path),
            String::from_utf8_lossy(&self.output)
        );
    }
    fn wait_for_exit(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "cmdq did not exit");
            self.drain(Duration::from_millis(20));
        }
    }
    fn expect_file(&mut self, name: &str, contents: &str) {
        let until = Instant::now() + Duration::from_secs(8);
        while Instant::now() < until {
            if std::fs::read_to_string(self.file(name)).ok().as_deref() == Some(contents) {
                return;
            }
            self.drain(Duration::from_millis(20));
        }
        panic!(
            "file {name} did not contain {contents:?}; output: {}",
            String::from_utf8_lossy(&self.output)
        );
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn simultaneous_sessions(shell: &str) {
    let dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
    let legacy_path = dir.path().join("data/cmdq/queue.json");
    let mut legacy = cmdq::queue::Queue::new();
    legacy.push("printf legacy > legacy-result", false);
    legacy.save(&legacy_path).unwrap();
    let legacy_bytes = std::fs::read(&legacy_path).unwrap();
    let Some(mut first) = Session::new_in(shell, "PROMPT='MATRIX> '\n", dir.clone()) else {
        return;
    };
    let first_path = first.queue_path();
    assert!(cmdq::queue::Queue::load_or_default(&first_path).is_empty());
    first.send(b"\x11printf first > first-result\r");
    first.expect_queue(&first_path, |queue| queue.len() == 1);
    // Clear and undo leaves the first queue paused with its command intact.
    first.send(b"\x0b\x0b\x1bu");
    first.expect_queue(&first_path, |queue| queue.paused && queue.len() == 1);
    let first_saved = std::fs::read(&first_path).unwrap();

    let mut second = Session::new_in(shell, "PROMPT='MATRIX> '\n", dir.clone()).unwrap();
    let second_path = second.queue_path();
    assert_ne!(first_path, second_path);
    second.drain(UNCHANGED_WAIT);
    let second_queue = cmdq::queue::Queue::load_or_default(&second_path);
    assert!(
        second_queue.is_empty(),
        "{shell}: inherited the first queue"
    );
    assert!(
        !second_queue.paused,
        "{shell}: inherited the first pause state"
    );
    assert!(!String::from_utf8_lossy(&second.output).contains("another session active"));
    second.send(b"\x11printf second > second-result\r");
    second.expect_queue(&second_path, |queue| queue.len() == 1);
    let second_queue = cmdq::queue::Queue::load_or_default(&second_path);
    assert_eq!(second_queue.len(), 1);
    assert_eq!(
        second_queue.front().unwrap().command,
        "printf second > second-result"
    );
    assert!(!second_queue.paused);

    second.send(b"\x0b\x0b");
    second.expect_queue(&second_path, |queue| queue.is_empty());
    first.drain(UNCHANGED_WAIT);
    assert_eq!(std::fs::read(&first_path).unwrap(), first_saved);
    second.send(b"\x1bu\x18"); // Undo and start only the second session's queue.
    second.expect_file("second-result", "second");
    first.drain(UNCHANGED_WAIT);
    assert!(!first.file("first-result").exists());
    assert!(!first.file("legacy-result").exists());
    assert_eq!(std::fs::read(&first_path).unwrap(), first_saved);
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes);

    // A later launch must not adopt a stopped session's saved commands.
    drop(first);
    let third = Session::new_in(shell, "PROMPT='MATRIX> '\n", dir.clone()).unwrap();
    assert_ne!(third.queue_path(), first_path);
    assert!(cmdq::queue::Queue::load_or_default(&third.queue_path()).is_empty());
    assert_eq!(std::fs::read(&first_path).unwrap(), first_saved);
}

#[test]
fn resume_runs_conditional_after_success_while_paused() {
    for shell in ["bash", "zsh", "fish"] {
        let Some(mut s) = Session::new(shell) else {
            continue;
        };
        let queue = s.queue_path();
        s.command("sh -c 'until test -f finish; do sleep 0.02; done'");
        s.expect(b"\x1b]133;C;cmdq=1");
        s.send(b"printf first >> result\x1bs\r");
        s.send(b"printf second >> result\r\x18");
        s.expect_queue(&queue, |q| {
            q.paused && q.len() == 2 && q.items()[0].conditional
        });

        std::fs::write(s.file("finish"), b"").unwrap();
        s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
        assert!(!s.file("result").exists());

        s.send(b"\x18");
        s.expect_queue(&queue, |q| !q.paused && q.is_empty());
        s.expect_file("result", "firstsecond");
    }
}

fn queue_lifecycle(shell: &str) {
    let Some(mut s) = Session::new(shell) else {
        return;
    };
    let queue = s.queue_path();
    // Hold the failing command until both followers are durably queued.
    s.command("sh -c 'until test -f fail-one; do sleep 0.02; done; exit 7'");
    s.expect(b"\x1b]133;C;cmdq=1");
    s.send(b"printf skipped > skipped\x1bs\r");
    s.send(b"printf dispatched > dispatched\r");
    s.expect_queue(&queue, |q| q.len() == 2);
    std::fs::write(s.file("fail-one"), b"").unwrap();
    s.expect_file("dispatched", "dispatched");
    assert!(
        !s.file("skipped").exists(),
        "conditional command ran after failure"
    );
    s.expect(b"\x1b]133;D;7;cmdq=1");
    s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
    s.command("sh -c 'until test -f fail-two; do sleep 0.02; done; exit 7'");
    s.expect(b"\x1b]133;C;cmdq=1");
    s.send(b"sh -c 'until test -f finish-first; do sleep 0.02; done; printf first > first'\r");
    s.send(b"sh -c 'test -f first && printf second > second'\x1bs\r");
    s.expect_queue(&queue, |q| q.len() == 2);
    std::fs::write(s.file("fail-two"), b"").unwrap();
    s.expect_queue(&queue, |q| q.len() == 1);
    assert!(!s.file("second").exists());
    std::fs::write(s.file("finish-first"), b"").unwrap();
    s.expect_file("second", "second");
}

#[test]
fn multiline_queue_item_uses_its_final_status_for_chaining() {
    for shell in ["bash", "zsh", "fish"] {
        let Some(mut s) = Session::new(shell) else {
            continue;
        };
        s.send(b"\x11\x1b[200~true\nsleep 0.2\nfalse\x1b[201~\r");
        s.send(b"printf wrong > should-not-run\x1bs\r");
        s.send(b"printf done > multiline-done\r\x18");
        s.expect_file("multiline-done", "done");
        assert!(
            !s.file("should-not-run").exists(),
            "{shell}: chained against an intermediate line instead of the whole item"
        );
    }
}

#[test]
fn queued_blocks_preserve_literals_and_shell_state() {
    for shell in ["bash", "zsh", "fish"] {
        let Some(mut s) = Session::new(shell) else {
            continue;
        };
        let assignment = if shell == "fish" {
            "set -g CMDQ_BLOCK_VALUE kept"
        } else {
            "CMDQ_BLOCK_VALUE=kept"
        };
        s.send(
            format!("\x11\x1b[200~{assignment}\nprintf '%s' 'a\tb' > literal\x1b[201~\r")
                .as_bytes(),
        );
        s.send(b"printf %s \"$CMDQ_BLOCK_VALUE\" > block-value\r\x18");
        s.expect_file("literal", "a\tb");
        s.expect_file("block-value", "kept");
        s.drain(Duration::from_millis(150));
        s.send(b"\x11printf %s value\\  > trailing-space\r\x18");
        s.expect_file("trailing-space", "value ");
    }
}

#[test]
fn integration_paths_preserve_quotes_and_backslashes_in_all_shells() {
    for shell in ["bash", "zsh", "fish"] {
        let dir = tempfile::Builder::new()
            .prefix("cmdq-quote'back\\\\")
            .tempdir()
            .unwrap();
        let Some(mut s) = Session::new_in(shell, "PROMPT='MATRIX> '\n", std::sync::Arc::new(dir))
        else {
            continue;
        };
        s.send(b"\x11printf ready > path-result\r\x18");
        s.expect_file("path-result", "ready");
    }
}

fn direct_input(shell: &str) {
    let Some(mut s) = Session::with_short_panel_delay(shell) else {
        return;
    };
    // No recognizable prompt and no alternate screen. Echo-off input must
    // never become a persisted queue entry (e.g. passwords). READY is split so
    // that the echoed command line does not count as the program being ready.
    s.command(
        "sh -c 'stty -echo; printf REA%s DY; read answer; stty echo; printf %s \"$answer\" > answer'",
    );
    s.expect(b"READY");
    s.drain(PANEL_WAIT);
    s.send(b"private-answer\r");
    s.expect_file("answer", "private-answer");
    s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
    let queue = std::fs::read_to_string(s.queue_path()).unwrap_or_default();
    assert!(!queue.contains("private-answer"));
    // A raw reader with no output also needs keys, including Ctrl-Q and Esc.
    s.command("sh -c 'stty raw -echo; head -c 2 > raw; stty sane'");
    s.expect(b"\x1b]133;C;cmdq=1");
    s.expect_file("raw", ""); // Created once raw mode is on.
    s.drain(PANEL_WAIT);
    s.send(b"\x11\x1b");
    s.expect_file("raw", "\x11\x1b");
    s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
    s.command("sh -c 'stty raw -echo; head -c 10 > keys; stty sane'");
    s.expect(b"\x1b]133;C;cmdq=1");
    s.expect_file("keys", "");
    s.drain(PANEL_WAIT);
    s.send(b"\x1bOA\x1b[15;2~");
    s.expect_file("keys", "\x1bOA\x1b[15;2~");
}

fn real_programs(shell: &str) {
    let Some(mut s) = Session::with_short_panel_delay(shell) else {
        return;
    };
    for program in ["vim", "less", "git"] {
        assert!(
            executable(program).is_some(),
            "missing test program: {program}"
        );
    }
    s.command("vim -Nu NONE -n -i NONE edited");
    s.expect(b"\x1b[?1049h");
    s.drain(PANEL_WAIT);
    s.send(b"ihello from vim\x1b");
    s.drain(Duration::from_millis(100));
    s.send(b":wq\r");
    s.expect_file("edited", "hello from vim\n");
    s.expect(b"\x1b]133;D;0;cmdq=1");
    std::fs::write(
        s.file("long-file"),
        (0..150).map(|n| format!("line {n}\n")).collect::<String>(),
    )
    .unwrap();
    s.command("less -X long-file");
    s.expect(b"line 0");
    s.drain(PANEL_WAIT);
    s.send(b" q");
    s.expect(b"\x1b]133;D;0;cmdq=1");
    std::fs::write(s.file("before"), "old\n".repeat(150)).unwrap();
    std::fs::write(s.file("after"), "new\n".repeat(150)).unwrap();
    s.command("env GIT_PAGER='less -+F' git --paginate diff --no-index before after");
    s.expect(b"diff --git");
    s.drain(PANEL_WAIT);
    s.send(b"q");
    s.expect(b"\x1b]133;D;1;cmdq=1");
    s.command("printf recovered > recovered");
    s.expect_file("recovered", "recovered");
}

macro_rules! shell_tests {
    ($sessions:ident, $queue:ident, $input:ident, $apps:ident, $shell:literal) => {
        #[test]
        fn $sessions() {
            simultaneous_sessions($shell);
        }
        #[test]
        fn $queue() {
            queue_lifecycle($shell);
        }
        #[test]
        fn $input() {
            direct_input($shell);
        }
        #[test]
        fn $apps() {
            real_programs($shell);
        }
    };
}
shell_tests!(
    bash_simultaneous_sessions,
    bash_queue,
    bash_direct_input,
    bash_real_programs,
    "bash"
);
shell_tests!(
    zsh_simultaneous_sessions,
    zsh_queue,
    zsh_direct_input,
    zsh_real_programs,
    "zsh"
);
shell_tests!(
    fish_simultaneous_sessions,
    fish_queue,
    fish_direct_input,
    fish_real_programs,
    "fish"
);

#[test]
fn manual_queue_recovery_waits_for_explicit_start_in_all_shells() {
    for shell in ["bash", "zsh", "fish"] {
        let Some(mut s) = Session::new(shell) else {
            continue;
        };
        s.send(b"\x11"); // Ctrl-Q: build at the prompt.
        s.send(b"printf recovered > recovery-result\r");
        s.send(b"\x0b\x0b"); // Ctrl-K twice: clear.
        s.send(b"\x1bu"); // Alt-U: restore, still paused.
        let path = s.queue_path();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            s.drain(Duration::from_millis(20));
            let restored = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .is_some_and(|q| {
                    q["paused"] == true
                        && q["items"].as_array().is_some_and(|items| items.len() == 1)
                });
            if restored {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{shell}: recovery was not persisted paused"
            );
        }
        assert!(
            !s.file("recovery-result").exists(),
            "{shell}: restore ran without approval"
        );
        s.send(b"\x18"); // Ctrl-X: start with one press.
        s.expect_file("recovery-result", "recovered");
    }
}

#[test]
fn zsh_rc_top_level_typeset_survives_the_startup_shim() {
    // A top-level `typeset` in ~/.zshrc must stay global. If the shim sourced
    // the file from inside a function, `path`/`fpath` would become locals:
    // PATH edits would vanish and no autoloadable function (add-zsh-hook
    // included) could be found, so the integration would never hook in.
    let rc = "typeset -U path PATH fpath FPATH\n\
              path+=(/cmdq-matrix-bin)\n\
              autoload -Uz add-zsh-hook\n\
              _matrix_precmd() { :; }\n\
              add-zsh-hook precmd _matrix_precmd\n\
              PROMPT='MATRIX> '\n";
    let Some(mut s) = Session::new_with_zshrc("zsh", rc) else {
        return;
    };
    s.command("print -r -- MARK-${path[-1]}-$(( $+functions[add-zsh-hook] ))");
    s.expect(b"MARK-/cmdq-matrix-bin-1");
    s.expect(b"\x1b]133;D;0;cmdq=1");
    assert!(
        !s.output
            .windows(b"function definition file not found".len())
            .any(|w| w == b"function definition file not found"),
        "autoload broke during startup: {}",
        String::from_utf8_lossy(&s.output)
    );
}

#[test]
fn zsh_keeps_the_keyboard_after_rejecting_a_line() {
    for (line, error) in [
        ("echo )", "parse error"),
        ("echo \"hi !nosuch\"", "event not found"),
    ] {
        let Some(mut s) = Session::with_short_panel_delay("zsh") else {
            return;
        };
        std::fs::write(s.file("unique-source"), "completed").unwrap();
        s.command(line);
        s.expect(error.as_bytes());
        s.expect(b"\x1b]133;A;cmdq=1");
        s.drain(PANEL_WAIT);
        // Only zsh completes file names. The queue would also run a line typed
        // into its editor, but with the unfinished name.
        s.send(b"cat unique-s\t > result\r");
        s.expect_file("result", "completed");
    }
}

/// What macOS sets up while ZDOTDIR is cmdq's generated folder: `/etc/zshrc`
/// derives HISTFILE from it, and Terminal.app's startup file copies the result.
/// Tests cannot edit `/etc/zshrc`, but the user's `.zshenv` runs just as early.
const MACOS_ZSH_HISTORY: &str = "HISTFILE=${ZDOTDIR:-$HOME}/.zsh_history\n\
                                 HISTSIZE=2000\n\
                                 SAVEHIST=1000\n\
                                 SHELL_SESSION_HISTFILE_SHARED=$HISTFILE\n";

/// A home folder whose zsh starts with `zshenv` and one earlier history entry.
fn home_with_zsh_history(zshenv: &str) -> std::sync::Arc<tempfile::TempDir> {
    let dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(".zshenv"), zshenv).unwrap();
    std::fs::write(home.join(".zsh_history"), "printf old > recalled\n").unwrap();
    dir
}

#[test]
fn zsh_history_survives_the_session_folder() {
    let dir = home_with_zsh_history(MACOS_ZSH_HISTORY);
    let Some(mut s) = Session::new_in("zsh", "PROMPT='MATRIX> '\n", dir) else {
        return;
    };
    let history = s.file("home/.zsh_history");
    s.send(b"\x1b[A\r");
    s.expect_file("recalled", "old");
    s.drain(Duration::from_millis(150));
    s.command("print -r -- $HISTFILE $SHELL_SESSION_HISTFILE_SHARED > paths");
    s.expect_file("paths", &format!("{0} {0}\n", history.display()));
    s.drain(Duration::from_millis(150));
    s.command("exit");
    s.wait_for_exit();
    let saved = std::fs::read_to_string(history).unwrap();
    assert!(saved.contains("printf old > recalled"), "{saved}");
    assert!(saved.contains("print -r -- $HISTFILE"), "{saved}");
}

#[test]
fn zsh_history_file_set_by_the_user_wins() {
    // `.zshrc` already sees the corrected path, as configs that only fill in
    // an empty HISTFILE need, and whatever it then sets is left alone.
    let dir = home_with_zsh_history(MACOS_ZSH_HISTORY);
    let rc = "inherited=$HISTFILE\nHISTFILE=$HOME/custom\nPROMPT='MATRIX> '\n";
    let Some(mut s) = Session::new_in("zsh", rc, dir) else {
        return;
    };
    let home = s.file("home");
    s.command("print -r -- $inherited $HISTFILE > paths");
    s.expect_file(
        "paths",
        &format!("{0}/.zsh_history {0}/custom\n", home.display()),
    );
}

#[test]
fn zsh_history_follows_a_zdotdir_set_in_zshenv() {
    // The new folder has no .zshrc, so the prompt comes from a hook that also
    // overrides the one macOS sets in /etc/zshrc.
    let zshenv =
        format!("{MACOS_ZSH_HISTORY}export ZDOTDIR=$HOME/zsh\nprecmd() {{ PROMPT='MATRIX> '; }}\n");
    let dir = home_with_zsh_history(&zshenv);
    let Some(mut s) = Session::new_in("zsh", "", dir) else {
        return;
    };
    let history = s.file("home/zsh/.zsh_history");
    s.command("print -r -- $HISTFILE $SHELL_SESSION_HISTFILE_SHARED > paths");
    s.expect_file("paths", &format!("{0} {0}\n", history.display()));
}

/// A home folder whose `.zshenv` moves the other startup files to `home/zsh`.
/// Neither variable is exported, so a shell that has both read both files.
fn home_with_moved_zsh_files() -> std::sync::Arc<tempfile::TempDir> {
    let dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join("zsh")).unwrap();
    std::fs::write(
        home.join(".zshenv"),
        "FROM_ZSHENV=zshenv\nexport ZDOTDIR=$HOME/zsh\n",
    )
    .unwrap();
    std::fs::write(
        home.join("zsh/.zshrc"),
        "FROM_ZSHRC=zshrc\nPROMPT='MATRIX> '\n",
    )
    .unwrap();
    dir
}

#[test]
fn zsh_started_after_cmdq_exits_loads_the_users_files() {
    let Some(mut s) = Session::new_in("zsh", "", home_with_moved_zsh_files()) else {
        return;
    };
    // Like a tmux server: started inside cmdq, it outlives the session and
    // then opens another zsh with the environment it inherited.
    std::fs::write(
        s.file("outlive"),
        format!(
            "trap '' HUP\n\
             while kill -0 {}; do sleep 0.1; done\n\
             zsh -ic 'print -r -- $FROM_ZSHENV $FROM_ZSHRC > reopened'\n",
            s.child.process_id().unwrap()
        ),
    )
    .unwrap();
    s.command("sh outlive < /dev/null > /dev/null 2>&1 &!");
    s.expect(b"\x1b]133;D;0;cmdq=1");
    s.drain(Duration::from_millis(150));
    s.command("exit");
    s.wait_for_exit();
    s.expect_file("reopened", "zshenv zshrc\n");
}

#[test]
fn zsh_sessions_share_startup_files_that_outlive_the_stale_sweep() {
    let dir = home_with_moved_zsh_files();
    let Some(mut first) = Session::new_in("zsh", "", dir.clone()) else {
        return;
    };
    // A folder an earlier version left behind more than a day ago.
    let day_old = std::time::SystemTime::now() - Duration::from_secs(25 * 60 * 60);
    let nanos = day_old
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let stale = first.file(&format!("data/cmdq/sessions/zsh-1-{}-0", nanos * 1000));
    std::fs::create_dir_all(&stale).unwrap();

    let mut second = Session::new_in("zsh", "", dir).unwrap();
    assert!(!stale.exists(), "stale session folder was kept");
    let shared = format!("{}\n", first.file("data/cmdq/zsh").display());
    first.command("print -r -- $ZDOTDIR > first-zdotdir");
    first.expect_file("first-zdotdir", &shared);
    second.command("print -r -- $ZDOTDIR > second-zdotdir");
    second.expect_file("second-zdotdir", &shared);

    first.drain(Duration::from_millis(150));
    first.command("exec zsh");
    first.expect(b"\x1b]133;A;cmdq=1");
    first.expect(b"MATRIX> ");
    first.drain(Duration::from_millis(150));
    first.send(b"\x11print -r -- $FROM_ZSHENV $FROM_ZSHRC > after-exec\r\x18");
    first.expect_file("after-exec", "zshenv zshrc\n");
}

#[test]
fn zsh_launched_with_the_generated_zdotdir_loads_the_users_files() {
    let dir = home_with_moved_zsh_files();
    let Some(mut s) = Session::new_in("zsh", "", dir.clone()) else {
        return;
    };
    let vars = [
        "ZDOTDIR",
        "_CMDQ_SYNTHETIC_ZDOTDIR",
        "_CMDQ_LAUNCH_ZDOTDIR",
        "_CMDQ_USER_ZDOTDIR",
    ];
    s.command(&format!(
        "for v in {}; do printenv $v || echo; done > inherited; print done > saved",
        vars.join(" ")
    ));
    s.expect_file("saved", "done\n");
    s.drain(Duration::from_millis(150));
    s.command("exit");
    s.wait_for_exit();

    let inherited = std::fs::read_to_string(s.file("inherited")).unwrap();
    let env: Vec<_> = vars.into_iter().zip(inherited.lines()).collect();
    // A program may pass on every variable, or only the standard one, and the
    // new session may then keep its generated files in another data folder.
    let other_data = s.file("other-data").display().to_string();
    let moved = [env[0], ("XDG_DATA_HOME", other_data.as_str())];
    for (name, env) in [
        ("all", &env[..]),
        ("zdotdir", &env[..1]),
        ("moved", &moved[..]),
    ] {
        let mut s = Session::spawn("zsh", "", dir.clone(), env).unwrap();
        s.command(&format!("print -r -- $FROM_ZSHENV $FROM_ZSHRC > {name}"));
        s.expect_file(name, "zshenv zshrc\n");
    }
}

#[test]
fn install_integration_inside_cmdq_edits_the_users_zshrc() {
    let Some(mut s) = Session::new_in("zsh", "", home_with_moved_zsh_files()) else {
        return;
    };
    s.command(&format!(
        "'{}' --shell zsh --install-integration; print $? > installed",
        Path::new(&common::cmdq_binary()).display()
    ));
    s.expect_file("installed", "0\n");
    let zshrc = std::fs::read_to_string(s.file("home/zsh/.zshrc")).unwrap();
    assert!(zshrc.starts_with("FROM_ZSHRC=zshrc\n"), "{zshrc}");
    assert_eq!(zshrc.matches("# >>> cmdq").count(), 1, "{zshrc}");
}

#[test]
fn install_fish_respects_config_home_and_symlink_chains() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("custom-config");
    std::fs::create_dir_all(config.join("fish")).unwrap();
    let real = dir.path().join("dotfiles.fish");
    std::fs::write(&real, "# user configuration\n").unwrap();
    let link = dir.path().join("link.fish");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let rc = config.join("fish/config.fish");
    std::os::unix::fs::symlink(&link, &rc).unwrap();
    for _ in 0..2 {
        let output = std::process::Command::new(common::cmdq_binary())
            .args(["--shell", "fish", "--install-integration"])
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(link.is_symlink());
    assert!(rc.is_symlink());
    let contents = std::fs::read_to_string(real).unwrap();
    assert!(contents.starts_with("# user configuration\n"));
    assert_eq!(contents.matches("# >>> cmdq").count(), 1);
}

#[test]
fn non_terminal_start_has_actionable_error_without_creating_state() {
    let dir = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(common::cmdq_binary())
        .env("XDG_DATA_HOME", dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("interactive terminal"));
    assert!(!dir.path().join("cmdq").exists());
}

#[test]
fn shell_exit_status_reaches_parent() {
    let Some(mut s) = Session::new("bash") else {
        return;
    };
    s.command("exit 7");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = s.child.try_wait().unwrap() {
            assert_eq!(status.exit_code(), 7);
            break;
        }
        assert!(Instant::now() < deadline, "cmdq did not exit");
        s.drain(Duration::from_millis(20));
    }
}

#[test]
fn continuous_output_can_be_interrupted() {
    let Some(mut s) = Session::new("bash") else {
        return;
    };
    s.command("yes");
    s.expect(b"\x1b]133;C;cmdq=1");
    s.drain(Duration::from_millis(250));
    s.send(b"\x03");
    s.expect(b"\x1b]133;D;130;cmdq=1");
    s.command("printf usable > usable");
    s.expect_file("usable", "usable");
}

#[test]
fn child_negotiated_keyboard_protocol_preserves_press_and_release() {
    let Some(mut s) = Session::new("bash") else {
        return;
    };
    s.command("sh -c 'stty raw -echo; printf \"\\033[>8u\"; head -c 14 > protocol; printf \"\\033[<u\"; stty sane'");
    s.expect(b"\x1b[>8u");
    s.drain(Duration::from_millis(150));
    s.send(b"\x1b[97u\x1b[97;1:3u");
    s.expect_file("protocol", "\x1b[97u\x1b[97;1:3u");
}

#[test]
fn posix_shell_is_explicit_transparent_passthrough() {
    let Some(mut s) = Session::with_short_panel_delay("sh") else {
        return;
    };
    assert!(String::from_utf8_lossy(&s.output).contains("no queue hooks"));
    s.command("sh -c 'stty raw -echo; head -c 1 > input; stty sane'");
    s.expect_file("input", ""); // Created once raw mode is on.
    s.drain(PANEL_WAIT);
    s.send(b"\x11");
    s.expect_file("input", "\x11");
    assert!(!s.file("data/cmdq/queue.json").exists());
}

fn editor_bug_bash(shell: &str) {
    let Some(mut s) = Session::with_short_panel_delay(shell) else {
        return;
    };
    // Edit, reorder, delete, and restore without losing the unfinished draft.
    s.send(b"\x11printf first >> order\rprintf second >> order\r");
    s.send(b"printf draft > draft");
    s.send(b"\x1b[A\x1b[1;3A\r"); // Edit second, move it first, save.
    s.send(b"\x1b[A\x04\x1bu"); // Delete first, restore paused.
    s.send(b"\r\x18"); // Queue restored draft, explicitly start.
    s.expect_file("order", "secondfirst");
    s.expect_file("draft", "draft");
    s.expect(b"\x1b]133;D;0;cmdq=1");
    s.drain(Duration::from_millis(150));

    // A bracketed multiline paste remains one command in every hosted shell.
    s.command("sh -c 'until test -f run-paste; do sleep 0.02; done'");
    s.expect(b"\x1b]133;C;cmdq=1");
    s.send(b"\x1b[200~sh -c 'cat > pasted <<EOF\nhello\nworld\nEOF'\x1b[201~\r");
    s.expect_queue(&s.queue_path(), |q| q.len() == 1);
    std::fs::write(s.file("run-paste"), b"").unwrap();
    s.expect_file("pasted", "hello\nworld\n");
    s.expect(b"\x1b]133;D;0;cmdq=1");
    s.drain(Duration::from_millis(150));

    // F2 sends input to a canonical reader, then restores the exact draft.
    s.command("sh -c 'read answer; printf %s \"$answer\" > answer'");
    s.expect(b"\x1b]133;C;cmdq=1");
    s.drain(PANEL_WAIT);
    s.send(b"printf kept > kept\x1bOQyes\r");
    s.expect_file("answer", "yes");
    s.expect(b"\x1b]133;D;0;cmdq=1");
    // D precedes Bash's prompt readiness. Wait for the visible restored draft
    // before pressing Enter; F2 direct-input routing ends at prompt readiness.
    s.expect("draft kept — Enter runs it now".as_bytes());
    s.send(b"\r");
    s.expect_file("kept", "kept");
}

#[test]
fn bash_editor_bug_bash() {
    editor_bug_bash("bash");
}

/// Bash 5.1 is the first release that enables bracketed paste by default.
fn bash_enables_bracketed_paste() -> bool {
    executable("bash").is_some_and(|bash| {
        std::process::Command::new(bash)
            .args(["-c", "((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 501))"])
            .status()
            .unwrap()
            .success()
    })
}

#[test]
fn bash_multiline_paste_waits_for_enter_after_a_command() {
    let Some(mut s) = Session::new("bash") else {
        return;
    };
    if !bash_enables_bracketed_paste() {
        eprintln!("skipping: bash older than 5.1 has no bracketed paste by default");
        return;
    }
    s.command("true");
    s.expect(b"\x1b]133;D;0;cmdq=1");
    s.expect(b"\x1b]133;B;cmdq=1");
    s.drain(Duration::from_millis(150));

    s.send(b"\x1b[200~printf one > paste-one\nprintf two > paste-two\n\x1b[201~");
    s.drain(Duration::from_millis(700));
    for name in ["paste-one", "paste-two"] {
        assert!(!s.file(name).exists(), "{name}: paste ran before Enter");
    }
    s.send(b"\r");
    s.expect_file("paste-one", "one");
    s.expect_file("paste-two", "two");
}

#[test]
fn bash_edits_a_recalled_command_in_an_external_editor() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
    let editor = dir.path().join("editor");
    std::fs::write(
        &editor,
        "#!/bin/sh\nsed s/original/edited/ \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let env = [("VISUAL", editor.to_str().unwrap())];
    let Some(mut s) = Session::spawn("bash", "", dir, &env) else {
        return;
    };
    s.command("printf original > result");
    s.expect_file("result", "original");
    s.expect(b"\x1b]133;B;cmdq=1");
    s.drain(Duration::from_millis(150));

    s.send(b"\x1b[A\x18\x05"); // Up, Ctrl-X Ctrl-E
    s.expect_file("result", "edited");
}

#[test]
fn manually_started_queue_gets_full_terminal_size() {
    for shell in ["bash", "zsh", "fish"] {
        let Some(mut s) = Session::new(shell) else {
            continue;
        };
        for attempt in 0..5 {
            s.output.clear();
            s.send(format!("\x11stty size > size-{attempt}\r").as_bytes());
            s.expect(b"Start");
            s.send(b"\x18");
            let until = Instant::now() + Duration::from_secs(8);
            let size = loop {
                if let Ok(size) = std::fs::read_to_string(s.file(&format!("size-{attempt}")))
                    && !size.trim().is_empty()
                {
                    break size;
                }
                assert!(
                    Instant::now() < until,
                    "{shell}: queued stty did not finish"
                );
                s.drain(Duration::from_millis(20));
            };
            assert_eq!(
                size.trim(),
                "30 100",
                "{shell}: command inherited panel size"
            );
            s.expect(b"\x1b]133;D;0;cmdq=1");
            s.drain(Duration::from_millis(150));
        }
    }
}
#[test]
fn zsh_editor_bug_bash() {
    editor_bug_bash("zsh");
}
#[test]
fn fish_editor_bug_bash() {
    editor_bug_bash("fish");
}

#[test]
fn interrupt_resize_and_recover_in_all_shells() {
    for shell in ["bash", "zsh", "fish"] {
        let Some(mut s) = Session::new(shell) else {
            continue;
        };
        s.command("sleep 30");
        s.expect(b"\x1b]133;C;cmdq=1");
        let queue = s.queue_path();
        s.send(b"printf queued > queued\r");
        s.expect_queue(&queue, |q| q.len() == 1);
        s.send(b"printf resized > resized");
        s.expect(b"printf resized > resized");
        for (rows, cols) in [(8, 25), (2, 5), (40, 140), (30, 100)] {
            s._master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            s.drain(Duration::from_millis(100));
        }
        s.send(b"\x03");
        s.expect_prompt_after(b"\x1b]133;D;130;cmdq=1");
        s.expect_queue(&queue, |q| q.paused && q.len() == 1);
        assert!(
            !s.file("queued").exists(),
            "{shell}: interruption dispatched the queue"
        );
        s.send(b"\r");
        s.expect_queue(&queue, |q| q.paused && q.len() == 2);
        s.send(b"\x18");
        s.expect_file("queued", "queued");
        s.expect_file("resized", "resized");
    }
}

#[test]
fn bash_occupied_prompt_preserves_line_until_explicit_resume() {
    // Shell setup, keys left at the prompt, keys that finish the line, result.
    for (setup, unfinished, finish, line) in [
        ("", "echo prefix ", "suffix > line", "prefix suffix\n"),
        // A recalled pipeline waits for its next line.
        ("echo prefix", "\x1b[A |\r", "cat > line", "prefix\n"),
        // Rebound history keys leave the recalled text in place.
        (
            r#"bind '"\e[B": beginning-of-line'; history -s 'echo prefix '"#,
            "\x1b[A\x1b[B\x15",
            "\x05suffix > line",
            "prefix suffix\n",
        ),
        // Alt-F stops before '#', so Ctrl-U removes only the x.
        ("", "x#comment\x01\x1bf\x15", "echo > line a", "a#comment\n"),
        // Without an interrupt key, quoted Ctrl-C is ordinary text.
        (
            "stty intr undef",
            "echo prefix \x16\x03",
            "\x7fsuffix > line",
            "prefix suffix\n",
        ),
    ] {
        let Some(mut s) = Session::new("bash") else {
            return;
        };
        if !setup.is_empty() {
            s.command(setup);
            s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
        }
        let path = s.queue_path();
        let paused = |q: &cmdq::queue::Queue| {
            q.paused && q.len() == 1 && q.items()[0].command == "printf ran > queued"
        };
        s.send(format!("{unfinished}\x11printf ran > queued\r\x18\x18").as_bytes());
        s.expect_queue(&path, paused);
        s.command(&format!("\x1bOQ{finish}")); // F2, then the rest of the line.
        s.expect_file("line", line);
        s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
        s.expect_queue(&path, paused);
        assert!(!s.file("queued").exists());
        s.send(b"\x18");
        s.expect_file("queued", "ran");
        s.expect_queue(&path, |q| q.is_empty());
    }
}

#[test]
fn bash_clear_occupied_prompt_then_resume() {
    // Ctrl-C then Ctrl-X, each after F2 or straight from the queue.
    for (focus, resume) in [("\x1bOQ", "\x1bOQ\x18"), ("", "\x18")] {
        let Some(mut s) = Session::new("bash") else {
            return;
        };
        let path = s.queue_path();
        s.send(b"echo prefix \x11printf ran > queued\r\x18");
        s.expect_queue(&path, |q| q.paused && q.len() == 1);
        s.expect("shell line is unfinished · finish it or Ctrl-C to clear".as_bytes());
        s.output.clear();
        s.send(focus.as_bytes());
        s.clear_line();
        // The resize from F2 can redraw the old prompt first. The new one is
        // ready at its end marker. The status is 1 in Bash 3.2, 130 in later ones.
        s.expect_prompt_after(b"\x1b]133;D;1");
        s.expect(b"\x1b]133;B;cmdq=1");
        s.send(resume.as_bytes());
        s.expect_file("queued", "ran");
        s.expect_queue(&path, |q| q.is_empty());
    }
}

#[test]
fn command_after_clearing_the_shell_line_returns_to_the_queue() {
    for shell in ["zsh", "fish"] {
        let Some(mut s) = Session::new(shell) else {
            continue;
        };
        let path = s.queue_path();
        s.send(b"echo prefix \x11printf ran > queued\r\x18");
        s.expect_queue(&path, |q| q.paused && q.len() == 1);
        s.send(b"\x1bOQ"); // F2
        s.clear_line();
        s.command("echo done > line");
        s.expect_file("line", "done\n");
        s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
        s.send(b"\x18"); // The queue has the keyboard again.
        s.expect_file("queued", "ran");
        s.expect_queue(&path, |q| q.is_empty());
    }
}

#[test]
fn bash_separate_escape_after_f2_keeps_recalled_text_out_of_the_queue() {
    // Longer than the reader waits to join Escape with the next key. The
    // second pause also outlasts the wait for a double Escape.
    for pause in [100, 600] {
        let Some(mut s) = Session::new("bash") else {
            return;
        };
        let path = s.queue_path();
        s.command("echo hello");
        s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
        s.send(b"\x11printf ran > queued\r\x1bOQ\x1b"); // Ctrl-Q, F2, Escape
        s.drain(Duration::from_millis(pause));
        s.output.clear();
        s.send(b".\x7f"); // Recall "hello", then delete its last letter.
        s.expect(b"hell");
        s.send(b"\x1bOQ\x18"); // F2, Ctrl-X
        s.expect_queue(&path, |q| q.paused && q.len() == 1);
        s.command("\x1bOQ\x01echo \x05 > line"); // F2, then finish the line.
        s.expect_file("line", "hell\n");
        s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
        assert!(!s.file("queued").exists());
        s.expect_queue(&path, |q| q.paused && q.len() == 1);
        s.send(b"\x18");
        s.expect_file("queued", "ran");
        s.expect_queue(&path, |q| q.is_empty());
    }
}

#[test]
fn bash_queue_advances_with_a_hook_after_the_prompt_markers() {
    let Some(mut s) = Session::new("bash") else {
        return;
    };
    s.command(r#"PROMPT_COMMAND="$PROMPT_COMMAND; history -a""#);
    s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
    let path = s.queue_path();
    s.command("sleep 1");
    s.send(b"printf one > one\rprintf two > two\r");
    s.expect_file("one", "one");
    s.expect_file("two", "two");
    s.expect_queue(&path, |q| q.is_empty() && !q.paused);
}

#[test]
fn bash_prompt_tool_that_drops_the_end_marker_keeps_the_keyboard() {
    let Some(mut s) = Session::new("bash") else {
        return;
    };
    // Prompt tools such as starship run the old hooks, then replace PS1.
    s.command(
        r#"old=$PROMPT_COMMAND; f() { eval "$old"; PS1='MATRIX> '; }; history -s 'sleep 2'; PROMPT_COMMAND=f"#,
    );
    s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
    let path = s.queue_path();
    // Recalled command: only Bash's own marker says that it started.
    s.send(b"\x1b[A\r");
    s.expect(b"\x1b]133;C;cmdq=1");
    s.output.clear();
    s.send(b"pwd\r");
    s.expect_queue(&path, |q| q.len() == 1);
    s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
    // Neither line runs anything, so Bash only reports the next prompt.
    for (index, line) in ["echo )", "# note"].iter().enumerate() {
        s.command(line);
        s.expect_prompt_after(b"\x1b]133;A;cmdq=1");
        let file = format!("typed{index}");
        s.command(&format!("echo {file} > {file}"));
        s.expect_file(&file, &format!("{file}\n"));
        s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
    }
}

#[test]
fn bash_line_read_ahead_without_an_end_marker_keeps_the_queue() {
    let Some(mut s) = Session::new("bash") else {
        return;
    };
    s.command(
        r#"bind 'set enable-bracketed-paste off'; old=$PROMPT_COMMAND; f() { eval "$old"; PS1='MATRIX> '; }; PROMPT_COMMAND=f"#,
    );
    s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
    let path = s.queue_path();
    // Bash reads the second line from the terminal after the first one ends.
    s.send(b"\x1b[200~true\nsleep 2\n\x1b[201~");
    s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
    s.expect(b"\x1b]133;C;cmdq=1");
    s.send(b"pwd\r");
    s.expect_queue(&path, |q| q.len() == 1);
}

#[test]
fn continuation_line_after_f2_keeps_the_queue_until_the_construct_ends() {
    // Alt-S makes the queued command conditional.
    for (shell, open, close, chain) in [
        ("bash", "echo hi; if true", "then echo done > line; fi", ""),
        (
            "bash",
            "echo hi; if true",
            "then echo done > line; fi",
            "\x1bs",
        ),
        (
            "zsh",
            "echo hi; if true",
            "then echo done > line; fi",
            "\x1bs",
        ),
        ("fish", "begin", "echo done > line; end", "\x1bs"),
    ] {
        let Some(mut s) = Session::new(shell) else {
            continue;
        };
        let path = s.queue_path();
        // Ctrl-Q, F2, open the construct, F2, Ctrl-X.
        s.send(format!("\x11printf ran > queued{chain}\r\x1bOQ{open}\r\x1bOQ\x18").as_bytes());
        s.expect_queue(&path, |q| q.paused && q.len() == 1);
        s.command(&format!("\x1bOQ{close}"));
        s.expect_file("line", "done\n");
        s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
        assert!(!s.file("queued").exists());
        s.send(b"\x18");
        s.expect_file("queued", "ran");
        s.expect_queue(&path, |q| q.is_empty());
    }
}

#[test]
fn bash_ctrl_c_in_a_prompt_hook_after_a_submitted_line_keeps_the_queue_usable() {
    let Some(mut s) = Session::new("bash") else {
        return;
    };
    // The hook is slow once `slow` exists, and says when it is running.
    s.command(
        r#"PROMPT_COMMAND="${PROMPT_COMMAND%_cmdq_prompt_end}"$'[[ ! -e slow ]] || { rm slow; echo HOOK; sleep 3; }\n_cmdq_prompt_end'"#,
    );
    s.expect_prompt_after(b"\x1b]133;D;0;cmdq=1");
    let path = s.queue_path();
    s.command("sleep 1; : > slow");
    s.expect(b"\x1b]133;C;cmdq=1");
    s.send(b"printf ran > queued\r");
    s.expect_queue(&path, |q| q.len() == 1);
    s.expect(b"HOOK");
    s.output.clear();
    s.send(b"echo typed > typed\r");
    s.drain(Duration::from_millis(200));
    s.send(b"\x03");
    s.expect_queue(&path, |q| q.paused && q.len() == 1);
    s.expect(b"MATRIX> ");
    // Longer than the wait before a running command's terminal mode counts.
    s.drain(Duration::from_millis(500));
    s.send(b"\x18");
    s.expect_file("queued", "ran");
    s.expect_queue(&path, |q| q.is_empty());
    assert!(!s.file("typed").exists());
}
