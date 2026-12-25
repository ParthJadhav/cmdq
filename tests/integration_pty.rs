//! Integration test: spawn a real bash shell with cmdq's OSC 133 integration
//! sourced, drive a command through it, and verify the OSC 133 markers reach
//! the master side. This proves the wiring end-to-end without a TUI.

use std::io::{Read, Write};
use std::process::Command;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

const SHELL_INTEGRATION_BASH: &str = include_str!("../shell/integration.bash");

/// Written once and shared: tests run in parallel, and rewriting the file would
/// let another test's shell source it while it is empty.
fn write_temp_integration() -> std::path::PathBuf {
    static PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("cmdq-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("integration.bash");
        std::fs::write(&path, SHELL_INTEGRATION_BASH).unwrap();
        path
    })
    .clone()
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[test]
fn bash_integration_emits_osc133_markers() {
    let bash = std::path::Path::new("/bin/bash");
    let bash_path = bash.to_string_lossy().into_owned();

    let integration_path = write_temp_integration();

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let rcfile = integration_path.parent().unwrap().join("bashrc");
    std::fs::write(
        &rcfile,
        format!(
            "PS1='PROMPT> '\nsource \"{}\"\n",
            integration_path.display()
        ),
    )
    .unwrap();

    let mut cmd = CommandBuilder::new(&bash_path);
    cmd.arg("--noprofile");
    cmd.arg("--rcfile");
    cmd.arg(&rcfile);
    cmd.arg("-i");
    cmd.env("CMDQ_ACTIVE", "1");
    cmd.env("TERM", "xterm-256color");

    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();

    // Reader thread.
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Helper: collect bytes for up to a duration.
    let collect_until = |needle: &[u8], timeout: Duration, accum: &mut Vec<u8>| -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if accum.windows(needle.len()).any(|w| w == needle) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
                Ok(b) => accum.extend_from_slice(&b),
                Err(_) => continue,
            }
        }
        accum.windows(needle.len()).any(|w| w == needle)
    };

    let mut accum: Vec<u8> = Vec::new();

    // Wait for first prompt + PromptStart marker.
    assert!(
        collect_until(b"PROMPT>", Duration::from_secs(5), &mut accum),
        "did not see initial prompt"
    );
    let saw_prompt_start = accum.windows(7).any(|w| w == b"\x1b]133;A");
    assert!(
        saw_prompt_start,
        "expected 133;A marker before first prompt; got {} bytes",
        accum.len()
    );

    // Run a command.
    writer.write_all(b"echo hello-cmdq\n").unwrap();
    writer.flush().unwrap();

    // Wait for D marker (final, comes after output) — by the time we see it
    // we will also have seen C.
    assert!(
        collect_until(b"\x1b]133;D", Duration::from_secs(5), &mut accum),
        "did not see CommandEnd marker; got: {:?}",
        String::from_utf8_lossy(&accum)
    );

    let saw_start = accum.windows(7).any(|w| w == b"\x1b]133;C");
    let saw_end = accum.windows(7).any(|w| w == b"\x1b]133;D");
    assert!(saw_start, "expected 133;C marker for command start");
    assert!(saw_end, "expected 133;D marker for command end");
    assert!(
        accum
            .windows(b"hello-cmdq".len())
            .any(|w| w == b"hello-cmdq"),
        "expected command output 'hello-cmdq' in stream"
    );

    // Clean up.
    writer.write_all(b"exit\n").unwrap();
    writer.flush().unwrap();
    let _ = child.wait();
}

/// Each shell's hook must report the new cwd (OSC 7) before the
/// command-end marker, so dispatch decisions see the directory the next
/// queued command would run in.
fn assert_integration_contract(shell: &str) {
    let Some(shell_path) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(shell))
        .find(|path| path.is_file())
    else {
        assert!(
            std::env::var_os("CMDQ_REQUIRE_SHELL_MATRIX").is_none(),
            "required shell missing: {shell}"
        );
        eprintln!("skipping unavailable shell: {shell}");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let start = dir.join("start");
    let next = dir.join("next");
    std::fs::create_dir_all(&start).unwrap();
    std::fs::create_dir_all(&next).unwrap();
    let snippet = match shell {
        "bash" => SHELL_INTEGRATION_BASH,
        "zsh" => include_str!("../shell/integration.zsh"),
        _ => include_str!("../shell/integration.fish"),
    };
    let integration = dir.join(format!("integration.{shell}"));
    std::fs::write(&integration, snippet).unwrap();

    let mut cmd = CommandBuilder::new(&shell_path);
    match shell {
        "bash" => {
            let rcfile = dir.join("bashrc");
            std::fs::write(
                &rcfile,
                format!(
                    "PS1='PROMPT> '\nsource {}\n",
                    shell_quote(&integration.to_string_lossy())
                ),
            )
            .unwrap();
            cmd.args(["--noprofile", "--rcfile"]);
            cmd.arg(&rcfile);
        }
        "zsh" => {
            std::fs::write(
                dir.join(".zshrc"),
                format!(
                    "PROMPT='PROMPT> '\nsource {}\n",
                    shell_quote(&integration.to_string_lossy())
                ),
            )
            .unwrap();
            cmd.env("ZDOTDIR", dir);
        }
        _ => {
            cmd.args(["--no-config", "--init-command"]);
            cmd.arg(format!(
                "source {}",
                shell_quote(&integration.to_string_lossy())
            ));
            cmd.env("XDG_CONFIG_HOME", dir);
        }
    }
    cmd.arg("-i");
    cmd.cwd(&start);
    cmd.env("CMDQ_ACTIVE", "1");
    cmd.env("TERM", "xterm-256color");
    cmd.env("HOME", dir);

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut accum = Vec::new();
    assert!(
        wait_answering_queries(&mut *writer, &rx, &mut accum, b"\x1b]133;A"),
        "{shell}: no prompt marker; output:\n{}",
        String::from_utf8_lossy(&accum)
    );
    accum.clear();
    writer
        .write_all(format!("cd {}\n", shell_quote(&next.to_string_lossy())).as_bytes())
        .unwrap();
    writer.flush().unwrap();
    assert!(
        wait_answering_queries(&mut *writer, &rx, &mut accum, b"\x1b]133;D;0;cmdq=1"),
        "{shell}: no command-end marker; output:\n{}",
        String::from_utf8_lossy(&accum)
    );

    let cwd_marker = format!("\x1b]7;file://localhost{}\x07", next.to_string_lossy());
    let cwd_pos = find_bytes(&accum, cwd_marker.as_bytes()).unwrap_or_else(|| {
        panic!(
            "{shell}: missing cwd marker for {}; output:\n{}",
            next.display(),
            String::from_utf8_lossy(&accum)
        )
    });
    let end_pos = find_bytes(&accum, b"\x1b]133;D;0;cmdq=1").unwrap();
    assert!(
        cwd_pos < end_pos,
        "{shell}: cwd marker must arrive before command end; output:\n{}",
        String::from_utf8_lossy(&accum)
    );

    // The load guard must not leak into programs the shell starts, or a
    // nested shell would skip its own integration.
    writer
        .write_all(b"/bin/sh -c 'echo nested-guard:${CMDQ_INTEGRATION_LOADED-unset}.'\n")
        .unwrap();
    writer.flush().unwrap();
    assert!(
        wait_answering_queries(&mut *writer, &rx, &mut accum, b"nested-guard:unset."),
        "{shell}: integration guard leaked into a child process; output:\n{}",
        String::from_utf8_lossy(&accum)
    );

    let _ = child.kill();
    let _ = child.wait();
}

/// Like `wait_for_bytes`, answering the terminal queries modern fish blocks
/// on before drawing its first prompt.
fn wait_answering_queries(
    writer: &mut dyn Write,
    rx: &std::sync::mpsc::Receiver<Vec<u8>>,
    accum: &mut Vec<u8>,
    needle: &[u8],
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while find_bytes(accum, needle).is_none() {
        if Instant::now() >= deadline {
            return false;
        }
        if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(50)) {
            for (query, reply) in [
                (&b"\x1b[0c"[..], &b"\x1b[?1;2c"[..]),
                (b"\x1b[?u", b"\x1b[?0u"),
            ] {
                if find_bytes(&chunk, query).is_some() {
                    writer.write_all(reply).unwrap();
                    writer.flush().unwrap();
                }
            }
            accum.extend_from_slice(&chunk);
        }
    }
    true
}

#[test]
fn integrations_report_cwd_first_and_keep_their_guard_local() {
    for shell in ["bash", "zsh", "fish"] {
        assert_integration_contract(shell);
    }
}

#[test]
fn detector_picks_up_real_shell_markers() {
    // Same setup as above, but feed bytes through cmdq's actual Detector.

    let integration_path = write_temp_integration();
    let rcfile = integration_path.parent().unwrap().join("bashrc-detector");
    std::fs::write(
        &rcfile,
        format!("PS1='$ '\nsource \"{}\"\n", integration_path.display()),
    )
    .unwrap();

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let mut cmd = CommandBuilder::new("/bin/bash");
    cmd.arg("--noprofile");
    cmd.arg("--rcfile");
    cmd.arg(&rcfile);
    cmd.arg("-i");
    cmd.env("CMDQ_ACTIVE", "1");
    cmd.env("TERM", "xterm-256color");

    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();

    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    use cmdq::osc133::{Detector, Event};
    let mut detector = Detector::new();
    let mut events: Vec<Event> = Vec::new();
    let mut deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(b) = rx.recv_timeout(Duration::from_millis(200)) {
            for ev in detector.feed(&b) {
                events.push(ev);
            }
        }
        if events.iter().any(|e| matches!(e, Event::PromptStart)) {
            break;
        }
    }
    assert!(
        events.iter().any(|e| matches!(e, Event::PromptStart)),
        "no PromptStart from detector after waiting; events: {:?}",
        events
    );

    // Run a quick command.
    writer.write_all(b"true\n").unwrap();
    writer.flush().unwrap();
    deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(b) = rx.recv_timeout(Duration::from_millis(200)) {
            for ev in detector.feed(&b) {
                events.push(ev);
            }
        }
        if events.iter().any(|e| matches!(e, Event::CommandEnd { .. })) {
            break;
        }
    }

    let saw_start = events.iter().any(|e| matches!(e, Event::CommandStart));
    let saw_end_zero = events
        .iter()
        .any(|e| matches!(e, Event::CommandEnd { exit_code: Some(0) }));
    assert!(
        saw_start,
        "detector missed CommandStart; events: {:?}",
        events
    );
    assert!(
        saw_end_zero,
        "detector missed CommandEnd exit=0; events: {:?}",
        events
    );

    writer.write_all(b"exit\n").unwrap();
    let _ = child.wait();
}

#[test]
fn bash_integration_preserves_existing_debug_trap() {
    let integration_path = write_temp_integration();
    let dir = integration_path.parent().unwrap();
    let debug_log = dir.join("debug-trap.log");
    let rcfile = dir.join("bashrc-debug-trap");
    std::fs::write(
        &rcfile,
        format!(
            "PS1='$ '\ntrap 'printf \"DEBUG:%s\\n\" \"$BASH_COMMAND\" >> \"$DEBUG_LOG\"' DEBUG\nsource \"{}\"\n: > \"$DEBUG_LOG\"\n",
            integration_path.display()
        ),
    )
    .unwrap();

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let mut cmd = CommandBuilder::new("/bin/bash");
    cmd.arg("--noprofile");
    cmd.arg("--rcfile");
    cmd.arg(&rcfile);
    cmd.arg("-i");
    cmd.env("CMDQ_ACTIVE", "1");
    cmd.env("TERM", "xterm-256color");
    cmd.env("DEBUG_LOG", &debug_log);

    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();

    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut accum = Vec::new();
    assert!(
        wait_for_bytes(&rx, &mut accum, b"\x1b]133;A", Duration::from_secs(5)),
        "no prompt marker before debug-trap command; output:\n{}",
        String::from_utf8_lossy(&accum)
    );

    writer.write_all(b"echo debug-target\n").unwrap();
    writer.flush().unwrap();
    assert!(
        wait_for_bytes(&rx, &mut accum, b"debug-target", Duration::from_secs(5)),
        "no user command output after debug-trap command; output:\n{}",
        String::from_utf8_lossy(&accum)
    );
    assert!(
        wait_for_bytes(&rx, &mut accum, b"\x1b]133;D;0", Duration::from_secs(5)),
        "no command-end marker after user command; output:\n{}",
        String::from_utf8_lossy(&accum)
    );

    let log = std::fs::read_to_string(&debug_log).unwrap_or_default();
    assert!(
        log.contains("echo debug-target"),
        "existing DEBUG trap did not see user command; log={log:?}; output:\n{}",
        String::from_utf8_lossy(&accum)
    );

    writer.write_all(b"exit\n").unwrap();
    let _ = child.wait();
}

/// The DEBUG trap fires for every simple command, so entering the hook function
/// after the start marker is sent makes loops many times slower.
#[test]
fn bash_integration_skips_hook_function_once_command_started() {
    let integration_path = write_temp_integration();
    let dir = integration_path.parent().unwrap();
    for (name, user_trap) in [("none", ""), ("user", "trap ': user-trap' DEBUG\n")] {
        let rcfile = dir.join(format!("bashrc-debug-guard-{name}"));
        std::fs::write(
            &rcfile,
            format!(
                "PS1='$ '\n{user_trap}source \"{}\"\n",
                integration_path.display()
            ),
        )
        .unwrap();

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut cmd = CommandBuilder::new("/bin/bash");
        cmd.arg("--noprofile");
        cmd.arg("--rcfile");
        cmd.arg(&rcfile);
        cmd.arg("-i");
        cmd.env("CMDQ_ACTIVE", "1");
        cmd.env("TERM", "xterm-256color");

        let mut child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });

        let mut accum = Vec::new();
        assert!(
            wait_for_bytes(&rx, &mut accum, b"\x1b]133;B", Duration::from_secs(10)),
            "{name}: no prompt; output:\n{}",
            String::from_utf8_lossy(&accum)
        );
        accum.clear();
        writer.write_all(b"set -x; : a; : b; set +x\n").unwrap();
        writer.flush().unwrap();
        let ended = wait_for_bytes(&rx, &mut accum, b"\x1b]133;D;0", Duration::from_secs(10));

        // Kill rather than type `exit`, so a stuck shell cannot hang the suite.
        let _ = child.kill();
        let _ = child.wait();

        let output = String::from_utf8_lossy(&accum);
        assert!(ended, "{name}: no command-end marker; output:\n{output}");
        assert_eq!(
            output.matches("\x1b]133;C").count(),
            1,
            "{name}: expected one command-start marker; output:\n{output}"
        );
        assert!(
            output.contains("+ : a") && output.contains("+ : b"),
            "{name}: commands were not traced; output:\n{output}"
        );
        assert_eq!(
            output.contains("+ : user-trap"),
            !user_trap.is_empty(),
            "{name}: unexpected user DEBUG trap activity; output:\n{output}"
        );
        assert!(
            !output.contains("_cmdq_preexec"),
            "{name}: hook function ran after the command started; output:\n{output}"
        );
    }
}

#[test]
fn bash_integration_accepts_prompt_command_with_trailing_semicolon() {
    let integration_path = write_temp_integration();
    let dir = integration_path.parent().unwrap();
    let hook = r#"printf "hook:%s\n" "$?" >> "$HOOK_LOG""#;

    for (case, suffix) in [("plain", ""), ("semicolon", ";"), ("semicolon-space", "; ")] {
        let hook_log = dir.join(format!("prompt-command-{case}.log"));
        let _ = std::fs::remove_file(&hook_log);
        let rcfile = dir.join(format!("bashrc-prompt-command-{case}"));
        // Some distributions' system bashrc makes PROMPT_COMMAND an array, and
        // assigning to it would keep it one. Unset it to test a plain string.
        std::fs::write(
            &rcfile,
            format!(
                "PS1='$ '\nunset PROMPT_COMMAND\nPROMPT_COMMAND={}\nsource \"{}\"\n",
                shell_quote(&format!("{hook}{suffix}")),
                integration_path.display()
            ),
        )
        .unwrap();

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();

        let mut cmd = CommandBuilder::new("/bin/bash");
        cmd.arg("--noprofile");
        cmd.arg("--rcfile");
        cmd.arg(&rcfile);
        cmd.arg("-i");
        cmd.env("CMDQ_ACTIVE", "1");
        cmd.env("TERM", "xterm-256color");
        cmd.env("HOOK_LOG", &hook_log);

        let mut child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut writer = pair.master.take_writer().unwrap();

        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });

        // Each round starts with an empty buffer, so the markers it sees belong
        // to that round's command and the prompt that follows it.
        let rounds: [(&str, &[&str]); 3] = [
            ("", &["\x1b]133;A", "\x1b]133;B"]),
            (
                "echo target\n",
                &["\x1b]133;C", "\x1b]133;D;0", "\x1b]133;A", "\x1b]133;B"],
            ),
            (
                "(exit 7)\n",
                &["\x1b]133;C", "\x1b]133;D;7", "\x1b]133;A", "\x1b]133;B"],
            ),
        ];
        for (input, markers) in rounds {
            writer.write_all(input.as_bytes()).unwrap();
            writer.flush().unwrap();
            let mut accum = Vec::new();
            for marker in markers {
                let seen =
                    wait_for_bytes(&rx, &mut accum, marker.as_bytes(), Duration::from_secs(5));
                let output = String::from_utf8_lossy(&accum);
                assert!(
                    seen,
                    "{case}: no {marker:?} after {input:?}; output:\n{output}"
                );
                assert!(
                    !output.contains("syntax error"),
                    "{case}: bash rejected PROMPT_COMMAND; output:\n{output}"
                );
            }
        }

        // The user's hook ran at every prompt and saw the command's status.
        let log = std::fs::read_to_string(&hook_log).unwrap_or_default();
        assert!(
            log.ends_with("hook:0\nhook:7\n"),
            "{case}: user prompt hook did not run with the command status; log={log:?}"
        );

        // Kill rather than type `exit`, so a stuck shell cannot hang the suite.
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[test]
fn bash_integration_preserves_prompt_command_array_shape() {
    let integration_path = write_temp_integration();
    let script = format!(
        "PROMPT_COMMAND=('printf user-one' 'printf user-two'); \
         CMDQ_ACTIVE=1; \
         source {}; \
         declare -p PROMPT_COMMAND",
        shell_quote(&integration_path.to_string_lossy())
    );

    let output = Command::new("/bin/bash")
        .args(["-lc", &script])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "bash failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("declare -a PROMPT_COMMAND="),
        "PROMPT_COMMAND was flattened instead of preserved as an array: {stdout}"
    );
    assert!(
        stdout.contains("[0]=\"_CMDQ_LAST_STATUS=") && stdout.contains("_cmdq_prompt_start"),
        "cmdq prompt start hook was not prepended: {stdout}"
    );
    assert!(
        stdout.contains("[1]=\"printf user-one\""),
        "first user PROMPT_COMMAND entry was not preserved: {stdout}"
    );
    assert!(
        stdout.contains("[2]=\"printf user-two\""),
        "second user PROMPT_COMMAND entry was not preserved: {stdout}"
    );
    assert!(
        stdout.contains("[3]=\"_cmdq_prompt_end\""),
        "cmdq prompt cleanup hook was not appended: {stdout}"
    );
}

fn wait_for_bytes(
    rx: &std::sync::mpsc::Receiver<Vec<u8>>,
    accum: &mut Vec<u8>,
    needle: &[u8],
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if accum.windows(needle.len()).any(|w| w == needle) {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if let Ok(b) = rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
            accum.extend_from_slice(&b);
        }
    }
    accum.windows(needle.len()).any(|w| w == needle)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
