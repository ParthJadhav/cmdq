//! Thin wrapper around `portable-pty`: spawn the user's shell in a pseudo
//! terminal and expose the master side for read/write/resize.
//!
//! We set `CMDQ_ACTIVE=1` so the shell integration snippet (sourced from rc)
//! knows to install OSC 133 hooks. We also try to source the snippet directly
//! for zsh/bash/fish via a generated rc/init hook so users without integration
//! in their rc still get markers automatically.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use portable_pty::{Child, CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system};

use crate::atomic_file::{self, Access};
use crate::shell_integration::{
    GENERATED_ZSHENV_START, ShellKind, shell_single_quote, write_integration_script, zsh_dot_dir,
    zsh_startup_dir,
};

const STALE_SESSION_DIR_AGE: Duration = Duration::from_secs(24 * 60 * 60);

pub struct ShellPty {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    session_dirs: Vec<PathBuf>,
}

pub struct PtyIo {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
}

impl ShellPty {
    /// Spawn `shell_path` with cmdq's integration. Returns the pty + io handles.
    pub fn spawn(shell_path: &str, kind: ShellKind, cols: u16, rows: u16) -> Result<(Self, PtyIo)> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("openpty failed")?;

        // A supported shell must have working hooks; silently falling back
        // leaves a queue that accepts commands but never dispatches them.
        let integration_script = match kind {
            ShellKind::Sh => None,
            _ => Some(write_integration_script(kind).context("prepare shell integration")?),
        };
        let mut session_dirs = Vec::new();

        let mut cmd = CommandBuilder::new(shell_path);

        cmd.env("CMDQ_ACTIVE", "1");

        // Force interactive shell so rc files / init hooks are sourced.
        match kind {
            ShellKind::Zsh => {
                cmd.arg("-i");
                if let Some(script) = &integration_script {
                    let user_zdotdir = zsh_dot_dir(&["_CMDQ_LAUNCH_ZDOTDIR", "_CMDQ_USER_ZDOTDIR"])
                        .context("no home directory")?;
                    let zdotdir = prepare_zdotdir(script).context("prepare zsh startup files")?;
                    cmd.env("ZDOTDIR", zdotdir);
                    cmd.env("_CMDQ_LAUNCH_ZDOTDIR", user_zdotdir);
                }
            }
            ShellKind::Bash => {
                cmd.arg("--noprofile");
                if let Some(script) = &integration_script {
                    let (rcfile, session_dir) =
                        prepare_bash_rcfile(script).context("prepare bash startup file")?;
                    cmd.arg("--rcfile");
                    cmd.arg(rcfile);
                    session_dirs.push(session_dir);
                }
                cmd.arg("-i");
            }
            ShellKind::Fish => {
                if let Some(script) = &integration_script {
                    cmd.arg("--init-command");
                    cmd.arg(format!("source {}", shell_single_quote(script)));
                }
                cmd.arg("-i");
            }
            ShellKind::Sh => {
                cmd.arg("-i");
            }
        }

        if let Ok(cwd) = std::env::current_dir() {
            cmd.cwd(cwd);
        }

        let child = match pair.slave.spawn_command(cmd) {
            Ok(child) => child,
            Err(error) => {
                for dir in &session_dirs {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return Err(error).context("failed to spawn shell");
            }
        };

        // Drop the slave; the child holds it open via its fd.
        drop(pair.slave);
        let pty = Self {
            master: pair.master,
            child,
            session_dirs,
        };

        let reader = pty
            .master
            .try_clone_reader()
            .context("failed to clone pty reader")?;
        let writer = pty
            .master
            .take_writer()
            .context("failed to take pty writer")?;

        Ok((pty, PtyIo { reader, writer }))
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("pty resize failed")?;
        Ok(())
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        Ok(self.child.try_wait()?)
    }

    pub fn kill(&mut self) -> Result<()> {
        self.child.kill()?;
        Ok(())
    }

    pub fn session_dirs(&self) -> &[PathBuf] {
        &self.session_dirs
    }

    /// Programs can read keys or passwords without entering the alternate
    /// screen (less -X, REPLs, read -s, ssh). Inspect the actual terminal
    /// discipline rather than depending on their prompt wording.
    pub fn needs_direct_input(&self) -> bool {
        #[cfg(unix)]
        {
            use nix::libc::{ECHO, ICANON};
            self.master.get_termios().is_some_and(|termios| {
                // portable-pty exposes flags from its own nix version. Compare
                // the OS bits so dependency upgrades do not couple Rust types.
                let flags = termios.local_flags.bits();
                flags & ICANON == 0 || flags & ECHO == 0
            })
        }
        #[cfg(not(unix))]
        false
    }
}

impl Drop for ShellPty {
    fn drop(&mut self) {
        // Also cover early errors after spawning (raw-mode setup, input or
        // output failure); otherwise the shell can outlive its wrapper.
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
        }
        for dir in self.session_dirs.drain(..) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Build a temporary bash rcfile that sources the user's real ~/.bashrc and
/// then cmdq's integration script. Interactive bash ignores BASH_ENV, so
/// --rcfile is the only reliable way to make clean bash sessions emit markers.
fn prepare_bash_rcfile(script: &Path) -> Result<(PathBuf, PathBuf)> {
    let session_dir = prepare_session_dir("bash")?;
    let rcfile = session_dir.join("bashrc");

    let real_home = dirs::home_dir().context("no home directory")?;
    let real_bashrc_q = shell_single_quote(&real_home.join(".bashrc"));
    let real_bash_profile_q = shell_single_quote(&real_home.join(".bash_profile"));
    let real_bash_login_q = shell_single_quote(&real_home.join(".bash_login"));
    let real_profile_q = shell_single_quote(&real_home.join(".profile"));
    let script_q = shell_single_quote(script);
    let content = format!(
        "if [ -f {real_bashrc_q} ]; then\n  . {real_bashrc_q}\nelif [ -f {real_bash_profile_q} ]; then\n  . {real_bash_profile_q}\nelif [ -f {real_bash_login_q} ]; then\n  . {real_bash_login_q}\nelif [ -f {real_profile_q} ]; then\n  . {real_profile_q}\nfi\n[ -f {script_q} ] && . {script_q}\n"
    );
    atomic_file::write(&rcfile, content.as_bytes(), Access::Inherit)?;
    Ok((rcfile, session_dir))
}

/// Write the ZDOTDIR files that source the user's real zsh startup files and
/// then our integration script. This means cmdq users get OSC 133 even without
/// running `--install-integration`.
///
/// Sessions share these files, so the user's folder must come from the
/// environment: `_CMDQ_LAUNCH_ZDOTDIR` is where zsh would have looked without
/// cmdq, and `_CMDQ_USER_ZDOTDIR` is where the user's `.zshenv` moved it to.
/// The first never changes, so `exec zsh` starts from the same `.zshenv`.
fn prepare_zdotdir(script: &Path) -> Result<PathBuf> {
    // Earlier versions kept these files in session folders.
    cleanup_stale_session_dirs(&sessions_dir()?);
    let zdotdir = zsh_startup_dir()?;

    let zdotdir_q = shell_single_quote(&zdotdir);
    let zshenv = format!(
        "{GENERATED_ZSHENV_START}{zdotdir_q}\n\
         _CMDQ_USER_ZDOTDIR=\"${{_CMDQ_LAUNCH_ZDOTDIR:-$HOME}}\"\n\
         [ -f \"$_CMDQ_USER_ZDOTDIR/.zshenv\" ] && source \"$_CMDQ_USER_ZDOTDIR/.zshenv\"\n\
         if [[ -n \"${{ZDOTDIR:-}}\" && \"$ZDOTDIR\" != \"$_CMDQ_SYNTHETIC_ZDOTDIR\" ]]; then\n\
         \x20 _CMDQ_USER_ZDOTDIR=\"$ZDOTDIR\"\n\
         fi\n\
         export _CMDQ_SYNTHETIC_ZDOTDIR _CMDQ_USER_ZDOTDIR\n\
         export ZDOTDIR=\"$_CMDQ_SYNTHETIC_ZDOTDIR\"\n"
    );
    atomic_file::write(&zdotdir.join(".zshenv"), zshenv.as_bytes(), Access::Inherit)?;

    // Source the user's file at top level, never from inside a function:
    // `typeset -U path PATH` or `typeset -U fpath` at the top of a zshrc
    // would otherwise become function-local and vanish (taking every
    // autoloadable function, including add-zsh-hook, with it).
    let mk = |dest: &Path, file: &str, is_zshrc: bool| -> Result<()> {
        let mut content = String::new();
        if is_zshrc {
            // macOS's /etc/zshrc has just derived HISTFILE from our ZDOTDIR,
            // and Terminal.app's startup file keeps a copy to append to on
            // exit. Point both at the user's folder.
            for var in ["HISTFILE", "SHELL_SESSION_HISTFILE_SHARED"] {
                content.push_str(&format!(
                    "if [[ \"${{{var}:-}}\" == \"$_CMDQ_SYNTHETIC_ZDOTDIR/.zsh_history\" ]]; then\n\
                     \x20 {var}=\"$_CMDQ_USER_ZDOTDIR/.zsh_history\"\n\
                     fi\n"
                ));
            }
        }
        content.push_str(&format!(
            "if [[ -n \"${{_CMDQ_USER_ZDOTDIR:-}}\" && -f \"$_CMDQ_USER_ZDOTDIR/{file}\" ]]; then\n\
             \x20 _cmdq_saved_zdotdir=\"${{ZDOTDIR:-}}\"\n\
             \x20 export ZDOTDIR=\"$_CMDQ_USER_ZDOTDIR\"\n\
             \x20 source \"$_CMDQ_USER_ZDOTDIR/{file}\"\n\
             \x20 export ZDOTDIR=\"$_cmdq_saved_zdotdir\"\n\
             \x20 unset _cmdq_saved_zdotdir\n\
             fi\n"
        ));
        if is_zshrc {
            let script_q = shell_single_quote(script);
            content.push_str(&format!("[ -f {script_q} ] && source {script_q}\n"));
        }
        atomic_file::write(dest, content.as_bytes(), Access::Inherit)
    };

    mk(&zdotdir.join(".zprofile"), ".zprofile", false)?;
    // Source the integration *after* user's own zshrc so our hooks add to theirs.
    mk(&zdotdir.join(".zshrc"), ".zshrc", true)?;
    mk(&zdotdir.join(".zlogin"), ".zlogin", false)?;

    Ok(zdotdir)
}

fn sessions_dir() -> Result<PathBuf> {
    Ok(crate::paths::data_dir()
        .context("could not locate home/data dir")?
        .join("cmdq")
        .join("sessions"))
}

fn prepare_session_dir(prefix: &str) -> Result<PathBuf> {
    let base = sessions_dir()?;
    std::fs::create_dir_all(&base).with_context(|| format!("creating {}", base.display()))?;
    cleanup_stale_session_dirs(&base);
    atomic_file::create_unique_dir(&base, &format!("{prefix}-"))
}

fn cleanup_stale_session_dirs(base: &Path) {
    cleanup_stale_session_dirs_at(base, atomic_file::unix_nanos());
}

fn cleanup_stale_session_dirs_at(base: &Path, now_nanos: u128) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    let stale_age = STALE_SESSION_DIR_AGE.as_nanos();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(created_nanos) = session_dir_created_nanos(name) else {
            continue;
        };
        if now_nanos.saturating_sub(created_nanos) > stale_age {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn session_dir_created_nanos(name: &str) -> Option<u128> {
    if !(name.starts_with("bash-") || name.starts_with("zsh-")) {
        return None;
    }
    let mut parts = name.rsplitn(3, '-');
    let _attempt = parts.next()?;
    let suffix = parts.next()?.parse::<u128>().ok()?;
    let _prefix_and_pid = parts.next()?;
    Some(atomic_file::unique_suffix_nanos(suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_stale_session_dirs_removes_only_old_synthetic_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let now = STALE_SESSION_DIR_AGE.as_nanos() + 1_000;
        let stale_suffix = (now - STALE_SESSION_DIR_AGE.as_nanos() - 1).saturating_mul(1000);
        let fresh_suffix = (now - 10).saturating_mul(1000);
        let stale = base.join(format!("bash-123-{stale_suffix}-0"));
        let fresh = base.join(format!("zsh-123-{fresh_suffix}-0"));
        let unrelated = base.join("notes-123-0-0");
        std::fs::create_dir(&stale).unwrap();
        std::fs::create_dir(&fresh).unwrap();
        std::fs::create_dir(&unrelated).unwrap();

        cleanup_stale_session_dirs_at(base, now);

        assert!(!stale.exists(), "stale synthetic dir should be pruned");
        assert!(fresh.exists(), "fresh synthetic dir should stay");
        assert!(unrelated.exists(), "unrelated dirs must not be pruned");
    }
}
