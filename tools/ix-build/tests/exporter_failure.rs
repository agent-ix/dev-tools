// SPDX-License-Identifier: MIT
//! A host whose state is missing shows a failing exporter, not only old data (SWM-1037).

use std::process::Command;

#[test]
fn a_missing_state_directory_leaves_an_export_error_in_the_textfile() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let output = root.path().join("ix-build.prom");
    std::fs::write(&output, "ix_build_export_timestamp_seconds{host=\"old\"} 1\n")?;
    let run = Command::new(env!("CARGO_BIN_EXE_ix-build"))
        .arg("--state")
        .arg(root.path().join("absent"))
        .args(["metrics", "--output"])
        .arg(&output)
        .env("HOME", root.path())
        .output()?;
    assert!(!run.status.success());
    let text = std::fs::read_to_string(&output)?;
    assert!(text.contains("ix_build_export_error{"), "{text}");
    assert!(text.contains("} 1"), "{text}");
    assert!(!text.contains("old"), "{text}");
    Ok(())
}
