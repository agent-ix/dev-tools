// SPDX-License-Identifier: MIT
//! A host whose state is missing shows a failing exporter, not only old data (SWM-1037).

use std::process::Command;

fn export(state_flag: Option<&std::path::Path>) -> Result<String, Box<dyn std::error::Error>> {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let output = root.path().join("ix-build.prom");
    std::fs::write(
        &output,
        "ix_build_export_timestamp_seconds{host=\"old\"} 1\n",
    )?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_ix-build"));
    if let Some(state) = state_flag {
        command.arg("--state").arg(root.path().join(state));
    }
    let run = command
        .args(["metrics", "--output"])
        .arg(&output)
        .env("HOME", root.path())
        .env_remove("IX_BUILD_STATE")
        .env_remove("IX_BUILD_CONFIG")
        .output()?;
    assert!(!run.status.success());
    Ok(std::fs::read_to_string(&output)?)
}

/// Trace: FR-018-AC-9. The units pass no `--state`, so the host's own state is used.
#[test]
fn a_missing_host_state_leaves_an_export_error_in_the_textfile()
-> Result<(), Box<dyn std::error::Error>> {
    let text = export(None)?;
    assert!(text.contains("ix_build_export_error{"), "{text}");
    assert!(text.contains("} 1"), "{text}");
    assert!(!text.contains("old"), "{text}");
    Ok(())
}

/// Trace: FR-018-AC-9.
#[test]
fn a_missing_explicit_state_leaves_an_export_error_in_the_textfile()
-> Result<(), Box<dyn std::error::Error>> {
    let text = export(Some(std::path::Path::new("absent")))?;
    assert!(text.contains("ix_build_export_error{"), "{text}");
    Ok(())
}
