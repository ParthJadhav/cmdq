//! Guards the CI action that installs the shells the PTY tests need. A source
//! build of those shells exhausts the job timeout before any test runs.

use std::path::Path;

/// The steps of the test-dependencies action, or `None` in the published
/// crate, which excludes `.github`.
fn action_steps() -> Option<Vec<String>> {
    let github = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github");
    if !github.exists() {
        eprintln!("skipping: .github is not part of the published crate");
        return None;
    }
    let action =
        std::fs::read_to_string(github.join("actions/test-dependencies/action.yml")).unwrap();
    Some(
        action
            .split("\n    - name: ")
            .skip(1)
            .map(str::to_owned)
            .collect(),
    )
}

fn condition(step: &str) -> &str {
    step.lines()
        .find_map(|line| line.trim().strip_prefix("if: "))
        .unwrap_or_default()
}

#[test]
fn homebrew_installs_only_on_apple_silicon() {
    let Some(steps) = action_steps() else { return };
    let brew: Vec<_> = steps
        .iter()
        .filter(|step| step.contains("brew install"))
        .collect();
    assert_eq!(brew.len(), 1, "expected one Homebrew step: {brew:?}");
    assert_eq!(
        condition(brew[0]),
        "runner.os == 'macOS' && runner.arch == 'ARM64'"
    );
}

#[test]
fn intel_macs_install_verified_prebuilt_shells() {
    let Some(steps) = action_steps() else { return };
    let step = steps
        .iter()
        .find(|step| condition(step) == "runner.os == 'macOS' && runner.arch == 'X64'")
        .expect("no step installs shells on Intel Macs");
    let line = |needle: &str| {
        step.lines()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("Intel step lacks {needle:?}:\n{step}"))
    };

    line("set -euo pipefail");
    let verify = line("shasum -a 256 -c");
    let install = line("sudo installer -pkg");
    assert!(verify < install, "checksum must be verified before install");
    assert!(
        step.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word.len() == 64 && word.chars().all(|c| c.is_ascii_hexdigit())),
        "Intel step has no pinned SHA-256:\n{step}"
    );

    // `-b` makes a missing archive an error instead of a source build.
    let ports: Vec<_> = step
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("bin/port "))
        .collect();
    assert_eq!(
        ports,
        ["sudo /opt/local/bin/port -N -b install fish bash tmux"]
    );
    line(r#"echo /opt/local/bin >> "$GITHUB_PATH""#);
}
