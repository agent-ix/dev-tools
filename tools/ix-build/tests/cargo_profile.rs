// SPDX-License-Identifier: MIT
//! Read-only Cargo profile CLI behavior (SWM-452).
use std::path::Path;
use std::process::{Command, Output};

fn doctor(home: &Path, arguments: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_ix-build"))
        .env_clear()
        .env("HOME", home)
        .env("CARGO_HOME", home.join(".cargo"))
        .env("IX_BUILD_STATE", home.join("state"))
        .env("IX_BUILD_CONFIG", home.join("policy.json"))
        .env("XDG_RUNTIME_DIR", home.join("runtime"))
        .env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "off")
        .env("PATH", "")
        .current_dir(home)
        // HOME alone does not isolate the machine-wide admission namespace.
        // Pin both roots even for commands whose success path is read-only.
        .arg("--state")
        .arg(home.join("state"))
        .arg("--config")
        .arg(home.join("policy.json"))
        .arg("doctor-build")
        .args(arguments)
        .output()
}

#[test]
fn doctor_reports_fixture_drift_cli_precedence_and_missing_probes_without_writes()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir_all(root.path().join(".cargo"))?;
    let config = root.path().join(".cargo/config.toml");
    let original = "# caller config\n[profile.dev]\nsplit-debuginfo = 'off'\n";
    std::fs::write(&config, original)?;
    let output = doctor(root.path(), &[])?;
    assert_eq!(
        output.status.code(),
        Some(if cfg!(target_os = "linux") { 1 } else { 0 })
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        report["profile"]["effective_dev"]["split-debuginfo"]["value"],
        "off"
    );
    assert_eq!(report["rustc"]["available"], false);
    assert!(report["active_toolchain"].is_null());
    let output = doctor(
        root.path(),
        &["--cargo-config", "profile.dev.split-debuginfo=\"unpacked\""],
    )?;
    assert_eq!(output.status.code(), Some(0));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        report["profile"]["effective_dev"]["split-debuginfo"]["value"],
        "unpacked"
    );
    assert_eq!(
        report["profile"]["effective_dev"]["split-debuginfo"]["source"],
        "--config"
    );
    assert_eq!(std::fs::read_to_string(config)?, original);
    assert!(!root.path().join(".ix").exists());
    assert!(!root.path().join(".cargo/config.ix-build.bak").exists());
    Ok(())
}

#[test]
fn doctor_rejects_malformed_profile_policy() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let directory = root.path().join(".ix/ix-build");
    std::fs::create_dir_all(&directory)?;
    std::fs::write(directory.join("cargo-profile.json"), r#"{"unknown":true}"#)?;
    let output = doctor(root.path(), &[])?;
    assert_eq!(output.status.code(), Some(2));
    assert!(!root.path().join("state").exists());
    assert!(!root.path().join("policy.json").exists());
    assert!(!directory.join("policy.json").exists());
    assert!(!directory.join("state").exists());
    let output = doctor(root.path(), &["--unknown-option"])?;
    assert_eq!(output.status.code(), Some(2));
    assert!(!root.path().join("state").exists());
    assert!(!root.path().join("policy.json").exists());
    Ok(())
}
