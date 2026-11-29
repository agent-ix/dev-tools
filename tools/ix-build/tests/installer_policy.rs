// SPDX-License-Identifier: MIT
//! Policy reconciliation through the CLI, entirely inside isolated roots.
use std::process::Command;

/// Trace: FR-011-AC-7. Provenance: SWM-484.
#[test]
fn runtime_policy_cli_refuses_divergence_previews_by_default_and_adopts_explicitly()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let state = root.path().join("state");
    let durable = root.path().join("durable.json");
    let home = root.path().join("home");
    std::fs::create_dir(&state)?;
    std::fs::create_dir(&home)?;
    let runtime = state.join("policy.json");
    let original = b"{\"hold_ms\":900}";
    std::fs::write(&runtime, b"{\"hold_ms\":500}")?;
    std::fs::write(&durable, original)?;
    let invoke = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ix-build"))
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .arg("--state")
            .arg(&state)
            .arg("--config")
            .arg(&durable)
            .args(args)
            .output()
    };
    let refused = invoke(&["run", "--", "true"])?;
    assert!(!refused.status.success());
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("policy divergence"), "{error}");
    assert!(error.contains("sha256"));
    assert!(error.contains("hold_ms"));
    assert!(!state.join("state.json").exists());
    for args in [
        vec!["policy", "adopt-runtime"],
        vec!["policy", "adopt-runtime", "--dry-run"],
    ] {
        let preview = invoke(&args)?;
        assert!(
            preview.status.success(),
            "{}",
            String::from_utf8_lossy(&preview.stderr)
        );
        assert!(String::from_utf8_lossy(&preview.stdout).contains("dry-run"));
        assert_eq!(std::fs::read(&durable)?, original);
        assert!(!std::fs::symlink_metadata(&runtime)?.is_symlink());
        assert!(!state.join("lock").exists());
        assert!(!state.join("admission.lock").exists());
    }
    let applied = invoke(&["policy", "adopt-runtime", "--apply"])?;
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(runtime.canonicalize()?, durable.canonicalize()?);
    let adopted: serde_json::Value = serde_json::from_slice(&std::fs::read(&durable)?)?;
    assert_eq!(adopted["hold_ms"], 500);
    assert!(!home.join(".ix").exists());
    Ok(())
}
