//! CLI and host-lifecycle conformance tests (SPEC §17.7).
//!
//! These drive the compiled `symphony` binary as a black box.

use std::process::Command;
use std::time::Duration;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_symphony"))
}

#[test]
fn errors_on_nonexistent_explicit_workflow_path() {
    let out = bin()
        .arg("/definitely/not/here/WORKFLOW.md")
        .output()
        .expect("run symphony");
    assert!(!out.status.success(), "should exit nonzero");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("workflow file not found"),
        "stderr was: {stderr}"
    );
}

#[test]
fn errors_on_missing_default_workflow() {
    // Run in an empty temp dir with no ./WORKFLOW.md and no path argument.
    let dir = tempfile::tempdir().unwrap();
    let out = bin()
        .current_dir(dir.path())
        .output()
        .expect("run symphony");
    assert!(!out.status.success(), "should exit nonzero");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("workflow file not found"),
        "stderr was: {stderr}"
    );
}

#[test]
fn errors_on_invalid_config_before_starting_loop() {
    // A workflow that parses but fails dispatch validation (missing tracker fields) must
    // fail startup cleanly rather than hang in the poll loop.
    let dir = tempfile::tempdir().unwrap();
    let wf = dir.path().join("WORKFLOW.md");
    std::fs::write(&wf, "---\ntracker:\n  kind: github\n---\nprompt body").unwrap();

    let mut child = bin()
        .arg(&wf)
        // Ensure no ambient token satisfies validation.
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn symphony");

    // It should exit on its own (validation failure), not hang.
    let mut waited = Duration::ZERO;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if waited > Duration::from_secs(10) {
            let _ = child.kill();
            panic!("symphony did not exit on invalid config");
        }
        std::thread::sleep(Duration::from_millis(100));
        waited += Duration::from_millis(100);
    };
    assert!(!status.success(), "invalid config should exit nonzero");
}

#[test]
fn help_flag_succeeds() {
    let out = bin().arg("--help").output().expect("run symphony --help");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("WORKFLOW.md"));
}

#[test]
fn validate_flag_succeeds_on_valid_config_without_running() {
    let dir = tempfile::tempdir().unwrap();
    let wf = dir.path().join("WORKFLOW.md");
    std::fs::write(
        &wf,
        "---\ntracker:\n  kind: github\n  owner: acme\n  project_number: 7\n  token: t\n---\nprompt body",
    )
    .unwrap();

    // --validate must return quickly and exit 0 without entering the poll loop.
    let out = bin()
        .arg("--validate")
        .arg(&wf)
        .output()
        .expect("run symphony --validate");
    assert!(out.status.success(), "valid config should exit 0");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("OK"), "stdout was: {stdout}");
}

#[test]
fn validate_flag_fails_on_invalid_config() {
    let dir = tempfile::tempdir().unwrap();
    let wf = dir.path().join("WORKFLOW.md");
    std::fs::write(&wf, "---\ntracker:\n  kind: github\n---\nbody").unwrap();

    let out = bin()
        .arg("--validate")
        .arg(&wf)
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .output()
        .expect("run symphony --validate");
    assert!(!out.status.success(), "invalid config should exit nonzero");
}

#[test]
fn dry_run_alias_works() {
    let dir = tempfile::tempdir().unwrap();
    let wf = dir.path().join("WORKFLOW.md");
    std::fs::write(
        &wf,
        "---\ntracker:\n  kind: github\n  owner: acme\n  project_number: 7\n  token: t\n---\nbody",
    )
    .unwrap();

    let out = bin()
        .arg("--dry-run")
        .arg(&wf)
        .output()
        .expect("run symphony --dry-run");
    assert!(out.status.success());
}
