// SPDX-License-Identifier: MIT
//! Compatibility diagnostics through the real CLI, with no host state access.
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

/// Provenance: SWM-515.
/// Trace: FR-011-AC-7.
#[test]
fn additive_record_fields_warn_once_per_process() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let state = root.path().join("state");
    std::fs::create_dir(&state)?;
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700))?;
    let policy = root.path().join("policy.json");
    std::fs::write(&policy, b"{}")?;
    // Isolate an unknown field in a hold: internally tagged enums must also warn.
    std::fs::write(state.join("queue-hold.json"), br#"{"state":"held","hold":{"id":"fixture","since_ms":1,"alert_after_ms":1,"deadline_ms":2,"reason":"operator","future_hold":true}}"#)?;
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_ix-build"))
            .args(["status", "--state"])
            .arg(&state)
            .arg("--config")
            .arg(&policy)
            .output()
    };
    let first = run()?;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&first.stderr)
            .matches("ignoring unknown record field")
            .count(),
        1
    );
    let output: serde_json::Value = serde_json::from_slice(&first.stdout)?;
    assert_eq!(output["queue_hold"]["id"], "fixture");
    assert!(!state.join("state.json").exists());
    assert!(!state.join("failures.jsonl").exists());
    std::fs::write(
        &policy,
        br#"{"future_policy":true,"cache":{"future_cache":true}}"#,
    )?;
    let second = run()?;
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&second.stderr)
            .matches("ignoring unknown record field")
            .count(),
        1
    );
    std::fs::remove_file(state.join("queue-hold.json"))?;
    std::fs::write(&policy, b"{}")?;
    let request = serde_json::json!({
        "id":"00000000000000000000000000000000:r1", "sequence":1,
        "owner":"fixture", "ticket":"SWM-515", "units":1, "priority":0,
        "enqueued_at_ms":1, "enqueued_clock_ms":1, "worker_generation":0,
        "phase":"queued", "command":["true"], "cwd":root.path()
    });
    let event = serde_json::json!({
        "schema_version":1, "event_id":"00000000000000000000000000000000:e1",
        "request_id":"00000000000000000000000000000000:r1",
        "host":"localhost", "owner":"fixture", "ticket":"SWM-515",
        "observed_at_ms":1, "state":"queued", "units":1, "priority":0,
        "capacity_units":1, "free_units":1, "wait_ms":0
    });
    let baseline = serde_json::json!({
        "schema_version":1, "store_id":"00000000000000000000000000000000",
        "config_path":policy, "host":"localhost", "boot_time":0,
        "next_sequence":2, "next_event":2, "pruned_events":0,
        "requests":[request], "events":[event]
    });
    // Each run has only the named unknown field: no policy/hold warning can mask it.
    for (collection, field) in [("requests", "future_request"), ("events", "future_event")] {
        let mut record = baseline.clone();
        record[collection][0][field] = true.into();
        std::fs::write(state.join("state.json"), serde_json::to_vec(&record)?)?;
        let result = run()?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert_eq!(
            stderr.matches("ignoring unknown record field").count(),
            1,
            "{stderr}"
        );
        assert!(stderr.contains(field), "{stderr}");
    }
    std::fs::write(state.join("state.json"), serde_json::to_vec(&baseline)?)?;
    let known = run()?;
    assert!(
        known.status.success(),
        "{}",
        String::from_utf8_lossy(&known.stderr)
    );
    assert!(!String::from_utf8_lossy(&known.stderr).contains("ignoring unknown record field"));
    Ok(())
}
