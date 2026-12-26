//! Guards the CI setup the PTY tests depend on: the action that installs their
//! shells, where a source build exhausts the job timeout before any test runs,
//! and the workflows, which run CI once per pull request and gate every tag.

use std::path::Path;

/// A file under `.github`, or `None` in the published crate, which excludes it.
fn github_file(path: &str) -> Option<String> {
    let github = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github");
    if !github.exists() {
        eprintln!("skipping: .github is not part of the published crate");
        return None;
    }
    Some(std::fs::read_to_string(github.join(path)).unwrap())
}

/// The steps of the test-dependencies action.
fn action_steps() -> Option<Vec<String>> {
    Some(
        github_file("actions/test-dependencies/action.yml")?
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
    assert!(
        brew[0]
            .lines()
            .any(|line| line.trim() == "run: brew install fish bash tmux"),
        "Homebrew command changed or disabled:\n{}",
        brew[0]
    );
}

#[test]
fn intel_macs_install_verified_prebuilt_shells() {
    let Some(steps) = action_steps() else { return };
    let step = steps
        .iter()
        .find(|step| condition(step) == "runner.os == 'macOS' && runner.arch == 'X64'")
        .expect("no step installs shells on Intel Macs");
    // Match whole lines, so a commented-out or altered command does not count.
    let line = |command: &str| {
        step.lines()
            .position(|line| line.trim() == command)
            .unwrap_or_else(|| panic!("Intel step does not run {command:?}:\n{step}"))
    };

    line("set -euo pipefail");
    let verify = |file: &str| {
        let suffix = format!(r#"  ${file}" | shasum -a 256 -c -"#);
        step.lines()
            .position(|line| {
                line.trim()
                    .strip_prefix("echo \"")
                    .and_then(|rest| rest.strip_suffix(&suffix))
                    .is_some_and(|sha| {
                        sha.len() == 64 && sha.chars().all(|c| c.is_ascii_hexdigit())
                    })
            })
            .unwrap_or_else(|| {
                panic!("Intel step does not verify a pinned SHA-256 for {file}:\n{step}")
            })
    };
    let install = line(r#"sudo installer -pkg "$pkg" -target /"#);
    assert!(
        verify("pkg") < install,
        "checksum must be verified before install"
    );

    // `-b` makes a missing archive an error instead of a source build.
    let ports: Vec<_> = step
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("bin/port "))
        .collect();
    assert_eq!(ports, ["sudo /opt/local/bin/port -N -b install bash tmux"]);
    line(r#"echo /opt/local/bin >> "$GITHUB_PATH""#);

    let extract = line(r#"unzip -q "$archive" -d "$RUNNER_TEMP""#);
    assert!(verify("archive") < extract, "verify fish before extraction");
    assert!(extract < line(r#""$fish_bin/fish" --version"#));
    line(r#"echo "$fish_bin" >> "$GITHUB_PATH""#);
}

/// The lines of `job` in a workflow, without its `  job:` header.
fn job<'a>(workflow: &'a str, job: &str) -> Vec<&'a str> {
    let header = format!("  {job}:");
    let lines: Vec<_> = workflow
        .lines()
        .skip_while(|line| *line != header)
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with("    "))
        .collect();
    assert!(!lines.is_empty(), "no job named {job}");
    lines
}

/// The job's own `if`, not one that belongs to a step.
fn job_condition<'a>(workflow: &'a str, name: &str) -> &'a str {
    job(workflow, name)
        .into_iter()
        .find_map(|line| line.strip_prefix("    if: "))
        .unwrap_or_default()
}

#[test]
fn ci_runs_for_pull_requests_to_any_branch() {
    let Some(ci) = github_file("workflows/ci.yml") else {
        return;
    };
    // The release workflow no longer runs CI for pull requests, so a branch
    // filter here would leave some of them untested.
    let mut trigger = ci.lines().skip_while(|line| *line != "  pull_request:");
    assert!(trigger.next().is_some(), "CI does not run on pull requests");
    assert_eq!(trigger.next(), Some("  workflow_call:"));
}

#[test]
fn release_runs_ci_for_tags_but_not_again_for_pull_requests() {
    let Some(release) = github_file("workflows/release.yml") else {
        return;
    };
    assert_eq!(
        job_condition(&release, "verify"),
        "${{ github.event_name != 'pull_request' }}"
    );
    assert!(job(&release, "verify").contains(&"    uses: ./.github/workflows/ci.yml"));
    // Only a pull request may go ahead without a successful CI run.
    assert!(job(&release, "plan").contains(&"    needs: [verify]"));
    assert_eq!(
        job_condition(&release, "plan"),
        "${{ !cancelled() && (needs.verify.result == 'success' || \
         (needs.verify.result == 'skipped' && github.event_name == 'pull_request')) }}"
    );
    assert_eq!(
        job_condition(&release, "host"),
        "${{ success() && needs.plan.outputs.publishing == 'true' }}"
    );
}

#[test]
fn pull_requests_build_and_test_archives_without_the_ci_gate() {
    let Some(release) = github_file("workflows/release.yml") else {
        return;
    };
    // GitHub skips every job downstream of the skipped `verify` unless its
    // condition has a status function, so each one checks its needs itself.
    for (name, needs) in [
        ("build-local-artifacts", &["plan"][..]),
        ("build-global-artifacts", &["plan", "build-local-artifacts"]),
        (
            "test-artifacts",
            &["plan", "build-local-artifacts", "build-global-artifacts"],
        ),
    ] {
        let condition = job_condition(&release, name);
        assert!(
            condition.starts_with("${{ !cancelled() && "),
            "{name} would be skipped on pull requests: {condition}"
        );
        for need in needs {
            assert!(
                condition.contains(&format!("needs.{need}.result == 'success'")),
                "{name} does not require {need} to succeed: {condition}"
            );
        }
    }
}
