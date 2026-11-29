// SPDX-License-Identifier: MIT
//! Read-only commands never initialize a mistyped or isolated state directory.
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::process::Command;

/// Trace: FR-011-AC-7. Provenance: SWM-600.
#[test]
fn malformed_read_commands_do_not_initialize_default_state()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let state = root.path().join("absent-state");
    fs::create_dir(&home)?;
    for args in [vec!["status", "--unknown"], vec!["status", "--state"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_ix-build"))
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("IX_BUILD_STATE", &state)
            .args(args)
            .output()?;
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("IB_INVALID_REQUEST"));
        assert!(!state.exists());
        assert!(!home.join(".ix").exists());
    }
    Ok(())
}

/// Trace: FR-011-AC-7. Provenance: SWM-600.
#[test]
fn missing_state_is_named_and_never_created_by_read_only_commands()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    fs::create_dir(&home)?;
    for name in ["running", "queued", "failed", "missing-state"] {
        let state = root.path().join(name);
        for args in [
            vec!["status"],
            vec!["wait", "missing"],
            vec!["metrics"],
            vec!["error-codes"],
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_ix-build"))
                .env_clear()
                .env("HOME", &home)
                .env("PATH", "/usr/bin:/bin")
                .arg("--state")
                .arg(&state)
                .args(args)
                .output()?;
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{error}");
            assert!(
                error.contains(state.to_str().ok_or("non-UTF8 fixture")?),
                "{error}"
            );
            if name != "missing-state" {
                assert!(error.contains("not a lifecycle filter"), "{error}");
                assert!(error.contains("requests by their state field"), "{error}");
            }
            assert!(!state.exists());
            assert!(!home.join(".ix").exists());
        }
    }
    Ok(())
}

/// Trace: FR-011-AC-7. Provenance: SWM-600.
#[test]
fn stray_state_divergence_preserves_newer_host_policy_without_adoption_advice()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let state = root.path().join("running");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home.join(".ix/ix-build"))?;
    fs::create_dir(&state)?;
    let runtime = state.join("policy.json");
    let durable = home.join(".ix/ix-build/policy.json");
    let old = b"{\"hold_ms\":500}";
    let host = b"{\"hold_ms\":900}";
    fs::write(&runtime, old)?;
    fs::File::options().write(true).open(&runtime)?.set_times(
        fs::FileTimes::new()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)),
    )?;
    fs::write(&durable, host)?;
    for args in [vec!["status"], vec!["run", "--", "true"]] {
        let read_only = args[0] == "status";
        let output = Command::new(env!("CARGO_BIN_EXE_ix-build"))
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .arg("--state")
            .arg(&state)
            .args(args)
            .output()?;
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{error}");
        for text in [
            runtime.to_str().ok_or("runtime path")?,
            durable.to_str().ok_or("durable path")?,
            "newer: durable",
            "drop --state",
            "sha256",
            "hold_ms",
        ] {
            assert!(error.contains(text), "{error}");
        }
        assert!(!error.contains("adopt-runtime"), "{error}");
        assert!(!error.contains("--apply"), "{error}");
        assert_eq!(fs::read(&durable)?, host);
        assert_eq!(fs::read(&runtime)?, old);
        if read_only {
            assert_eq!(fs::read_dir(&state)?.count(), 1);
        }
        assert!(!state.join("state.json").exists());
        assert!(!fs::symlink_metadata(&runtime)?.is_symlink());
    }
    Ok(())
}

/// Trace: FR-011-AC-7. Provenance: SWM-600.
#[test]
fn existing_empty_state_does_not_initialize_policy_or_aliases()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let state = root.path().join("state");
    fs::create_dir(&home)?;
    fs::create_dir(&state)?;
    for args in [vec!["status"], vec!["wait", "missing"], vec!["metrics"]] {
        let metrics = args[0] == "metrics";
        let output = Command::new(env!("CARGO_BIN_EXE_ix-build"))
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .arg("--state")
            .arg(&state)
            .args(args)
            .output()?;
        if metrics {
            assert!(output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.starts_with("ix_build_export_error{") && line.ends_with(" 1"))
            );
        } else {
            assert!(!output.status.success());
        }
        assert_eq!(fs::read_dir(&state)?.count(), 0);
        assert!(!home.join(".ix").exists());
    }
    Ok(())
}
