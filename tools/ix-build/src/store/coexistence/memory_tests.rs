// SPDX-License-Identifier: MIT
//! Crash and legacy-rewrite coverage for identity-bound RSS history.
use super::*;
use crate::model::{Completion, Phase};

fn complete(
    state: &mut State,
    config: &Config,
    id: &crate::model::RequestId,
    peak: u64,
    now: u64,
) -> Result<()> {
    let request = state.find_mut(id)?;
    request.peak_rss_bytes = Some(peak);
    request.memory_parallelism = Some(4);
    state.finish(
        id,
        Completion {
            code: Some(0),
            ..Default::default()
        },
        config,
        now,
        now,
    )
}

/// Trace: FR-005-AC-4
#[test]
fn psi_coexistence_restores_history_and_peak_after_legacy_rewrites_and_pruning() -> Result<()> {
    let (_root, store, id) = tests::fixture()?;
    store.transaction(|state, config| complete(state, config, &id, 20_000_000_000, 100))?;
    let raw = fs::read(store.path.join("state.json"))?;
    let wire: serde_json::Value = serde_json::from_slice(&raw)?;
    assert!(wire.get("memory_history").is_none());
    assert!(wire["requests"][0].get("peak_rss_bytes").is_none());
    // Simulate a strict legacy reader rewriting the authoritative base.
    let legacy: State = serde_json::from_slice(&raw)?;
    fs::write(
        store.path.join("state.json"),
        ix_build::wire::persistence::to_vec(&legacy)?,
    )?;
    let (restored, policy) = store.snapshot()?;
    assert_eq!(restored.find(&id)?.peak_rss_bytes, Some(20_000_000_000));
    assert_eq!(
        restored.memory_history.per_job("periodic", &policy),
        5_000_000_000
    );
    store.transaction(|state, _| {
        state.requests.clear();
        state.events.clear();
        Ok(())
    })?;
    let (restored, policy) = store.snapshot()?;
    assert!(restored.requests.is_empty());
    assert_eq!(
        restored.memory_history.per_job("periodic", &policy),
        5_000_000_000
    );
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn psi_pending_history_never_learns_an_unpublished_completion_or_a_reused_event_number()
-> Result<()> {
    let (_root, store, first) = tests::fixture()?;
    let second =
        crate::runtime::enqueue(&store, "fixture", "SWM-439", 1, 0, None, &["true".into()])?;
    let (base, config) = store.snapshot()?;
    let raw = fs::read(store.path.join("state.json"))?;
    let mut pending: State = serde_json::from_slice(&serde_json::to_vec(&base)?)?;
    complete(&mut pending, &config, &first, 32_000_000_000, 100)?;
    let mut extra = Extensions::load(&store, &base)?;
    extra.capture(&pending);
    extra.save(&store)?;
    // Crash after sidecar publication: base is still queued, so no RSS is learned.
    let (unchanged, _) = store.snapshot()?;
    assert_eq!(unchanged.find(&first)?.phase, Phase::Queued);
    assert_eq!(
        unchanged.memory_history.per_job("periodic", &config),
        3_000_000_000
    );
    // An old writer completes another request using that pending event sequence.
    let mut other: State = serde_json::from_slice(&raw)?;
    complete(&mut other, &config, &second, 0, 100)?;
    assert_eq!(other.next_event, pending.next_event);
    fs::write(
        store.path.join("state.json"),
        ix_build::wire::persistence::to_vec(&other)?,
    )?;
    let (restored, _) = store.snapshot()?;
    assert_eq!(
        restored.memory_history.per_job("periodic", &config),
        3_000_000_000
    );
    assert_eq!(restored.find(&first)?.phase, Phase::Queued);
    // The genuine completion is recorded once when it is finally published.
    store.transaction(|state, config| complete(state, config, &first, 20_000_000_000, 200))?;
    store.transaction(|_, _| Ok(()))?;
    let (restored, _) = store.snapshot()?;
    assert_eq!(
        restored.memory_history.per_job("periodic", &config),
        5_000_000_000
    );
    let history = serde_json::to_value(restored.memory_history)?;
    assert_eq!(history["periodic"].as_array().map(Vec::len), Some(1));
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn psi_pending_peak_is_not_confirmed_by_a_conflicting_outcome_for_the_same_request() -> Result<()> {
    let (_root, store, id) = tests::fixture()?;
    let (base, config) = store.snapshot()?;
    let mut pending: State = serde_json::from_slice(&serde_json::to_vec(&base)?)?;
    pending.find_mut(&id)?.peak_rss_bytes = Some(32_000_000_000);
    pending.find_mut(&id)?.memory_parallelism = Some(4);
    pending.finish(
        &id,
        Completion {
            code: Some(1),
            ..Default::default()
        },
        &config,
        100,
        100,
    )?;
    let mut extra = Extensions::load(&store, &base)?;
    extra.capture(&pending);
    extra.save(&store)?;
    let mut canonical: State = serde_json::from_slice(&serde_json::to_vec(&base)?)?;
    canonical.finish(
        &id,
        Completion {
            code: Some(2),
            ..Default::default()
        },
        &config,
        100,
        100,
    )?;
    assert_eq!(canonical.next_event, pending.next_event);
    assert_eq!(canonical.find(&id)?.reason, pending.find(&id)?.reason);
    fs::write(
        store.path.join("state.json"),
        ix_build::wire::persistence::to_vec(&canonical)?,
    )?;
    let (restored, _) = store.snapshot()?;
    assert_eq!(restored.find(&id)?.exit_code, Some(2));
    assert_eq!(
        restored.memory_history.per_job("periodic", &config),
        3_000_000_000
    );
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn psi_legacy_rewrites_preserve_the_granted_rss_divisor_only_for_the_same_worker() -> Result<()> {
    for (generation, explicit_jobs) in [(1, None), (1, Some(2)), (2, None)] {
        let (_root, store, id) = tests::fixture()?;
        store.transaction(|state, _| {
            let row = state.find_mut(&id)?;
            row.phase = Phase::Running;
            row.worker = Some(crate::process::Processes::self_identity()?);
            row.worker_generation = 1;
            row.started_at_ms = Some(100);
            row.started_clock_ms = Some(100);
            row.memory_cap_bytes = Some(32_000_000_000);
            row.memory_reservation_bytes = Some(12_000_000_000);
            row.memory_parallelism = Some(4);
            row.memory_cargo_jobs = Some(4);
            row.memory_rust_test_threads = Some(4);
            row.peak_rss_bytes = Some(20_000_000_000);
            Ok(())
        })?;
        let path = store.path.join("state.json");
        let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        let row = raw["requests"][0]
            .as_object_mut()
            .ok_or_else(|| Error::new(ErrorCode::State, "fixture row"))?;
        for field in [
            "memory_parallelism",
            "memory_cargo_jobs",
            "memory_rust_test_threads",
        ] {
            row.remove(field);
        }
        row.insert("worker_generation".into(), generation.into());
        if let Some(jobs) = explicit_jobs {
            for field in [
                "memory_parallelism",
                "memory_cargo_jobs",
                "memory_rust_test_threads",
            ] {
                row.insert(field.into(), jobs.into());
            }
        }
        fs::write(&path, serde_json::to_vec(&raw)?)?;
        let (restored, _) = store.snapshot()?;
        let row = restored.find(&id)?;
        let expected_jobs = if generation == 1 {
            explicit_jobs.or(Some(4))
        } else {
            None
        };
        assert_eq!(row.memory_parallelism, expected_jobs);
        assert_eq!(row.memory_cargo_jobs, expected_jobs);
        assert_eq!(row.memory_rust_test_threads, expected_jobs);
        store.transaction(|state, policy| {
            state.finish(
                &id,
                Completion {
                    code: Some(0),
                    ..Default::default()
                },
                policy,
                200,
                200,
            )
        })?;
        let (restored, policy) = store.snapshot()?;
        let expected = match (generation, explicit_jobs) {
            (1, None) => 5_000_000_000,
            (1, Some(2)) => 10_000_000_000,
            _ => 3_000_000_000,
        };
        assert_eq!(
            restored.memory_history.per_job("periodic", &policy),
            expected
        );
    }
    Ok(())
}
