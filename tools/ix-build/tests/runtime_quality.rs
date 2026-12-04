// SPDX-License-Identifier: MIT
//! Isolated runtime-quality CLI regressions.

use std::path::Path;
use std::process::Command;
#[cfg(target_os = "linux")]
use std::process::Stdio;

fn check_command(root: &Path) -> std::io::Result<Command> {
    let manifest = root.join("manifest.json");
    std::fs::write(
        &manifest,
        br#"{"schema_version":1,"tools":[{"name":"true","executable":"/usr/bin/true"}]}"#,
    )?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_ix-build"));
    command
        .env("HOME", root)
        .env("IX_BUILD_STATE", root.join("state"))
        .arg("check-install")
        .arg("--manifest")
        .arg(manifest);
    Ok(command)
}

/// Provenance: SWM-499. Trace: FR-011-AC-7
#[test]
fn check_install_checks_environment_selected_store_and_reports_missing_binary()
-> std::io::Result<()> {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    std::fs::create_dir(root.path().join("state"))?;
    std::fs::write(
        root.path().join("state/state.json"),
        br#"{"schema_version":4,"min_reader_version":99}"#,
    )?;
    let output = check_command(root.path())?.output()?;
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("mismatch ix-build live-store StoreVersion:"),
        "{stdout}"
    );
    assert!(stdout.contains("min_reader_version=99"), "{stdout}");
    assert!(stdout.contains("ix-build reset"), "{stdout}");
    assert!(stdout.contains("mismatch ix-build process-images"));
    assert!(stdout.contains("ok true present"));
    Ok(())
}

/// Provenance: SWM-506. Trace: FR-005-AC-4
#[test]
fn cargo_cache_refusal_is_named_before_command_launch() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let home = root.path().join("cargo-home");
    std::fs::create_dir(&home)?;
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o500))?;
    let policy = root.path().join("policy.json");
    std::fs::write(&policy, include_bytes!("../policy.example.json"))?;
    let output = Command::new(env!("CARGO_BIN_EXE_ix-build"))
        .env("HOME", root.path())
        .env("CARGO_HOME", &home)
        .arg("--state")
        .arg(root.path().join("state"))
        .arg("--config")
        .arg(policy)
        .args(["run", "--class", "point", "--", "cargo", "--version"])
        .output()?;
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))?;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("IB_CARGO_HOME_NOT_WRITABLE"), "{stderr}");
    assert!(stderr.contains("CARGO_HOME not writable:"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("cargo 1."));
    Ok(())
}

#[cfg(target_os = "linux")]
struct Parking(std::process::Child);
#[cfg(target_os = "linux")]
impl Drop for Parking {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Provenance: SWM-499. Trace: FR-011-AC-7
#[test]
#[cfg(target_os = "linux")]
fn check_install_reports_a_running_different_executable_image() -> std::io::Result<()> {
    use std::io::Write;
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let installed = root.path().join(".local/bin/ix-build");
    std::fs::create_dir_all(
        installed
            .parent()
            .ok_or_else(|| std::io::Error::other("parent"))?,
    )?;
    std::fs::copy(env!("CARGO_BIN_EXE_ix-build"), &installed)?;
    let old = root.path().join("old/ix-build");
    std::fs::create_dir_all(
        old.parent()
            .ok_or_else(|| std::io::Error::other("parent"))?,
    )?;
    std::fs::copy(&installed, &old)?;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&old)?
        .write_all(b"old-image-fixture")?;
    let child = Parking(
        Command::new(&old)
            .arg("parking")
            .stdin(Stdio::piped())
            .spawn()?,
    );
    let output = check_command(root.path())?.output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.lines().any(|line| line
            .contains(&format!("process pid={} version=ix-build", child.0.id()))
            && line.contains("image=/proc/")),
        "{stdout}"
    );
    Ok(())
}
