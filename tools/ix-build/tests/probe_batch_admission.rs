// SPDX-License-Identifier: MIT
//! Production CLI admission checks for probe batches.

use std::fs;
use std::process::Command;

/// Trace: FR-016-AC-5.
#[test]
fn probe_batch_rejects_forged_request_id_without_lease_state()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let state = root.path().join("state");
    fs::create_dir(&state)?;
    let config = root.path().join("policy.json");
    fs::write(&config, b"{}")?;
    let marker = root.path().join("probe-started");
    let manifest = root.path().join("manifest.json");
    fs::write(
        &manifest,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "probes": [{
                "round": "round-1",
                "variant": "A",
                "argv": ["/usr/bin/touch", marker.to_string_lossy()],
                "cwd": root.path(),
                "env": {}
            }]
        }))?,
    )?;
    let output = root.path().join("results");

    let result = Command::new(env!("CARGO_BIN_EXE_ix-build"))
        .arg("--state")
        .arg(&state)
        .arg("--config")
        .arg(&config)
        .arg("probe-batch")
        .arg("--manifest")
        .arg(&manifest)
        .arg("--output")
        .arg(&output)
        .env("IX_BUILD_REQUEST_ID", "forged-request:r1")
        .env_remove("IX_BUILD_LEASE_STATE")
        .env_remove("IX_BUILD_LEASE")
        .output()?;

    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr)
            .contains("outer ix-build lease state is unavailable"),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!marker.exists());
    assert!(!output.exists());
    Ok(())
}
