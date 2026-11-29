// SPDX-License-Identifier: MIT
//! Durable compatibility regressions use only isolated temporary roots.
use super::*;
use crate::error::Result;
use crate::store::Store;

/// Provenance: SWM-515.
#[test]
fn mode_decoder_rejects_malformed_known_fields_and_accepts_either_field_order() -> Result<()> {
    for bytes in [
        r#"{}"#,
        r#"{"state":42}"#,
        r#"{"state":"held"}"#,
        r#"{"state":"held","hold":null}"#,
        r#"{"state":"open","state":"held"}"#,
        r#"{"state":"held","hold":{},"hold":{}}"#,
        r#"{"state":"future"}"#,
    ] {
        assert!(
            from_slice::<crate::queue::Mode>(bytes.as_bytes()).is_err(),
            "{bytes}"
        );
    }
    let mut fixture: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../tests/fixtures/v0.3.9/queue-hold.json"
    ))?;
    for (key, value) in [
        ("id", serde_json::json!(42)),
        ("reason", serde_json::json!(false)),
        ("since_ms", serde_json::json!(-1)),
        ("alert_after_ms", serde_json::json!("soon")),
        ("deadline_ms", serde_json::json!(null)),
    ] {
        let previous = fixture["hold"][key].take();
        fixture["hold"][key] = value;
        assert!(
            from_slice::<crate::queue::Mode>(&serde_json::to_vec(&fixture)?).is_err(),
            "{key}"
        );
        fixture["hold"][key] = previous;
    }
    // Value's sorted map emits hold before state, opposite to the production writer.
    assert!(matches!(
        from_slice::<crate::queue::Mode>(&serde_json::to_vec(&fixture)?)?,
        crate::queue::Mode::Held { .. }
    ));
    Ok(())
}

/// Provenance: SWM-515.
#[test]
fn previous_release_hold_and_policy_fixtures_remain_readable() -> Result<()> {
    let root = tempfile::tempdir()?;
    let policy = root.path().join("policy.json");
    std::fs::write(
        &policy,
        include_bytes!("../../tests/fixtures/v0.3.9/policy.json"),
    )?;
    let store = Store::open(&root.path().join("state"), &policy)?;
    store.write_atomic(
        "queue-hold.json",
        include_bytes!("../../tests/fixtures/v0.3.9/queue-hold.json"),
    )?;
    let hold = store
        .queue_hold()?
        .ok_or_else(|| std::io::Error::other("missing legacy hold"))?;
    assert_eq!(hold.id, "ada6bc47d07d8fb00e12e5cb1ab3f9bb");
    assert_eq!(hold.since_ms, 1795919463710);
    assert_eq!(hold.deadline_ms, 1795920363710);
    assert_eq!(hold.alert_after_ms, 900000);
    assert_eq!(hold.reason, "operator");
    assert!(hold.holder.is_empty());
    assert!(store.try_admission_lock()?.is_none());
    assert_eq!(
        crate::config::Config::read(&policy)?.host,
        "your-build-host"
    );
    Ok(())
}

/// Provenance: SWM-515.
#[test]
fn additive_hold_queue_lease_and_policy_fields_are_ignored_but_versions_are_enforced() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let policy = root.path().join("policy.json");
    let mut config = serde_json::to_value(crate::config::Config::default())?;
    config["future_policy"] = serde_json::json!({"enabled":true});
    config["cache"]["future_cache"] = true.into();
    std::fs::write(&policy, serde_json::to_vec(&config)?)?;
    let store = Store::open(&root.path().join("state"), &policy)?;
    let id = crate::runtime::enqueue(&store, "fixture", "SWM-515", 1, 0, None, &["true".into()])?;
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.path.join("state.json"))?)?;
    state["future_queue"] = true.into();
    state["requests"][0]["future_request"] = true.into();
    let mut lease = serde_json::to_value(crate::model::LeaseRecord::default())?;
    lease["future_lease"] = true.into();
    lease["memory_sample"] = serde_json::json!({"bytes":42,"metric":"rss","future_sample":true});
    state["requests"][0]["lease_record"] = lease;
    store.write_atomic("state.json", &serde_json::to_vec(&state)?)?;
    let (read, _) = store.snapshot()?;
    assert_eq!(read.requests[0].id, id);
    assert_eq!(
        read.requests[0]
            .lease_record
            .as_ref()
            .and_then(|l| l.memory_sample.as_ref())
            .map(|s| s.bytes),
        Some(42)
    );
    let mut hold: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../tests/fixtures/v0.3.9/queue-hold.json"
    ))?;
    hold["hold"]["future_hold"] = true.into();
    hold["future_mode"] = true.into();
    store.write_atomic("queue-hold.json", &serde_json::to_vec(&hold)?)?;
    assert!(store.queue_hold()?.is_some());
    state["min_reader_version"] = 99.into();
    store.write_atomic("state.json", &serde_json::to_vec(&state)?)?;
    assert_eq!(
        store.snapshot().err().map(|e| e.code),
        Some(crate::error::ErrorCode::StoreVersion)
    );
    assert!(from_slice::<crate::queue::Mode>(br#"{"state":"held","hold":{"id":42}}"#).is_err());
    assert!(from_slice::<crate::queue::Mode>(br#"{"state":"future"}"#).is_err());
    assert!(from_slice::<crate::queue::Mode>(br#"{"state":"open"} {}"#).is_err());
    Ok(())
}
