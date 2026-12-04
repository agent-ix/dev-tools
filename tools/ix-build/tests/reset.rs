// SPDX-License-Identifier: MIT
//! The store lives under the home directory, a broken store is recovered with
//! `ix-build reset`, and no request is ever refused over a missing side file.
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn invoke(home: &Path, arguments: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_ix-build"))
        .args(arguments)
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("USER", "qa")
        .env("PATH", "/usr/bin:/bin")
        .output()
}

fn home() -> Result<tempfile::TempDir, std::io::Error> {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Trace: FR-011-AC-7
#[test]
fn the_default_store_is_under_the_home_ix_directory() -> TestResult {
    let root = home()?;
    let output = invoke(root.path(), &["run", "--", "/usr/bin/true"])?;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(root.path().join(".ix/ix-build/state/state.json").is_file());
    assert!(root.path().join(".ix/ix-build/policy.json").is_file());
    Ok(())
}

/// Trace: FR-011-AC-7
#[test]
fn an_explicit_store_under_the_system_temporary_directory_is_refused() -> TestResult {
    let root = home()?;
    let output = invoke(
        root.path(),
        &["--state", "/tmp/ix-build-store-refused", "status"],
    )?;
    assert!(!output.status.success());
    assert!(
        text(&output.stderr).contains("temporary"),
        "{}",
        text(&output.stderr)
    );
    assert!(!Path::new("/tmp/ix-build-store-refused").exists());
    Ok(())
}

/// Replays the 2026-12-04 incident: the cleaner deleted the side files and
/// admission refused every request, naming the wrong file, with no way out.
/// Trace: FR-005-AC-4
#[test]
fn a_store_with_only_state_json_still_admits_requests() -> TestResult {
    let root = home()?;
    let first = invoke(root.path(), &["run", "--", "/usr/bin/true"])?;
    assert!(first.status.success(), "{}", text(&first.stderr));
    let state = root.path().join(".ix/ix-build/state");
    for entry in std::fs::read_dir(&state)? {
        let entry = entry?;
        if entry.file_name() != "state.json" && entry.path().is_file() {
            std::fs::remove_file(entry.path())?;
        }
    }
    let second = invoke(root.path(), &["run", "--", "/usr/bin/true"])?;
    assert!(second.status.success(), "{}", text(&second.stderr));
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn a_corrupt_store_names_its_file_and_reset_archives_it_for_a_fresh_queue() -> TestResult {
    let root = home()?;
    let first = invoke(root.path(), &["run", "--", "/usr/bin/true"])?;
    assert!(first.status.success(), "{}", text(&first.stderr));
    let state = root.path().join(".ix/ix-build/state");
    std::fs::write(
        state.join("state.json"),
        b"{\"schema_version\":2,\"surprise\":1}",
    )?;
    let refused = invoke(root.path(), &["run", "--", "/usr/bin/true"])?;
    assert!(!refused.status.success());
    let stderr = text(&refused.stderr);
    assert!(stderr.contains("state.json"), "{stderr}");
    assert!(stderr.contains("ix-build reset"), "{stderr}");

    let reset = invoke(root.path(), &["reset"])?;
    assert!(reset.status.success(), "{}", text(&reset.stderr));
    let report: Value = serde_json::from_slice(&reset.stdout)?;
    let archive = Path::new(report["archive"].as_str().ok_or("archive")?);
    assert!(archive.starts_with(root.path().join(".ix/ix-build/archive")));
    assert_eq!(
        std::fs::read(archive.join("state.json"))?,
        b"{\"schema_version\":2,\"surprise\":1}"
    );
    assert!(!state.join("state.json").exists());

    let admitted = invoke(root.path(), &["run", "--", "/usr/bin/true"])?;
    assert!(admitted.status.success(), "{}", text(&admitted.stderr));
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn reset_refuses_and_lists_pids_while_a_lease_is_live() -> TestResult {
    let root = home()?;
    let mut build = Command::new(env!("CARGO_BIN_EXE_ix-build"))
        .args(["run", "--", "/bin/sleep", "30"])
        .current_dir(root.path())
        .env_clear()
        .env("HOME", root.path())
        .env("USER", "qa")
        .env("PATH", "/usr/bin:/bin")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let request = loop {
        let status = invoke(root.path(), &["status"])?;
        if let Ok(report) = serde_json::from_slice::<Value>(&status.stdout)
            && let Some(row) = report["requests"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["state"] == "running"))
        {
            break row["request_id"].as_str().ok_or("request id")?.to_owned();
        }
        assert!(Instant::now() < deadline, "build never started running");
        std::thread::sleep(Duration::from_millis(100));
    };
    let reset = invoke(root.path(), &["reset"])?;
    let stderr = text(&reset.stderr);
    let refused =
        !reset.status.success() && stderr.contains("reset refused") && stderr.contains("pids");
    let untouched = root.path().join(".ix/ix-build/state/state.json").is_file()
        && !root.path().join(".ix/ix-build/archive").exists();
    let _ = invoke(root.path(), &["cancel", &request]);
    let _ = build.kill();
    build.wait()?;
    assert!(refused, "{stderr}");
    assert!(untouched, "reset touched a live store");
    Ok(())
}

/// The layout `install-tools` leaves in the store: lock files and records, no
/// queue yet. The first build must be admitted.
/// Trace: FR-005-AC-4
#[test]
fn a_freshly_installed_store_admits_its_first_run() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let root = home()?;
    let state = root.path().join(".ix/ix-build/state");
    std::fs::create_dir_all(&state)?;
    for directory in [
        root.path().join(".ix"),
        root.path().join(".ix/ix-build"),
        state.clone(),
    ] {
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
    }
    for (member, bytes) in [
        ("admission.lock", String::new()),
        ("lock", String::new()),
        (
            "service-binary.json",
            serde_json::to_string(env!("CARGO_BIN_EXE_ix-build"))?,
        ),
        ("failures.jsonl", String::new()),
    ] {
        std::fs::write(state.join(member), bytes)?;
    }
    let output = invoke(root.path(), &["run", "--", "/usr/bin/true"])?;
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(state.join("state.json").is_file());
    Ok(())
}

/// A HOME under the system temporary directory refuses the default store up
/// front, with the reason, and creates nothing.
/// Trace: FR-011-AC-7
#[test]
fn a_home_under_the_system_temporary_directory_is_refused_up_front() -> TestResult {
    let root = tempfile::tempdir()?;
    let output = invoke(root.path(), &["run", "--", "/usr/bin/true"])?;
    assert!(!output.status.success());
    assert!(
        text(&output.stderr).contains("system temporary directory"),
        "{}",
        text(&output.stderr)
    );
    assert!(!root.path().join(".ix").exists());
    Ok(())
}
