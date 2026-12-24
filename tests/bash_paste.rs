//! Bracketed paste at a Bash prompt that follows a command. A scripted shell
//! stands in for Bash 5.1+, so this also runs where Bash is older (macOS) and
//! never enables paste mode itself.
#![cfg(unix)]

mod common;

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

/// Prints what Bash 5.1+ prints around one command: paste mode goes on after
/// the command-end marker (D) and before the prompt-end marker (B). Then saves
/// the raw input it gets at the second prompt.
const FAKE_BASH: &str = r#"#!/bin/sh
prompt() { printf '\033]133;A;cmdq=1\007\033[?2004h%s\033]133;B;cmdq=1\007' "$1"; }
prompt 'first> '
read -r _
printf '\033[?2004l\033]133;C;cmdq=1\007\033]133;D;0;cmdq=1\007'
stty raw -echo
prompt 'second> '
exec cat > "${0%/*}/received"
"#;

#[test]
fn paste_after_a_bash_command_keeps_its_markers() {
    let dir = tempfile::tempdir().unwrap();
    // cmdq picks its Bash handling from the file name.
    let shell = dir.path().join("bash");
    std::fs::write(&shell, FAKE_BASH).unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(common::cmdq_binary());
    cmd.arg("--shell");
    cmd.arg(&shell);
    cmd.cwd(dir.path());
    cmd.env_remove("CMDQ_ACTIVE");
    cmd.env("HOME", dir.path());
    cmd.env("XDG_CONFIG_HOME", dir.path().join("config"));
    cmd.env("XDG_DATA_HOME", dir.path().join("data"));
    cmd.env("TERM", "xterm-256color");
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut output = Vec::new();
    let mut wait_for = |needle: &str| {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !String::from_utf8_lossy(&output).contains(needle) {
            assert!(
                Instant::now() < deadline,
                "missing {needle:?}; output: {:?}",
                String::from_utf8_lossy(&output)
            );
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(20)) {
                output.extend_from_slice(&chunk);
            }
        }
    };

    wait_for("first> \x1b]133;B;cmdq=1\x07");
    writer.write_all(b"true\r").unwrap();
    wait_for("second> \x1b]133;B;cmdq=1\x07");
    let paste = "\x1b[200~echo one\necho two\n\x1b[201~";
    writer.write_all(paste.as_bytes()).unwrap();

    let received = || std::fs::read_to_string(dir.path().join("received")).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(5);
    while received() != paste && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(received(), paste, "the shell got the paste without markers");
}
