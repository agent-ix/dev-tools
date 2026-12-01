// SPDX-License-Identifier: MIT
//! Controlled recovery/claim interleavings and generation-fence regressions.

use std::fs::{File, TryLockError};
use std::sync::mpsc;

use ix_trace_rs::trace;

use super::*;

/// Trace: FR-005-AC-4, FR-005-AC-7. Provenance: SWM-621.
#[test]
fn submitted_worker_handoff_and_foreign_lifetime_lock_are_preserved() -> Result<()> {
    for handoff in [true, false] {
        let root = tempfile::tempdir()?;
        let store = store(root.path())?;
        let id = queued(&store)?;
        let lease = spawn_worker_with(&store, &id, false, |_, lease| Ok(lease))?
            .ok_or_else(|| Error::new(ErrorCode::State, "fixture spawn refused"))?;
        let identity = ProcessIdentity {
            pid: i32::MAX as u32,
            started_seconds: 1,
        };
        claim_spawned_worker(&store, &id, &identity, 1)?;
        store.transaction(|state, _| {
            let mut claim = store
                .claim(&id)?
                .ok_or_else(|| Error::new(ErrorCode::State, "fixture claim missing"))?;
            let request = state.find_mut(&id)?;
            request.detached = true;
            request.enqueued_clock_ms = clock_ms()?.saturating_sub(11_000);
            if handoff {
                claim.worker = None;
            } else {
                request.pid_namespace = Some("pid:[foreign-live]".into());
                claim.pid_namespace = request.pid_namespace.clone();
            }
            store.write_claim(&claim)?;
            Ok(())
        })?;
        let live = || {
            Processes::test_snapshot([(
                identity.clone(),
                identity.pid,
                vec!["ix-build".into(), "worker".into(), id.0.clone()],
            )])
        };
        recover_with_processes(&store, live)?;
        assert_eq!(
            store.snapshot()?.0.find(&id)?.phase,
            Phase::Queued,
            "handoff={handoff}"
        );
        drop(lease);
        recover_with_processes(&store, || Processes::test_snapshot([]))?;
        assert_eq!(
            store.snapshot()?.0.find(&id)?.phase,
            Phase::Failed,
            "handoff={handoff}"
        );
    }
    Ok(())
}

/// Trace: FR-005-AC-7. Provenance: SWM-621.
#[test]
fn submitted_worker_start_failure_is_terminal() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    // Make the executable lookup fail after the launch claim is persisted.
    store.publish_service_binary(&root.path().join("missing-worker"))?;
    let Err(error) = start_submitted_worker(&store, &id) else {
        panic!("missing worker must fail submit");
    };
    assert!(error.to_string().contains("use ix-build run"));
    let request = store.snapshot()?.0.find(&id)?.clone();
    assert_eq!(request.phase, Phase::Failed);
    assert_eq!(request.reason.as_deref(), Some("supervision_lost"));
    Ok(())
}

/// Trace: FR-005-AC-4, FR-005-AC-7. Provenance: SWM-621.
#[test]
fn abandoned_submitted_worker_releases_queue_reservation() -> Result<()> {
    for layout in ["no-claim", "pending", "gone"] {
        let root = tempfile::tempdir()?;
        let store = store(root.path())?;
        let id = queued(&store)?;
        let behind = queued(&store)?;
        store.transaction(|state, _| {
            let request = state.find_mut(&id)?;
            request.detached = true;
            request.priority = 3;
            request.enqueued_clock_ms = clock_ms()?.saturating_sub(11_000);
            Ok(())
        })?;
        if layout != "no-claim" {
            spawn_worker_with(&store, &id, false, |_, _| Ok(()))?;
            if layout == "gone" {
                let identity = ProcessIdentity {
                    pid: i32::MAX as u32,
                    started_seconds: 1,
                };
                claim_spawned_worker(&store, &id, &identity, 1)?;
            }
        }
        assert_eq!(status(&store)?.requests[0].trace.position, Some(1));
        let respawn = recover(&store)?;
        let (state, _) = store.snapshot()?;
        let request = state.find(&id)?;
        assert_eq!(request.phase, Phase::Failed, "{layout}");
        assert_eq!(request.reason.as_deref(), Some("supervision_lost"));
        assert!(!respawn.contains(&id));
        assert_eq!(
            state
                .queue_positions(&Config::read(&store.config_path)?, clock_ms()?)
                .get(&behind.0),
            Some(&1)
        );
        assert_eq!(
            status(&store)?.requests[0].trace.diagnostic.code,
            Some(ix_build::wire::Code::SupervisionLost)
        );
    }
    Ok(())
}

/// Trace: FR-005-AC-4, FR-005-AC-7. Provenance: SWM-621.
#[test]
fn submitted_worker_startup_grace_and_live_legacy_are_preserved() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    store.transaction(|state, _| {
        state.find_mut(&id)?.detached = true;
        Ok(())
    })?;
    spawn_worker_with(&store, &id, false, |_, _| Ok(()))?;
    recover(&store)?;
    assert_eq!(store.snapshot()?.0.find(&id)?.phase, Phase::Queued);
    let report = status(&store)?;
    assert_eq!(
        report.requests[0].reason.as_deref(),
        Some("submitted_worker_not_registered")
    );
    assert!(
        report.requests[0]
            .current_blocked_reasons
            .iter()
            .all(|reason| !reason.reason.contains("legacy"))
    );
    // A worker predating launch claims keeps its original recovery behavior.
    let identity = Processes::self_identity()?;
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.worker = Some(identity.clone());
        request.pid_namespace = crate::process::pid_namespace()?;
        request.enqueued_clock_ms = clock_ms()?.saturating_sub(11_000);
        Ok(())
    })?;
    std::fs::remove_file(store.path.join(format!("{}.launch.json", id.0)))?;
    recover_with_processes(&store, || {
        Processes::test_snapshot([(
            identity.clone(),
            identity.pid,
            vec!["ix-build".into(), "worker".into(), id.0.clone()],
        )])
    })?;
    assert_eq!(store.snapshot()?.0.find(&id)?.phase, Phase::Queued);
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-622.
#[cfg(target_os = "linux")]
#[test]
fn birth_drift_preserves_registered_worker_and_fence() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let identity = ProcessIdentity {
        pid: 42,
        started_seconds: 100,
    };
    let fence = claim_worker(&store, &id, &identity)?
        .ok_or_else(|| Error::new(ErrorCode::State, "missing fence"))?;
    let (state, _) = store.snapshot()?;
    let original = state.find(&id)?.clone();
    let claim = crate::model::WorkerClaim {
        protocol: 2,
        store_id: state.store_id.clone(),
        request_id: id,
        generation: fence.generation,
        launcher: identity.clone(),
        pid_namespace: None,
        worker: Some(identity),
    };
    for birth in [99, 100, 101, 102] {
        let mut request = original.clone();
        if let Some(worker) = request.worker.as_mut() {
            worker.started_seconds = birth;
        }
        assert_eq!(fence.owns(&request), birth != 102, "birth={birth}");
        assert_eq!(
            registered_worker(&request, &state.store_id, Some(&claim)),
            birth != 102,
            "birth={birth}"
        );
    }
    let mut reused = original;
    if let Some(worker) = reused.worker.as_mut() {
        worker.pid += 1;
    }
    assert!(!fence.owns(&reused));
    assert!(!registered_worker(&reused, &state.store_id, Some(&claim)));
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-622 revert.
#[test]
fn reverted_reader_admits_0328_and_0329_state_and_protocol_two_claims() -> Result<()> {
    // Both releases use the same additive identity field and protocol-2 claim.
    // Exercise full records, their coexistence projection, and an old writer's
    // rewrite (ticks absent from canonical state but present in the sidecars).
    for layout in ["full", "coexistence", "legacy-rewrite"] {
        for class in crate::config::SUPPORTED_CLASSES {
            let root = tempfile::tempdir()?;
            let store = store(root.path())?;
            let id = queued(&store)?;
            let identity = Processes::self_identity()?;
            store.transaction(|state, _| {
                let request = state.find_mut(&id)?;
                request.class = class.into();
                request.detached = true;
                request.completion_notification_command = Some("true".into());
                request.worker = Some(identity.clone());
                request.worker_generation = 1;
                Ok(())
            })?;
            if layout != "full" {
                store.begin_coexistence()?;
            }
            let (before, _) = store.snapshot()?;
            let request_before = before.find(&id)?.clone();
            let claim = crate::model::WorkerClaim {
                protocol: 2,
                store_id: before.store_id.clone(),
                request_id: id.clone(),
                generation: 1,
                launcher: identity.clone(),
                pid_namespace: crate::process::pid_namespace()?,
                worker: None,
            };
            let mut wire = serde_json::to_value(&claim)?;
            add_released_start_ticks(&mut wire);
            let claim_path = store.path.join(format!("{}.launch.json", id.0));
            std::fs::write(&claim_path, serde_json::to_vec(&wire)?)?;
            // #112/#115 leave this sidecar in coexistence mode. Its extension
            // must not change the legacy identity or authorize a second launch.
            std::fs::write(
                store.path.join(format!("{}.launch-v2.json", id.0)),
                serde_json::to_vec(&wire)?,
            )?;
            for member in ["state.json", "state-v2.json"] {
                let path = store.path.join(member);
                if path.exists() && !(layout == "legacy-rewrite" && member == "state.json") {
                    let mut wire: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&path)?)?;
                    add_released_start_ticks(&mut wire);
                    std::fs::write(path, serde_json::to_vec(&wire)?)?;
                }
            }
            let (loaded, _) = store.snapshot()?;
            let loaded = loaded.find(&id)?;
            assert_eq!(loaded.class, class, "{layout}");
            assert_eq!(loaded.worker.as_ref(), Some(&identity), "{layout}");
            assert!(loaded.detached, "{layout}");
            assert_eq!(
                loaded.completion_notification_command.as_deref(),
                Some("true")
            );
            let fence = claim_spawned_worker(&store, &id, &identity, 1)?
                .ok_or_else(|| Error::new(ErrorCode::State, "released claim refused"))?;
            // A live worker holds this lock while the scheduler admits it.
            let _lease = store
                .try_lock_member(&format!("{}.spawn.lock", id.0))?
                .ok_or_else(|| Error::new(ErrorCode::State, "fixture spawn lock busy"))?;
            schedule_queue(&store)?;
            let (admitted, _) = store.snapshot()?;
            let admitted = admitted.find(&id)?;
            assert_eq!(admitted.phase, Phase::Running, "{layout}/{class}");
            assert!(fence.owns(admitted));
            assert_eq!(admitted.enqueued_at_ms, request_before.enqueued_at_ms);
            assert_eq!(admitted.enqueued_clock_ms, request_before.enqueued_clock_ms);
            assert_eq!(admitted.worker_generation, 1);
            assert!(claim_spawned_worker(&store, &id, &identity, 1)?.is_none());
        }
    }
    Ok(())
}

// Construct the released wire extension without retaining the reverted type.
fn add_released_start_ticks(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(fields) => {
            if fields.contains_key("pid") && fields.contains_key("started_seconds") {
                fields.insert("started_ticks".into(), 123_456.into());
            }
            for value in fields.values_mut() {
                add_released_start_ticks(value);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                add_released_start_ticks(value);
            }
        }
        _ => {}
    }
}

/// Trace: FR-005-AC-1, FR-005-AC-4. Provenance: SWM-601.
#[test]
fn status_reports_max_wait_countdown_and_reservation_position() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let old = queued(&store)?;
    let urgent = queued(&store)?;
    store.transaction(|state, _| {
        state.find_mut(&old)?.enqueued_clock_ms = 100;
        let request = state.find_mut(&urgent)?;
        request.enqueued_clock_ms = 1_200_099;
        request.priority = 3;
        request.class = "must-fix".into();
        Ok(())
    })?;
    let now = now_ms()?;
    // The aging reservation has begun, but hard backfill exclusion is 19 minutes away.
    assert_eq!(
        status_at(&store, now, 60_100)?.requests[0].starvation_reservation_in_seconds,
        Some(1140.0)
    );
    let before = status_at(&store, now, 1_200_099)?;
    assert_eq!(
        before.requests[0].starvation_reservation_in_seconds,
        Some(0.001)
    );
    assert_eq!(before.requests[1].trace.position, Some(1));
    let due = status_at(&store, now, 1_200_100)?;
    assert_eq!(due.requests[0].starvation_reservation_in_seconds, Some(0.0));
    assert_eq!(due.requests[0].trace.position, Some(1));
    assert_eq!(
        due.requests[1].starvation_reservation_in_seconds,
        Some(1199.999)
    );
    // Re-reading an edited policy updates the countdown immediately.
    let mut config = Config::read(&store.config_path)?;
    config.max_wait_ms = 1_800_000;
    std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
    assert_eq!(
        status_at(&store, now, 1_200_100)?.requests[0].starvation_reservation_in_seconds,
        Some(600.0)
    );
    store.transaction(|state, _| {
        let request = state.find_mut(&old)?;
        request.phase = Phase::Cancelled;
        request.ended_at_ms = Some(now);
        request.ended_clock_ms = Some(1_200_100);
        Ok(())
    })?;
    let done = status_at(&store, now, 1_200_100)?;
    assert_eq!(done.requests[0].starvation_reservation_in_seconds, None);
    let json = serde_json::to_value(&due)?;
    assert_eq!(
        json["requests"][0]["starvation_reservation_in_seconds"],
        0.0
    );
    Ok(())
}

/// Trace: FR-005-AC-1, FR-005-AC-4. Provenance: SWM-580.
#[test]
fn status_reports_worker_readiness_until_matching_claim_is_registered() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let worker = ProcessIdentity {
        pid: 123,
        started_seconds: 7,
    };
    let fence = claim_worker(&store, &id, &worker)?
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture claim missing"))?;
    let (state, _) = store.snapshot()?;
    let mut claim = crate::model::WorkerClaim {
        protocol: 2,
        store_id: state.store_id.clone(),
        request_id: id.clone(),
        generation: fence.generation,
        launcher: worker.clone(),
        pid_namespace: None,
        worker: Some(worker),
    };
    for matching in [None, Some(false), Some(true)] {
        if let Some(matching) = matching {
            claim.generation = fence.generation + u64::from(!matching);
            store.write_claim(&claim)?;
        }
        let report = status(&store)?;
        let request = &report.requests[0];
        if matching == Some(true) {
            assert_eq!(request.reason, None);
            assert!(request.current_blocked_reasons.is_empty());
        } else {
            assert_eq!(
                request.reason.as_deref(),
                Some("legacy_worker_requires_reattach")
            );
            assert!(
                request
                    .current_blocked_reasons
                    .iter()
                    .any(|r| r.reason == "legacy_worker_requires_reattach")
            );
        }
    }
    Ok(())
}

/// Trace: FR-005-AC-1, FR-005-AC-4. Provenance: SWM-580.
#[test]
fn status_separates_current_policy_blocks_from_accumulated_history() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    fixture_available_memory(&store, 15_000_000_000)?;
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.observe_blocks(
            vec![ix_build::wire::BlockObservation {
                reason: "memory_reserve".into(),
                value: 14_000_000_000.0,
                limit: 20_000_000_000.0,
                seconds: 70.0,
            }],
            clock_ms()?,
        );
        request.reason = Some("memory_reserve".into());
        Ok(())
    })?;
    let mut config = Config::read(&store.config_path)?;
    config.memory_reserve_bytes = 8_000_000_000;
    config.memory_limit_per_job_bytes = 100;
    config.memory_reserve_per_job_bytes = 100;
    std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
    let before = std::fs::read(store.path.join("state.json"))?;
    let report = status(&store)?;
    let request = &report.requests[0];
    assert!(
        request.current_blocked_reasons.is_empty(),
        "{:?}",
        request.current_blocked_reasons
    );
    assert_eq!(request.reason, None);
    assert_eq!(
        request.historical_blocked_reasons[0].limit,
        20_000_000_000.0
    );
    assert!(request.historical_blocked_reasons[0].seconds >= 70.0);
    assert_eq!(std::fs::read(store.path.join("state.json"))?, before);
    assert!(request.trace.blocked_reasons.is_empty());
    config.memory_reserve_bytes = 16_000_000_000;
    std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
    let report = status(&store)?;
    let current = report.requests[0]
        .current_blocked_reasons
        .iter()
        .find(|r| r.reason == "memory_reserve")
        .ok_or_else(|| Error::new(ErrorCode::State, "current reserve blocker missing"))?;
    assert_eq!(current.limit, 16_000_000_001.0);
    assert_eq!(current.seconds, 0.0);
    assert_eq!(
        report.requests[0].historical_blocked_reasons[0].limit,
        20_000_000_000.0
    );
    Ok(())
}

/// Trace: FR-005-AC-1, FR-005-AC-4, FR-011-AC-7. Provenance: SWM-604.
#[test]
fn status_names_hold_on_every_waiter_and_separates_running_history() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let running = queued(&store)?;
    let queued = queued(&store)?;
    store.transaction(|state, _| {
        let request = state.find_mut(&running)?;
        request.observe_blocks(
            vec![ix_build::wire::BlockObservation {
                reason: "memory_budget".into(),
                value: 12.0,
                limit: 10.0,
                seconds: 4.0,
            }],
            100,
        );
        request.phase = Phase::Running;
        request.worker = Some(Processes::self_identity()?);
        request.worker_generation = 1;
        request.started_at_ms = Some(now_ms()?);
        request.started_clock_ms = Some(100);
        request.reason = Some("memory_budget".into());
        Ok(())
    })?;
    let hold = crate::queue::pause(&store, 60_000)?;
    let before = std::fs::read(store.path.join("state.json"))?;
    let report = status_at(&store, hold.since_ms + 2_000, 200)?;
    let running_report = report
        .requests
        .iter()
        .find(|r| r.request_id == running)
        .ok_or_else(|| Error::new(ErrorCode::State, "running fixture missing"))?;
    assert!(running_report.current_blocked_reasons.is_empty());
    assert!(running_report.trace.blocked_reasons.is_empty());
    assert_eq!(running_report.reason, None);
    assert!(running_report.queue_hold.is_none());
    assert_eq!(
        running_report.historical_blocked_reasons[0].reason,
        "memory_budget"
    );
    let waiter = report
        .requests
        .iter()
        .find(|r| r.request_id == queued)
        .ok_or_else(|| Error::new(ErrorCode::State, "queued fixture missing"))?;
    assert_eq!(waiter.reason.as_deref(), Some("install_drain"));
    let json = serde_json::to_value(waiter)?;
    assert_eq!(json["queue_hold"]["holder"], hold.holder);
    assert_eq!(json["queue_hold"]["deadline_ms"], hold.deadline_ms);
    assert_eq!(json["queue_hold"]["reason"], hold.reason);
    assert!(
        waiter
            .trace
            .blocked_reasons
            .iter()
            .any(|b| b.reason == "install_drain" && b.seconds == 2.0)
    );
    assert_eq!(
        serde_json::to_value(&waiter.trace.blocked_reasons)?,
        serde_json::to_value(&waiter.current_blocked_reasons)?
    );
    assert_eq!(std::fs::read(store.path.join("state.json"))?, before);
    crate::queue::resume(&store)?;
    let resumed = status(&store)?;
    assert!(resumed.requests.iter().all(|r| r.queue_hold.is_none()));
    assert!(resumed.requests.iter().all(|r| {
        r.current_blocked_reasons
            .iter()
            .all(|b| b.reason != "install_drain")
    }));
    Ok(())
}

/// Provenance: SWM-421. Trace: FR-005-AC-4
#[test]
fn scope_probe_and_launch_require_the_same_oom_policy() {
    let spec = lease_command_spec(
        LauncherPlatform::Linux,
        "/usr/bin/true",
        &[],
        Some(64),
        Some(ScopeProperties::Full),
    );
    let args: Vec<_> = spec
        .arguments
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        [
            "--user",
            "--scope",
            "--quiet",
            "-p",
            "MemoryMax=64",
            "-p",
            "MemorySwapMax=0",
            "-p",
            "OOMPolicy=stop",
            "--",
            "/usr/bin/true"
        ]
    );
}
use crate::config::{Config, HostSample};
use crate::model::ProcessIdentity;

/// Provenance: SWM-444. Trace: FR-005-AC-4, FR-011-AC-7, FR-015-AC-8
#[test]
fn all_memory_policy_keys_are_live_from_file_and_policy_set() -> Result<()> {
    let settings = [
        ("memory_pressure_full_avg60_max", "25.0"),
        ("memory_pressure_some_avg10_max", "30.0"),
        ("memory_available_floor_bytes", "1000000000"),
        ("memory_rss_window_requests", "8"),
        ("memory_sample_failure_limit", "3"),
        ("memory_expected_peak_percent", "75"),
        ("memory_cap_overcommit_percent", "150"),
        ("memory_budget_bytes", "60000000000"),
        ("memory_reserve_per_job_bytes", "2000000000"),
        ("memory_limit_per_job_bytes", "6000000000"),
        ("memory_reserve_per_job_by_class", r#"{"point":1500000000}"#),
        ("memory_per_job_by_class", r#"{"point":4000000000}"#),
        ("memory_cap_by_class", r#"{"point":24000000000}"#),
        ("max_request_memory", "42000000000"),
        ("memory_per_unit_bytes", "700000000"),
        ("memory_reserve_bytes", "3000000000"),
        ("swap_used_fraction_max", "0.6"),
        ("swap_io_rate_max", "500.0"),
        ("swap_io_window_ms", "2000"),
        ("on_missing_cgroup", r#""refuse""#),
        ("memory_admission", r#""live_available""#),
    ];
    for use_set in [false, true] {
        let root = tempfile::tempdir()?;
        let store = lease_accounted_store(root.path(), 8, 52_000_000_000, 0)?;
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&store.config_path)?)?;
        raw["disk_reserve_bytes"] = 100_000_000_000_u64.into();
        std::fs::write(&store.config_path, serde_json::to_vec(&raw)?)?;
        // This inventory assertion forces new memory settings into this test.
        let keys: std::collections::BTreeSet<_> = raw
            .as_object()
            .ok_or_else(|| Error::new(ErrorCode::State, "policy object"))?
            .keys()
            .filter(|key| {
                key.starts_with("memory_")
                    || matches!(
                        key.as_str(),
                        "max_request_memory"
                            | "on_missing_cgroup"
                            | "swap_used_fraction_max"
                            | "swap_io_rate_max"
                            | "swap_io_window_ms"
                    )
            })
            .map(String::as_str)
            .collect();
        assert_eq!(keys, settings.iter().map(|(key, _)| *key).collect());
        for (key, value) in settings {
            let expected: serde_json::Value = serde_json::from_str(value)?;
            if use_set {
                crate::policy::set(&store, key, value)?;
            } else {
                raw[key] = expected.clone();
                std::fs::write(&store.config_path, serde_json::to_vec(&raw)?)?;
            }
            store.transaction(|_, config| {
                assert_eq!(
                    serde_json::to_value(config)?[key],
                    expected,
                    "live {key}, policy set={use_set}"
                );
                Ok(())
            })?;
        }
        store.transaction(|_, config| {
            assert_eq!(
                estimate_memory_reservation(config, "periodic", 4)?,
                8_000_000_000
            );
            assert_eq!(
                estimate_memory_lease(config, "periodic", 4)?,
                24_000_000_000
            );
            assert_eq!(
                estimate_memory_reservation(config, "point", 4)?,
                6_000_000_000
            );
            assert_eq!(estimate_memory_lease(config, "point", 4)?, 16_000_000_000);
            assert!(estimate_memory_lease(config, "point", 7).is_err());
            assert_eq!(config.request_memory_cap(), Some(42_000_000_000));
            let sample = HostSample {
                host: config.host.clone(),
                observed_at_ms: 100,
                memory_available_bytes: Some(4_000_000_000),
                memory_available_error: None,
                disk_available_bytes: 200_000_000_000,
                memory_pressure: crate::memory_pressure::MemoryPressure {
                    full_avg60: Some(0.0),
                    some_avg10: Some(0.0),
                    swap_used_fraction: Some(0.0),
                    swap_io_rate: Some(0.0),
                    swap_io_window_pending: false,
                },
                load_one: 0.0,
            };
            assert_eq!(
                sample.block_reason(config, 100, 0, 2),
                Some("memory_reserve")
            );
            assert_eq!(sample.block_reason(config, 100, 0, 1), None);
            assert_eq!(
                config.on_missing_cgroup,
                crate::config::OnMissingCgroup::Refuse
            );
            Ok(())
        })?;
        if use_set {
            crate::policy::set(&store, "memory_admission", r#""lease_accounted""#)?;
        } else {
            raw["memory_admission"] = "lease_accounted".into();
            std::fs::write(&store.config_path, serde_json::to_vec(&raw)?)?;
        }
        // The override permits more than the automatic half-budget ceiling
        // (30 GB), but still refuses values above the configured 42 GB cap.
        let command = ["true".into()];
        let id = enqueue_with_memory(
            &store,
            "override",
            "SWM-444",
            1,
            0,
            Some("periodic"),
            &command,
            Some(40_000_000_000),
        )?;
        assert_eq!(
            store.snapshot()?.0.find(&id)?.memory_cap_bytes,
            Some(40_000_000_000)
        );
        assert!(
            enqueue_with_memory(
                &store,
                "refused",
                "SWM-444",
                1,
                0,
                Some("periodic"),
                &command,
                Some(43_000_000_000)
            )
            .is_err()
        );
    }
    Ok(())
}

/// Provenance: SWM-435. Trace: FR-005-AC-4
#[test]
fn memory_only_capability_keeps_both_limits_in_the_actual_launch() {
    let (enforcement, spec) = select_lease_launch(
        LauncherPlatform::Linux,
        "/usr/bin/cargo",
        &["check".into(), "-j".into(), "4".into()],
        Some(8_000_000_000),
        crate::config::OnMissingCgroup::Refuse,
        |_| Some(ScopeProperties::MemoryOnly),
    );
    assert_eq!(enforcement, MemoryEnforcement::SystemdScope);
    assert_eq!(spec.program, "systemd-run");
    assert_eq!(spec.scope_properties, Some(ScopeProperties::MemoryOnly));
    assert_eq!(
        spec.arguments,
        [
            "--user",
            "--scope",
            "--quiet",
            "-p",
            "MemoryMax=8000000000",
            "-p",
            "MemorySwapMax=0",
            "--",
            "/usr/bin/cargo",
            "check",
            "-j",
            "4",
        ]
    );
}

/// Provenance: SWM-429. Trace: FR-005-AC-4, FR-011-AC-7
#[test]
fn install_drain_holds_admission_without_reordering_or_cancelling_waiters() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let first = queued(&store)?;
    let second = queued(&store)?;
    let identity = Processes::self_identity()?;
    let mut leases = Vec::new();
    for id in [&first, &second] {
        let (generation, lease) = spawn_worker_with(&store, id, false, |claim, lease| {
            Ok((claim.generation, lease))
        })?
        .ok_or_else(|| Error::new(ErrorCode::State, "claim missing"))?;
        claim_spawned_worker(&store, id, &identity, generation)?;
        leases.push(lease);
    }
    let (before, config) = store.snapshot()?;
    let positions = before.queue_positions(&config, clock_ms()?);
    let hold = store
        .try_lock_member("admission.lock")?
        .ok_or_else(|| Error::new(ErrorCode::State, "admission hold missing"))?;
    schedule_queue(&store)?;
    let (held, _) = store.snapshot()?;
    assert_eq!(held.find(&first)?.phase, Phase::Queued);
    assert_eq!(held.find(&second)?.phase, Phase::Queued);
    assert_eq!(held.queue_positions(&config, clock_ms()?), positions);
    assert!(held.requests.iter().all(|request| request.stop.is_none()));
    drop(hold);
    schedule_queue(&store)?;
    assert_eq!(store.snapshot()?.0.find(&first)?.phase, Phase::Running);
    assert_eq!(store.snapshot()?.0.find(&second)?.phase, Phase::Queued);
    Ok(())
}

/// Provenance: SWM-400. Trace: FR-005-AC-4
#[test]
fn owned_oom_result_does_not_invent_a_memory_events_counter() -> Result<()> {
    for (count, result, counter, scope, killed) in [
        (
            0,
            true,
            "unavailable; source=systemd.Result=oom-kill",
            Some("owned.scope"),
            "scope:owned.scope/true",
        ),
        (3, false, "3", None, "pgid:42/true"),
        (3, true, "3", Some("owned.scope"), "scope:owned.scope/true"),
    ] {
        let root = tempfile::tempdir()?;
        let store = store(root.path())?;
        let id = queued(&store)?;
        store.transaction(|state, config| {
            let request = state.find_mut(&id)?;
            request.memory_cap_bytes = Some(67_108_864);
            request.memory_limit_key = Some("policy.memory_limit_per_job_bytes*parallelism".into());
            request.measured_memory_bytes = Some(12_345_678);
            request.watchdog = Some(ProcessIdentity {pid:42,started_seconds:7});
            request.lease_record = Some(LeaseRecord {memory_scope:scope.map(str::to_owned),memory_enforcement:MemoryEnforcement::SystemdScope,..Default::default()});
            record_scope_oom(request, Some(MemoryEnforcement::SystemdScope), count, result);
            state.finish(&id, Completion {signal:Some(9),..Completion::default()}, config, now_ms()?, clock_ms()?)?;
            assert_eq!(state.find(&id)?.trace.diagnostic.message.as_deref().and_then(|message| message.split_once("; cap source=")).map(|parts| parts.0.to_owned()), Some(format!("ix-build: IB_OOM_KILLED request={} limit=policy.memory_limit_per_job_bytes*parallelism=67108864 measured=12345678 (rss_bytes; cgroup_oom_kill={counter}; cgroup_memory_peak_bytes=unavailable) killed={killed}", id.0)));
            assert_eq!(state.find(&id)?.lease_record.as_ref().map(|record|record.oom_kill_count), Some(count));
            assert_eq!(state.find(&id)?.reason.as_deref(), Some("rss_cap"));
            Ok(())
        })?;
    }
    Ok(())
}

/// Provenance: SWM-590. Trace: FR-005-AC-4
#[test]
fn descendant_scope_evidence_survives_leaving_the_lease() -> Result<()> {
    let root = tempfile::tempdir()?;
    let owned = root.path().join("owned.scope/memory.events");
    let nested = root.path().join("nested-16GB.scope/memory.events");
    std::fs::create_dir_all(
        owned
            .parent()
            .ok_or_else(|| Error::new(ErrorCode::State, "parent"))?,
    )?;
    std::fs::create_dir_all(
        nested
            .parent()
            .ok_or_else(|| Error::new(ErrorCode::State, "parent"))?,
    )?;
    std::fs::write(&owned, "oom_kill 0\n")?;
    std::fs::write(&nested, "oom_kill 1\n")?;
    let mut evidence = CgroupOomEvidence {
        scope: Some("owned.scope".into()),
        ..Default::default()
    };
    evidence.event_files.extend([owned.clone(), nested.clone()]);
    evidence.read_known_files();
    assert!(evidence.detected());
    assert_eq!(evidence.oom_kill_count, 1);
    std::fs::remove_file(nested)?;
    assert!(
        !evidence.scope_vanished(),
        "the lease scope is still present"
    );
    std::fs::remove_file(owned)?;
    assert!(evidence.scope_vanished());
    assert!(
        evidence.detected(),
        "retain OOM evidence after cgroup removal"
    );
    let mut evidence = CgroupOomEvidence::default();
    evidence.observe_scope_text("Result=success\nMemoryPeak=67108864\n");
    assert!(!evidence.detected());
    evidence.observe_scope_text("Result=oom-kill\nMemoryPeak=67112960\n");
    assert!(evidence.detected());
    assert_eq!(evidence.oom_kill_count, 0);
    assert!(evidence.scope_oom_killed);
    assert_eq!(evidence.peak_bytes, Some(67_112_960));
    Ok(())
}

/// Provenance: SWM-590. Trace: FR-005-AC-4
#[test]
fn nested_scope_admission_warns_for_direct_and_shell_commands() {
    for command in [
        vec!["/usr/bin/systemd-run", "--user", "--scope", "true"],
        vec![
            "sh",
            "-c",
            "exec systemd-run --user --scope -p MemoryMax=10G cargo test",
        ],
    ] {
        let warning =
            nested_scope_warning(&command.into_iter().map(str::to_owned).collect::<Vec<_>>());
        assert!(warning.is_some_and(|text| text.contains("ix-build run --memory")));
    }
    for command in [vec!["cargo", "test"], vec!["systemd-run", "--user", "true"]] {
        assert!(
            nested_scope_warning(&command.into_iter().map(str::to_owned).collect::<Vec<_>>())
                .is_none()
        );
    }
}

/// Provenance: SWM-590. Trace: FR-005-AC-4
#[test]
fn reused_scope_path_cannot_contribute_another_requests_oom() -> Result<()> {
    let root = tempfile::tempdir()?;
    let events = root.path().join("memory.events");
    std::fs::write(&events, "oom_kill 0\n")?;
    let mut evidence = CgroupOomEvidence::default();
    evidence.observe_file(&events);
    assert!(!evidence.detected());
    std::fs::remove_file(&events)?;
    std::fs::write(&events, "oom_kill 1\n")?;
    std::fs::write(root.path().join("memory.peak"), "999999\n")?;
    evidence.read_known_files();
    assert!(!evidence.detected());
    assert_eq!(evidence.peak_bytes, None);
    Ok(())
}

/// Provenance: SWM-590. Trace: FR-005-AC-4, FR-005-AC-5
#[test]
fn nested_oom_without_peak_does_not_report_the_outer_scopes_peak() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let own = root.path().join("own.scope");
    std::fs::create_dir(&own)?;
    let events = own.join("memory.events");
    std::fs::write(&events, "oom_kill 0\n")?;
    std::fs::write(own.join("memory.peak"), "123456\n")?;
    let mut evidence = CgroupOomEvidence {
        scope: Some("own.scope".into()),
        ..Default::default()
    };
    evidence.observe_file(&events);
    assert_eq!(evidence.peak_bytes, Some(123456));
    let directory = store.path.join(format!("{}.scope-evidence", id.0));
    std::fs::create_dir(&directory)?;
    std::fs::write(
        directory.join("nested.json"),
        serde_json::to_vec(&crate::nested_scope::Evidence {
            scope: "nested.scope".into(),
            memory_max: Some(67108864),
            memory_peak: None,
            oom_kill_count: 1,
        })?,
    )?;
    evidence.read_nested_evidence(&store, &id)?;
    evidence.read_nested_evidence(&store, &id)?;
    assert_eq!(evidence.oom_kill_count, 1);
    evidence.read_known_files();
    assert_eq!(evidence.peak_bytes, None);
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.lease_record = Some(LeaseRecord {
            memory_sample: Some(crate::model::MemorySample {
                bytes: 123456,
                contributors: Vec::new(),
                metric: crate::model::MemoryMetric::CgroupMemoryPeak,
            }),
            ..Default::default()
        });
        record_scope_peak(request, &evidence);
        assert!(request.lease_record.as_ref().is_some_and(
            |r| r.memory_sample.is_none() && r.oom_scope.as_deref() == Some("nested.scope")
        ));
        Ok(())
    })?;
    Ok(())
}

/// Provenance: SWM-590. Trace: FR-005-AC-4, FR-005-AC-5
#[test]
fn nested_scope_counter_without_peak_clears_the_earlier_outer_peak() -> Result<()> {
    let root = tempfile::tempdir()?;
    let own = root.path().join("own.scope");
    let nested = root.path().join("nested.scope");
    std::fs::create_dir(&own)?;
    std::fs::create_dir(&nested)?;
    std::fs::write(own.join("memory.events"), "oom_kill 0\n")?;
    std::fs::write(own.join("memory.peak"), "123456\n")?;
    std::fs::write(nested.join("memory.events"), "oom_kill 0\n")?;
    let mut evidence = CgroupOomEvidence::default();
    evidence.observe_file(&own.join("memory.events"));
    evidence.observe_file(&nested.join("memory.events"));
    assert_eq!(evidence.peak_bytes, Some(123456));
    std::fs::write(nested.join("memory.events"), "oom_kill 1\n")?;
    evidence.read_known_files();
    assert_eq!(evidence.oom_scope.as_deref(), Some("nested.scope"));
    assert_eq!(evidence.peak_bytes, None);
    Ok(())
}

/// Provenance: SWM-400. Trace: FR-005-AC-4, FR-005-AC-7
#[test]
fn owned_exit_result_corrects_an_orphan_inference_without_losing_success() -> Result<()> {
    for (code, phase) in [(0, Phase::Succeeded), (75, Phase::Failed)] {
        let root = tempfile::tempdir()?;
        let store = store(root.path())?;
        let id = queued(&store)?;
        let worker = ProcessIdentity {
            pid: 2_000_000_000,
            started_seconds: 1,
        };
        let fence = claim_worker(&store, &id, &worker)?
            .ok_or_else(|| Error::new(ErrorCode::State, "no claim"))?;
        store.transaction(|state, config| {
            let request = state.find_mut(&id)?;
            request.phase = Phase::Running;
            request.started_at_ms = Some(now_ms()?);
            request.started_clock_ms = Some(clock_ms()?);
            state.finish(
                &id,
                Completion {
                    reason: Some("supervisor_lost"),
                    ..Completion::default()
                },
                config,
                now_ms()?,
                clock_ms()?,
            )?;
            reconcile_orphan_outcome(
                state,
                config,
                &id,
                &fence,
                CommandOutcome {
                    code: Some(code),
                    signal: None,
                },
            )?;
            assert_eq!(state.find(&id)?.phase, phase);
            assert_eq!(state.find(&id)?.exit_code, Some(code));
            assert_eq!(
                state.find(&id)?.reason.as_deref(),
                Some(if code == 0 {
                    "supervision_degraded"
                } else {
                    "command_exit"
                })
            );
            assert!(state.events.last().is_some_and(|event| event.correction));
            Ok(())
        })?;
    }
    Ok(())
}

/// Provenance: SWM-406. Trace: FR-005-AC-1, FR-005-AC-2
#[test]
fn explicit_memory_is_reserved_enforced_bounded_and_budget_authoritative() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 4, 34_359_738_368, 0)?;
    let mut policy = Config::read(&store.config_path)?;
    policy.max_request_memory = None;
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let submit = |bytes| {
        enqueue_with_memory(
            &store,
            "memory-owner",
            "SWM-406",
            1,
            0,
            None,
            &["cargo".into()],
            Some(bytes),
        )
    };
    let first = submit(17_179_869_184)?;
    let second = submit(17_179_869_184)?;
    let third = submit(1)?;
    let refused = submit(17_179_869_185)
        .err()
        .ok_or_else(|| Error::new(ErrorCode::State, "oversized request accepted"))?;
    let diagnostic = crate::diagnostics::unscoped(&refused, "unused".into()).diagnostic;
    assert_eq!(diagnostic.code, Some(ix_build::wire::Code::RefusedClassCap));
    assert!(
        diagnostic
            .message
            .unwrap_or_default()
            .contains("limit=policy.max_request_memory=17179869184 measured=17179869185")
    );
    store.transaction(|state, config| {
        assert_eq!(state.find(&first)?.memory_cap_bytes, Some(17_179_869_184));
        assert_eq!(
            state.find(&first)?.memory_reservation_bytes,
            Some(17_179_869_184)
        );
        state.find_mut(&first)?.phase = Phase::Running;
        state.find_mut(&first)?.worker = Some(ProcessIdentity {
            pid: 2_000_000_000,
            started_seconds: 1,
        });
        state.find_mut(&first)?.worker_generation = 1;
        state.find_mut(&first)?.started_at_ms = Some(now_ms()?);
        state.find_mut(&first)?.started_clock_ms = Some(clock_ms()?);
        state.find_mut(&second)?.phase = Phase::Running;
        state.find_mut(&second)?.worker = Some(ProcessIdentity {
            pid: 2_000_000_001,
            started_seconds: 1,
        });
        state.find_mut(&second)?.worker_generation = 1;
        state.find_mut(&second)?.started_at_ms = Some(now_ms()?);
        state.find_mut(&second)?.started_clock_ms = Some(clock_ms()?);
        let sample = HostSample {
            host: config.host.clone(),
            observed_at_ms: now_ms()?,
            memory_available_bytes: Some(1_000_000_000_000),
            memory_available_error: None,
            disk_available_bytes: 1_000_000,
            memory_pressure: crate::memory_pressure::MemoryPressure {
                full_avg60: Some(0.0),
                some_avg10: Some(0.0),
                swap_used_fraction: Some(0.0),
                swap_io_rate: Some(0.0),
                swap_io_window_pending: false,
            },
            load_one: 0.0,
        };
        assert_eq!(
            state.admission_reason(&third, config, Some(&sample), now_ms()?, clock_ms()?)?,
            Some("memory_budget")
        );
        Ok(())
    })?;
    let report = status(&store)?;
    assert_eq!(
        report.requests[0].trace.requested_memory_bytes,
        Some(17_179_869_184)
    );
    let scrape = metrics(&store)?;
    assert!(scrape.contains("ix_build_active_memory_reserved_bytes{class=\"periodic\",host=\"your-build-host\",state=\"running\"} 34359738368"), "{scrape}");
    let mut policy = Config::read(&store.config_path)?;
    policy.max_request_memory = Some(68_719_476_736);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let over_budget = submit(51_539_607_552)
        .err()
        .ok_or_else(|| Error::new(ErrorCode::State, "over-budget accepted"))?;
    let diagnostic = crate::diagnostics::unscoped(&over_budget, "unused".into()).diagnostic;
    assert_eq!(
        diagnostic.code,
        Some(ix_build::wire::Code::RefusedMemoryBudget)
    );
    assert_eq!(
        diagnostic.limit_key.as_deref(),
        Some("policy.memory_budget_bytes")
    );
    policy
        .memory_cap_by_class
        .insert("periodic".into(), 8_589_934_592);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let over_class = submit(17_179_869_184)
        .err()
        .ok_or_else(|| Error::new(ErrorCode::State, "over-class accepted"))?;
    let diagnostic = crate::diagnostics::unscoped(&over_class, "unused".into()).diagnostic;
    assert_eq!(diagnostic.code, Some(ix_build::wire::Code::RefusedClassCap));
    assert_eq!(
        diagnostic.limit_key.as_deref(),
        Some("policy.memory_cap_by_class.periodic")
    );
    Ok(())
}

/// Provenance: SWM-401. Trace: FR-005-AC-1
#[test]
fn owner_queue_cap_refuses_only_that_owners_queued_work() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut policy: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&store.config_path)?)?;
    policy["max_queued_per_owner"] = 2.into();
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let submit = |owner| enqueue(&store, owner, "SWM-401", 1, 0, None, &["cargo".into()]);
    let first = submit("owner-a")?;
    submit("owner-a")?;
    let error = submit("owner-a")
        .err()
        .ok_or_else(|| Error::new(ErrorCode::State, "third request admitted"))?;
    let diagnostic = crate::diagnostics::unscoped(&error, "test".into()).diagnostic;
    assert_eq!(diagnostic.code, Some(ix_build::wire::Code::RefusedQueue));
    let line = diagnostic.message.unwrap_or_default();
    assert!(
        line.contains("limit=policy.max_queued_per_owner=2 measured=3"),
        "{line}"
    );
    submit("owner-b")?;
    let report = serde_json::to_value(status(&store)?)?;
    assert_eq!(
        report["queued_by_owner"],
        serde_json::json!({"owner-a":2,"owner-b":1})
    );
    assert_eq!(report["max_queued_per_owner"], 2);
    cancel(&store, &first)?;
    submit("owner-a")?;
    Ok(())
}

/// Provenance: SWM-391. Trace: FR-005-AC-1, FR-005-AC-4
#[test]
#[ignore = "explicit 300-request release performance lane; set IX_BUILD_IX_BUILD_BIN"]
fn three_hundred_launches_claim_before_spawn_and_wait_without_the_state_lock() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let first = queued(&store)?;
    let ids = store.transaction(|state, _| {
        let template = state.find(&first)?.clone();
        let mut ids = vec![first.clone()];
        for sequence in 2..=300 {
            let mut request = template.clone();
            request.sequence = sequence;
            request.id = RequestId(format!("{}:r{sequence}", state.store_id));
            ids.push(request.id.clone());
            state.requests.push(request);
        }
        state.next_sequence = 301;
        Ok(ids)
    })?;
    let mut leases = Vec::new();
    for id in &ids {
        let lease = spawn_worker_with(&store, id, false, |claim, lease| {
            let (state, _) = store.snapshot()?;
            assert_eq!(state.find(id)?.worker_generation, claim.generation);
            assert_eq!(
                store.claim(id)?.map(|row| row.generation),
                Some(claim.generation)
            );
            assert!(claim.worker.is_none(), "claim must precede fork");
            Ok(lease)
        })?
        .ok_or_else(|| Error::new(ErrorCode::State, "launch missing"))?;
        leases.push(lease);
    }
    let lock = File::options()
        .read(true)
        .write(true)
        .open(store.path.join("lock"))?;
    lock.lock()?;
    let started = std::time::Instant::now();
    // A stuck state writer cannot block either a repeated launch attempt or status.
    for id in &ids {
        assert!(
            spawn_worker_with(&store, id, false, |_, _| -> Result<()> {
                panic!("duplicate worker fork")
            })?
            .is_none()
        );
    }
    let report = status(&store)?;
    assert_eq!(report.requests.len(), 300);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "read-only status / duplicate claims stalled"
    );
    if let Some(binary) = std::env::var_os("IX_BUILD_IX_BUILD_BIN") {
        let started = std::time::Instant::now();
        let output = std::process::Command::new(binary)
            .arg("--state")
            .arg(&store.path)
            .arg("--config")
            .arg(&store.config_path)
            .arg("status")
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report["requests"].as_array().map(Vec::len), Some(300));
        eprintln!(
            "300-request CLI status with writer lock held: {:?}",
            started.elapsed()
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }
    drop(lock);
    let identity = Processes::self_identity()?;
    for id in ids.iter().take(1) {
        let claim = store
            .claim(id)?
            .ok_or_else(|| Error::new(ErrorCode::State, "claim absent"))?;
        claim_spawned_worker(&store, id, &identity, claim.generation)?;
    }
    // Register the rest as fixture preparation in one commit; generation
    // registration itself is exercised above and by the failed-fork tests.
    store.transaction(|state, _| {
        for id in ids.iter().skip(1) {
            let mut claim = store
                .claim(id)?
                .ok_or_else(|| Error::new(ErrorCode::State, "claim missing"))?;
            claim.worker = Some(identity.clone());
            store.write_claim(&claim)?;
            let request = state.find_mut(id)?;
            request.worker = Some(identity.clone());
            request.pid_namespace = crate::process::pid_namespace()?;
            request.heartbeat_at_ms = Some(now_ms()?);
        }
        Ok(())
    })?;
    let started = std::time::Instant::now();
    let config = Config::read(&store.config_path)?;
    let sample = HostSample {
        host: config.host.clone(),
        observed_at_ms: now_ms()?,
        memory_available_bytes: Some(1_000_000_000_000),
        memory_available_error: None,
        disk_available_bytes: 1_000_000,
        memory_pressure: crate::memory_pressure::MemoryPressure {
            full_avg60: Some(0.0),
            some_avg10: Some(0.0),
            swap_used_fraction: Some(0.0),
            swap_io_rate: Some(0.0),
            swap_io_window_pending: false,
        },
        load_one: 0.0,
    };
    std::fs::write(
        config
            .sample_file
            .ok_or_else(|| Error::new(ErrorCode::State, "sample missing"))?,
        serde_json::to_vec(&sample)?,
    )?;
    schedule_queue(&store)?;
    eprintln!("300-request batch admission: {:?}", started.elapsed());
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "batch admission stalled"
    );
    let (state, _) = store.snapshot()?;
    assert_eq!(
        state
            .requests
            .iter()
            .filter(|r| r.phase == Phase::Running)
            .count(),
        1
    );
    assert_eq!(state.find(&first)?.phase, Phase::Running);
    drop(leases);
    Ok(())
}

/// Provenance: SWM-391. Trace: FR-005-AC-4
#[test]
fn failed_fork_releases_launch_claim_and_fences_the_stale_child() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let failed = spawn_worker_with(&store, &id, false, |_, _| -> Result<()> {
        Err(Error::new(ErrorCode::State, "injected fork failure"))
    });
    assert!(failed.is_err());
    let old = store
        .claim(&id)?
        .ok_or_else(|| Error::new(ErrorCode::State, "claim absent"))?;
    let replacement = spawn_worker_with(&store, &id, false, |claim, lease| {
        Ok((claim.generation, lease))
    })?
    .ok_or_else(|| Error::new(ErrorCode::State, "replacement missing"))?;
    assert_eq!(replacement.0, old.generation + 1);
    assert!(
        claim_spawned_worker(&store, &id, &Processes::self_identity()?, old.generation)?.is_none()
    );
    Ok(())
}

/// Provenance: SWM-391. Trace: FR-005-AC-4
#[test]
fn concurrent_waiters_claim_before_spawning_exactly_one_worker() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let barrier = std::sync::Barrier::new(8);
    let leases = std::thread::scope(|scope| -> Result<Vec<Option<File>>> {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    spawn_worker_with(&store, &id, false, |claim, lease| {
                        let state = store.snapshot()?.0;
                        assert_eq!(state.find(&id)?.worker_generation, claim.generation);
                        assert_eq!(
                            store.claim(&id)?.map(|row| row.generation),
                            Some(claim.generation)
                        );
                        Ok(lease)
                    })
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .map_err(|_| Error::new(ErrorCode::State, "launch fixture panicked"))?
            })
            .collect()
    })?;
    assert_eq!(leases.iter().filter(|lease| lease.is_some()).count(), 1);
    Ok(())
}

/// Provenance: SWM-391. Trace: FR-005-AC-4
#[test]
fn dead_registered_worker_cannot_be_admitted_from_its_stale_claim() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let (generation, lease) = spawn_worker_with(&store, &id, false, |claim, lease| {
        Ok((claim.generation, lease))
    })?
    .ok_or_else(|| Error::new(ErrorCode::State, "claim missing"))?;
    claim_spawned_worker(&store, &id, &Processes::self_identity()?, generation)?;
    drop(lease);
    schedule_queue(&store)?;
    assert_eq!(store.snapshot()?.0.find(&id)?.phase, Phase::Queued);
    Ok(())
}

/// Provenance: SWM-391. Trace: FR-005-AC-4
#[cfg(target_os = "linux")]
#[test]
fn queued_handoff_preserves_age_and_ids_and_never_replaces_running_workers() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let running = queued(&store)?;
    let waiting = queued(&store)?;
    let mut legacy_process = Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()?;
    let group = legacy_process.id();
    let legacy = ProcessIdentity {
        pid: group,
        started_seconds: 1,
    };
    let live_fence = claim_worker(&store, &running, &legacy)?
        .ok_or_else(|| Error::new(ErrorCode::State, "running claim missing"))?;
    let old_fence = claim_worker(&store, &waiting, &legacy)?
        .ok_or_else(|| Error::new(ErrorCode::State, "queued claim missing"))?;
    store.transaction(|state, config| {
        grant_request(state, config, &running, now_ms()?, clock_ms()?)
    })?;
    let before = store.snapshot()?.0.find(&waiting)?.clone();
    assert!(
        spawn_worker_with(&store, &waiting, false, |_, _| -> Result<()> {
            panic!("legacy worker duplicated")
        })?
        .is_none()
    );
    assert!(
        spawn_worker_with(&store, &running, true, |_, _| -> Result<()> {
            panic!("running worker replaced")
        })?
        .is_none()
    );
    let (_claim, _lease) = spawn_worker_with(&store, &waiting, true, |claim, lease| {
        Ok((claim.clone(), lease))
    })?
    .ok_or_else(|| Error::new(ErrorCode::State, "handoff missing"))?;
    let state = store.snapshot()?.0;
    let after = state.find(&waiting)?;
    assert_eq!(after.id, before.id);
    assert_eq!(after.enqueued_at_ms, before.enqueued_at_ms);
    assert_eq!(after.enqueued_clock_ms, before.enqueued_clock_ms);
    assert!(!old_fence.owns(after));
    assert!(live_fence.owns(state.find(&running)?));
    assert_eq!(state.find(&running)?.phase, Phase::Running);
    stop_child_group(&mut legacy_process)?;
    Ok(())
}

/// Provenance: SWM-391. Trace: FR-005-AC-4
#[test]
fn foreign_pending_launch_cannot_be_spawned_or_registered_locally() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let generation = spawn_worker_with(&store, &id, false, |claim, _| Ok(claim.generation))?
        .ok_or_else(|| Error::new(ErrorCode::State, "claim missing"))?;
    let mut claim = store
        .claim(&id)?
        .ok_or_else(|| Error::new(ErrorCode::State, "claim missing"))?;
    claim.pid_namespace = Some("pid:[hand-written-foreign]".into());
    store.write_claim(&claim)?;
    assert!(
        spawn_worker_with(&store, &id, false, |_, _| -> Result<()> {
            panic!("foreign fork")
        })?
        .is_none()
    );
    assert!(claim_spawned_worker(&store, &id, &Processes::self_identity()?, generation)?.is_none());
    assert_eq!(store.snapshot()?.0.find(&id)?.worker_generation, generation);
    Ok(())
}

/// Provenance: SWM-391. Trace: FR-005-AC-4
#[test]
fn failed_notice_and_snapshot_publication_cannot_undo_a_terminal_commit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    std::fs::remove_file(store.path.join("snapshot.json"))?;
    std::fs::create_dir(store.path.join("snapshot.json"))?;
    let notice = store.path.join(format!("{}.notice.json", id.0));
    std::fs::remove_file(&notice)?;
    std::fs::create_dir(&notice)?;
    cancel(&store, &id)?;
    let (state, _) = store.snapshot()?;
    assert_eq!(state.find(&id)?.phase, Phase::Cancelled);
    assert_eq!(wait(&store, &id, Vec::new())?.0, 130);
    std::fs::remove_dir(&notice)?;
    store.repair_notices(&state);
    // Terminal notices may be absent: authoritative snapshot fallback still returns.
    assert_eq!(wait(&store, &id, Vec::new())?.0, 130);
    Ok(())
}

/// Trace: FR-005-AC-1, FR-005-AC-8
#[test]
fn host_c_reservations_bound_admission_independently_of_hard_caps() -> Result<()> {
    for (class_reservation, expected_running) in [(None, 5_u64), (Some(2_500_000_000), 6)] {
        let root = tempfile::tempdir()?;
        let store = lease_accounted_store(root.path(), 24, 49_400_000_000, 0)?;
        let mut policy = Config::read(&store.config_path)?;
        policy.memory_reserve_per_job_bytes = 3_000_000_000;
        policy.memory_limit_per_job_bytes = 8_000_000_000;
        policy.cargo_build_jobs = Some(4);
        if let Some(reservation) = class_reservation {
            policy
                .memory_reserve_per_job_by_class
                .insert("point".into(), reservation);
        }
        std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
        let mut admitted = 0;
        for sequence in 1..=7 {
            let id = enqueue(
                &store,
                "host_c-fixture",
                "SWM-379",
                1,
                0,
                Some("point"),
                &["cargo".into(), "build".into(), "-j3".into()],
            )?;
            let worker = ProcessIdentity {
                pid: u32::MAX - sequence,
                started_seconds: 7,
            };
            let fence = claim_worker(&store, &id, &worker)?
                .ok_or_else(|| Error::new(ErrorCode::State, "fixture claim missing"))?;
            if matches!(
                admit_worker(&store, &id, &fence, &AtomicBool::new(false))?,
                Admission::Granted
            ) {
                admitted += 1;
            }
            let request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
            assert_eq!(request.memory_cap_bytes, Some(24_000_000_000));
            assert_eq!(
                request.memory_reservation_bytes,
                Some(if class_reservation.is_some() {
                    7_500_000_000
                } else {
                    9_000_000_000
                })
            );
        }
        assert_eq!(admitted, expected_running);
        store.transaction(|state, config| {
            assert_eq!(state.memory_used(config), 45_000_000_000);
            assert!(
                state
                    .requests
                    .iter()
                    .filter(|request| request.phase == Phase::Running)
                    .map(|request| request.memory_cap_bytes.unwrap_or(0))
                    .sum::<u64>()
                    > 49_400_000_000
            );
            Ok(())
        })?;
        let report = status(&store)?;
        assert!(
            report
                .requests
                .iter()
                .filter(|request| request.state == "queued")
                .all(|request| request.memory_free_budget_bytes == Some(4_400_000_000))
        );
    }
    Ok(())
}

/// Trace: FR-005-AC-1, FR-005-AC-3, FR-015-AC-3
#[test]
fn jobs_four_records_twelve_gb_reservation_and_thirty_two_gb_limit_and_refusals_keep_inputs()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 4, 49_400_000_000, 0)?;
    let mut policy = Config::read(&store.config_path)?;
    policy.memory_reserve_per_job_bytes = 3_000_000_000;
    policy.memory_limit_per_job_bytes = 8_000_000_000;
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let id = enqueue(
        &store,
        "host_c-fixture",
        "SWM-379",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j4".into()],
    )?;
    let worker = ProcessIdentity {
        pid: u32::MAX - 1,
        started_seconds: 7,
    };
    let fence = claim_worker(&store, &id, &worker)?
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture claim missing"))?;
    assert!(matches!(
        admit_worker(&store, &id, &fence, &AtomicBool::new(false))?,
        Admission::Granted
    ));
    let report = status(&store)?;
    assert_eq!(report.requests[0].trace.requested_jobs, Some(4));
    assert_eq!(
        report.requests[0].trace.requested_memory_bytes,
        Some(32_000_000_000)
    );
    assert_eq!(
        report.requests[0].trace.granted_memory_bytes,
        Some(32_000_000_000)
    );
    assert_eq!(
        report.requests[0].trace.granted_memory_reservation_bytes,
        Some(12_000_000_000)
    );
    policy.memory_budget_bytes = Some(11_000_000_000);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let error = enqueue(
        &store,
        "host_c-fixture",
        "SWM-379",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j8".into()],
    )
    .err()
    .ok_or_else(|| Error::new(ErrorCode::State, "fixture refusal missing"))?;
    let failure = error
        .failure
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture diagnostic missing"))?;
    assert_eq!(
        failure.diagnostic.message,
        Some(format!(
            "ix-build: IB_REFUSED_MEMORY_BUDGET request={} limit=policy.memory_budget_bytes=11000000000 measured=12000000000 (memory reservation bytes; per_job_bytes=3000000000; effective_jobs=4) killed=not-started/command",
            failure.request_id
        ))
    );
    let event = status(&store)?
        .events
        .pop()
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture event missing"))?;
    assert_eq!(event.trace.requested_jobs, Some(8));
    assert_eq!(event.trace.requested_memory_bytes, Some(64_000_000_000));
    assert_eq!(
        event.trace.requested_memory_reservation_bytes,
        Some(24_000_000_000)
    );
    assert_eq!(event.trace.granted_memory_bytes, None);
    assert_eq!(event.trace.granted_memory_reservation_bytes, None);
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn host_c_eight_point_three_gb_peak_survives_a_two_job_sixteen_gb_limit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let mut request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    let policy = Config::default();
    request.memory_cap_bytes = Some(estimate_memory_lease(
        &Config {
            memory_budget_bytes: Some(49_400_000_000),
            ..policy.clone()
        },
        "point",
        2,
    )?);
    request.memory_reservation_bytes = Some(6_000_000_000);
    request.lease_record = Some(LeaseRecord {
        memory_enforcement: MemoryEnforcement::RssWatchdog,
        ..Default::default()
    });
    let cap = request.memory_cap_bytes.unwrap_or(0);
    assert_eq!(cap, 16_000_000_000);
    crate::watchdog::observe_memory_sample(
        &mut request,
        crate::model::MemorySample {
            contributors: Vec::new(),
            bytes: 8_300_000_000,
            metric: crate::model::MemoryMetric::PssAnon,
        },
        cap,
    );
    assert_eq!(request.stop, None);
    let launch = lease_command_spec_for_enforcement(
        LauncherPlatform::Linux,
        "cargo",
        &["build".into()],
        Some(cap),
        MemoryEnforcement::SystemdScope,
        Some(ScopeProperties::Full),
    );
    assert!(
        launch
            .arguments
            .iter()
            .any(|argument| argument == "MemoryMax=16000000000")
    );
    crate::watchdog::observe_memory_sample(
        &mut request,
        crate::model::MemorySample {
            contributors: Vec::new(),
            bytes: 17_000_000_000,
            metric: crate::model::MemoryMetric::PssAnon,
        },
        cap,
    );
    assert_eq!(request.stop, Some(StopReason::MemoryCap));
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn recovery_adopts_a_legacy_workerless_queued_request() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    store.transaction(|state, _| {
        state.find_mut(&id)?.pid_namespace = None;
        Ok(())
    })?;
    assert_eq!(recover(&store)?.as_slice(), std::slice::from_ref(&id));
    store.transaction(|state, _| {
        assert_eq!(
            state.find(&id)?.pid_namespace,
            crate::process::pid_namespace()?
        );
        Ok(())
    })
}

/// Trace: FR-005-AC-8
#[test]
fn injected_boot_jitter_keeps_a_running_lease_but_real_reboot_expires_it() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let worker = ProcessIdentity {
        pid: u32::MAX - 1,
        started_seconds: 7,
    };
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.phase = Phase::Running;
        request.worker = Some(worker.clone());
        request.worker_generation = 1;
        request.started_clock_ms = Some(clock_ms()?);
        request.started_at_ms = Some(now_ms()?);
        state.boot_time = 10_000;
        state.boot_id = None;
        Ok(())
    })?;
    for boot in [10_001, 10_090] {
        let processes = Processes::test_snapshot([(
            worker.clone(),
            worker.pid,
            vec!["ix-build".into(), "worker".into(), id.0.clone()],
        )]);
        recover_with_boot(&store, || processes, None, boot)?;
        assert_eq!(
            store.transaction(|state, _| Ok(state.find(&id)?.phase))?,
            Phase::Running
        );
    }
    recover_with_boot(&store, Processes::read, None, 10_600)?;
    let finished = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    assert_eq!(finished.phase, Phase::Failed);
    assert_eq!(finished.reason.as_deref(), Some("host_rebooted"));
    assert_eq!(
        finished.trace.diagnostic.code,
        Some(ix_build::wire::Code::SupervisionLost)
    );
    Ok(())
}

/// Trace: FR-005-AC-8, FR-015-AC-3
#[test]
fn vanished_watchdog_keeps_worker_supervision_and_real_success() -> Result<()> {
    vanished_watchdog_scenario(false)
}

/// Trace: FR-005-AC-8, FR-015-AC-3. Provenance: SWM-581.
#[test]
fn vanished_watchdog_preserves_nonzero_exit_and_warning() -> Result<()> {
    vanished_watchdog_scenario(true)
}

fn vanished_watchdog_scenario(fail: bool) -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut policy = Config::read(&store.config_path)?;
    policy.termination_grace_ms = 20;
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let id = queued(&store)?;
    let mut watchdog_child = Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()?;
    let group = i32::try_from(watchdog_child.id())
        .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let mut command = Command::new("/bin/cat");
    if fail {
        // cat keeps reading stdin after reporting this missing input file.
        command.arg(root.path().join("absent-input")).arg("-");
    }
    let mut command = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(group)
        .spawn()?;
    let input = command.stdin.take();
    // The owned watchdog leader will die while a distinct command remains live.
    let watchdog = ProcessIdentity {
        pid: watchdog_child.id(),
        started_seconds: 1,
    };
    let worker = ProcessIdentity {
        pid: u32::MAX - 1,
        started_seconds: 1,
    };
    let fence = claim_worker(&store, &id, &worker)?
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture claim missing"))?;
    let request = store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.phase = Phase::Running;
        request.started_at_ms = Some(now_ms()?);
        request.started_clock_ms = Some(clock_ms()?);
        request.watchdog = Some(watchdog.clone());
        request.memory_cap_bytes = Some(1_000_000_000);
        request.lease_record = Some(LeaseRecord {
            command: Processes::read().member_identity(command.id()),
            memory_enforcement: MemoryEnforcement::RssWatchdog,
            ..Default::default()
        });
        Ok(request.clone())
    })?;
    watchdog_child.kill()?;
    let path = store.path.clone();
    let config_path = store.config_path.clone();
    // Keep the command alive until the worker has durably observed degradation.
    let release = std::thread::spawn(move || -> Result<()> {
        let observer = Store::open(&path, &config_path)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if observer.transaction(|state, _| {
                Ok(state
                    .requests
                    .iter()
                    .any(|request| request.reason.as_deref() == Some("supervision_degraded")))
            })? {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(Error::new(
                    ErrorCode::State,
                    "fixture did not observe degradation",
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(input);
        Ok(())
    });
    supervise_started_command(
        &store,
        &request,
        &fence,
        &watchdog,
        &mut watchdog_child,
        &AtomicBool::new(false),
        command,
        |_, _, _| {},
    )?;
    release
        .join()
        .map_err(|_| Error::new(ErrorCode::State, "fixture observer panicked"))??;
    let finished = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    assert_eq!(finished.exit_code, Some(i32::from(fail)));
    if fail {
        assert_eq!(finished.phase, Phase::Failed);
        assert_eq!(finished.reason.as_deref(), Some("command_exit"));
        assert_eq!(
            finished.trace.diagnostic.code,
            Some(ix_build::wire::Code::CommandExit)
        );
    } else {
        assert_eq!(finished.phase, Phase::Succeeded);
        assert_eq!(finished.reason.as_deref(), Some("supervision_degraded"));
        assert_eq!(finished.trace.diagnostic.code, None);
        assert_eq!(finished.trace.diagnostic.killed, None);
    }
    assert!(status(&store)?.requests[0].supervision_warning.is_some());
    assert!(group_absent(watchdog.pid));
    Ok(())
}

/// Trace: FR-005-AC-1, FR-015-AC-3
#[test]
fn refusal_ledger_metrics_and_requested_parallelism_use_hand_written_values() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 4, 49_400_000_000, 0)?;
    let mut policy = Config::read(&store.config_path)?;
    policy.memory_limit_per_job_bytes = 6_000_000_000;
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let id = enqueue(
        &store,
        "fixture",
        "SWM-379",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j8".into()],
    )?;
    let request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    assert_eq!(request.trace.requested_jobs, Some(8));
    assert_eq!(request.trace.requested_memory_bytes, Some(48_000_000_000));
    assert_eq!(request.memory_cap_bytes, Some(24_000_000_000));
    let refused = enqueue(&store, "fixture", "SWM-379", 5, 0, None, &["true".into()]);
    let failure = refused
        .err()
        .and_then(|error| error.failure)
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture refusal missing"))?;
    assert_eq!(failure.diagnostic.message.as_deref(), Some("ix-build: IB_REFUSED_QUEUE request=PLACEHOLDER limit=policy.maximum_units=4 measured=5 (requested units) killed=not-started/command".replace("PLACEHOLDER", &failure.request_id).as_str()));
    let report = status(&store)?;
    let refusal_event = report
        .events
        .last()
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture event missing"))?;
    assert_eq!(
        refusal_event.trace.diagnostic.message,
        failure.diagnostic.message
    );
    let mut rendered = String::new();
    crate::telemetry::render(&report.metrics.telemetry, &mut rendered);
    assert!(rendered.contains("outcome=\"refused\""));
    assert!(rendered.contains("code=\"IB_REFUSED_QUEUE\""));
    Ok(())
}

/// Provenance: SWM-374. Trace: FR-011-AC-7
#[test]
fn readonly_target_root_uses_shared_writable_targets() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = enqueue(
        &store,
        "swm-374-target-fixture",
        "SWM-374",
        1,
        0,
        None,
        &["true".into()],
    )?;
    let mut policy = Config::read(&store.config_path)?;
    let readonly = root.path().join("readonly");
    std::fs::create_dir(&readonly)?;
    std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o500))?;
    policy.target_root = Some(readonly.join("targets"));
    let mut request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    let result = target_directory(&policy, &request, true);
    std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o700))?;
    let target = result?.ok_or_else(|| Error::new(ErrorCode::State, "missing fallback target"))?;
    assert_eq!(
        target.parent(),
        Some(crate::writable::shared_root()?.join("targets").as_path())
    );
    std::fs::write(target.join("test-output"), b"hand-written")?;
    request.lease_record = Some(crate::model::LeaseRecord {
        cargo_target_dir: Some(target.clone()),
        ..Default::default()
    });
    assert_eq!(
        target_directory(&policy, &request, false)?,
        Some(target.clone())
    );
    std::fs::remove_dir_all(target)?;
    Ok(())
}

#[derive(Clone, Copy)]
struct TestClock {
    now_ms: u64,
    clock_ms: u64,
}

impl TestClock {
    fn new() -> Result<Self> {
        Ok(Self {
            now_ms: now_ms()?,
            clock_ms: clock_ms()?,
        })
    }

    fn advance(self, millis: u64) -> Self {
        Self {
            now_ms: self.now_ms.saturating_add(millis),
            clock_ms: self.clock_ms.saturating_add(millis),
        }
    }
}

fn admit_at(
    store: &Store,
    id: &RequestId,
    fence: &WorkerFence,
    clock: TestClock,
) -> Result<Admission> {
    admit_worker_at(
        store,
        id,
        fence,
        &AtomicBool::new(false),
        clock.now_ms,
        clock.clock_ms,
        |config, now| {
            let available = config
                .sample_file
                .as_ref()
                .and_then(|path| std::fs::read(path).ok())
                .and_then(|bytes| serde_json::from_slice::<HostSample>(&bytes).ok())
                .and_then(|sample| sample.memory_available_bytes)
                .unwrap_or(1_000_000_000_000);
            Some(HostSample {
                host: config.host.clone(),
                observed_at_ms: now,
                memory_available_bytes: Some(available),
                memory_available_error: None,
                disk_available_bytes: 1_000_000,
                memory_pressure: crate::memory_pressure::MemoryPressure {
                    full_avg60: Some(0.0),
                    some_avg10: Some(0.0),
                    swap_used_fraction: Some(0.0),
                    swap_io_rate: Some(0.0),
                    swap_io_window_pending: false,
                },
                load_one: 0.0,
            })
        },
    )
}

fn metrics_at_clock(store: &Store, clock: TestClock) -> Result<String> {
    metrics_at(store, clock.now_ms, clock.clock_ms)
}

fn cancel_at_clock(store: &Store, id: &RequestId, clock: TestClock) -> Result<()> {
    cancel_at(store, id, clock.now_ms, clock.clock_ms)
}

fn store(root: &Path) -> Result<Store> {
    let mut policy: Config = serde_json::from_str(include_str!("../../policy.example.json"))?;
    policy.capacity_units = 1;
    policy.disk_path = root.to_owned();
    policy.memory_available_floor_bytes = 0;
    // Scheduler tests deliberately enqueue many requests; quota tests override this.
    policy.max_queued_per_owner = Some(1000);
    policy.memory_per_unit_bytes = 1;
    policy.memory_reserve_bytes = 0;
    policy.disk_reserve_bytes = 0;
    policy.maximum_load = 1_000_000.0;
    policy.memory_admission = crate::config::MemoryAdmissionMode::LiveAvailable;
    policy.memory_budget_bytes = None;
    // Scheduling fixtures test grants independently of automatic cap defaults.
    policy.max_request_memory = Some(u64::MAX);
    policy.memory_cap_by_class.clear();
    policy.memory_reserve_per_job_by_class.clear();
    let sample_path = root.join("sample.json");
    let sample = crate::config::HostSample {
        host: policy.host.clone(),
        observed_at_ms: now_ms()?,
        memory_available_bytes: Some(1_000_000_000_000),
        memory_available_error: None,
        disk_available_bytes: 1_000_000,
        memory_pressure: crate::memory_pressure::MemoryPressure {
            full_avg60: Some(0.0),
            some_avg10: Some(0.0),
            swap_used_fraction: Some(0.0),
            swap_io_rate: Some(0.0),
            swap_io_window_pending: false,
        },
        load_one: 0.0,
    };
    std::fs::write(&sample_path, serde_json::to_vec(&sample)?)?;
    policy.sample_file = Some(sample_path);
    let path = root.join("policy.json");
    std::fs::write(&path, serde_json::to_vec(&policy)?)?;
    Store::open(&root.join("queue"), &path)
}

/// Supply the availability observation required by a blocking fixture.
fn fixture_available_memory(store: &Store, bytes: u64) -> Result<()> {
    let config = Config::read(&store.config_path)?;
    let path = config
        .sample_file
        .as_ref()
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture sample missing"))?;
    let mut sample: HostSample = serde_json::from_slice(&std::fs::read(path)?)?;
    sample.memory_available_bytes = Some(bytes);
    sample.observed_at_ms = now_ms()?;
    std::fs::write(path, serde_json::to_vec(&sample)?)?;
    Ok(())
}

fn lease_accounted_store(root: &Path, capacity: u32, budget: u64, reserve: u64) -> Result<Store> {
    let initial = store(root)?;
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&initial.config_path)?)?;
    policy.capacity_units = capacity;
    policy.maximum_units = capacity;
    policy.memory_admission = crate::config::MemoryAdmissionMode::LeaseAccounted;
    policy.memory_budget_bytes = Some(budget);
    policy.memory_reserve_bytes = reserve;
    policy.memory_limit_per_job_bytes = 2_500_000_000;
    policy.memory_reserve_per_job_bytes = 2_500_000_000;
    policy.memory_per_job_by_class.clear();
    policy.memory_cap_by_class.clear();
    policy.cargo_build_jobs = Some(capacity);
    policy.rust_test_threads = None;
    std::fs::write(&initial.config_path, serde_json::to_vec(&policy)?)?;
    Store::open(&initial.path, &initial.config_path)
}

fn queued(store: &Store) -> Result<RequestId> {
    enqueue(
        store,
        "test:team:lead",
        "TEST-1",
        1,
        0,
        None,
        &["/usr/bin/true".into()],
    )
}

/// Trace: FR-005-AC-4
#[test]
fn refused_command_cannot_finish_after_worker_fence_changes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    store.transaction(|state, config| {
        let identity = ProcessIdentity {
            pid: 41,
            started_seconds: 7,
        };
        let request = state.find_mut(&id)?;
        request.phase = Phase::Running;
        request.worker = Some(identity.clone());
        request.worker_generation = 2;
        request.started_at_ms = Some(1);
        request.started_clock_ms = Some(1);
        let stale_fence = WorkerFence {
            identity,
            generation: 1,
        };

        assert!(finish_refused_command(state, config, &id, &stale_fence).is_err());
        let request = state.find(&id)?;
        assert_eq!(request.phase, Phase::Running);
        assert_eq!(request.reason, None);
        Ok(())
    })
}

/// Trace: FR-011-AC-7
#[test]
fn direct_run_default_class_is_persisted_on_the_request() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    store.transaction(|state, _| {
        assert_eq!(state.find(&id)?.class, "periodic");
        Ok(())
    })
}

fn live_worker_process(id: &RequestId) -> Result<(Child, ProcessIdentity)> {
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg("trap '' TERM; sleep 60")
        .arg("worker")
        .arg(&id.0)
        .process_group(0)
        .spawn()?;
    for _ in 0..50 {
        let system = sysinfo::System::new_with_specifics(
            sysinfo::RefreshKind::nothing()
                .with_processes(sysinfo::ProcessRefreshKind::everything()),
        );
        if let Some(process) = system.process(sysinfo::Pid::from_u32(child.id())) {
            let identity = ProcessIdentity {
                pid: child.id(),
                started_seconds: process.start_time(),
            };
            if Processes::read().identity(&identity, id) == IdentityState::Matching {
                return Ok((child, identity));
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    stop_child_group(&mut child)?;
    Err(Error::new(
        ErrorCode::State,
        "test worker process identity was not visible",
    ))
}

fn stop_child_group(child: &mut Child) -> Result<()> {
    let group = i32::try_from(child.id())
        .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(group),
        nix::sys::signal::Signal::SIGKILL,
    );
    let _ = child.wait()?;
    Ok(())
}

/// Trace: FR-015-AC-1
#[test]
fn runtime_admission_and_completion_update_exported_metrics() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let identity = ProcessIdentity {
        pid: u32::MAX - 1,
        started_seconds: 1,
    };
    let fence = claim_worker(&store, &id, &identity)?
        .ok_or_else(|| Error::new(ErrorCode::State, "worker claim missing"))?;
    assert!(matches!(
        admit_worker(&store, &id, &fence, &AtomicBool::new(false))?,
        Admission::Granted
    ));

    let admitted = metrics(&store)?;
    assert!(admitted.contains("ix_build_units_used{host=\"your-build-host\"} 1"));
    assert!(admitted.contains("ix_build_units_capacity{host=\"your-build-host\"} 1"));
    assert!(!admitted.contains("ix_build_queue_wait_seconds"));
    assert!(
        admitted.contains("ix_build_queue_depth_by_reason{class=\"periodic\",host=\"your-build-host\",reason=\"ready\"} 0")
    );

    store.transaction(|state, config| {
        state.finish(
            &id,
            Completion {
                code: Some(0),
                ..Completion::default()
            },
            config,
            now_ms()?,
            clock_ms()?,
        )
    })?;
    let completed = metrics(&store)?;
    assert!(completed.contains(
        "ix_build_builds_total{class=\"periodic\",host=\"your-build-host\",outcome=\"ok\"} 1"
    ));
    assert!(completed.contains("ix_build_units_used{host=\"your-build-host\"} 0"));
    let state_bytes = std::fs::read_to_string(store.path.join("state.json"))?;
    assert!(!state_bytes.contains("\"metrics\""));
    Ok(())
}

/// Trace: FR-015-AC-11
#[test]
fn runtime_counts_one_blocked_interval_for_multiple_waiters_and_closes_it_on_last_leave()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let config_path = root.path().join("policy.json");
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    policy.memory_reserve_bytes = 2_000_000;
    fixture_available_memory(&store, 1_000_000)?;
    std::fs::write(&config_path, serde_json::to_vec(&policy)?)?;

    let first = queued(&store)?;
    let second = queued(&store)?;
    let first_fence = claim_worker(
        &store,
        &first,
        &ProcessIdentity {
            pid: u32::MAX - 1,
            started_seconds: 1,
        },
    )?
    .ok_or_else(|| Error::new(ErrorCode::State, "first worker claim missing"))?;
    let second_fence = claim_worker(
        &store,
        &second,
        &ProcessIdentity {
            pid: u32::MAX - 2,
            started_seconds: 1,
        },
    )?
    .ok_or_else(|| Error::new(ErrorCode::State, "second worker claim missing"))?;
    let clock = TestClock::new()?;
    assert!(matches!(
        admit_at(&store, &first, &first_fence, clock)?,
        Admission::Waiting
    ));
    assert!(matches!(
        admit_at(&store, &second, &second_fence, clock)?,
        Admission::Waiting
    ));

    let blocked = metrics_at_clock(&store, clock.advance(1_000))?;
    assert!(blocked.contains("reason=\"memory\""));
    let blocked_value = metric_value(
        &blocked,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    assert!(blocked_value > 0.0);

    cancel_at_clock(&store, &first, clock.advance(1_100))?;
    let one_waiter_left = metrics_at_clock(&store, clock.advance(1_200))?;
    let after_first_leave = metric_value(
        &one_waiter_left,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    assert!(after_first_leave >= blocked_value);
    cancel_at_clock(&store, &second, clock.advance(1_300))?;
    let closed = metrics_at_clock(&store, clock.advance(1_400))?;
    let closed_value = metric_value(
        &closed,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let later = metrics_at_clock(&store, clock.advance(1_500))?;
    let later_value = metric_value(
        &later,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    assert_eq!(closed_value, later_value);
    Ok(())
}

/// Trace: FR-015-AC-11
#[test]
fn host_blocked_accumulator_survives_late_polls_recovery_and_interrupts() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let config_path = root.path().join("policy.json");
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    policy.memory_reserve_bytes = 2_000_000;
    fixture_available_memory(&store, 1_000_000)?;
    std::fs::write(&config_path, serde_json::to_vec(&policy)?)?;
    let first = queued(&store)?;
    let second = queued(&store)?;
    let (mut first_child, first_identity) = live_worker_process(&first)?;
    let (mut second_child, second_identity) = live_worker_process(&second)?;
    let first_fence = claim_worker(&store, &first, &first_identity)?
        .ok_or_else(|| Error::new(ErrorCode::State, "worker claim missing"))?;
    let second_fence = claim_worker(&store, &second, &second_identity)?
        .ok_or_else(|| Error::new(ErrorCode::State, "second worker claim missing"))?;
    assert!(matches!(
        admit_worker(&store, &first, &first_fence, &AtomicBool::new(false))?,
        Admission::Waiting
    ));
    assert!(matches!(
        admit_worker(&store, &second, &second_fence, &AtomicBool::new(false))?,
        Admission::Waiting
    ));

    store.transaction(|state, _| {
        state.find_mut(&first)?.heartbeat_at_ms = Some(now_ms()?.saturating_sub(60_000));
        state.find_mut(&second)?.heartbeat_at_ms = Some(now_ms()?.saturating_sub(60_000));
        Ok(())
    })?;
    let before_lag = metrics(&store)?;
    let value = metric_value(
        &before_lag,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let blocker = File::options()
        .read(true)
        .write(true)
        .open(store.path.join("lock"))?;
    blocker.lock()?;
    let blocked_store = Store {
        path: store.path.clone(),
        config_path: store.config_path.clone(),
    };
    let (sender, receiver) = mpsc::channel();
    let exporter = std::thread::spawn(move || {
        let _ = sender.send(metrics(&blocked_store));
    });
    std::thread::sleep(Duration::from_millis(30));
    blocker.unlock()?;
    let after_lag = receiver
        .recv()
        .map_err(|_| Error::new(ErrorCode::State, "blocked metrics export disappeared"))??;
    exporter
        .join()
        .map_err(|_| Error::new(ErrorCode::State, "metrics exporter panicked"))?;
    let lagged_value = metric_value(
        &after_lag,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    assert!(
        lagged_value >= value,
        "counter regressed across stale heartbeat"
    );

    // Recovery of a queued worker and interrupted admission of the selected head
    // must preserve host time while another waiter remains queued.
    stop_child_group(&mut first_child)?;
    recover(&store)?;
    let after_recover = metrics(&store)?;
    let recovered_value = metric_value(
        &after_recover,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    assert!(recovered_value >= lagged_value);
    let reopened = Store::open(&store.path, &store.config_path)?;
    let after_reopen = metrics(&reopened)?;
    let reopened_value = metric_value(
        &after_reopen,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    assert!(reopened_value >= recovered_value);

    let replacement = claim_worker(
        &reopened,
        &first,
        &ProcessIdentity {
            pid: u32::MAX - 3,
            started_seconds: 1,
        },
    )?
    .ok_or_else(|| Error::new(ErrorCode::State, "recovered first worker claim missing"))?;
    assert!(matches!(
        admit_worker(&reopened, &first, &replacement, &AtomicBool::new(true))?,
        Admission::Stopped
    ));
    let after_interrupt = metrics(&reopened)?;
    let interrupted_value = metric_value(
        &after_interrupt,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    assert!(interrupted_value >= recovered_value);
    cancel(&reopened, &second)?;
    stop_child_group(&mut second_child)?;
    Ok(())
}

/// Trace: FR-015-AC-11
#[test]
fn scheduler_checkpoints_expired_last_waiter_without_counter_regression() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let config_path = root.path().join("policy.json");
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    policy.memory_reserve_bytes = 2_000_000;
    fixture_available_memory(&store, 1_000_000)?;
    std::fs::write(&config_path, serde_json::to_vec(&policy)?)?;
    let id = queued(&store)?;
    let (mut child, identity) = live_worker_process(&id)?;
    let fence = claim_worker(&store, &id, &identity)?
        .ok_or_else(|| Error::new(ErrorCode::State, "worker claim missing"))?;
    assert!(matches!(
        admit_worker(&store, &id, &fence, &AtomicBool::new(false))?,
        Admission::Waiting
    ));
    std::thread::sleep(Duration::from_millis(
        2 * crate::config::POLL_INTERVAL_MS + 50,
    ));
    stop_child_group(&mut child)?;
    store.transaction(|_, _| Ok(()))?;
    let expired = metrics(&store)?;
    let value = metric_value(
        &expired,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    assert!(
        value > 0.0,
        "expiry discarded the last valid blocked interval"
    );
    let sidecar: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.path.join("metrics.json"))?)?;
    assert!(sidecar["blocked_millis"]["memory"].as_u64().unwrap_or(0) > 0);
    assert!(sidecar["active_block"].is_null());

    let reopened = Store::open(&store.path, &store.config_path)?;
    let after_reopen = metrics(&reopened)?;
    let reopened_value = metric_value(
        &after_reopen,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    assert!(reopened_value >= value);
    cancel(&reopened, &id)?;
    Ok(())
}

/// Trace: FR-015-AC-11
#[test]
fn metrics_exposition_does_not_write_monotonic_or_utc_block_checkpoints() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let config_path = root.path().join("policy.json");
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    policy.memory_reserve_bytes = 2_000_000;
    fixture_available_memory(&store, 1_000_000)?;
    std::fs::write(&config_path, serde_json::to_vec(&policy)?)?;
    let id = queued(&store)?;
    let fence = claim_worker(
        &store,
        &id,
        &ProcessIdentity {
            pid: u32::MAX - 7,
            started_seconds: 1,
        },
    )?
    .ok_or_else(|| Error::new(ErrorCode::State, "worker claim missing"))?;
    let clock = TestClock::new()?;
    assert!(matches!(
        admit_at(&store, &id, &fence, clock)?,
        Admission::Waiting
    ));

    let first = metrics_at_clock(&store, clock)?;
    let first_value = metric_value(
        &first,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let checkpoint_before: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.path.join("metrics.json"))?)?;
    let clock_before = checkpoint_before["active_block"][1]
        .as_u64()
        .ok_or_else(|| Error::new(ErrorCode::State, "monotonic start missing"))?;
    let utc_before = checkpoint_before["active_started_at_ms"]
        .as_u64()
        .ok_or_else(|| Error::new(ErrorCode::State, "UTC start missing"))?;

    let second = metrics_at_clock(&store, clock.advance(100))?;
    let second_value = metric_value(
        &second,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let checkpoint_after: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.path.join("metrics.json"))?)?;
    assert!(second_value >= first_value);
    assert_eq!(checkpoint_after, checkpoint_before);
    assert_eq!(
        checkpoint_after["active_block"][1].as_u64(),
        Some(clock_before)
    );
    assert_eq!(
        checkpoint_after["active_started_at_ms"].as_u64(),
        Some(utc_before)
    );
    Ok(())
}

/// Trace: FR-015-AC-11
#[test]
fn host_interval_reselects_the_next_queued_reason_after_head_cancellation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let config_path = root.path().join("policy.json");
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    policy.maximum_units = 2;
    policy.memory_per_unit_bytes = 100;
    policy.memory_reserve_bytes = 0;
    policy.disk_reserve_bytes = 2_000_000;
    let sample_path = policy
        .sample_file
        .clone()
        .ok_or_else(|| Error::new(ErrorCode::Configuration, "sample path missing"))?;
    let mut sample: crate::config::HostSample =
        serde_json::from_slice(&std::fs::read(&sample_path)?)?;
    sample.memory_available_bytes = Some(150);
    sample.disk_available_bytes = 1_000_000;
    std::fs::write(&sample_path, serde_json::to_vec(&sample)?)?;
    std::fs::write(&config_path, serde_json::to_vec(&policy)?)?;

    let first = enqueue(
        &store,
        "test:team:lead",
        "TEST-LARGE",
        2,
        0,
        None,
        &["/usr/bin/true".into()],
    )?;
    let second = enqueue(
        &store,
        "test:team:lead",
        "TEST-SMALL",
        1,
        0,
        None,
        &["/usr/bin/true".into()],
    )?;
    for (id, pid) in [(&first, u32::MAX - 5), (&second, u32::MAX - 6)] {
        let fence = claim_worker(
            &store,
            id,
            &ProcessIdentity {
                pid,
                started_seconds: 1,
            },
        )?
        .ok_or_else(|| Error::new(ErrorCode::State, "worker claim missing"))?;
        assert!(matches!(
            admit_worker(&store, id, &fence, &AtomicBool::new(false))?,
            Admission::Waiting
        ));
    }
    let before = metrics(&store)?;
    cancel(&store, &first)?;
    let after = metrics(&store)?;
    let memory_before = metric_value(
        &before,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let memory_after = metric_value(
        &after,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let disk_after = metric_value(
        &after,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"target_disk\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "target disk series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    assert!(memory_after >= memory_before);
    assert!(
        disk_after > 0.0,
        "next queued request's reason was not selected"
    );
    std::thread::sleep(Duration::from_millis(20));
    let later = metrics(&store)?;
    let memory_later = metric_value(
        &later,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let disk_later = metric_value(
        &later,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"target_disk\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "target disk series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    assert_eq!(memory_later, memory_after);
    assert!(disk_later >= disk_after);
    cancel(&store, &second)?;
    Ok(())
}

/// Trace: FR-015-AC-11
#[test]
fn hold_expiry_of_running_request_does_not_reset_queued_host_interval() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let config_path = root.path().join("policy.json");
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    policy.memory_reserve_bytes = 2_000_000;
    std::fs::write(&config_path, serde_json::to_vec(&policy)?)?;
    let running = queued(&store)?;
    let queued_id = queued(&store)?;
    store.transaction(|state, config| {
        let request = state.find_mut(&running)?;
        request.phase = Phase::Running;
        request.started_clock_ms = Some(clock_ms()?.saturating_sub(config.hold_ms));
        request.started_at_ms = Some(now_ms()?);
        request.worker = Some(ProcessIdentity {
            pid: u32::MAX - 4,
            started_seconds: 1,
        });
        request.worker_generation = 1;
        request.stop = Some(crate::model::StopReason::TimedOut);
        state
            .metrics
            .observe_block(Some("memory_reserve"), now_ms()?, clock_ms()?)
    })?;
    let before = metrics(&store)?;
    let before_value = metric_value(
        &before,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    store.transaction(|state, config| {
        state.finish(
            &running,
            Completion::default(),
            config,
            now_ms()?,
            clock_ms()?,
        )
    })?;
    let after = metrics(&store)?;
    let after_value = metric_value(
        &after,
        "ix_build_admission_blocked_seconds_total{host=\"your-build-host\",reason=\"memory\"} ",
    )
    .ok_or_else(|| Error::new(ErrorCode::State, "memory blocked series missing"))?
    .parse::<f64>()
    .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    assert!(after_value >= before_value);
    assert_eq!(state_phase(&store, &queued_id)?, Phase::Queued);
    cancel(&store, &queued_id)?;
    Ok(())
}

fn state_phase(store: &Store, id: &RequestId) -> Result<Phase> {
    store.transaction(|state, _| Ok(state.find(id)?.phase))
}

fn metric_value<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.lines().find_map(|line| line.strip_prefix(prefix))
}

/// Trace: FR-015-AC-1
#[test]
fn metrics_open_refuses_a_missing_state_path_without_creating_it() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = root.path().join("policy.json");
    let policy = Config {
        host: "host".to_owned(),
        disk_path: root.path().to_owned(),
        memory_admission: crate::config::MemoryAdmissionMode::LiveAvailable,
        memory_per_unit_bytes: 1,
        ..Config::default()
    };
    std::fs::write(&config, serde_json::to_vec(&policy)?)?;
    let missing = root.path().join("not-created");
    assert!(Store::open_existing(&missing, &config).is_err());
    assert!(!missing.exists());
    Ok(())
}

#[test]
fn lease_environment_uses_policy_values_and_scales_jobs_by_active_units() -> Result<()> {
    let mut policy: Config = serde_json::from_str(include_str!("../../policy.example.json"))?;
    policy.cargo_build_jobs = Some(8);
    policy.rust_test_threads = Some(3);
    policy.cargo_incremental = Some(false);

    let mut command = Command::new("/usr/bin/env");
    command
        .env_remove("CARGO_BUILD_JOBS")
        .env_remove("RUST_TEST_THREADS")
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("IX_BUILD_LEASE")
        .env_remove("LOCKED_BUILD_LEASE");
    let mut arguments = Vec::new();
    let prepared = prepare_build_environment(&policy, &mut arguments, None, None, 2);
    if let Some(value) = prepared.cargo_build_jobs_env {
        command.env("CARGO_BUILD_JOBS", value);
    }
    if let Some(value) = prepared.rust_test_threads_env {
        command.env("RUST_TEST_THREADS", value);
    }
    apply_incremental_environment(&mut command, &policy, None);
    let output = command.output()?;
    assert!(output.status.success());
    let environment = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut actual: Vec<_> = environment
        .lines()
        .filter(|line| {
            line.starts_with("CARGO_BUILD_JOBS=")
                || line.starts_with("RUST_TEST_THREADS=")
                || line.starts_with("CARGO_INCREMENTAL=")
                || line.starts_with("IX_BUILD_LEASE=")
        })
        .collect();
    actual.sort_unstable();
    assert_eq!(
        actual,
        [
            "CARGO_BUILD_JOBS=4",
            "CARGO_INCREMENTAL=0",
            "IX_BUILD_LEASE=1",
            "RUST_TEST_THREADS=3"
        ]
    );
    assert_eq!(prepared.record.cargo_build_jobs, Some(4));
    assert_eq!(prepared.record.rust_test_threads, Some(3));
    Ok(())
}

#[test]
fn direct_test_binary_thread_limit_is_clamped_without_separator() {
    let mut arguments = vec!["--test-threads=20".to_owned()];
    let limited = clamp_test_threads(&mut arguments, Some(4));
    assert!(limited.is_some_and(|limit| limit.clamped));
    assert_eq!(arguments, ["--test-threads=4"]);
}

#[test]
fn caller_environment_overrides_incremental_and_policy_target_values() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    let mut policy: Config = serde_json::from_str(include_str!("../../policy.example.json"))?;
    policy.cargo_incremental = None;
    policy.disk_path = root.path().to_owned();
    let policy_target_root = root.path().join("policy-targets");
    policy.target_root = Some(policy_target_root.clone());
    let mut request = request;
    request.caller_cargo_incremental = Some("1".to_owned());
    let caller_target = root.path().join("caller-target");
    request.caller_cargo_target_dir = Some(caller_target.to_string_lossy().into_owned());
    let mut command = Command::new("/usr/bin/env");
    command
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CARGO_TARGET_DIR");
    let (incremental, incremental_overwrote) = apply_incremental_environment(
        &mut command,
        &policy,
        request.caller_cargo_incremental.as_deref(),
    );
    let (target, target_overwrote) = apply_target_environment(&mut command, &policy, &request)?;
    let output = command.output()?;
    assert!(output.status.success());
    let environment = String::from_utf8_lossy(&output.stdout);
    assert!(
        environment
            .lines()
            .any(|line| line == "CARGO_INCREMENTAL=1")
    );
    assert!(
        environment
            .lines()
            .any(|line| line == format!("CARGO_TARGET_DIR={}", caller_target.display()))
    );
    assert_eq!(incremental.as_deref(), Some("1"));
    assert!(!incremental_overwrote);
    assert_eq!(target.as_deref(), Some(caller_target.as_path()));
    assert!(!target_overwrote);
    assert!(!policy_target_root.exists());
    let expected_tmp = request_tmp_directory(&policy, &request)?.canonicalize()?;
    assert!(
        environment
            .lines()
            .any(|line| line == format!("TMPDIR={}", expected_tmp.display()))
    );

    let mut policy_override = policy;
    policy_override.cargo_incremental = Some(false);
    let mut command = Command::new("/usr/bin/true");
    let (effective, overwritten) =
        apply_incremental_environment(&mut command, &policy_override, Some("1"));
    assert_eq!(effective.as_deref(), Some("0"));
    assert!(overwritten);
    Ok(())
}

/// Provenance: SWM-412. Trace: FR-011-AC-7
#[test]
fn relative_caller_target_gets_an_absolute_temporary_directory_on_its_disk() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let (state, policy) = store.snapshot()?;
    let mut request = state.find(&id)?.clone();
    request.cwd = root.path().to_owned();
    request.caller_cargo_target_dir = Some("relative-target".into());
    let mut command = Command::new("/usr/bin/env");
    command
        .current_dir(root.path())
        .env("TMPDIR", "/slow-root-tmp");
    let (target, _) = apply_target_environment(&mut command, &policy, &request)?;
    assert_eq!(target.as_deref(), Some(Path::new("relative-target")));
    let expected = request_tmp_directory(&policy, &request)?.canonicalize()?;
    let output = command.output()?;
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == format!("TMPDIR={}", expected.display()))
    );
    assert!(expected.is_dir());
    Ok(())
}

/// Provenance: SWM-412. Trace: FR-011-AC-7
#[test]
fn temporary_directory_symlink_cannot_redirect_io_to_a_slow_disk() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let (state, mut policy) = store.snapshot()?;
    policy.tmpdir = Some(root.path().join("unsafe-tmp"));
    let request = state.find(&id)?;
    let tmp = request_tmp_directory(&policy, request)?;
    std::fs::create_dir_all(
        tmp.parent()
            .ok_or_else(|| Error::new(ErrorCode::State, "tmp parent"))?,
    )?;
    let slow = root.path().join("slow");
    std::fs::create_dir(&slow)?;
    std::os::unix::fs::symlink(&slow, &tmp)?;
    let mut command = Command::new("/usr/bin/true");
    assert!(apply_request_tmp_environment(&mut command, &policy, request).is_err());
    assert!(!command.get_envs().any(|(key, _)| key == "TMPDIR"));

    Ok(())
}

#[test]
fn explicit_cargo_limits_win_under_pressure_and_are_recorded() -> Result<()> {
    let mut policy: Config = serde_json::from_str(include_str!("../../policy.example.json"))?;
    policy.cargo_build_jobs = Some(16);
    policy.rust_test_threads = Some(8);
    let mut arguments = [
        "test".to_owned(),
        "-j".to_owned(),
        "4".to_owned(),
        "--".to_owned(),
        "--test-threads=4".to_owned(),
    ];

    let prepared = prepare_build_environment(&policy, &mut arguments, Some("1"), Some("1"), 16);

    assert_eq!(arguments, ["test", "-j", "4", "--", "--test-threads=4"]);
    assert_eq!(prepared.cargo_build_jobs_env.as_deref(), Some("4"));
    assert_eq!(prepared.rust_test_threads_env.as_deref(), Some("4"));
    assert_eq!(prepared.record.cargo_build_jobs, Some(4));
    assert!(!prepared.record.cargo_build_jobs_clamped);
    assert_eq!(prepared.record.rust_test_threads, Some(4));
    assert!(!prepared.record.rust_test_threads_clamped);
    Ok(())
}

#[test]
fn explicit_cargo_env_values_are_clamped_to_policy_maximum() -> Result<()> {
    let mut policy: Config = serde_json::from_str(include_str!("../../policy.example.json"))?;
    policy.cargo_build_jobs = Some(8);
    policy.rust_test_threads = Some(4);
    let mut arguments = Vec::new();

    let prepared = prepare_build_environment(&policy, &mut arguments, Some("12"), Some("9"), 8);

    assert_eq!(prepared.cargo_build_jobs_env.as_deref(), Some("8"));
    assert_eq!(prepared.rust_test_threads_env.as_deref(), Some("4"));
    assert_eq!(prepared.record.cargo_build_jobs, Some(8));
    assert!(prepared.record.cargo_build_jobs_clamped);
    assert_eq!(prepared.record.rust_test_threads, Some(4));
    assert!(prepared.record.rust_test_threads_clamped);
    Ok(())
}

#[test]
fn invalid_cargo_job_limits_are_rejected_in_arguments_and_environment() {
    for arguments in [
        vec![
            "cargo".to_owned(),
            "test".to_owned(),
            "-j".to_owned(),
            "-1".to_owned(),
        ],
        vec![
            "cargo".to_owned(),
            "test".to_owned(),
            "--jobs=-1".to_owned(),
        ],
        vec![
            "cargo".to_owned(),
            "test".to_owned(),
            "-j".to_owned(),
            "default".to_owned(),
        ],
        vec!["cargo".to_owned(), "test".to_owned(), "-j".to_owned()],
    ] {
        assert!(validate_parallelism_input(&arguments, None, None).is_err());
    }
    assert!(
        validate_parallelism_input(&["cargo".into(), "test".into()], Some("-1"), None).is_err()
    );
    assert!(
        validate_parallelism_input(&["cargo".into(), "test".into()], Some("default"), None)
            .is_err()
    );
    assert!(validate_parallelism_input(&["cargo".into(), "test".into()], Some("8"), None).is_ok());
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn memory_charge_uses_cargo_jobs_and_non_cargo_environment_is_capped_by_units() -> Result<()> {
    let mut policy: Config = serde_json::from_str(include_str!("../../policy.example.json"))?;
    policy.memory_admission = crate::config::MemoryAdmissionMode::LeaseAccounted;
    policy.memory_budget_bytes = Some(100_000_000_000);
    policy.cargo_build_jobs = Some(16);
    policy.rust_test_threads = Some(16);
    policy.memory_limit_per_job_bytes = 2_500_000_000;
    policy.memory_reserve_per_job_bytes = 2_500_000_000;

    let cargo_command = [
        "cargo".into(),
        "test".into(),
        "-j4".into(),
        "--".into(),
        "--test-threads=8".into(),
    ];
    validate_parallelism_input(&cargo_command, None, None)?;
    let (jobs, threads, parallelism) =
        resolve_build_parallelism(&policy, &cargo_command, None, None, 1, 1);
    assert_eq!(jobs, Some(4));
    assert_eq!(threads, Some(8));
    assert_eq!(parallelism, 4);
    assert_eq!(
        estimate_memory_lease(&policy, "periodic", parallelism)?,
        10_000_000_000
    );

    let make_command = ["make".into(), "-j8".into()];
    let (jobs, threads, parallelism) =
        resolve_build_parallelism(&policy, &make_command, Some("16"), Some("12"), 1, 1);
    assert_eq!(jobs, None);
    assert_eq!(threads, Some(1));
    assert_eq!(parallelism, 1);
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let mut request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    request.command = make_command.to_vec();
    request.caller_cargo_build_jobs = Some("16".to_owned());
    request.caller_rust_test_threads = Some("12".to_owned());
    request.memory_parallelism = Some(parallelism);
    request.memory_rust_test_threads = threads;
    request.memory_cargo_jobs = jobs;
    let mut arguments = request.command[1..].to_vec();
    let environment = prepare_request_environment(&policy, &request, &mut arguments, 1);
    assert_eq!(environment.cargo_build_jobs_env.as_deref(), Some("1"));
    assert_eq!(environment.rust_test_threads_env.as_deref(), Some("1"));
    Ok(())
}

#[test]
fn named_priority_uses_policy_mapping_and_rejects_unconfigured_classes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&store.config_path)?)?;
    policy.priority_classes.insert("must-fix".to_owned(), 2);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;

    assert_eq!(priority_for_class(&store, "must-fix")?, 2);
    assert!(priority_for_class(&store, "missing").is_err());
    Ok(())
}

#[test]
fn new_requests_use_per_class_memory_cap_overrides_and_default_cap() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&store.config_path)?)?;
    policy.memory_limit_per_job_bytes = 512;
    policy.memory_reserve_per_job_bytes = 512;
    policy.memory_admission = crate::config::MemoryAdmissionMode::LeaseAccounted;
    policy.memory_budget_bytes = Some(2_000);
    policy
        .memory_per_job_by_class
        .insert("must-fix".to_owned(), 768);
    policy.priority_classes.insert("must-fix".to_owned(), 2);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;

    let class_id = enqueue(
        &store,
        "test:team:lead",
        "TEST-MEMORY-CLASS",
        1,
        2,
        Some("must-fix"),
        &["/usr/bin/true".into()],
    )?;
    let default_id = enqueue(
        &store,
        "test:team:lead",
        "TEST-MEMORY-DEFAULT",
        1,
        2,
        None,
        &["/usr/bin/true".into()],
    )?;
    store.transaction(|state, _| {
        assert_eq!(state.find(&class_id)?.memory_cap_bytes, Some(768));
        assert_eq!(state.find(&default_id)?.memory_cap_bytes, Some(512));
        assert_eq!(state.find(&default_id)?.class, "periodic");
        Ok(())
    })?;
    Ok(())
}

/// Trace: FR-015-AC-8
#[test]
fn lease_accounting_charges_effective_jobs_and_rejects_a_lease_larger_than_budget() -> Result<()> {
    const GIB: u64 = 1_000_000_000;
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 33, 54 * GIB, 8 * GIB)?;
    let one_job = enqueue(
        &store,
        "test:team:lead",
        "TEST-MEMORY-ONE",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j1".into()],
    )?;
    let eight_jobs = enqueue(
        &store,
        "test:team:lead",
        "TEST-MEMORY-EIGHT",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j8".into()],
    )?;
    let eight_job_lease = store.transaction(|state, _| {
        assert_eq!(state.find(&one_job)?.memory_cap_bytes, Some(2_500_000_000));
        assert_eq!(
            state.find(&eight_jobs)?.memory_cap_bytes,
            Some(20_000_000_000)
        );
        Ok(state.find(&eight_jobs)?.memory_cap_bytes)
    })?;
    let launch = lease_command_spec_for_enforcement(
        LauncherPlatform::Linux,
        "cargo",
        &[],
        eight_job_lease,
        MemoryEnforcement::SystemdScope,
        Some(ScopeProperties::Full),
    );
    assert!(
        launch
            .arguments
            .iter()
            .any(|argument| argument == "MemoryMax=20000000000")
    );
    let too_large = enqueue(
        &store,
        "test:team:lead",
        "TEST-MEMORY-TOO-LARGE",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j30".into()],
    );
    assert!(too_large.is_err_and(|error| error.to_string().contains("exceeds memory budget")));
    Ok(())
}

/// Trace: FR-015-AC-8
#[test]
fn start_environment_uses_the_exact_job_count_reserved_by_its_memory_cap() -> Result<()> {
    const GIB: u64 = 1_000_000_000;
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 16, 54 * GIB, 8 * GIB)?;
    let high_parallelism = enqueue(
        &store,
        "test:team:lead",
        "TEST-MEMORY-JOBS-HIGH",
        1,
        0,
        None,
        &["cargo".into(), "build".into()],
    )?;
    store.transaction(|state, _| {
        assert_eq!(state.find(&high_parallelism)?.memory_cargo_jobs, Some(16));
        assert_eq!(
            state.find(&high_parallelism)?.memory_cap_bytes,
            Some(40 * GIB)
        );
        Ok(())
    })?;

    for index in 0..7_u32 {
        let id = enqueue(
            &store,
            "test:team:lead",
            &format!("TEST-MEMORY-PRESSURE-{index}"),
            1,
            0,
            None,
            &["/usr/bin/true".into()],
        )?;
        let _fence = claim_worker(
            &store,
            &id,
            &ProcessIdentity {
                pid: u32::MAX - index,
                started_seconds: 1,
            },
        )?
        .ok_or_else(|| Error::new(ErrorCode::State, "worker claim missing"))?;
        store.transaction(|state, _| {
            let request = state.find_mut(&id)?;
            request.phase = Phase::Running;
            request.started_at_ms = Some(now_ms()?);
            request.started_clock_ms = Some(clock_ms()?);
            Ok(())
        })?;
    }
    let low_parallelism = enqueue(
        &store,
        "test:team:lead",
        "TEST-MEMORY-JOBS-LOW",
        1,
        0,
        None,
        &["cargo".into(), "build".into()],
    )?;
    let low_request = store.transaction(|state, _| {
        let request = state.find(&low_parallelism)?.clone();
        assert_eq!(request.memory_cargo_jobs, Some(2));
        assert_eq!(request.memory_cap_bytes, Some(5 * GIB));
        Ok(request)
    })?;
    let mut start_policy: Config = serde_json::from_slice(&std::fs::read(&store.config_path)?)?;
    start_policy.cargo_build_jobs = Some(16);
    let mut high_arguments = vec!["build".to_owned()];
    let high_environment = prepare_request_environment(
        &start_policy,
        &store.transaction(|state, _| Ok(state.find(&high_parallelism)?.clone()))?,
        &mut high_arguments,
        16,
    );
    let mut low_arguments = vec!["build".to_owned()];
    let low_environment =
        prepare_request_environment(&start_policy, &low_request, &mut low_arguments, 1);
    assert_eq!(high_environment.record.cargo_build_jobs, Some(16));
    assert_eq!(low_environment.record.cargo_build_jobs, Some(2));
    assert_eq!(
        u64::from(high_environment.record.cargo_build_jobs.unwrap_or_default()) * 2_500_000_000,
        40 * GIB
    );
    assert_eq!(
        u64::from(low_environment.record.cargo_build_jobs.unwrap_or_default()) * 2_500_000_000,
        5 * GIB
    );
    Ok(())
}

/// Trace: FR-015-AC-8
#[test]
fn memory_budget_admits_exactly_twenty_one_one_job_leases_concurrently() -> Result<()> {
    use std::sync::{Arc, Barrier};

    const GIB: u64 = 1_000_000_000;
    let root = tempfile::tempdir()?;
    let initial = lease_accounted_store(root.path(), 33, 54 * GIB, 8 * GIB)?;
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&initial.config_path)?)?;
    policy.sample_file = None;
    std::fs::write(&initial.config_path, serde_json::to_vec(&policy)?)?;
    let store = Store::open(&initial.path, &initial.config_path)?;
    let mut claims = Vec::new();
    for sequence in 0..33_u32 {
        let id = enqueue(
            &store,
            "test:team:lead",
            &format!("TEST-MEMORY-{sequence}"),
            1,
            0,
            None,
            &["cargo".into(), "build".into(), "-j1".into()],
        )?;
        let identity = ProcessIdentity {
            pid: u32::MAX - sequence,
            started_seconds: 1,
        };
        let fence = claim_worker(&store, &id, &identity)?
            .ok_or_else(|| Error::new(ErrorCode::State, "worker claim missing"))?;
        claims.push((id, fence));
    }

    let claims = Arc::new(claims);
    let barrier = Arc::new(Barrier::new(claims.len()));
    let mut threads = Vec::new();
    for index in 0..claims.len() {
        let barrier = barrier.clone();
        let claims = claims.clone();
        let path = store.path.clone();
        let config_path = store.config_path.clone();
        threads.push(std::thread::spawn(move || -> Result<()> {
            let store = Store::open(&path, &config_path)?;
            barrier.wait();
            let (id, fence) = &claims[index];
            let _ = admit_worker(&store, id, fence, &AtomicBool::new(false))?;
            Ok(())
        }));
    }
    for thread in threads {
        thread
            .join()
            .map_err(|_| Error::new(ErrorCode::State, "concurrent admission thread panicked"))??;
    }
    for (id, fence) in claims.iter() {
        let _ = admit_worker(&store, id, fence, &AtomicBool::new(false))?;
    }
    store.transaction(|state, config| {
        let now = now_ms()?;
        let clock = clock_ms()?;
        let sample = config.sample(now).ok();
        let queued_head = state
            .requests
            .iter()
            .find(|request| request.phase == Phase::Queued);
        let head_reason = queued_head
            .map(|request| state.admission_reason(&request.id, config, sample.as_ref(), now, clock))
            .transpose()?;
        let running = state
            .requests
            .iter()
            .filter(|request| request.phase == Phase::Running)
            .count();
        let sum = state
            .requests
            .iter()
            .filter(|request| request.phase == Phase::Running)
            .map(|request| request.memory_cap_bytes.unwrap_or(0))
            .sum::<u64>();
        assert_eq!(
            running,
            21,
            "running={running}, sum={sum}, budget={:?}, capacity={}, used={}, head_reason={head_reason:?}, queued_caps={:?}",
            config.memory_budget_bytes,
            config.capacity_units,
            state.used(),
            state
                .requests
                .iter()
                .filter(|request| request.phase == Phase::Queued)
                .map(|request| request.memory_cap_bytes)
                .collect::<Vec<_>>()
        );
        assert_eq!(sum, 52_500_000_000);
        assert!(sum <= 54 * GIB);
        Ok(())
    })?;
    Ok(())
}

/// Trace: FR-015-AC-8
#[test]
fn memory_budget_survives_reopen_and_releases_on_completion_and_cancel() -> Result<()> {
    const GIB: u64 = 1_000_000_000;
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 3, 5 * GIB, 0)?;
    let mut requests = Vec::new();
    let mut fences = Vec::new();
    for sequence in 0..4_u32 {
        let id = enqueue(
            &store,
            "test:team:lead",
            &format!("TEST-MEMORY-RELEASE-{sequence}"),
            1,
            0,
            None,
            &["cargo".into(), "build".into(), "-j1".into()],
        )?;
        let fence = claim_worker(
            &store,
            &id,
            &ProcessIdentity {
                pid: u32::MAX - sequence,
                started_seconds: 1,
            },
        )?
        .ok_or_else(|| Error::new(ErrorCode::State, "worker claim missing"))?;
        requests.push(id);
        fences.push(fence);
    }
    let clock = TestClock::new()?;
    assert!(matches!(
        admit_at(&store, &requests[0], &fences[0], clock)?,
        Admission::Granted
    ));
    assert!(matches!(
        admit_at(&store, &requests[1], &fences[1], clock)?,
        Admission::Granted
    ));
    assert!(matches!(
        admit_at(&store, &requests[2], &fences[2], clock)?,
        Admission::Waiting
    ));

    let reopened = Store::open(&store.path, &store.config_path)?;
    assert!(matches!(
        admit_at(&reopened, &requests[2], &fences[2], clock)?,
        Admission::Waiting
    ));
    reopened.transaction_with_clock(
        || Ok((clock.now_ms, clock.clock_ms)),
        |state, config, _, _| {
            state.find_mut(&requests[0])?.stop = Some(StopReason::Cancelled);
            state.finish(
                &requests[0],
                Completion::default(),
                config,
                clock.now_ms,
                clock.clock_ms,
            )
        },
    )?;
    assert!(matches!(
        admit_at(&reopened, &requests[2], &fences[2], clock)?,
        Admission::Granted
    ));
    assert!(matches!(
        admit_at(&reopened, &requests[3], &fences[3], clock)?,
        Admission::Waiting
    ));
    reopened.transaction_with_clock(
        || Ok((clock.now_ms, clock.clock_ms)),
        |state, config, _, _| {
            state.finish(
                &requests[1],
                Completion {
                    code: Some(0),
                    ..Completion::default()
                },
                config,
                clock.now_ms,
                clock.clock_ms,
            )
        },
    )?;
    assert!(matches!(
        admit_at(&reopened, &requests[3], &fences[3], clock)?,
        Admission::Granted
    ));
    Ok(())
}

#[test]
fn lease_launcher_builds_systemd_argv_without_spawning_a_cgroup() {
    let spec = lease_command_spec(
        LauncherPlatform::Linux,
        "/usr/bin/cargo",
        &["test".to_owned(), "-p".to_owned(), "ix-build".to_owned()],
        Some(4_294_967_296),
        Some(ScopeProperties::Full),
    );
    let actual: Vec<_> = spec
        .arguments
        .into_iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    assert_eq!(spec.program, "systemd-run");
    assert_eq!(
        actual,
        [
            "--user",
            "--scope",
            "--quiet",
            "-p",
            "MemoryMax=4294967296",
            "-p",
            "MemorySwapMax=0",
            "-p",
            "OOMPolicy=stop",
            "--",
            "/usr/bin/cargo",
            "test",
            "-p",
            "ix-build"
        ]
    );
}

#[test]
fn non_linux_lease_launcher_uses_direct_command_for_watchdog_fallback() {
    let spec = lease_command_spec(
        LauncherPlatform::Other,
        "/usr/bin/cargo",
        &["check".to_owned()],
        Some(1_024),
        None,
    );
    assert_eq!(spec.program, "/usr/bin/cargo");
    assert_eq!(spec.arguments, ["check"]);
}

#[test]
fn failed_systemd_launcher_obeys_missing_cgroup_policy_and_records_choice() -> Result<()> {
    let refused = select_memory_enforcement(
        LauncherPlatform::Linux,
        Some(4_096),
        crate::config::OnMissingCgroup::Refuse,
        |_| false,
    );
    assert_eq!(refused, MemoryEnforcement::Refused);

    let (fallback, fallback_spec) = select_lease_launch(
        LauncherPlatform::Linux,
        "/usr/bin/true",
        &[],
        Some(4_096),
        crate::config::OnMissingCgroup::RssWatchdog,
        |_| None,
    );
    assert_eq!(fallback, MemoryEnforcement::RssWatchdog);
    assert_eq!(fallback_spec.program, "/usr/bin/true");
    assert!(
        Command::new(fallback_spec.program)
            .args(fallback_spec.arguments)
            .status()?
            .success()
    );
    let recorded = LeaseRecord {
        memory_enforcement: fallback,
        ..LeaseRecord::default()
    };
    assert_eq!(
        serde_json::to_value(recorded)?["memory_enforcement"],
        "rss_watchdog"
    );
    assert_eq!(cgroup_cap_kill_reason(Some(fallback), false), None);
    assert_eq!(
        cgroup_cap_kill_reason(Some(MemoryEnforcement::SystemdScope), true),
        Some("rss_cap")
    );
    assert_eq!(
        cgroup_cap_kill_reason(Some(MemoryEnforcement::SystemdScope), false),
        None
    );

    let scoped = select_memory_enforcement(
        LauncherPlatform::Linux,
        Some(4_096),
        crate::config::OnMissingCgroup::Refuse,
        |_| true,
    );
    assert_eq!(scoped, MemoryEnforcement::SystemdScope);
    Ok(())
}

#[test]
fn systemd_scope_probe_requires_delegated_memory_controller() -> Result<()> {
    let root = tempfile::tempdir()?;
    let parent = root.path().join("user.slice");
    let child = parent.join("session.scope");
    std::fs::create_dir_all(&child)?;
    std::fs::write(parent.join("cgroup.subtree_control"), "cpu memory\n")?;
    std::fs::write(child.join("memory.max"), "max\n")?;
    assert!(memory_controller_delegated_at(
        root.path(),
        "user.slice/session.scope"
    ));

    std::fs::write(parent.join("cgroup.subtree_control"), "cpu\n")?;
    assert!(!memory_controller_delegated_at(
        root.path(),
        "user.slice/session.scope"
    ));
    std::fs::write(parent.join("cgroup.subtree_control"), "memory\n")?;
    std::fs::remove_file(child.join("memory.max"))?;
    assert!(!memory_controller_delegated_at(
        root.path(),
        "user.slice/session.scope"
    ));
    assert!(!memory_controller_delegated_at(root.path(), "../escape"));
    Ok(())
}

fn supervise_scope_exit(
    events_at_completion: &str,
    expected_reason: &str,
    expected_stop: Option<StopReason>,
    scope_collected: bool,
) -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let stale_request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    let mut command = Command::new("/bin/sleep")
        .arg("10")
        .process_group(0)
        .spawn()?;
    let command_pid = command.id();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(
            i32::try_from(command_pid)
                .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?,
        ),
        nix::sys::signal::Signal::SIGTERM,
    )
    .map_err(|error| Error::new(ErrorCode::Io, error.to_string()))?;
    assert_eq!(command.wait()?.signal(), Some(15));
    let mut watchdog_child = Command::new("/usr/bin/true").process_group(0).spawn()?;
    let watchdog = ProcessIdentity {
        pid: watchdog_child.id(),
        started_seconds: 1,
    };
    let worker = ProcessIdentity {
        pid: u32::MAX - 1,
        started_seconds: 1,
    };
    let fence = claim_worker(&store, &id, &worker)?
        .ok_or_else(|| Error::new(ErrorCode::State, "worker claim missing"))?;
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.phase = Phase::Running;
        request.started_at_ms = Some(now_ms()?);
        request.started_clock_ms = Some(clock_ms()?);
        request.watchdog = Some(watchdog.clone());
        request.memory_cap_bytes = Some(1_000_000);
        request.measured_memory_bytes = Some(123_456);
        request.lease_record = Some(LeaseRecord {
            memory_enforcement: MemoryEnforcement::SystemdScope,
            memory_scope: Some("owned.scope".into()),
            ..LeaseRecord::default()
        });
        Ok(())
    })?;
    assert!(stale_request.lease_record.is_none());
    let events = root.path().join("owned.scope/memory.events");
    std::fs::create_dir(
        events
            .parent()
            .ok_or_else(|| Error::new(ErrorCode::State, "events parent missing"))?,
    )?;
    std::fs::write(&events, "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\n")?;
    let mut observations = 0;
    supervise_started_command(
        &store,
        &stale_request,
        &fence,
        &watchdog,
        &mut watchdog_child,
        &AtomicBool::new(false),
        command,
        |evidence, _processes, _group| {
            observations += 1;
            if observations == 1 {
                evidence.observe_file(&events);
            } else {
                // The scope counter changes only at completion; production's
                // final read must find it even without another process sample.
                assert!(std::fs::write(&events, events_at_completion).is_ok());
                if scope_collected {
                    assert!(
                        std::fs::write(
                            store.path.join(format!("{}.scope-oom.json", id.0)),
                        br#"{"outcome":{"code":null,"signal":15},"oom_kill_count":1,"memory_peak_bytes":null}"#,
                        )
                        .is_ok()
                    );
                    assert!(std::fs::remove_file(&events).is_ok());
                }
            }
        },
    )?;
    let finished = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    assert_eq!(finished.reason.as_deref(), Some(expected_reason));
    assert_eq!(finished.signal, Some(15));
    assert_eq!(finished.stop, expected_stop);
    let report = status(&store)?;
    assert_eq!(report.requests[0].request_id, id);
    assert_eq!(report.requests[0].memory_cap_bytes, Some(1_000_000));
    assert_eq!(report.requests[0].reason.as_deref(), Some(expected_reason));
    if expected_stop == Some(StopReason::MemoryCap) {
        assert_eq!(
            report.requests[0]
                .trace
                .diagnostic
                .message
                .as_deref()
                .and_then(|message| message.split_once("; cap source="))
                .map(|parts| parts.0.to_owned()),
            Some(format!(
                "ix-build: IB_OOM_KILLED request={} limit=policy.memory_limit_per_job_bytes*parallelism=1000000 measured=123456 (rss_bytes; cgroup_oom_kill=1; cgroup_memory_peak_bytes=unavailable) killed=scope:owned.scope/true",
                id.0
            ))
        );
    } else {
        assert_eq!(
            report.requests[0].trace.diagnostic.code,
            Some(ix_build::wire::Code::ExternalSignal)
        );
    }
    Ok(())
}

/// Provenance: SWM-379. Trace: FR-005-AC-4
#[test]
fn supervise_loop_uses_persisted_scope_and_injected_scope_kill() -> Result<()> {
    supervise_scope_exit(
        "low 0\nhigh 0\nmax 1\noom 1\noom_kill 1\n",
        "rss_cap",
        Some(StopReason::MemoryCap),
        false,
    )
}

/// Provenance: SWM-379. Trace: FR-005-AC-4
#[test]
fn scope_without_oom_kill_retains_command_signal() -> Result<()> {
    supervise_scope_exit(
        "low 0\nhigh 0\nmax 1\noom 1\noom_kill 0\n",
        "command_signaled",
        None,
        false,
    )
}

/// Provenance: SWM-435. Trace: FR-005-AC-4
#[test]
fn scope_helper_final_counter_survives_cgroup_collection_after_exit() -> Result<()> {
    supervise_scope_exit(
        "oom 1\noom_kill 1\n",
        "rss_cap",
        Some(StopReason::MemoryCap),
        true,
    )
}

/// Provenance: SWM-379. Trace: FR-005-AC-4
#[test]
fn scope_oom_evidence_survives_scope_cleanup() -> Result<()> {
    let root = tempfile::tempdir()?;
    let events = root.path().join("memory.events");
    std::fs::write(&events, "oom 1\noom_kill 1\n")?;
    let mut evidence = CgroupOomEvidence::default();
    evidence.observe_file(&events);
    std::fs::remove_file(events)?;
    evidence.read_known_files();
    assert!(evidence.detected());
    Ok(())
}

/// Provenance: SWM-379. Trace: FR-005-AC-4
#[test]
fn default_memory_reservation_and_hard_limit_are_separate() -> Result<()> {
    let mut policy: Config = serde_json::from_str(
        r#"{"host":"fixture","capacity_units":4,"maximum_units":4,"memory_budget_bytes":50000000000}"#,
    )?;
    assert!(estimate_memory_lease(&policy, "point", 4).is_err());
    policy.max_request_memory = Some(32_000_000_000);
    assert_eq!(estimate_memory_lease(&policy, "point", 4)?, 32_000_000_000);
    assert_eq!(
        estimate_memory_reservation(&policy, "point", 4)?,
        12_000_000_000
    );
    policy.memory_limit_per_job_bytes = 2_500_000_000;
    policy.memory_reserve_per_job_bytes = 2_500_000_000;
    assert_eq!(estimate_memory_lease(&policy, "point", 4)?, 10_000_000_000);
    Ok(())
}

/// Provenance: SWM-379. Trace: FR-005-AC-4
#[test]
fn scope_oom_evidence_survives_watchdog_finalizing_first() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let worker = ProcessIdentity {
        pid: u32::MAX - 1,
        started_seconds: 1,
    };
    assert!(claim_worker(&store, &id, &worker)?.is_some());
    let events = root.path().join("memory.events");
    std::fs::write(&events, "low 0\nhigh 0\nmax 9\noom 2\noom_kill 1\n")?;
    let mut evidence = CgroupOomEvidence::default();
    evidence.observe_file(&events);
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.phase = Phase::Running;
        request.started_at_ms = Some(now_ms()?);
        request.started_clock_ms = Some(clock_ms()?);
        request.watchdog = Some(ProcessIdentity {
            pid: u32::MAX - 2,
            started_seconds: 1,
        });
        record_scope_oom(
            request,
            Some(MemoryEnforcement::SystemdScope),
            evidence.oom_kill_count,
            evidence.scope_oom_killed,
        );
        request.command_finished = Some(CommandOutcome {
            code: None,
            signal: Some(15),
        });
        Ok(())
    })?;
    // The watchdog has no worker-local evidence or Completion.reason.
    store.transaction(|state, config| {
        state.finish(
            &id,
            Completion {
                signal: Some(15),
                ..Completion::default()
            },
            config,
            now_ms()?,
            clock_ms()?,
        )
    })?;
    let request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    assert_eq!(request.reason.as_deref(), Some("rss_cap"));
    assert_eq!(request.phase, Phase::Failed);
    assert_eq!(request.signal, Some(15));
    Ok(())
}

fn supervision_loss_scenario(lease_ends: bool) -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut policy = Config::read(&store.config_path)?;
    policy.termination_grace_ms = 20;
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let id = queued(&store)?;
    let worker = ProcessIdentity {
        pid: u32::MAX - 1,
        started_seconds: 1,
    };
    let fence = claim_worker(&store, &id, &worker)?
        .ok_or_else(|| Error::new(ErrorCode::State, "missing claim"))?;
    let mut anchor = Command::new("/bin/sleep")
        .arg("10")
        .process_group(0)
        .spawn()?;
    let group = anchor.id();
    let native_group =
        i32::try_from(group).map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let command = Command::new("/bin/sleep")
        .arg("10")
        .process_group(native_group)
        .spawn()?;
    let mut descendant = Command::new("/bin/sleep")
        .arg("10")
        .process_group(native_group)
        .spawn()?;
    let descendant_wait = std::thread::spawn(move || descendant.wait());
    let watchdog = ProcessIdentity {
        pid: group,
        started_seconds: 1,
    };
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.phase = Phase::Running;
        request.started_at_ms = Some(now_ms()?);
        request.started_clock_ms = Some(clock_ms()?);
        request.watchdog = Some(watchdog.clone());
        request.lease_record = Some(LeaseRecord {
            memory_enforcement: MemoryEnforcement::SystemdScope,
            memory_scope: Some("owned.scope".into()),
            ..LeaseRecord::default()
        });
        Ok(())
    })?;
    let request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    std::fs::create_dir(root.path().join("owned.scope"))?;
    let events = root.path().join("owned.scope/memory.events");
    std::fs::write(&events, "oom 0\noom_kill 0\n")?;
    if lease_ends {
        store.transaction(|state, config| {
            state.finish(
                &id,
                Completion {
                    code: Some(0),
                    ..Completion::default()
                },
                config,
                now_ms()?,
                clock_ms()?,
            )
        })?;
    }
    let result = supervise_started_command(
        &store,
        &request,
        &fence,
        &watchdog,
        &mut anchor,
        &AtomicBool::new(false),
        command,
        |evidence, _, _| {
            evidence.observe_file(&events);
            if !lease_ends {
                assert!(std::fs::remove_file(&events).is_ok());
            }
        },
    );
    assert!(result.is_err());
    assert!(group_absent(group));
    let descendant_status = descendant_wait
        .join()
        .map_err(|_| Error::new(ErrorCode::State, "descendant wait panicked"))??;
    assert_eq!(descendant_status.signal(), Some(15));
    let finished = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    assert_eq!(finished.reason.as_deref(), Some("supervision_lost"));
    assert_eq!(finished.phase, Phase::Failed);
    Ok(())
}

/// Provenance: SWM-380. Trace: FR-005-AC-2, FR-005-AC-4
#[test]
fn vanishing_scope_terminates_the_whole_group_before_reporting_loss() -> Result<()> {
    supervision_loss_scenario(false)
}

/// Provenance: SWM-380. Trace: FR-005-AC-2, FR-005-AC-4
#[test]
fn expired_lease_terminates_live_children_and_corrects_the_success_record() -> Result<()> {
    supervision_loss_scenario(true)
}

/// Provenance: SWM-380. Trace: FR-005-AC-2, FR-005-AC-4
#[test]
fn boot_timestamp_drift_between_admission_and_watchdog_startup_keeps_the_lease() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let worker = ProcessIdentity {
        pid: 10000,
        started_seconds: 1,
    };
    let fence = claim_worker(&store, &id, &worker)?
        .ok_or_else(|| Error::new(ErrorCode::State, "claim missing"))?;
    store.transaction(|state, _| {
        state.boot_id = Some("kernel-boot-a".to_owned());
        state.boot_time = 100;
        let request = state.find_mut(&id)?;
        request.phase = Phase::Running;
        request.started_at_ms = Some(now_ms()?);
        request.started_clock_ms = Some(clock_ms()?);
        Ok(())
    })?;
    let recovered = recover_with_boot(
        &store,
        || {
            Processes::test_snapshot([(
                worker.clone(),
                worker.pid,
                vec![id.0.clone(), "worker".to_owned()],
            )])
        },
        Some("kernel-boot-a".to_owned()),
        112,
    )?;
    assert!(recovered.is_empty());
    store.transaction(|state, _| {
        let request = state.find(&id)?;
        assert_eq!(request.phase, Phase::Running);
        assert_eq!(request.worker.as_ref(), Some(&worker));
        assert_eq!(request.worker_generation, fence.generation);
        assert!(request.watchdog.is_none());
        Ok(())
    })
}

/// Provenance: SWM-380. Trace: FR-005-AC-2, FR-005-AC-4
#[test]
fn recovery_never_reaps_or_respawns_a_foreign_pid_namespace_lease() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let running = queued(&store)?;
    let queued = queued(&store)?;
    let worker = ProcessIdentity {
        pid: 99_999_998,
        started_seconds: 1,
    };
    assert!(claim_worker(&store, &running, &worker)?.is_some());
    store.transaction(|state, _| {
        for id in [&running, &queued] {
            state.find_mut(id)?.pid_namespace = Some("pid:[foreign-sandbox]".into());
        }
        let request = state.find_mut(&running)?;
        request.phase = Phase::Running;
        request.started_at_ms = Some(now_ms()?);
        request.started_clock_ms = Some(clock_ms()?);
        request.watchdog = Some(ProcessIdentity {
            pid: 99_999_999,
            started_seconds: 1,
        });
        Ok(())
    })?;
    assert!(recover_with_processes(&store, || Processes::test_snapshot([]))?.is_empty());
    store.transaction(|state, _| {
        assert_eq!(state.find(&running)?.phase, Phase::Running);
        assert_eq!(state.find(&running)?.worker.as_ref(), Some(&worker));
        assert_eq!(
            state.find(&running)?.reason.as_deref(),
            Some("foreign_pid_namespace_live_or_unverifiable")
        );
        assert_eq!(state.used(), 1);
        assert_eq!(state.find(&queued)?.phase, Phase::Queued);
        Ok(())
    })
}

/// Provenance: SWM-380. Trace: FR-005-AC-4
#[test]
fn memory_cap_diagnostic_reports_measured_value_cap_and_metric() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let sample = crate::model::MemorySample {
        contributors: Vec::new(),
        bytes: 25_000_000_000,
        metric: crate::model::MemoryMetric::PssAnon,
    };
    let diagnostic = store.transaction(|state, config| {
        let mut request = state.find(&id)?.clone();
        request.phase = Phase::Running;
        request.memory_cap_bytes = Some(24_000_000_000);
        request.stop = Some(StopReason::MemoryCap);
        request.watchdog = Some(ProcessIdentity {
            pid: 42,
            started_seconds: 7,
        });
        request.lease_record = Some(LeaseRecord {
            memory_sample: Some(sample),
            memory_enforcement: MemoryEnforcement::RssWatchdog,
            ..Default::default()
        });
        Ok(crate::diagnostics::for_request(&request, config, 100))
    })?;
    assert_eq!(
        diagnostic
            .message
            .as_deref()
            .and_then(|message| message.split_once("; cap source="))
            .map(|parts| parts.0.to_owned()),
        Some(format!(
            "ix-build: IB_RSS_CAP request={} limit=policy.memory_limit_per_job_bytes*parallelism=24000000000 measured=25000000000 (pss_anon) killed=pgid:42/true",
            id.0
        ))
    );
    Ok(())
}

/// Provenance: SWM-380. Trace: FR-005-AC-2, FR-005-AC-4
#[test]
fn supervision_loss_escalates_to_sigkill_and_spares_unrelated_groups() -> Result<()> {
    fn fixture(group: u32) -> Result<Child> {
        use std::io::BufRead;
        let native_group = i32::try_from(group)
            .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "runtime::tests::supervision_cleanup_fixture",
                "--ignored",
                "--nocapture",
                "--test-threads=4",
            ])
            .stdout(Stdio::piped())
            .process_group(native_group)
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::new(ErrorCode::State, "fixture stdout missing"))?;
        let mut ready = false;
        for line in std::io::BufReader::new(stdout).lines() {
            if line?.contains("cleanup-fixture-ready") {
                ready = true;
                break;
            }
        }
        assert!(ready, "TERM handler must be ready before cleanup");
        Ok(child)
    }
    let mut anchor = fixture(0)?;
    let group = anchor.id();
    // A systemd launcher may have moved the actual command to its own group.
    let mut child = fixture(0)?;
    let child_group = child.id();
    let mut unrelated = Command::new("/bin/sleep")
        .arg("10")
        .process_group(0)
        .spawn()?;
    terminate_supervision_group(&mut anchor, Some(&mut child), group, 20)?;
    let still_running = unrelated.try_wait()?.is_none();
    unrelated.kill()?;
    unrelated.wait()?;
    assert!(still_running);
    assert_eq!(anchor.wait()?.signal(), Some(9));
    assert_eq!(child.wait()?.signal(), Some(9));
    assert!(group_absent(group));
    assert!(group_absent(child_group));
    Ok(())
}

/// Provenance: SWM-380. Trace: FR-005-AC-4
#[test]
#[ignore = "TERM-resistant subprocess workload invoked by cleanup tests"]
fn supervision_cleanup_fixture() -> Result<()> {
    use std::io::Write;
    signal_hook::flag::register(
        signal_hook::consts::SIGTERM,
        Arc::new(AtomicBool::new(false)),
    )?;
    println!("cleanup-fixture-ready");
    std::io::stdout().flush()?;
    loop {
        std::thread::park_timeout(Duration::from_secs(60));
    }
}

#[test]
fn hanging_systemd_probe_is_killed_at_its_timeout() {
    let started = std::time::Instant::now();
    let available = run_probe_with_timeout(std::time::Duration::from_millis(50), || {
        Command::new("/bin/sleep").arg("10").spawn()
    });

    assert!(!available);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

/// Provenance: SWM-446
#[test]
fn target_key_has_a_stable_hand_written_digest() -> Result<()> {
    // SHA-256("/") starts with 8a5edab282632443. Keep this oracle literal.
    assert_eq!(
        worktree_target_key("", Path::new("/"))?,
        "owner-cbf29ce484222325-8a5edab282632443"
    );
    Ok(())
}

/// Provenance: SWM-446
#[test]
fn target_key_uses_canonical_cwd_without_a_git_executable() -> Result<()> {
    const CHILD: &str = "IX_BUILD_TEST_TARGET_WITHOUT_GIT";
    if std::env::var_os(CHILD).is_some() {
        assert_eq!(
            worktree_target_key("", Path::new("/"))?,
            "owner-cbf29ce484222325-8a5edab282632443"
        );
        return Ok(());
    }
    let empty_path = tempfile::tempdir()?;
    let output = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "runtime::tests::target_key_uses_canonical_cwd_without_a_git_executable",
            "--test-threads=4",
        ])
        .env(CHILD, "1")
        .env("PATH", empty_path.path())
        .output()?;
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Provenance: SWM-446
#[test]
fn target_directory_is_distinct_per_worktree_and_reused_from_subdirectories() -> Result<()> {
    let root = tempfile::tempdir()?;
    let repo = root.path().join("repo");
    std::fs::create_dir(&repo)?;
    let git = |args: &[&std::ffi::OsStr]| -> Result<()> {
        let output = Command::new("git").current_dir(&repo).args(args).output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    git(&["init".as_ref()])?;
    git(&[
        "-c".as_ref(),
        "user.name=Test".as_ref(),
        "-c".as_ref(),
        "user.email=test@example.com".as_ref(),
        "-c".as_ref(),
        "commit.gpgsign=false".as_ref(),
        "commit".as_ref(),
        "--allow-empty".as_ref(),
        "-m".as_ref(),
        "fixture".as_ref(),
    ])?;
    let other = root.path().join("other");
    git(&[
        "worktree".as_ref(),
        "add".as_ref(),
        "--detach".as_ref(),
        other.as_os_str(),
    ])?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let mut request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    let policy = Config {
        target_root: Some(root.path().join("targets")),
        ..Config::default()
    };
    request.cwd = repo.clone();
    let first = target_directory(&policy, &request, true)?;
    assert!(first.as_ref().is_some_and(|path| path.is_dir()));
    assert_eq!(target_directory(&policy, &request, true)?, first);
    let nested = repo.join("nested");
    std::fs::create_dir(&nested)?;
    request.cwd = nested;
    assert_eq!(target_directory(&policy, &request, true)?, first);
    request.cwd = other;
    let second = target_directory(&policy, &request, true)?;
    assert!(second.as_ref().is_some_and(|path| path.is_dir()));
    assert_ne!(first, second);
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&repo, &alias)?;
    request.cwd = alias;
    assert_eq!(target_directory(&policy, &request, true)?, first);
    request.cwd = root.path().to_path_buf();
    let outside = target_directory(&policy, &request, true)?;
    request.cwd = root.path().canonicalize()?;
    assert_eq!(target_directory(&policy, &request, true)?, outside);
    assert_ne!(outside, first);
    request.owner = "another:team:lead".into();
    assert_ne!(target_directory(&policy, &request, true)?, outside);
    Ok(())
}

/// Provenance: SWM-446
#[test]
fn target_cleanup_uses_the_recorded_assignment_after_cwd_is_removed() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&store.config_path)?)?;
    policy.target_root = Some(root.path().join("targets"));
    policy.max_bytes = Some(1);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let id = queued(&store)?;
    let cwd = root.path().join("removed-worktree");
    std::fs::create_dir(&cwd)?;
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.cwd = cwd.clone();
        request.caller_cargo_target_dir = None;
        Ok(())
    })?;
    let request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    let target = target_directory(&policy, &request, true)?
        .ok_or_else(|| Error::new(ErrorCode::State, "missing fixture target"))?;
    std::fs::write(target.join("artifact"), b"oversized")?;
    store.transaction(|state, _| {
        state.find_mut(&id)?.lease_record = Some(LeaseRecord {
            cargo_target_dir: Some(target.clone()),
            ..LeaseRecord::default()
        });
        Ok(())
    })?;
    finish_started_request(&store, &id)?;
    std::fs::remove_dir(&cwd)?;
    cleanup_target(&store, &id)?;
    assert!(!target.exists());
    Ok(())
}

/// Provenance: SWM-446
#[test]
fn target_cleanup_is_blocked_only_by_a_lease_using_the_same_target() -> Result<()> {
    // Fixtures stay outside Git so each cwd is a distinct target identity.
    let root = tempfile::tempdir_in("/tmp")?;
    let store = store(root.path())?;
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&store.config_path)?)?;
    policy.target_root = Some(root.path().join("targets"));
    policy.max_bytes = Some(1);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let first = queued(&store)?;
    let second = queued(&store)?;
    let cwd = root.path().join("first");
    let other = root.path().join("second");
    std::fs::create_dir(&cwd)?;
    std::fs::create_dir(&other)?;
    store.transaction(|state, _| {
        state.find_mut(&first)?.cwd = cwd.clone();
        state.find_mut(&first)?.caller_cargo_target_dir = None;
        let running = state.find_mut(&second)?;
        running.cwd = cwd.clone();
        running.caller_cargo_target_dir = None;
        running.phase = Phase::Running;
        running.worker = Some(ProcessIdentity {
            pid: 41,
            started_seconds: 7,
        });
        running.worker_generation = 1;
        running.started_at_ms = Some(now_ms()?);
        running.started_clock_ms = Some(clock_ms()?);
        Ok(())
    })?;
    let request = store.transaction(|state, _| Ok(state.find(&first)?.clone()))?;
    let target = target_directory(&policy, &request, true)?
        .ok_or_else(|| Error::new(ErrorCode::State, "missing fixture target"))?;
    std::fs::write(target.join("artifact"), b"oversized")?;
    finish_started_request(&store, &first)?;
    cleanup_target(&store, &first)?;
    assert!(
        target.is_dir(),
        "same-worktree lease must protect its target"
    );
    store.transaction(|state, _| {
        state.find_mut(&second)?.cwd = other;
        Ok(())
    })?;
    cleanup_target(&store, &first)?;
    assert!(!target.exists(), "another worktree must not defer cleanup");
    Ok(())
}

/// Provenance: SWM-446
#[test]
fn target_directory_never_reuses_legacy_targets_but_trims_them() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&store.config_path)?)?;
    let targets = root.path().join("targets");
    policy.target_root = Some(targets.clone());
    policy.max_bytes = Some(1);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let id = queued(&store)?;
    clear_caller_target_directory(&store, &id)?;
    let request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    let legacy = targets.join(owner_target_key(&request.owner));
    std::fs::create_dir_all(&legacy)?;
    std::fs::write(legacy.join("artifact"), b"old")?;
    let target = target_directory(&policy, &request, true)?;
    assert_ne!(target.as_deref(), Some(legacy.as_path()));
    finish_started_request(&store, &id)?;
    cleanup_target(&store, &id)?;
    assert!(!legacy.exists());
    assert!(target.is_some_and(|path| path.is_dir()));
    Ok(())
}

#[test]
fn target_lifecycle_assigns_owner_directory_and_deletes_oversized_target() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&store.config_path)?)?;
    let target_root = root.path().join("targets");
    policy.target_root = Some(target_root.clone());
    policy.max_bytes = Some(3);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;

    let id = queued(&store)?;
    clear_caller_target_directory(&store, &id)?;
    let request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    let target = target_directory(&policy, &request, true)?
        .ok_or_else(|| Error::new(ErrorCode::Configuration, "target directory missing"))?;
    let canonical_root = target_root.canonicalize()?;
    assert_eq!(target.parent(), Some(canonical_root.as_path()));
    let mut command = Command::new("/usr/bin/env");
    command.env_remove("CARGO_TARGET_DIR");
    apply_target_environment(&mut command, &policy, &request)?;
    let expected_tmp = request_tmp_directory(&policy, &request)?.canonicalize()?;
    assert!(
        command
            .get_envs()
            .any(|(key, value)| key == "TMPDIR" && value == Some(expected_tmp.as_os_str()))
    );
    assert!(expected_tmp.is_dir());
    let output = command.output()?;
    assert!(output.status.success());
    let expected_target = format!("CARGO_TARGET_DIR={}", target.display());
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == expected_target)
    );
    std::fs::write(target.join("artifact"), b"four")?;
    finish_started_request(&store, &id)?;

    cleanup_target(&store, &id)?;
    assert!(!target.exists());
    Ok(())
}

#[test]
fn caller_target_directory_survives_lease_cleanup() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&store.config_path)?)?;
    policy.target_root = Some(root.path().join("policy-targets"));
    policy.max_bytes = Some(1);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;

    let caller_target = root.path().join("caller-target");
    std::fs::create_dir(&caller_target)?;
    let caller_artifact = caller_target.join("artifact");
    std::fs::write(&caller_artifact, b"caller data")?;
    let id = queued(&store)?;
    store.transaction(|state, _| {
        state.find_mut(&id)?.caller_cargo_target_dir =
            Some(caller_target.to_string_lossy().into_owned());
        Ok(())
    })?;
    finish_started_request(&store, &id)?;

    cleanup_target(&store, &id)?;

    assert_eq!(std::fs::read(caller_artifact)?, b"caller data");
    assert!(!root.path().join("policy-targets").exists());
    Ok(())
}

#[test]
fn target_lifecycle_skips_symlinks_and_size_cleans_oversized_targets() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&store.config_path)?)?;
    policy.target_root = Some(root.path().join("targets"));
    policy.max_bytes = Some(1);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;

    let id = queued(&store)?;
    clear_caller_target_directory(&store, &id)?;
    let request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    let target = target_directory(&policy, &request, true)?
        .ok_or_else(|| Error::new(ErrorCode::Configuration, "target directory missing"))?;
    let outside = root.path().join("outside");
    std::fs::create_dir(&outside)?;
    std::fs::write(outside.join("keep"), b"safe")?;
    std::os::unix::fs::symlink(&outside, target.join("escape"))?;
    std::fs::write(target.join("small"), b"data")?;
    finish_started_request(&store, &id)?;

    cleanup_target(&store, &id)?;
    assert_eq!(std::fs::read(outside.join("keep"))?, b"safe");
    assert!(!target.exists());
    Ok(())
}

fn finish_started_request(store: &Store, id: &RequestId) -> Result<()> {
    store.transaction(|state, config| {
        let now = now_ms()?;
        let clock = clock_ms()?;
        let request = state.find_mut(id)?;
        request.phase = Phase::Running;
        request.started_at_ms = Some(now);
        request.started_clock_ms = Some(clock);
        state.finish(
            id,
            Completion {
                code: Some(0),
                ..Completion::default()
            },
            config,
            now,
            clock,
        )
    })
}

fn clear_caller_target_directory(store: &Store, id: &RequestId) -> Result<()> {
    store.transaction(|state, _| {
        state.find_mut(id)?.caller_cargo_target_dir = None;
        Ok(())
    })
}

#[test]
fn target_cleanup_treats_walk_bound_as_oversized_and_removes_symlink_tree() -> Result<()> {
    const TOO_MANY_ENTRIES: usize = 100_005;
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&store.config_path)?)?;
    policy.target_root = Some(root.path().join("targets"));
    policy.max_bytes = Some(1);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;

    let id = queued(&store)?;
    clear_caller_target_directory(&store, &id)?;
    let request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
    let target = target_directory(&policy, &request, true)?
        .ok_or_else(|| Error::new(ErrorCode::Configuration, "target directory missing"))?;
    let outside = root.path().join("outside");
    std::fs::create_dir(&outside)?;
    std::fs::write(outside.join("keep"), b"safe")?;
    std::os::unix::fs::symlink(&outside, target.join("escape"))?;
    for index in 0..TOO_MANY_ENTRIES {
        std::fs::write(target.join(format!("artifact-{index}")), [])?;
    }
    finish_started_request(&store, &id)?;

    cleanup_target(&store, &id)?;
    assert!(!target.exists());
    assert_eq!(std::fs::read(outside.join("keep"))?, b"safe");
    Ok(())
}

/// Trace: FR-015-AC-10
#[test]
fn legacy_embedded_metrics_field_is_ignored_without_breaking_state_decode() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut encoded = store.transaction(|state, _| Ok(serde_json::to_value(state)?))?;
    let object = encoded
        .as_object_mut()
        .ok_or_else(|| Error::new(ErrorCode::State, "state JSON is not an object"))?;
    object.insert("schema_version".into(), 1.into());
    object.remove("min_reader_version");
    object.insert(
        "metrics".to_owned(),
        serde_json::json!({
            "builds": [
                [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
            ],
            "queue_wait": [
                {"buckets": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "count": 0, "sum_ms": 0},
                {"buckets": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "count": 0, "sum_ms": 0},
                {"buckets": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "count": 0, "sum_ms": 0}
            ],
            "blocked_millis": [0, 0, 0, 0, 0],
            "active_block": null
        }),
    );
    let decoded: crate::model::State = serde_json::from_value(encoded)?;
    assert_eq!(decoded.schema_version, 1);
    Ok(())
}

/// Trace: FR-015-AC-10
#[test]
fn corrupt_metrics_ledger_is_reported_without_replacing_history() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    std::fs::write(store.path.join("metrics.json"), "{broken")?;
    assert!(queued(&store).is_err());
    assert!(metrics(&store).is_err());
    assert_eq!(
        std::fs::read_to_string(store.path.join("metrics.json"))?,
        "{broken"
    );
    Ok(())
}

/// Trace: FR-015-AC-10
#[test]
fn metrics_write_failure_after_state_commit_does_not_fail_enqueue() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    std::fs::create_dir(store.path.join("metrics.json.next"))?;
    let id = queued(&store)?;
    assert_eq!(
        store.transaction(|state, _| Ok(state.find(&id)?.phase))?,
        Phase::Queued
    );
    Ok(())
}

/// Trace: FR-015-AC-10
#[test]
fn metrics_sidecar_is_rebound_when_state_file_is_recreated() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let _id = queued(&store)?;
    let old: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.path.join("state.json"))?)?;
    let old_id = old["store_id"]
        .as_str()
        .ok_or_else(|| Error::new(ErrorCode::State, "store id missing"))?;
    std::fs::remove_file(store.path.join("state.json"))?;
    let _ = metrics(&store)?;
    assert!(
        !store.path.join("state.json").exists(),
        "read-only scrape must not recreate scheduler state"
    );
    let _ = queued(&store)?;
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.path.join("state.json"))?)?;
    let metrics_sidecar: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.path.join("metrics.json"))?)?;
    let new_id = state["store_id"]
        .as_str()
        .ok_or_else(|| Error::new(ErrorCode::State, "store id missing"))?;
    assert_ne!(old_id, new_id);
    assert_eq!(metrics_sidecar["store_id"].as_str(), Some(new_id));
    assert_eq!(state["requests"].as_array().map(Vec::len), Some(1));
    Ok(())
}

/// Trace: FR-015-AC-11
#[test]
fn status_and_repeat_wait_polls_do_not_rewrite_unchanged_metrics_sidecar() -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let config_path = root.path().join("policy.json");
    let mut policy: Config = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    policy.memory_reserve_bytes = 2_000_000;
    fixture_available_memory(&store, 1_000_000)?;
    std::fs::write(&config_path, serde_json::to_vec(&policy)?)?;
    let id = queued(&store)?;
    let identity = ProcessIdentity {
        pid: u32::MAX - 1,
        started_seconds: 1,
    };
    let fence = claim_worker(&store, &id, &identity)?
        .ok_or_else(|| Error::new(ErrorCode::State, "worker claim missing"))?;
    let clock = TestClock::new()?;
    assert!(matches!(
        admit_at(&store, &id, &fence, clock)?,
        Admission::Waiting
    ));
    let sidecar = store.path.join("metrics.json");
    let first_inode = std::fs::metadata(&sidecar)?.ino();
    let _ = status_at(&store, clock.now_ms, clock.clock_ms)?;
    assert_eq!(std::fs::metadata(&sidecar)?.ino(), first_inode);
    assert!(matches!(
        admit_at(&store, &id, &fence, clock)?,
        Admission::Waiting
    ));
    assert_eq!(std::fs::metadata(&sidecar)?.ino(), first_inode);
    Ok(())
}

/// Trace: FR-015-AC-8
#[test]
fn priorities_above_two_are_admitted_and_counted_under_gate() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let config_path = root.path().join("policy.json");
    let policy: Config = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    std::fs::write(&config_path, serde_json::to_vec(&policy)?)?;
    let id = enqueue(
        &store,
        "test:team:lead",
        "TEST-PRIORITY",
        1,
        3,
        Some("must-fix"),
        &["/usr/bin/true".into()],
    )?;
    let fence = claim_worker(
        &store,
        &id,
        &ProcessIdentity {
            pid: u32::MAX - 1,
            started_seconds: 1,
        },
    )?
    .ok_or_else(|| Error::new(ErrorCode::State, "worker claim missing"))?;
    assert!(matches!(
        admit_worker(&store, &id, &fence, &AtomicBool::new(false))?,
        Admission::Granted
    ));
    store.transaction(|state, config| {
        state.finish(
            &id,
            Completion {
                code: Some(0),
                ..Completion::default()
            },
            config,
            now_ms()?,
            clock_ms()?,
        )
    })?;
    assert!(metrics(&store)?.contains(
        "ix_build_builds_total{class=\"must-fix\",host=\"your-build-host\",outcome=\"ok\"} 1"
    ));
    Ok(())
}

/// Trace: FR-015-AC-3
#[test]
fn concurrent_textfile_exports_leave_a_complete_document_without_scheduler_lock() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let output = root.path().join("collector.prom");
    std::thread::scope(|scope| -> Result<()> {
        let mut exporters = Vec::new();
        for _ in 0..8 {
            exporters.push(scope.spawn(|| metrics_to_file(&store, &output)));
        }
        for exporter in exporters {
            exporter
                .join()
                .map_err(|_| Error::new(ErrorCode::State, "metrics exporter panicked"))??;
        }
        Ok(())
    })?;
    let without_refresh = |text: String| {
        text.lines()
            .filter(|line| {
                !line.starts_with("ix_build_export_timestamp_seconds{")
                    && !line.starts_with("ix_build_state_dir_free_bytes{")
                    // Other lanes can start/end unleased compilers between scrapes.
                    && !line.starts_with("ix_build_unleased_build_processes{")
                    // Cache observations have their own freshness and probe locks.
                    && !line.starts_with("ix_kache_")
                    && !line.starts_with("# HELP ix_kache_")
                    && !line.starts_with("# TYPE ix_kache_")
            })
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        without_refresh(std::fs::read_to_string(&output)?),
        without_refresh(metrics(&store)?)
    );
    let leftovers = std::fs::read_dir(root.path())?
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftovers, 0);
    Ok(())
}

/// Trace: FR-015-AC-5
#[test]
fn metrics_scrape_completes_while_a_request_is_being_admitted() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let fence = claim_worker(
        &store,
        &id,
        &ProcessIdentity {
            pid: u32::MAX - 1,
            started_seconds: 1,
        },
    )?
    .ok_or_else(|| Error::new(ErrorCode::State, "worker claim missing"))?;
    let clock = TestClock::new()?;
    let barrier = std::sync::Barrier::new(2);
    let (scrape_sender, scrape_receiver) = std::sync::mpsc::channel();
    let (admit_sender, admit_receiver) = std::sync::mpsc::channel();
    std::thread::scope(|scope| -> Result<()> {
        let scraper = scope.spawn(|| {
            barrier.wait();
            let result = metrics_at_clock(&store, clock);
            let _ = scrape_sender.send(result);
        });
        let admitting = scope.spawn(|| {
            barrier.wait();
            let result = admit_at(&store, &id, &fence, clock);
            let _ = admit_sender.send(result);
        });
        let scrape = scrape_receiver
            .recv_timeout(Duration::from_secs(30))
            .map_err(|error| Error::new(ErrorCode::State, error.to_string()))??;
        let admitted = admit_receiver
            .recv_timeout(Duration::from_secs(30))
            .map_err(|error| Error::new(ErrorCode::State, error.to_string()))??;
        scraper
            .join()
            .map_err(|_| Error::new(ErrorCode::State, "metrics scrape thread panicked"))?;
        admitting
            .join()
            .map_err(|_| Error::new(ErrorCode::State, "admission thread panicked"))?;
        assert!(scrape.contains("# TYPE ix_build_queue_depth_by_reason gauge"));
        assert!(scrape.contains("ix_build_units_used{host=\"your-build-host\"}"));
        assert!(matches!(admitted, Admission::Granted));
        Ok(())
    })?;
    Ok(())
}

/// Trace: FR-005-AC-2, FR-005-AC-4
#[test]
fn recovery_snapshot_and_state_lock_do_not_erase_an_interleaved_claim() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let identity = ProcessIdentity {
        pid: u32::MAX - 1,
        started_seconds: 1,
    };
    let (sampled_tx, sampled_rx) = mpsc::sync_channel(0);
    let (resume_tx, resume_rx) = mpsc::sync_channel(0);
    std::thread::scope(|scope| -> Result<()> {
        let recovery_store = &store;
        let handle = scope.spawn(move || {
            recover_with_processes(recovery_store, || {
                let processes = Processes::read();
                assert!(sampled_tx.send(()).is_ok());
                assert!(resume_rx.recv().is_ok());
                processes
            })
        });
        sampled_rx
            .recv()
            .map_err(|_| Error::new(ErrorCode::State, "sample checkpoint lost"))?;
        let lock = File::options()
            .read(true)
            .write(true)
            .open(store.path.join("lock"))?;
        let claimed_before_resume = match lock.try_lock() {
            Ok(()) => {
                lock.unlock()?;
                assert!(claim_worker(&store, &id, &identity)?.is_some());
                true
            }
            Err(TryLockError::WouldBlock) => false,
            Err(TryLockError::Error(error)) => return Err(error.into()),
        };
        resume_tx
            .send(())
            .map_err(|_| Error::new(ErrorCode::State, "recovery resume lost"))?;
        handle
            .join()
            .map_err(|_| Error::new(ErrorCode::State, "recovery thread panicked"))??;
        if !claimed_before_resume {
            assert!(claim_worker(&store, &id, &identity)?.is_some());
        }
        store.transaction(|state, _| {
            assert_eq!(
                state.find(&id)?.worker.as_ref(),
                Some(&identity),
                "a snapshot collected before the state lock erased a newer worker claim"
            );
            Ok(())
        })
    })
}

/// Trace: FR-005-AC-2, FR-005-AC-4
#[test]
fn superseded_worker_cannot_admit_or_complete_a_replacement_generation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let identity = ProcessIdentity {
        pid: i32::MAX as u32 - 1,
        started_seconds: 1,
    };
    let old = claim_worker(&store, &id, &identity)?
        .ok_or_else(|| Error::new(ErrorCode::State, "claim missing"))?;
    recover(&store)?;
    // Reuse even the same synthetic identity: the generation must still fence it.
    let replacement = claim_worker(&store, &id, &identity)?
        .ok_or_else(|| Error::new(ErrorCode::State, "replacement missing"))?;
    assert!(replacement.generation > old.generation);
    let interrupted = AtomicBool::new(false);
    assert!(matches!(
        admit_worker(&store, &id, &old, &interrupted)?,
        Admission::Stopped
    ));
    store.transaction(|state, _| {
        assert_eq!(state.used(), 0);
        Ok(())
    })?;
    assert!(matches!(
        admit_worker(&store, &id, &replacement, &interrupted)?,
        Admission::Granted
    ));
    assert!(
        store
            .transaction(|state, config| finish_owned(
                state,
                config,
                &id,
                &old,
                u32::MAX - 1,
                Completion {
                    code: Some(0),
                    ..Completion::default()
                }
            ))
            .is_err()
    );
    store.transaction(|state, _| {
        assert_eq!(
            state.used(),
            1,
            "a stale completion released the replacement lease"
        );
        assert_eq!(state.find(&id)?.worker_generation, replacement.generation);
        Ok(())
    })
}

/// Trace: FR-005-AC-2, FR-005-AC-4
#[test]
fn recovery_keeps_actual_occupancy_for_a_command_born_after_pid_capture() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let snapshot = Processes::read();
    let mut child = Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()?;
    let identity = ProcessIdentity {
        pid: child.id(),
        started_seconds: 1,
    };
    let fence = claim_worker(&store, &id, &identity)?
        .ok_or_else(|| Error::new(ErrorCode::State, "claim missing"))?;
    let admission = admit_worker(&store, &id, &fence, &AtomicBool::new(false))?;
    assert!(matches!(admission, Admission::Granted));
    recover_with_processes(&store, || snapshot)?;
    let used_while_alive = store.transaction(|state, _| Ok(state.used()))?;
    let alive = child.try_wait()?.is_none();
    child.kill()?;
    child.wait()?;
    assert!(
        alive,
        "the missed process must still occupy its group at the decision"
    );
    assert_eq!(
        used_while_alive, 1,
        "a non-atomic enumeration released occupied capacity"
    );
    recover(&store)?;
    store.transaction(|state, _| {
        assert_eq!(
            state.used(),
            0,
            "kernel-confirmed group exit must reclaim the lease"
        );
        Ok(())
    })
}

/// Trace: FR-015-AC-3, FR-015-AC-10
#[test]
fn outcome_counters_survive_store_reopen_and_prune() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let recovered_id = queued(&store)?;
    store.transaction(|state, config| {
        state.find_mut(&id)?.stop = Some(crate::model::StopReason::Cancelled);
        state.finish(&id, Completion::default(), config, now_ms()?, clock_ms()?)?;
        let request = state.find_mut(&recovered_id)?;
        request.phase = Phase::Running;
        request.started_at_ms = Some(now_ms()?);
        request.started_clock_ms = Some(clock_ms()?);
        request.worker = Some(ProcessIdentity {
            pid: u32::MAX - 1,
            started_seconds: 1,
        });
        request.worker_generation = 1;
        state.boot_time = u64::MAX;
        state.boot_id = Some("previous-kernel-boot".to_owned());
        Ok(())
    })?;
    recover_with_boot(
        &store,
        Processes::read,
        Some("current-kernel-boot".into()),
        2,
    )?;
    let after_first_recovery = metric_outcome_lines(&metrics(&store)?);
    drop(store);

    let reopened = Store::open(&root.path().join("queue"), &root.path().join("policy.json"))?;
    recover_with_boot(
        &reopened,
        Processes::read,
        Some("current-kernel-boot".into()),
        2,
    )?;
    let before_prune = metric_outcome_lines(&metrics(&reopened)?);
    assert_eq!(after_first_recovery, before_prune);
    assert_eq!(prune(&reopened)?, 2);
    let output = metrics(&reopened)?;
    assert_eq!(before_prune, metric_outcome_lines(&output));
    assert!(output.contains(
        "ix_build_builds_total{class=\"periodic\",host=\"your-build-host\",outcome=\"cancelled\"} 1"
    ));
    assert!(!output.contains("aborted_thermal"));
    assert!(output.contains(
        "ix_build_builds_total{class=\"periodic\",host=\"your-build-host\",outcome=\"failed\"} 1"
    ));
    Ok(())
}

fn metric_outcome_lines(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| line.starts_with("ix_build_builds_total{"))
        .map(str::to_owned)
        .collect()
}

/// Trace: FR-015-AC-3, FR-015-AC-10
/// Provenance: SWM-405
#[test]
fn missing_ledger_after_pruning_cannot_publish_a_counter_reset() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    cancel(&store, &id)?;
    prune(&store)?;
    let path = store.path.join("metrics.json");
    let ledger = std::fs::read(&path)?;
    let output = root.path().join("collector.prom");
    metrics_to_file(&store, &output)?;
    let before = std::fs::read(&output)?;
    std::fs::remove_file(&path)?;
    assert!(metrics_to_file(&store, &output).is_err());
    assert!(status(&store).is_err());
    assert_eq!(std::fs::read(&output)?, before);
    std::fs::write(&path, ledger)?;
    assert!(metrics(&store)?.contains("outcome=\"cancelled\"} 1"));
    Ok(())
}

/// Trace: FR-005-AC-8, FR-015-AC-1
/// Provenance: SWM-405
#[test]
fn scope_peak_records_success_and_watchdog_keeps_the_highest_sample() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.lease_record = Some(LeaseRecord::default());
        for bytes in [100, 150, 110] {
            crate::watchdog::observe_memory_sample(
                request,
                crate::model::MemorySample {
                    contributors: vec![],
                    bytes,
                    metric: crate::model::MemoryMetric::Rss,
                },
                200,
            );
        }
        assert_eq!(
            request
                .lease_record
                .as_ref()
                .and_then(|r| r.memory_sample.as_ref())
                .map(|s| s.bytes),
            Some(150)
        );
        record_scope_peak(
            request,
            &CgroupOomEvidence {
                peak_bytes: Some(180),
                ..Default::default()
            },
        );
        let sample = request
            .lease_record
            .as_ref()
            .and_then(|r| r.memory_sample.as_ref())
            .ok_or_else(|| Error::new(ErrorCode::State, "peak missing"))?;
        assert_eq!(sample.bytes, 180);
        assert!(matches!(
            sample.metric,
            crate::model::MemoryMetric::CgroupMemoryPeak
        ));
        assert_eq!(request.stop, None);
        Ok(())
    })
}

/// Trace: FR-005-AC-4, FR-015-AC-1, FR-015-AC-10
/// Provenance: SWM-405, SR-001 FND-003
#[test]
fn pending_live_launch_does_not_count_as_repaired_until_replacement_registers() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let (generation, lease) = spawn_worker_with(&store, &id, false, |claim, lease| {
        Ok((claim.generation, lease))
    })?
    .ok_or_else(|| Error::new(ErrorCode::State, "first claim absent"))?;
    for _ in 0..2 {
        assert!(recover_with_processes(&store, || Processes::test_snapshot([]))?.contains(&id));
        assert!(
            spawn_worker_with(&store, &id, false, |_, _| -> Result<()> {
                panic!("live launch duplicated")
            })?
            .is_none()
        );
    }
    let zero = metrics(&store)?;
    assert!(zero.contains("ix_build_recover_events_total{host=\"your-build-host\"} 0"));
    assert!(zero.contains("ix_build_supervisor_restarts_total{host=\"your-build-host\"} 0"));
    let identity = Processes::self_identity()?;
    assert!(claim_spawned_worker(&store, &id, &identity, generation)?.is_some());
    drop(lease);
    let (generation, _lease) = spawn_worker_with(&store, &id, true, |claim, lease| {
        Ok((claim.generation, lease))
    })?
    .ok_or_else(|| Error::new(ErrorCode::State, "replacement claim absent"))?;
    assert!(metrics(&store)?.contains("ix_build_recover_events_total{host=\"your-build-host\"} 0"));
    assert!(claim_spawned_worker(&store, &id, &identity, generation)?.is_some());
    assert!(claim_spawned_worker(&store, &id, &identity, generation)?.is_none());
    let text = metrics(&store)?;
    assert!(text.contains("ix_build_recover_events_total{host=\"your-build-host\"} 1"));
    assert!(text.contains("ix_build_supervisor_restarts_total{host=\"your-build-host\"} 1"));
    Ok(())
}

/// Trace: FR-015-AC-5, FR-005-AC-4
#[test]
fn telemetry_metrics_finishes_while_scheduler_holds_store_write_lock() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let _id = queued(&store)?;
    let before = std::fs::read(store.path.join("metrics.json"))?;
    let lock = File::options()
        .read(true)
        .write(true)
        .open(store.path.join("lock"))?;
    lock.lock()?;
    std::thread::scope(|scope| -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let store = &store;
        scope.spawn(move || {
            let _ = tx.send(metrics(store));
        });
        // The exporter has a five-second sampling deadline. Keep the store
        // lock held throughout; this checks lock independence, not host speed.
        let text = rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|e| Error::new(ErrorCode::State, e.to_string()))??;
        assert!(text.contains("ix_build_export_timestamp_seconds"));
        Ok(())
    })?;
    assert_eq!(std::fs::read(store.path.join("metrics.json"))?, before);
    drop(lock);
    Ok(())
}

/// Trace: FR-015-AC-3, FR-015-AC-10
#[test]
fn telemetry_daily_prune_keeps_unexported_requests_and_durable_totals() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let first = queued(&store)?;
    cancel(&store, &first)?;
    let (snapshot, _) = store.snapshot()?;
    let ack = crate::model::ExportCheckpoint {
        store_id: snapshot.store_id.clone(),
        sequence: snapshot.metrics.exported_sequence(),
    };
    std::fs::write(store.path.join("exported.json"), serde_json::to_vec(&ack)?)?;
    let second = queued(&store)?;
    cancel(&store, &second)?;
    assert_eq!(prune_exported(&store, true)?, 1);
    let (after, _) = store.snapshot()?;
    assert!(after.find(&first).is_err());
    assert_eq!(after.find(&second)?.phase, Phase::Cancelled);
    let text = metrics(&store)?;
    assert!(text.contains("outcome=\"cancelled\"} 2"));
    // Another store's checkpoint cannot authorize pruning, even with a large sequence.
    std::fs::write(
        store.path.join("exported.json"),
        serde_json::to_vec(&crate::model::ExportCheckpoint {
            store_id: "another-store".into(),
            sequence: u64::MAX,
        })?,
    )?;
    assert_eq!(prune_exported(&store, true)?, 0);
    Ok(())
}

/// Trace: FR-015-AC-5
#[test]
#[ignore = "named release performance lane: ten full scrapes of 10k retained requests"]
fn telemetry_10k_request_ledger_scrape_p95_is_under_half_a_second() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    cancel(&store, &id)?;
    store.transaction(|state, _| {
        let template = state.find(&id)?.clone();
        for sequence in 2..=10_000 {
            let mut request = template.clone();
            request.sequence = sequence;
            request.id = RequestId(format!("{}:r{sequence}", state.store_id));
            state.requests.push(request);
        }
        state.next_sequence = 10_001;
        Ok(())
    })?;
    let snapshot_size = std::fs::metadata(store.path.join("snapshot.json"))?.len();
    let binary = std::env::var_os("IX_BUILD_IX_BUILD_BIN").ok_or_else(|| {
        Error::new(
            ErrorCode::Configuration,
            "CLI performance lane requires IX_BUILD_IX_BUILD_BIN",
        )
    })?;
    let output_path = root.path().join("metrics.prom");
    let mut durations = Vec::new();
    for _ in 0..20 {
        let start = std::time::Instant::now();
        let output = std::process::Command::new(&binary)
            .arg("--state")
            .arg(&store.path)
            .arg("--config")
            .arg(&store.config_path)
            .args(["metrics", "--output"])
            .arg(&output_path)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = std::fs::read_to_string(&output_path)?;
        assert!(text.contains("ix_build_snapshot_size_bytes"));
        assert!(text.contains("ix_build_export_error{host=\"your-build-host\"} 0"));
        durations.push(start.elapsed());
    }
    durations.sort();
    let p95 = durations[18];
    eprintln!(
        "SWM-417 {} 10k-request snapshot_bytes={snapshot_size} scrape_p95={p95:?} max={:?}",
        sysinfo::System::host_name().unwrap_or_default(),
        durations[19]
    );
    assert!(p95 < Duration::from_millis(500), "scrape p95={p95:?}");
    Ok(())
}

#[path = "telemetry_fault_tests.rs"]
mod telemetry_fault_tests;

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn granted_memory_admits_host_c_head_and_status_explains_budget() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 8, 49_399_452_672, 0)?;
    let mut policy = store.snapshot()?.1;
    policy.cargo_build_jobs = Some(4);
    policy.rust_test_threads = Some(4);
    policy.memory_reserve_per_job_bytes = 3_000_000_000;
    policy.memory_limit_per_job_bytes = 8_000_000_000;
    policy
        .memory_per_job_by_class
        .insert("block".into(), 13_000_000_000);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let urgent = enqueue(
        &store,
        "urgent",
        "SWM-437",
        3,
        3,
        Some("must-fix"),
        &["cargo".into(), "build".into(), "-j4".into()],
    )?;
    let mut blocks = Vec::new();
    for index in 0..4 {
        blocks.push(enqueue(
            &store,
            &format!("block-{index}"),
            "SWM-437",
            1,
            1,
            Some("block"),
            &["cargo".into(), "build".into()],
        )?);
    }
    store.transaction(|state, config| {
        // Use the fixture policy independently of the outer leased test runner.
        for id in &blocks {
            let request = state.find_mut(id)?;
            request.caller_cargo_build_jobs = None;
            request.caller_rust_test_threads = None;
        }
        // An idle host estimates four jobs before the grant is recalculated.
        assert_eq!(
            admission_reservation(state, state.find(&blocks[3])?, config, 1)?,
            12_000_000_000
        );
        grant_memory_fixture(state, config, &urgent, 100, 100)?;
        for id in &blocks[..3] {
            grant_memory_fixture(state, config, id, 100, 100)?;
            let r = state.find(id)?;
            assert_eq!(r.memory_cargo_jobs, Some(1));
            assert_eq!(r.memory_reservation_bytes, Some(3_000_000_000));
            assert_eq!(r.memory_cap_bytes, Some(13_000_000_000));
            assert_eq!(
                r.lease_record.as_ref().and_then(|l| l.cargo_build_jobs),
                Some(1)
            );
        }
        assert_eq!(state.find(&urgent)?.memory_cargo_jobs, Some(4));
        assert_eq!(
            state.find(&urgent)?.memory_reservation_bytes,
            Some(12_000_000_000)
        );
        assert_eq!(state.memory_used(config), 21_000_000_000);
        let sample = HostSample {
            host: config.host.clone(),
            observed_at_ms: 100,
            memory_available_bytes: Some(51_800_000_000),
            memory_available_error: None,
            disk_available_bytes: 1_000_000,
            memory_pressure: crate::memory_pressure::MemoryPressure {
                full_avg60: Some(0.0),
                some_avg10: Some(0.0),
                swap_used_fraction: Some(0.0),
                swap_io_rate: Some(0.0),
                swap_io_window_pending: false,
            },
            load_one: 0.0,
        };
        assert_eq!(
            state.admission_reason(&blocks[3], config, Some(&sample), 100, 100)?,
            None
        );
        grant_memory_fixture(state, config, &blocks[3], 100, 100)?;
        assert_eq!(state.memory_used(config), 24_000_000_000);
        Ok(())
    })?;
    let report = status(&store)?;
    assert_eq!(report.memory_reserved_bytes, 24_000_000_000);
    assert_eq!(report.memory_budget_bytes, Some(49_399_452_672));
    let head = report
        .requests
        .iter()
        .find(|r| r.request_id == blocks[3])
        .ok_or_else(|| Error::new(ErrorCode::State, "missing head"))?;
    assert_eq!(head.trace.granted_jobs, Some(1));
    assert_eq!(
        head.trace.granted_memory_reservation_bytes,
        Some(3_000_000_000)
    );
    assert_eq!(head.memory_cap_bytes, Some(13_000_000_000));
    Ok(())
}

/// Provenance: SWM-444. Trace: FR-005-AC-4, FR-011-AC-7, FR-015-AC-8
#[test]
fn plain_policy_edits_admit_the_same_queued_worker_and_preserve_running_leases() -> Result<()> {
    for change_budget in [true, false] {
        let root = tempfile::tempdir()?;
        let store = lease_accounted_store(root.path(), 8, 7_000_000_000, 0)?;
        let mut policy = Config::read(&store.config_path)?;
        policy.cargo_build_jobs = Some(4);
        policy
            .memory_reserve_per_job_by_class
            .insert("block".into(), 1_250_000_000);
        policy.memory_limit_per_job_bytes = 8_000_000_000;
        let legacy = store.path.join("policy.json");
        std::fs::write(&legacy, serde_json::to_vec(&policy)?)?;
        let store = Store::open(&store.path, &legacy)?;
        let running = enqueue(
            &store,
            "running",
            "SWM-444",
            1,
            1,
            Some("block"),
            &["cargo".into(), "build".into(), "-j4".into()],
        )?;
        let waiting = enqueue(
            &store,
            "waiting",
            "SWM-444",
            1,
            1,
            Some("block"),
            &["cargo".into(), "build".into(), "-j4".into()],
        )?;
        let identity = Processes::self_identity()?;
        let mut leases = Vec::new();
        for id in [&running, &waiting] {
            let (generation, lease) = spawn_worker_with(&store, id, false, |claim, lease| {
                Ok((claim.generation, lease))
            })?
            .ok_or_else(|| Error::new(ErrorCode::State, "missing worker claim"))?;
            claim_spawned_worker(&store, id, &identity, generation)?;
            leases.push(lease);
        }
        schedule_queue(&store)?;
        let (before, _) = store.snapshot()?;
        assert_eq!(before.find(&running)?.phase, Phase::Running);
        assert_eq!(
            before.find(&running)?.memory_reservation_bytes,
            Some(5_000_000_000)
        );
        assert_eq!(
            before.find(&running)?.memory_cap_bytes,
            Some(32_000_000_000)
        );
        assert_eq!(before.find(&waiting)?.phase, Phase::Queued);
        assert_eq!(
            before.find(&waiting)?.reason.as_deref(),
            Some("memory_budget")
        );
        let durable = root.path().join(".ix/ix-build/policy.json");
        crate::writable::durable_policy(&durable, &store.path)?;
        assert!(!std::fs::symlink_metadata(&durable)?.is_symlink());
        assert_eq!(store.config_path, legacy);
        // A plain editor write after migration, using the existing scheduler's
        // Store and worker claims rather than replacing or restarting either.
        if change_budget {
            policy.memory_budget_bytes = Some(10_000_000_000);
        } else {
            policy
                .memory_reserve_per_job_by_class
                .insert("block".into(), 500_000_000);
            policy
                .memory_per_job_by_class
                .insert("block".into(), 2_000_000_000);
        }
        std::fs::write(&durable, serde_json::to_vec(&policy)?)?;
        schedule_queue(&store)?;
        let (after, config) = store.snapshot()?;
        let admitted = after.find(&waiting)?;
        assert_eq!(admitted.phase, Phase::Running);
        assert_eq!(admitted.worker, before.find(&waiting)?.worker);
        assert_eq!(
            admitted.worker_generation,
            before.find(&waiting)?.worker_generation
        );
        assert_eq!(
            admitted.memory_reservation_bytes,
            Some(if change_budget {
                5_000_000_000
            } else {
                2_000_000_000
            })
        );
        assert_eq!(
            admitted.memory_cap_bytes,
            Some(if change_budget {
                32_000_000_000
            } else {
                8_000_000_000
            })
        );
        assert_eq!(
            after.memory_used(&config),
            if change_budget {
                10_000_000_000
            } else {
                7_000_000_000
            }
        );
        assert_eq!(
            serde_json::to_value(after.find(&running)?)?,
            serde_json::to_value(before.find(&running)?)?
        );
    }
    Ok(())
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn grant_recomputes_class_reservations_and_explicit_jobs_keep_four() -> Result<()> {
    for explicit in [false, true] {
        let root = tempfile::tempdir()?;
        let store = lease_accounted_store(root.path(), 8, 49_399_452_672, 0)?;
        let mut policy = store.snapshot()?.1;
        policy.cargo_build_jobs = Some(4);
        policy.rust_test_threads = Some(4);
        policy.memory_reserve_per_job_bytes = 3_000_000_000;
        policy.memory_limit_per_job_bytes = 8_000_000_000;
        policy
            .memory_reserve_per_job_by_class
            .insert("block".into(), 2_000_000_000);
        policy
            .memory_per_job_by_class
            .insert("block".into(), 13_000_000_000);
        std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
        let mut command = vec!["cargo".into(), "build".into()];
        if explicit {
            command.push("-j4".into());
        }
        let id = enqueue(&store, "block", "SWM-437", 1, 1, Some("block"), &command)?;
        let other = enqueue(&store, "other", "SWM-437", 3, 0, None, &["true".into()])?;
        store.transaction(|state, config| {
            // Exercise an implicit request even when the test runner is leased
            // with CARGO_BUILD_JOBS set; the explicit case uses its -j4 argument.
            state.find_mut(&id)?.caller_cargo_build_jobs = None;
            grant_memory_fixture(state, config, &id, 100, 100)?;
            assert_eq!(state.find(&id)?.memory_cargo_jobs, Some(4));
            assert_eq!(
                state.find(&id)?.memory_reservation_bytes,
                Some(8_000_000_000)
            );
            assert_eq!(state.find(&id)?.memory_cap_bytes, Some(52_000_000_000));
            // Recreate the grant with pressure that did not exist at enqueue.
            state.find_mut(&id)?.phase = Phase::Queued;
            grant_memory_fixture(state, config, &other, 100, 100)?;
            grant_memory_fixture(state, config, &id, 100, 100)?;
            let r = state.find(&id)?;
            assert_eq!(r.memory_cargo_jobs, Some(if explicit { 4 } else { 1 }));
            assert_eq!(
                r.memory_reservation_bytes,
                Some(if explicit {
                    8_000_000_000
                } else {
                    2_000_000_000
                })
            );
            assert_eq!(
                r.memory_cap_bytes,
                Some(if explicit {
                    52_000_000_000
                } else {
                    13_000_000_000
                })
            );
            let mut args = r.command[1..].to_vec();
            assert_eq!(
                prepare_request_environment(config, r, &mut args, 8)
                    .record
                    .cargo_build_jobs,
                r.memory_cargo_jobs
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn oversized_effective_reservation_is_refused_before_enqueue_with_values() -> Result<()> {
    for (jobs, per_job, reservation) in [
        (4, 3_000_000_000, 12_000_000_000_u64),
        (1, 11_000_000_000, 11_000_000_000),
    ] {
        let root = tempfile::tempdir()?;
        let store = lease_accounted_store(root.path(), 8, 10_000_000_000, 0)?;
        let mut policy = store.snapshot()?.1;
        policy.cargo_build_jobs = Some(jobs);
        policy.memory_limit_per_job_bytes = 13_000_000_000;
        policy
            .memory_reserve_per_job_by_class
            .insert("block".into(), per_job);
        std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
        let error = enqueue(
            &store,
            "block",
            "SWM-437",
            1,
            1,
            Some("block"),
            &["cargo".into(), "build".into()],
        )
        .err()
        .ok_or_else(|| Error::new(ErrorCode::State, "oversized request queued"))?;
        let failure = error
            .failure
            .ok_or_else(|| Error::new(ErrorCode::State, "missing refusal"))?;
        assert_eq!(
            failure.diagnostic.code,
            Some(ix_build::wire::Code::RefusedMemoryBudget)
        );
        assert_eq!(
            failure.diagnostic.limit_value,
            Some(10_000_000_000_u64.into())
        );
        assert_eq!(failure.diagnostic.measured_value, Some(reservation.into()));
        assert_eq!(
            failure.diagnostic.measured_what,
            Some(format!(
                "memory reservation bytes; per_job_bytes={per_job}; effective_jobs={jobs}"
            ))
        );
        let (state, _) = store.snapshot()?;
        assert!(state.requests.is_empty());
        assert_eq!(state.events.len(), 1);
        assert_eq!(state.events[0].kind, "refused");
    }
    Ok(())
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn blocked_head_status_uses_current_reservation_and_preserves_bounded_backfill() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 8, 10_000_000_000, 0)?;
    let mut policy = store.snapshot()?.1;
    policy.cargo_build_jobs = Some(4);
    policy.memory_reserve_per_job_bytes = 3_000_000_000;
    policy.memory_limit_per_job_bytes = 8_000_000_000;
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let running = enqueue(
        &store,
        "running",
        "SWM-437",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j2".into()],
    )?;
    let head = enqueue(
        &store,
        "head",
        "SWM-437",
        1,
        1,
        Some("block"),
        &["cargo".into(), "build".into(), "-j2".into()],
    )?;
    let small = enqueue(
        &store,
        "small",
        "SWM-437",
        1,
        1,
        Some("block"),
        &["cargo".into(), "build".into(), "-j1".into()],
    )?;
    store.transaction(|state, config| {
        grant_memory_fixture(state, config, &running, 100, 100)?;
        let sample = HostSample {
            host: config.host.clone(),
            observed_at_ms: 100,
            memory_available_bytes: Some(51_800_000_000),
            memory_available_error: None,
            disk_available_bytes: 1_000_000,
            memory_pressure: crate::memory_pressure::MemoryPressure {
                full_avg60: Some(0.0),
                some_avg10: Some(0.0),
                swap_used_fraction: Some(0.0),
                swap_io_rate: Some(0.0),
                swap_io_window_pending: false,
            },
            load_one: 0.0,
        };
        assert_eq!(
            state.admission_reason(&head, config, Some(&sample), 100, 100)?,
            Some("memory_budget")
        );
        assert_eq!(
            state.admission_reason(&small, config, Some(&sample), 100, 100)?,
            None
        );
        state.find_mut(&head)?.enqueued_clock_ms = 0;
        Ok(())
    })?;
    let report = status_at(&store, 700_000, 700_000)?;
    assert_eq!(report.memory_reserved_bytes, 6_000_000_000);
    assert_eq!(report.memory_budget_bytes, Some(10_000_000_000));
    let row = report
        .requests
        .iter()
        .find(|r| r.request_id == head)
        .ok_or_else(|| Error::new(ErrorCode::State, "head missing"))?;
    assert_eq!(row.memory_needed_bytes, Some(6_000_000_000));
    assert_eq!(row.memory_free_budget_bytes, Some(4_000_000_000));
    let (state, config) = store.snapshot()?;
    let text = state
        .metrics
        .exposition(&state, &config, 700_000, 700_000)?;
    assert!(text.contains("ix_build_head_queued_seconds{host=\"your-build-host\"} 700\n"));
    assert!(
        text.contains(
            "ix_build_head_memory_reservation_bytes{host=\"your-build-host\"} 6000000000\n"
        )
    );
    Ok(())
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn reservation_clamps_to_one_job_and_live_available_grants_keep_live_accounting_with_caps()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = enqueue(
        &store,
        "live",
        "SWM-437",
        1,
        0,
        None,
        &["cargo".into(), "build".into()],
    )?;
    store.transaction(|state, config| {
        let mut accounted = config.clone();
        accounted.memory_admission = crate::config::MemoryAdmissionMode::LeaseAccounted;
        accounted.cargo_build_jobs = Some(4);
        accounted.memory_budget_bytes = Some(20_000_000_000);
        accounted.memory_reserve_per_job_bytes = 3_000_000_000;
        assert_eq!(
            admission_reservation(state, state.find(&id)?, &accounted, 8)?,
            3_000_000_000
        );
        grant_memory_fixture(state, config, &id, 100, 100)?;
        let r = state.find(&id)?;
        assert_eq!(r.memory_cap_bytes, Some(32_000_000_000));
        assert_eq!(r.memory_reservation_bytes, None);
        assert_eq!(
            r.lease_record.as_ref().and_then(|l| l.cargo_build_jobs),
            Some(4)
        );
        Ok(())
    })?;
    Ok(())
}

fn grant_memory_fixture(
    state: &mut crate::model::State,
    config: &Config,
    id: &RequestId,
    now: u64,
    clock: u64,
) -> Result<()> {
    let request = state.find_mut(id)?;
    request.worker = Some(Processes::self_identity()?);
    request.worker_generation = 1;
    grant_request(state, config, id, now, clock)
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn newly_impossible_head_is_terminally_refused_when_pressure_falls() -> Result<()> {
    for (budget, class_cap, expected) in [
        (
            10_000_000_000,
            None,
            ix_build::wire::Code::RefusedMemoryBudget,
        ),
        (
            49_399_452_672,
            Some(16_000_000_000),
            ix_build::wire::Code::RefusedClassCap,
        ),
    ] {
        let root = tempfile::tempdir()?;
        let store = lease_accounted_store(root.path(), 8, budget, 0)?;
        let mut policy = store.snapshot()?.1;
        policy.cargo_build_jobs = Some(4);
        policy.memory_reserve_per_job_bytes = 3_000_000_000;
        policy.memory_limit_per_job_bytes = 8_000_000_000;
        if let Some(cap) = class_cap {
            policy.memory_cap_by_class.insert("block".into(), cap);
        }
        std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
        let prior = enqueue(&store, "prior", "SWM-437", 3, 0, None, &["true".into()])?;
        store.transaction(|state, config| grant_memory_fixture(state, config, &prior, 100, 100))?;
        let head = enqueue(
            &store,
            "head",
            "SWM-437",
            1,
            1,
            Some("block"),
            &["cargo".into(), "build".into()],
        )?;
        let next = enqueue(
            &store,
            "next",
            "SWM-437",
            1,
            1,
            Some("point"),
            &["cargo".into(), "build".into(), "-j1".into()],
        )?;
        store.transaction(|state, config| {
            assert_eq!(state.find(&head)?.memory_cargo_jobs, Some(1));
            state.finish(
                &prior,
                Completion {
                    code: Some(0),
                    ..Completion::default()
                },
                config,
                200,
                200,
            )
        })?;
        if class_cap.is_some() {
            // Lower policy below ONE job; larger counts now fit by reduction.
            policy
                .memory_cap_by_class
                .insert("block".into(), 7_000_000_000);
            std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
        }
        schedule_queue(&store)?;
        let report = status(&store)?;
        let head = report
            .requests
            .iter()
            .find(|r| r.request_id == head)
            .ok_or_else(|| Error::new(ErrorCode::State, "missing head"))?;
        assert_eq!(head.state, "failed");
        assert_eq!(head.trace.lifecycle_state, "refused");
        assert_eq!(head.trace.diagnostic.code, Some(expected));
        assert!(head.started_at_ms.is_none());
        assert!(
            head.trace
                .diagnostic
                .message
                .as_deref()
                .is_some_and(|m| m.contains(&format!("request={} ", head.request_id.0)))
        );
        let event = report
            .events
            .iter()
            .find(|e| e.request_id == head.request_id && e.kind == "refused")
            .ok_or_else(|| Error::new(ErrorCode::State, "missing refusal event"))?;
        assert_eq!(event.trace.diagnostic.code, Some(expected));
        let (state, config) = store.snapshot()?;
        assert_eq!(state.next(&config, clock_ms()?).map(|r| &r.id), Some(&next));
    }
    Ok(())
}

/// Provenance: SWM-437. Trace: FR-005-AC-1, FR-005-AC-8, FR-015-AC-8
#[test]
fn bounded_memory_backfill_admits_granted_jobs_without_overcommitting() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 8, 15_000_000_000, 0)?;
    let mut policy = store.snapshot()?.1;
    policy.cargo_build_jobs = Some(4);
    policy.memory_reserve_per_job_bytes = 3_000_000_000;
    policy.memory_limit_per_job_bytes = 8_000_000_000;
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let running = enqueue(
        &store,
        "running",
        "SWM-437",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j2".into()],
    )?;
    let head = enqueue(
        &store,
        "head",
        "SWM-437",
        1,
        1,
        Some("block"),
        &["cargo".into(), "build".into(), "-j4".into()],
    )?;
    let small = enqueue(
        &store,
        "small",
        "SWM-437",
        1,
        0,
        None,
        &["cargo".into(), "build".into()],
    )?;
    let overflow = enqueue(
        &store,
        "overflow",
        "SWM-437",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j2".into()],
    )?;
    let fence = claim_worker(&store, &small, &Processes::self_identity()?)?
        .ok_or_else(|| Error::new(ErrorCode::State, "missing backfill worker"))?;
    let (clock, sample) = store.transaction(|state, config| {
        state.find_mut(&small)?.caller_cargo_build_jobs = None;
        grant_memory_fixture(state, config, &running, 100, 100)?;
        let clock = state.find(&head)?.enqueued_clock_ms;
        let sample = HostSample {
            host: config.host.clone(),
            observed_at_ms: 100,
            memory_available_bytes: Some(51_800_000_000),
            memory_available_error: None,
            disk_available_bytes: 1_000_000,
            memory_pressure: crate::memory_pressure::MemoryPressure {
                full_avg60: Some(0.0),
                some_avg10: Some(0.0),
                swap_used_fraction: Some(0.0),
                swap_io_rate: Some(0.0),
                swap_io_window_pending: false,
            },
            load_one: 0.0,
        };
        assert_eq!(
            state.find(&small)?.memory_reservation_bytes,
            Some(12_000_000_000)
        );
        assert_eq!(
            admission_reservation(state, state.find(&small)?, config, 2)?,
            6_000_000_000
        );
        assert_eq!(
            state.admission_reason(&head, config, Some(&sample), 100, clock)?,
            Some("memory_budget")
        );
        assert_eq!(
            state.admission_reason(&small, config, Some(&sample), 100, clock)?,
            None
        );
        let deadline = clock + (u64::from(config.max_priority()) + 1) * config.aging_ms;
        assert_eq!(
            state.admission_reason(&small, config, Some(&sample), 100, deadline - 1)?,
            None
        );
        assert_eq!(
            state.admission_reason(&small, config, Some(&sample), 100, deadline)?,
            Some("fifo_or_priority_reservation")
        );
        Ok((clock, sample))
    })?;
    assert!(matches!(
        admit_worker_at(
            &store,
            &small,
            &fence,
            &AtomicBool::new(false),
            100,
            clock,
            |_, _| Some(sample.clone())
        )?,
        Admission::Granted
    ));
    let (state, config) = store.snapshot()?;
    assert_eq!(state.find(&head)?.phase, Phase::Queued);
    assert_eq!(state.find(&small)?.phase, Phase::Running);
    assert_eq!(state.find(&small)?.memory_cargo_jobs, Some(2));
    assert_eq!(
        state.find(&small)?.memory_reservation_bytes,
        Some(6_000_000_000)
    );
    assert_eq!(state.find(&small)?.memory_cap_bytes, Some(16_000_000_000));
    assert_eq!(state.memory_used(&config), 12_000_000_000);
    assert_eq!(config.memory_budget_bytes, Some(15_000_000_000));
    assert_eq!(
        state.admission_reason(&overflow, &config, Some(&sample), 100, clock)?,
        Some("fifo_or_priority_reservation")
    );
    assert_eq!(state.find(&overflow)?.phase, Phase::Queued);
    Ok(())
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn backfill_candidate_that_outgrows_class_cap_is_refused_without_poisoning_queue() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 8, 15_000_000_000, 0)?;
    let mut policy = store.snapshot()?.1;
    policy.cargo_build_jobs = Some(4);
    policy.memory_reserve_per_job_bytes = 3_000_000_000;
    policy.memory_limit_per_job_bytes = 8_000_000_000;
    policy
        .memory_cap_by_class
        .insert("point".into(), 8_000_000_000);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    let running = enqueue(
        &store,
        "running",
        "SWM-437",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j2".into()],
    )?;
    let filler = enqueue(&store, "filler", "SWM-437", 1, 0, None, &["true".into()])?;
    store.transaction(|state, config| {
        grant_memory_fixture(state, config, &running, now_ms()?, clock_ms()?)?;
        grant_memory_fixture(state, config, &filler, now_ms()?, clock_ms()?)
    })?;
    let head = enqueue(
        &store,
        "head",
        "SWM-437",
        1,
        1,
        Some("block"),
        &["cargo".into(), "build".into(), "-j4".into()],
    )?;
    let impossible = enqueue(
        &store,
        "impossible",
        "SWM-437",
        1,
        0,
        Some("point"),
        &["cargo".into(), "build".into()],
    )?;
    let small = enqueue(
        &store,
        "small",
        "SWM-437",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j1".into()],
    )?;
    let identity = Processes::self_identity()?;
    let mut leases = Vec::new();
    for id in [&impossible, &small] {
        let (generation, lease) = spawn_worker_with(&store, id, false, |claim, lease| {
            Ok((claim.generation, lease))
        })?
        .ok_or_else(|| Error::new(ErrorCode::State, "missing backfill claim"))?;
        claim_spawned_worker(&store, id, &identity, generation)?;
        leases.push(lease);
    }
    store.transaction(|state, config| {
        assert_eq!(state.find(&impossible)?.memory_cargo_jobs, Some(1));
        state.finish(
            &filler,
            Completion {
                code: Some(0),
                ..Completion::default()
            },
            config,
            now_ms()?,
            clock_ms()?,
        )
    })?;
    // A class ceiling that fits even one job is reduced rather than refused.
    policy
        .memory_cap_by_class
        .insert("point".into(), 7_000_000_000);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    schedule_queue(&store)?;
    let (state, config) = store.snapshot()?;
    assert_eq!(state.find(&head)?.phase, Phase::Queued);
    let refused = state.find(&impossible)?;
    assert_eq!(refused.phase, Phase::Failed);
    assert_eq!(refused.trace.lifecycle_state, "refused");
    assert_eq!(
        refused.trace.diagnostic.code,
        Some(ix_build::wire::Code::RefusedClassCap)
    );
    assert!(refused.started_at_ms.is_none());
    assert_eq!(state.find(&small)?.phase, Phase::Running);
    assert_eq!(state.find(&small)?.memory_cargo_jobs, Some(1));
    assert_eq!(state.memory_used(&config), 9_000_000_000);
    assert_eq!(config.memory_budget_bytes, Some(15_000_000_000));
    Ok(())
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn status_and_scrape_survive_overflowing_and_over_cap_queued_reservations() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 8, 49_399_452_672, 0)?;
    let id = enqueue(
        &store,
        "head",
        "SWM-437",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j4".into()],
    )?;
    let mut policy = store.snapshot()?.1;
    policy.memory_reserve_per_job_bytes = u64::MAX;
    policy.memory_limit_per_job_bytes = u64::MAX;
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    for (stored_reservation, stored_cap) in [
        (Some(10_000_000_000), Some(20_000_000_000)),
        (None, Some(20_000_000_000)),
        (None, None),
    ] {
        store.transaction(|state, config| {
            let request = state.find_mut(&id)?;
            request.memory_reservation_bytes = stored_reservation;
            request.memory_cap_bytes = stored_cap;
            assert_eq!(
                admission_reservation(state, state.find(&id)?, config, 1)?,
                u64::MAX
            );
            Ok(())
        })?;
        let report = status(&store)?;
        assert_eq!(report.requests.len(), 1);
        assert_eq!(report.requests[0].memory_needed_bytes, Some(u64::MAX));
        let text = metrics(&store)?;
        assert!(text.contains("ix_build_head_queued_seconds{"));
        assert!(text.contains("ix_build_memory_budget_total_bytes{"));
        let measured = metric_value(
            &text,
            "ix_build_head_memory_reservation_bytes{host=\"your-build-host\"} ",
        )
        .ok_or_else(|| Error::new(ErrorCode::State, "missing fitted reservation"))?
        .parse::<f64>()
        .map_err(|e| Error::new(ErrorCode::State, e.to_string()))?;
        assert_eq!(measured, u64::MAX as f64);
    }
    policy.memory_reserve_per_job_bytes = 4_000_000_000;
    policy.memory_limit_per_job_bytes = 8_000_000_000;
    policy
        .memory_cap_by_class
        .insert("periodic".into(), 8_000_000_000);
    std::fs::write(&store.config_path, serde_json::to_vec(&policy)?)?;
    assert!(estimate_memory_lease(&policy, "periodic", 4).is_err());
    assert_eq!(
        status(&store)?.requests[0].memory_needed_bytes,
        Some(4_000_000_000)
    );
    assert!(
        metrics(&store)?.contains(
            "ix_build_head_memory_reservation_bytes{host=\"your-build-host\"} 4000000000\n"
        )
    );
    Ok(())
}

/// Provenance: SWM-606. Trace: FR-011-AC-7.
#[test]
fn temporary_directory_ignores_empty_and_incomplete_git_markers() -> Result<()> {
    let root = tempfile::tempdir_in("/tmp")?;
    let root = root.path().canonicalize()?;
    let store = store(&root)?;
    let id = queued(&store)?;
    let (state, policy) = store.snapshot()?;
    let request = state.find(&id)?;
    let marker = root.join(".git");
    let expected = request_tmp_directory(&policy, request)?;
    assert!(expected.starts_with(&root));
    std::fs::create_dir(&marker)?;
    for incomplete in [false, true] {
        if incomplete {
            std::fs::write(marker.join("config"), "[core]\n")?;
        }
        assert_eq!(worktree_git_marker(&expected), None);
        let mut command = Command::new("/usr/bin/env");
        apply_target_environment(&mut command, &policy, request)?;
        assert_eq!(request_tmp_directory(&policy, request)?, expected);
        assert!(
            command
                .get_envs()
                .any(|(key, value)| { key == "TMPDIR" && value == Some(expected.as_os_str()) })
        );
    }
    std::fs::remove_dir_all(&marker)?;
    for contents in ["", "not a gitdir: file", "gitdir: \n"] {
        std::fs::write(&marker, contents)?;
        assert_eq!(worktree_git_marker(&expected), None);
        assert_eq!(request_tmp_directory(&policy, request)?, expected);
    }
    std::fs::remove_file(&marker)?;
    nix::unistd::mkfifo(&marker, nix::sys::stat::Mode::S_IRUSR).map_err(std::io::Error::from)?;
    assert_eq!(worktree_git_marker(&expected), None);
    Ok(())
}

/// Provenance: SWM-606. Trace: FR-011-AC-7.
#[test]
fn temporary_directory_ignores_read_only_empty_git_marker() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir_in("/tmp")?;
    let root = root.path().canonicalize()?;
    let store = store(&root)?;
    let id = queued(&store)?;
    let (state, policy) = store.snapshot()?;
    let request = state.find(&id)?;
    let marker = root.join(".git");
    std::fs::create_dir(&marker)?;
    std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o555))?;
    let mut command = Command::new("/usr/bin/env");
    apply_target_environment(&mut command, &policy, request)?;
    let tmp = request_tmp_directory(&policy, request)?;
    assert!(tmp.starts_with(&root));
    assert!(tmp.is_dir());
    assert_eq!(worktree_git_marker(&tmp), None);
    assert_eq!(std::fs::read_dir(&marker)?.count(), 0);
    assert!(
        command
            .get_envs()
            .any(|(key, value)| { key == "TMPDIR" && value == Some(tmp.as_os_str()) })
    );
    Ok(())
}

/// Provenance: SWM-606. Trace: FR-011-AC-7.
#[test]
fn temporary_directory_preserves_git_safeguard_and_names_both_markers() -> Result<()> {
    let root = tempfile::tempdir_in("/tmp")?;
    let primary = root.path().join("primary");
    let fallback = root.path().join("fallback");
    let primary_marker = primary.join(".git");
    let fallback_marker = fallback.join(".git");
    std::fs::create_dir_all(&primary_marker)?;
    std::fs::write(primary_marker.join("HEAD"), "ref: refs/heads/main\n")?;
    std::fs::create_dir(&fallback)?;
    assert_eq!(
        default_tmp_directory(primary.join("tmp"), fallback.join("tmp"))?,
        fallback.join("tmp")
    );
    std::fs::write(&fallback_marker, "gitdir: /repo/.git/worktrees/topic\n")?;
    assert_eq!(
        worktree_git_marker(&fallback.join("tmp")),
        Some(fallback_marker.clone())
    );
    let error = default_tmp_directory(primary.join("tmp"), fallback.join("tmp"))
        .err()
        .ok_or_else(|| Error::new(ErrorCode::State, "expected Git refusal"))?;
    assert_eq!(error.code, ErrorCode::TargetUnavailable);
    let message = error.to_string();
    for path in [&primary_marker, &fallback_marker] {
        assert!(message.contains(&path.display().to_string()), "{message}");
    }
    assert!(message.contains("caller TMPDIR does not override per-request isolation"));
    assert!(message.contains("policy.tmpdir"));
    std::fs::write(&fallback_marker, b"gitdir: /repo/\xff/worktree\n")?;
    assert_eq!(
        worktree_git_marker(&fallback.join("tmp")),
        Some(fallback_marker)
    );
    Ok(())
}

/// Provenance: SWM-606. Trace: FR-011-AC-7.
#[test]
fn temporary_directory_finds_real_repository_above_placeholder() -> Result<()> {
    let root = tempfile::tempdir_in("/tmp")?;
    let marker = root.path().join(".git");
    std::fs::create_dir_all(&marker)?;
    std::fs::write(marker.join("HEAD"), "ref: refs/heads/main\n")?;
    let nested = root.path().join("nested");
    std::fs::create_dir_all(nested.join(".git"))?;
    assert_eq!(
        worktree_git_marker(&nested.join("not-created-yet")),
        Some(marker)
    );
    Ok(())
}

/// Provenance: SWM-469, SWM-606. Trace: FR-011-AC-7
#[test]
fn temporary_directory_is_short_outside_worktree_and_override_is_honored() -> Result<()> {
    use std::os::unix::net::UnixListener;
    let root = tempfile::tempdir_in("/var/tmp")?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let (state, mut policy) = store.snapshot()?;
    let mut request = state.find(&id)?.clone();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(repo.join(".git"))?;
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n")?;
    policy.disk_path = repo.clone();
    request.cwd = repo.clone();
    request.caller_cargo_target_dir = Some(repo.join("target").to_string_lossy().into_owned());
    let mut command = Command::new("/usr/bin/env");
    apply_target_environment(&mut command, &policy, &request)?;
    let tmp = request_tmp_directory(&policy, &request)?.canonicalize()?;
    assert!(!tmp.starts_with(&repo));
    assert!(tmp.as_os_str().len() < 90);
    let socket = tmp.join("fixture.sock");
    let listener = UnixListener::bind(&socket)?;
    drop(listener);
    std::fs::remove_file(socket)?;
    let override_path = root.path().join("override");
    policy.tmpdir = Some(override_path.clone());
    apply_target_environment(&mut command, &policy, &request)?;
    let output = command.output()?;
    let expected_override = override_path.canonicalize()?;
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == format!("TMPDIR={}", expected_override.display()))
    );

    Ok(())
}

/// Provenance: SWM-412. Trace: FR-005-AC-4
#[test]
fn supervision_names_missing_bus_and_cgroup_resources() -> Result<()> {
    let root = tempfile::tempdir()?;
    let runtime = root.path().join("runtime");
    let cgroup = root.path().join("cgroup");
    std::fs::create_dir_all(&runtime)?;
    std::fs::create_dir_all(&cgroup)?;
    assert!(
        memory_backend_resources(&runtime, &cgroup)
            .contains(&runtime.join("bus").display().to_string())
    );
    std::fs::write(runtime.join("bus"), b"fixture")?;
    assert!(
        memory_backend_resources(&runtime, &cgroup)
            .contains(&cgroup.join("cgroup.controllers").display().to_string())
    );
    Ok(())
}

/// Provenance: SWM-506. Trace: FR-005-AC-4, FR-015-AC-8
#[trace("FR-005-AC-4")]
#[test]
fn explicit_memory_is_bounded_in_both_admission_modes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 4, 100_000_000_000, 0)?;
    let mut config = Config::read(&store.config_path)?;
    config.max_request_memory = Some(2_000_000_000);
    config.memory_admission = crate::config::MemoryAdmissionMode::LiveAvailable;
    config.memory_budget_bytes = Some(500_000_000);
    config.memory_cap_overcommit_percent = 200;
    config.memory_reserve_bytes = 0;
    config.memory_available_floor_bytes = 0;
    std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
    let command = vec!["/usr/bin/true".to_owned()];
    let live_id = enqueue_with_memory(
        &store,
        "owner",
        "TEST",
        1,
        0,
        Some("point"),
        &command,
        Some(1_000_000_000),
    )?;
    let live_request = store.snapshot()?.0.find(&live_id)?.clone();
    assert_eq!(live_request.memory_cap_bytes, Some(1_000_000_000));
    assert_eq!(live_request.memory_reservation_bytes, Some(1_000_000_000));
    assert_eq!(
        live_request.trace.requested_memory_bytes,
        Some(1_000_000_000)
    );
    let fence = claim_worker(&store, &live_id, &Processes::self_identity()?)?
        .ok_or_else(|| Error::new(ErrorCode::State, "live worker claim missing"))?;
    assert!(matches!(
        admit_at(&store, &live_id, &fence, TestClock::new()?)?,
        Admission::Granted
    ));
    assert_eq!(store.snapshot()?.0.find(&live_id)?.phase, Phase::Running);

    let error = enqueue_with_memory(
        &store,
        "owner",
        "TEST",
        1,
        0,
        Some("point"),
        &command,
        Some(1_000_000_001),
    )
    .err()
    .ok_or_else(|| Error::new(ErrorCode::State, "live ceiling refusal absent"))?;
    let failure = error
        .failure
        .ok_or_else(|| Error::new(ErrorCode::State, "missing diagnostic"))?;
    assert_eq!(
        failure.diagnostic.limit_key.as_deref(),
        Some("policy.max_request_memory")
    );
    assert_eq!(
        failure.diagnostic.limit_value,
        Some(1_000_000_000_u64.into())
    );
    assert_eq!(
        failure.diagnostic.measured_value,
        Some(1_000_000_001_u64.into())
    );

    config.memory_admission = crate::config::MemoryAdmissionMode::LeaseAccounted;
    std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
    let accounted_id = enqueue_with_memory(
        &store,
        "owner",
        "TEST",
        1,
        0,
        Some("point"),
        &command,
        Some(400_000_000),
    )?;
    assert_eq!(
        store.snapshot()?.0.find(&accounted_id)?.memory_cap_bytes,
        Some(400_000_000)
    );
    let error = enqueue_with_memory(
        &store,
        "owner",
        "TEST",
        1,
        0,
        Some("point"),
        &command,
        Some(600_000_000),
    )
    .err()
    .ok_or_else(|| Error::new(ErrorCode::State, "accounted budget refusal absent"))?;
    let failure = error
        .failure
        .ok_or_else(|| Error::new(ErrorCode::State, "missing diagnostic"))?;
    assert_eq!(
        failure.diagnostic.limit_key.as_deref(),
        Some("policy.memory_budget_bytes")
    );
    assert_eq!(failure.diagnostic.limit_value, Some(500_000_000_u64.into()));
    Ok(())
}

/// Provenance: SWM-494. Trace: FR-005-AC-4
#[test]
fn owner_status_and_metrics_expose_counts_ages_and_zero_samples() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let command = vec!["/usr/bin/true".to_owned()];
    let a = enqueue(&store, "owner-a", "TEST", 1, 0, None, &command)?;
    let b = enqueue(&store, "owner-b", "TEST", 1, 0, None, &command)?;
    store.transaction(|state, _| {
        state.find_mut(&a)?.phase = Phase::Running;
        state.find_mut(&a)?.worker = Some(ProcessIdentity {
            pid: u32::MAX - 2,
            started_seconds: 1,
        });
        state.find_mut(&a)?.started_at_ms = Some(100);
        state.find_mut(&a)?.worker_generation = 1;
        state.find_mut(&a)?.started_clock_ms = Some(100);
        state.find_mut(&b)?.enqueued_clock_ms = 100;
        Ok(())
    })?;
    let report = status_at(&store, now_ms()?, 2100)?;
    assert_eq!(report.running_by_owner.get("owner-a"), Some(&1));
    assert_eq!(report.queued_by_owner.get("owner-b"), Some(&1));
    assert_eq!(
        report.oldest_queued_seconds_by_owner.get("owner-b"),
        Some(&2.0)
    );
    let text = metrics_at(&store, now_ms()?, 2100)?;
    for line in [
        "ix_build_owner_running{host=\"your-build-host\",owner=\"owner-a\"} 1",
        "ix_build_owner_running{host=\"your-build-host\",owner=\"owner-b\"} 0",
        "ix_build_owner_queued{host=\"your-build-host\",owner=\"owner-a\"} 0",
        "ix_build_owner_queued{host=\"your-build-host\",owner=\"owner-b\"} 1",
    ] {
        assert!(text.lines().any(|actual| actual == line), "missing {line}");
    }
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-559.
#[test]
fn automatic_and_legacy_caps_obey_the_default_request_bound_with_numeric_refusals() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    store.transaction(|state, original| {
        let mut config = original.clone();
        config.total_memory_bytes = 64_000_000_000;
        config.memory_reserve_bytes = 12_000_000_000;
        config.memory_budget_bytes = Some(52_000_000_000);
        config.max_request_memory = None;
        config.memory_limit_per_job_bytes = 52_000_000_000;
        let error = estimate_memory_lease(&config, "periodic", 1)
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "oversized cap accepted"))?;
        let failure = crate::diagnostics::unscoped(&error, id.0.clone());
        assert_eq!(
            failure.diagnostic.limit_value,
            Some(26_000_000_000_u64.into())
        );
        assert_eq!(
            failure.diagnostic.measured_value,
            Some(52_000_000_000_u64.into())
        );
        assert!(refuse_impossible_request(state, &config, &id, 100, 100)?);
        assert!(state.find(&id)?.phase.terminal());
        assert_eq!(state.find(&id)?.trace.lifecycle_state, "refused");
        let mut legacy = state.find(&id)?.clone();
        legacy.memory_cap_bytes = Some(52_000_000_000);
        legacy.memory_parallelism = None;
        assert!(admission_memory_cap(&legacy, &config, 1).is_err());
        config.max_request_memory = Some(52_000_000_000);
        assert_eq!(admission_memory_cap(&legacy, &config, 1)?, 52_000_000_000);
        Ok(())
    })?;
    Ok(())
}

/// Trace: FR-005-AC-4, FR-011-AC-7. Provenance: SWM-559.
#[test]
fn generated_defaults_fit_automatic_builds_within_the_request_ceiling() -> Result<()> {
    for (cores, ram, jobs, cap) in [
        (16, 64_000_000_000, 3, 24_000_000_000),
        (32, 20_000_000_000, 1, 7_500_000_000),
        (2, 1_000_000_000, 1, 375_000_000),
    ] {
        let mut config = Config::default();
        config.apply_hardware(cores, ram)?;
        config.validate()?;
        for args in [
            vec!["cargo".into(), "build".into()],
            vec!["cargo".into(), "build".into(), "-j4".into()],
        ] {
            let (granted, _, parallelism) =
                resolve_build_parallelism(&config, &args, None, None, 1, 1);
            assert_eq!(granted, Some(jobs));
            assert_eq!(
                estimate_memory_lease(&config, "periodic", parallelism)?,
                cap
            );
            assert!(cap <= config.request_memory_cap().unwrap_or(0));
        }
    }
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-559.
#[test]
fn explicit_reservations_are_not_replaced_by_per_job_estimates_on_refusal() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = lease_accounted_store(root.path(), 4, 10_000_000_000, 0)?;
    let mut config = Config::read(&store.config_path)?;
    config.memory_reserve_per_job_bytes = 3_000_000_000;
    config.memory_limit_per_job_bytes = 8_000_000_000;
    config.max_request_memory = Some(10_000_000_000);
    std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
    let id = enqueue_with_memory(
        &store,
        "explicit",
        "SWM-559",
        1,
        0,
        None,
        &["cargo".into(), "build".into(), "-j4".into()],
        Some(2_000_000_000),
    )?;
    store.transaction(|state, config| {
        assert!(!refuse_impossible_request(state, config, &id, 100, 100)?);
        grant_memory_fixture(state, config, &id, 100, 100)?;
        assert_eq!(state.find(&id)?.memory_cap_bytes, Some(2_000_000_000));
        assert_eq!(
            state.find(&id)?.memory_reservation_bytes,
            Some(2_000_000_000)
        );
        Ok(())
    })?;
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-559.
#[test]
fn oversized_nonhead_requests_cannot_abort_queue_observation_transactions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut config = Config::read(&store.config_path)?;
    config.max_request_memory = Some(26_000_000_000);
    config.memory_limit_per_job_bytes = 2_000_000_000;
    config.memory_reserve_per_job_bytes = 1_000_000_000;
    config
        .memory_per_job_by_class
        .insert("point".into(), 52_000_000_000);
    std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
    let head = queued(&store)?;
    let later = enqueue(
        &store,
        "later",
        "SWM-559",
        1,
        0,
        Some("point"),
        &["true".into()],
    )?;
    let sample_path = config
        .sample_file
        .as_ref()
        .ok_or_else(|| Error::new(ErrorCode::State, "missing sample file"))?;
    let mut sample = config.sample(now_ms()?)?;
    sample.load_one = config.maximum_load + 1.0;
    std::fs::write(sample_path, serde_json::to_vec(&sample)?)?;
    schedule_queue(&store)?;
    let (state, _) = store.snapshot()?;
    assert_eq!(state.find(&head)?.phase, Phase::Queued);
    assert_eq!(state.find(&later)?.phase, Phase::Queued);
    let blocks = &state.find(&later)?.trace.blocked_reasons;
    let invalid = blocks
        .iter()
        .find(|b| b.reason == "memory_request_invalid")
        .ok_or_else(|| {
            Error::new(
                ErrorCode::State,
                "missing numeric invalid-request observation",
            )
        })?;
    assert_eq!(
        (invalid.value, invalid.limit),
        (52_000_000_000.0, 26_000_000_000.0)
    );
    assert!(state.events.iter().any(|event| event.kind == "blocked"));
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-559.
#[test]
fn aggregate_status_does_not_claim_enforcement_for_unrecorded_running_leases() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    assert!(
        status(&store)?.memory_slice_status.contains("not enforced") || !cfg!(target_os = "linux")
    );
    let id = queued(&store)?;
    store.transaction(|state, config| {
        grant_memory_fixture(state, config, &id, 100, 100)?;
        state.find_mut(&id)?.lease_record = None;
        Ok(())
    })?;
    assert!(status(&store)?.memory_slice_status.contains("not enforced"));
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-564.
#[test]
fn memory_ceiling_fits_jobs_from_cli_environment_and_defaults_and_launches_them() -> Result<()> {
    for (ceiling, per_job, granted) in [
        (26_000_000_000, 10_000_000_000, 2),
        (25_769_000_000, 8_000_000_000, 3),
        (22_932_968_448, 8_000_000_000, 2),
    ] {
        let config = Config {
            max_request_memory: Some(ceiling),
            memory_limit_per_job_bytes: per_job,
            cargo_build_jobs: Some(4),
            rust_test_threads: Some(4),
            ..Config::default()
        };
        for (args, env) in [
            (
                vec!["cargo", "test", "-j", "4", "--", "--test-threads=4"],
                None,
            ),
            (
                vec!["cargo", "test", "-j4", "--", "--test-threads", "4"],
                None,
            ),
            (vec!["cargo", "build", "--jobs=4"], None),
            (vec!["cargo", "build", "-j=4"], None),
            (vec!["cargo", "build", "--jobs", "4"], None),
            (
                vec!["cargo", "nextest", "run", "-j4", "--test-threads=4"],
                None,
            ),
            (
                vec!["cargo", "nextest", "run", "--test-threads", "4"],
                Some("4"),
            ),
            (
                vec![
                    "env",
                    "TMPDIR=/var/tmp",
                    "cargo",
                    "test",
                    "-j4",
                    "--",
                    "--test-threads=4",
                ],
                None,
            ),
            (
                vec![
                    "env",
                    "-u",
                    "CARGO_BUILD_JOBS",
                    "CARGO_BUILD_JOBS=4",
                    "RUST_TEST_THREADS=4",
                    "cargo",
                    "nextest",
                    "run",
                    "--test-threads=4",
                ],
                Some("8"),
            ),
            (vec!["cargo", "build"], Some("4")),
            (vec!["cargo", "build"], None),
            (vec!["cargo", "build", "-j4", "--jobs=4"], None),
        ] {
            let command: Vec<String> = args.into_iter().map(str::to_owned).collect();
            let (jobs, threads, parallelism) =
                resolve_memory_parallelism(&config, "block", false, &command, env, Some("4"), 1, 1);
            assert_eq!(jobs, Some(granted));
            assert_eq!(threads, Some(granted));
            assert_eq!(
                estimate_memory_lease(&config, "block", parallelism)?,
                u64::from(granted) * per_job
            );
            let root = tempfile::tempdir()?;
            let store = store(root.path())?;
            let id = queued(&store)?;
            let mut request = store.transaction(|state, _| Ok(state.find(&id)?.clone()))?;
            request.command = command.clone();
            request.memory_parallelism = Some(parallelism);
            request.memory_cargo_jobs = jobs;
            request.memory_rust_test_threads = threads;
            request.caller_cargo_build_jobs = env.map(str::to_owned);
            request.caller_rust_test_threads = Some("4".into());
            let mut arguments = command[1..].to_vec();
            let prepared = prepare_request_environment(&config, &request, &mut arguments, 1);
            assert_eq!(prepared.cargo_build_jobs_env, Some(granted.to_string()));
            assert_eq!(prepared.rust_test_threads_env, Some(granted.to_string()));
            let mut launched = vec![command[0].clone()];
            launched.extend(arguments);
            let invocation = cargo_invocation(
                &launched,
                prepared.cargo_build_jobs_env.as_deref(),
                prepared.rust_test_threads_env.as_deref(),
            )
            .ok_or_else(|| Error::new(ErrorCode::State, "missing Cargo invocation"))?;
            assert_eq!(invocation.jobs, Some(granted.to_string()).as_deref());
            assert_eq!(invocation.threads, Some(granted.to_string()).as_deref());
            assert!(
                !launched[invocation.index + 1..]
                    .iter()
                    .any(|arg| arg == "4" || arg.ends_with("=4") || arg == "-j4"),
                "{launched:?}"
            );
        }
    }
    Ok(())
}

/// Trace: FR-005-AC-1. Provenance: SWM-558.
#[test]
fn memory_mode_status_and_metrics_separate_budget_caps_and_measured_usage() -> Result<()> {
    for mode in [
        crate::config::MemoryAdmissionMode::LiveAvailable,
        crate::config::MemoryAdmissionMode::LeaseAccounted,
    ] {
        let root = tempfile::tempdir()?;
        let store = lease_accounted_store(root.path(), 4, 52_000_000_000, 0)?;
        let id = queued(&store)?;
        let mut config = Config::read(&store.config_path)?;
        config.memory_admission = mode;
        config.max_request_memory = Some(26_000_000_000);
        config.memory_cap_overcommit_percent = 150;
        config.memory_expected_peak_percent = 75;
        std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
        store.transaction(|state, _| {
            let request = state.find_mut(&id)?;
            request.phase = Phase::Running;
            request.worker = Some(ProcessIdentity {
                pid: u32::MAX - 1,
                started_seconds: 1,
            });
            request.worker_generation = 1;
            request.started_at_ms = Some(now_ms()?);
            request.started_clock_ms = Some(clock_ms()?);
            request.memory_cap_bytes = Some(20_000_000_000);
            request.memory_reservation_bytes = Some(3_000_000_000);
            request.lease_record = Some(LeaseRecord {
                latest_memory_sample: Some(crate::model::MemorySample {
                    bytes: 1_234_567_890,
                    metric: crate::model::MemoryMetric::Rss,
                    contributors: Vec::new(),
                }),
                ..LeaseRecord::default()
            });
            Ok(())
        })?;
        let report = status(&store)?;
        let accounted = mode == crate::config::MemoryAdmissionMode::LeaseAccounted;
        assert_eq!(report.memory_admission, mode);
        assert_eq!(report.memory_budget_enforced, accounted);
        assert_eq!(
            report.memory_budget_bytes,
            accounted.then_some(52_000_000_000)
        );
        assert_eq!(report.memory_configured_budget_bytes, Some(52_000_000_000));
        assert_eq!(report.memory_reserved_bytes, 3_000_000_000);
        assert_eq!(
            report.active_memory.memory_hard_cap_sum_bytes,
            20_000_000_000
        );
        assert_eq!(
            report.active_memory.memory_current_usage_bytes,
            Some(1_234_567_890)
        );
        assert_eq!(report.memory_cap_overcommit_percent, 150);
        assert_eq!(report.memory_expected_peak_percent, 75);
        assert_eq!(report.max_request_memory, Some(26_000_000_000));
        let families = &report.metrics.telemetry;
        let metric = |name: &str| families.iter().find(|f| f.name == name);
        assert_eq!(
            metric("ix_build_memory_budget_total_bytes").is_some(),
            accounted
        );
        assert_eq!(
            metric("ix_build_memory_budget_used_bytes").is_some(),
            accounted
        );
        for (name, expected) in [
            ("ix_build_max_request_memory_bytes", 26_000_000_000_f64),
            ("ix_build_memory_cap_overcommit_percent", 150.),
            ("ix_build_memory_expected_peak_percent", 75.),
            ("ix_build_memory_hard_cap_sum_bytes", 20_000_000_000.),
            ("ix_build_memory_current_usage_bytes", 1_234_567_890.),
        ] {
            let family = metric(name)
                .ok_or_else(|| Error::new(ErrorCode::State, format!("missing {name}")))?;
            assert!(
                matches!(family.samples[0].value, ix_build::wire::MetricValue::Number(value) if value == expected)
            );
            assert_eq!(
                family.samples[0]
                    .labels
                    .get("memory_admission")
                    .map(String::as_str),
                Some(mode.label())
            );
        }
        store.transaction(|state, _| {
            state.find_mut(&id)?.memory_sample_failures = 1;
            Ok(())
        })?;
        let report = status(&store)?;
        assert_eq!(report.active_memory.memory_current_usage_bytes, None);
        assert_eq!(report.active_memory.memory_unsampled_running, 1);
        assert!(
            !report
                .metrics
                .telemetry
                .iter()
                .any(|f| f.name == "ix_build_memory_current_usage_bytes")
        );
    }
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-564.
#[test]
fn env_prefix_validation_stops_at_the_child_and_honors_worker_inputs() {
    for command in [
        vec!["env", "-u", "FOO"],
        vec!["env", "-0"],
        vec!["env", "-u"],
        vec![
            "env",
            "TMPDIR=/var/tmp",
            "/usr/bin/printf",
            "--",
            "%s",
            "value",
        ],
        vec![
            "env",
            "TMPDIR=/var/tmp",
            "rustfmt",
            "--edition",
            "2024",
            "file.rs",
        ],
        vec![
            "env",
            "-u",
            "CARGO_BUILD_JOBS",
            "cargo",
            "test",
            "-j4",
            "--",
            "--test-threads=4",
        ],
        vec!["env", "-i", "CARGO_BUILD_JOBS=4", "cargo", "build"],
        vec!["env", "--", "CARGO_BUILD_JOBS=4", "cargo", "build"],
    ] {
        let command: Vec<String> = command.into_iter().map(str::to_owned).collect();
        assert!(
            validate_parallelism_input(&command, None, None).is_ok(),
            "{command:?}"
        );
    }
    for command in [
        vec!["env", "-S", "cargo test -j4"],
        vec!["cargo", "nextest", "run", "--test-threads=0"],
        vec!["cargo", "nextest", "run", "--test-threads", "num-cpus"],
        vec!["env", "CARGO_BUILD_JOBS=bad", "cargo", "build"],
    ] {
        let command: Vec<String> = command.into_iter().map(str::to_owned).collect();
        assert!(
            validate_parallelism_input(&command, None, None).is_err(),
            "{command:?}"
        );
    }
}

/// Trace: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-564.
#[test]
fn class_ceiling_reduces_jobs_but_one_impossible_job_still_refuses() -> Result<()> {
    let command = vec!["cargo".into(), "build".into(), "-j4".into()];
    let mut config = Config {
        max_request_memory: Some(26_000_000_000),
        memory_limit_per_job_bytes: 8_000_000_000,
        cargo_build_jobs: Some(4),
        ..Config::default()
    };
    config
        .memory_cap_by_class
        .insert("block".into(), 16_000_000_000);
    let (jobs, _, parallelism) =
        resolve_memory_parallelism(&config, "block", false, &command, None, None, 1, 1);
    assert_eq!(jobs, Some(2));
    assert_eq!(
        estimate_memory_lease(&config, "block", parallelism)?,
        16_000_000_000
    );
    config
        .memory_cap_by_class
        .insert("block".into(), 7_000_000_000);
    let (_, _, parallelism) =
        resolve_memory_parallelism(&config, "block", false, &command, None, None, 1, 1);
    assert_eq!(parallelism, 1);
    assert!(estimate_memory_lease(&config, "block", parallelism).is_err());
    config.memory_cap_by_class.clear();
    config.max_request_memory = Some(7_000_000_000);
    assert!(estimate_memory_lease(&config, "block", parallelism).is_err());
    // Explicit total memory remains independent of automatic per-job sizes.
    let (jobs, _, parallelism) =
        resolve_memory_parallelism(&config, "block", true, &command, None, None, 1, 1);
    assert_eq!(jobs, Some(4));
    assert_eq!(parallelism, 4);
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-572.
#[test]
fn live_idle_impossible_heads_are_refused_and_automatic_jobs_fit_before_grant() -> Result<()> {
    const GB: u64 = 1_000_000_000;
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let head = queued(&store)?;
    let next = queued(&store)?;
    store.transaction(|state, original| {
        let mut config = original.clone();
        config.total_memory_bytes = 64 * GB;
        config.capacity_units = 8;
        config.maximum_units = 8;
        config.memory_reserve_bytes = 20 * GB;
        config.memory_available_floor_bytes = 8 * GB;
        config.max_request_memory = Some(64 * GB);
        config.memory_limit_per_job_bytes = 16 * GB;
        config.cargo_build_jobs = Some(4);
        let request = state.find_mut(&head)?;
        // A fixed legacy or explicit cap cannot be silently resized.
        request.memory_cap_bytes = Some(64 * GB);
        request.memory_parallelism = None;
        request.memory_limit_key = Some("request.memory_bytes".into());
        assert!(refuse_impossible_head(state, &config, 100, 100)?);
        let refused = state.find(&head)?;
        assert!(refused.phase.terminal());
        assert_eq!(refused.trace.lifecycle_state, "refused");
        assert_eq!(
            refused.trace.diagnostic.measured_value,
            Some((64 * GB).into())
        );
        assert_eq!(refused.trace.diagnostic.limit_value, Some((44 * GB).into()));
        assert!(
            refused
                .trace
                .diagnostic
                .message
                .as_deref()
                .is_some_and(|m| m.contains("reduce memory or jobs"))
        );
        assert_eq!(state.next(&config, 100).map(|r| &r.id), Some(&next));
        let request = state.find_mut(&next)?;
        request.command = vec![
            "cargo".into(),
            "test".into(),
            "-j4".into(),
            "--".into(),
            "--test-threads=4".into(),
        ];
        request.memory_parallelism = Some(4);
        assert!(!refuse_impossible_head(state, &config, 100, 100)?);
        grant_memory_fixture(state, &config, &next, 100, 100)?;
        let request = state.find(&next)?;
        // Four 16 GB workers become two: 32 <= the 44 GB idle bound.
        assert_eq!(request.memory_cap_bytes, Some(32 * GB));
        assert_eq!(request.memory_cargo_jobs, Some(2));
        assert_eq!(request.memory_rust_test_threads, Some(2));
        assert_eq!(
            request
                .lease_record
                .as_ref()
                .and_then(|r| r.cargo_build_jobs),
            Some(2)
        );
        // The independent per-unit reserve can also be impossible while caps fit.
        let mut impossible_units = request.clone();
        impossible_units.units = 8;
        config.memory_per_unit_bytes = 8 * GB;
        let error = admission_memory_cap(&impossible_units, &config, 8)
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "impossible units accepted"))?;
        let failure = crate::diagnostics::unscoped(&error, impossible_units.id.0);
        assert_eq!(failure.diagnostic.limit_value, Some((64 * GB).into()));
        assert_eq!(failure.diagnostic.measured_value, Some((84 * GB).into()));
        assert!(
            failure
                .diagnostic
                .message
                .as_deref()
                .is_some_and(|m| m.contains("reduce request units"))
        );
        Ok(())
    })?;
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-572.
#[test]
fn live_four_job_queue_drains_under_the_cap_sum_and_host_reserve() -> Result<()> {
    const GB: u64 = 1_000_000_000;
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let mut ids = Vec::new();
    for _ in 0..14 {
        ids.push(queued(&store)?);
    }
    store.transaction(|state, original| {
        let mut config = original.clone();
        config.total_memory_bytes = 64 * GB;
        config.capacity_units = 8;
        config.maximum_units = 8;
        config.memory_reserve_bytes = 20 * GB;
        config.memory_available_floor_bytes = 8 * GB;
        config.max_request_memory = None;
        config.memory_limit_per_job_bytes = 10 * GB;
        config.cargo_build_jobs = Some(4);
        for id in &ids[..2] {
            grant_memory_fixture(state, &config, id, 100, 100)?;
            let r = state.find_mut(id)?;
            r.memory_cap_bytes = Some(12 * GB);
            r.lease_record
                .as_mut()
                .ok_or_else(|| Error::new(ErrorCode::State, "missing lease"))?
                .latest_memory_sample = Some(crate::model::MemorySample {
                bytes: 2 * GB,
                metric: crate::model::MemoryMetric::Rss,
                contributors: Vec::new(),
            });
        }
        for id in &ids[2..] {
            let r = state.find_mut(id)?;
            r.class = "block".into();
            r.command = vec![
                "cargo".into(),
                "test".into(),
                "-j4".into(),
                "--".into(),
                "--test-threads=4".into(),
            ];
            r.memory_parallelism = Some(4);
            r.memory_cap_bytes = Some(40 * GB);
        }
        let mut host = HostSample {
            host: config.host.clone(),
            observed_at_ms: 500,
            memory_available_bytes: Some(39_600_000_000),
            memory_available_error: None,
            disk_available_bytes: u64::MAX,
            memory_pressure: Default::default(),
            load_one: 0.0,
        };
        for id in &ids[2..] {
            assert!(!refuse_impossible_head(state, &config, 500, 500)?);
            assert_eq!(
                state.admission_reason(id, &config, Some(&host), 500, 500)?,
                None
            );
            grant_memory_fixture(state, &config, id, 500, 500)?;
            assert_eq!(state.find(id)?.memory_cap_bytes, Some(20 * GB));
            assert_eq!(state.find(id)?.memory_cargo_jobs, Some(2));
            // The first grant fills the cap-sum exactly: 12 + 12 + 20 = 44.
            assert!(state.active_memory().memory_hard_cap_sum_bytes <= 44 * GB);
            assert!(state.used() <= 8);
            // Even every running tree at its cap leaves the full 20 GB reserve.
            assert!(64 * GB - state.active_memory().memory_hard_cap_sum_bytes >= 20 * GB);
            // Complete all running work, as the real scheduler will observe later.
            let running: Vec<_> = state
                .requests
                .iter()
                .filter(|r| r.phase == Phase::Running)
                .map(|r| r.id.clone())
                .collect();
            for done in running {
                state.finish(
                    &done,
                    Completion {
                        code: Some(0),
                        ..Default::default()
                    },
                    &config,
                    500,
                    500,
                )?;
            }
            host.memory_available_bytes = Some(64 * GB);
        }
        assert!(state.requests.iter().all(|r| r.phase == Phase::Succeeded));
        Ok(())
    })?;
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-570.
#[test]
fn launch_identity_unreadable_retries_then_matches_without_launching_twice() -> Result<()> {
    let mut request = crate::metrics::tests::request(1, "fixture".into(), Phase::Running);
    let watchdog = ProcessIdentity {
        pid: 77,
        started_seconds: 42,
    };
    request.watchdog = Some(watchdog.clone());
    let mut reads = 0;
    let mut pauses = 0;
    verify_launch_watchdog_with(
        &request,
        &watchdog,
        || {
            reads += 1;
            Processes::test_snapshot([(
                watchdog.clone(),
                watchdog.pid,
                if reads < 3 {
                    vec![]
                } else {
                    vec!["watchdog".into(), request.id.0.clone()]
                },
            )])
        },
        || {
            pauses += 1;
        },
    )?;
    assert_eq!(reads, 3);
    assert_eq!(pauses, 2);
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-570.
#[test]
fn launch_identity_names_record_mismatch_unreadable_and_absence() -> Result<()> {
    let mut request = crate::metrics::tests::request(1, "fixture".into(), Phase::Running);
    let watchdog = ProcessIdentity {
        pid: 77,
        started_seconds: 42,
    };
    request.watchdog = Some(watchdog.clone());
    for (arguments, birth, check, expected_reads) in [
        (vec![], 42, "watchdog_identity_unreadable", 3),
        (
            vec!["watchdog".into(), request.id.0.clone()],
            44,
            "watchdog_identity_mismatch",
            1,
        ),
    ] {
        let mut reads = 0;
        let error = verify_launch_watchdog_with(
            &request,
            &watchdog,
            || {
                reads += 1;
                Processes::test_snapshot([(
                    ProcessIdentity {
                        pid: 77,
                        started_seconds: birth,
                    },
                    77,
                    arguments.clone(),
                )])
            },
            || {},
        )
        .err()
        .ok_or_else(|| Error::new(ErrorCode::State, "bad identity allowed launch"))?;
        assert_eq!(reads, expected_reads);
        for text in [
            check,
            "pid=77",
            "namespace=",
            "errno=",
            "command not started",
            "retryable",
        ] {
            assert!(
                error.message.contains(text),
                "{} lacks {text}",
                error.message
            );
        }
    }
    let absent =
        verify_launch_watchdog_with(&request, &watchdog, || Processes::test_snapshot([]), || {})
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "absent watchdog allowed launch"))?;
    assert!(absent.message.contains("watchdog_identity_absent"));
    request.watchdog = None;
    let changed = verify_launch_watchdog_with(
        &request,
        &watchdog,
        || panic!("record change must not read processes"),
        || {},
    )
    .err()
    .ok_or_else(|| Error::new(ErrorCode::State, "changed record allowed launch"))?;
    assert!(changed.message.contains("watchdog_record_changed"));
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-570.
#[test]
fn launch_record_loss_finishes_once_without_returning_an_unscoped_worker_error() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let worker = ProcessIdentity {
        pid: u32::MAX - 1,
        started_seconds: 1,
    };
    let fence = claim_worker(&store, &id, &worker)?
        .ok_or_else(|| Error::new(ErrorCode::State, "claim missing"))?;
    let mut anchor = Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()?;
    let watchdog = Processes::read()
        .member_identity(anchor.id())
        .ok_or_else(|| Error::new(ErrorCode::State, "anchor identity missing"))?;
    let request = store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.phase = Phase::Running;
        request.watchdog = None; // The persisted record changed before start.
        request.started_at_ms = Some(now_ms()?);
        request.started_clock_ms = Some(clock_ms()?);
        Ok(request.clone())
    })?;
    supervise(
        &store,
        &request,
        &fence,
        &watchdog,
        &mut anchor,
        &AtomicBool::new(false),
    )?;
    let (state, _) = store.snapshot()?;
    let finished = state.find(&id)?;
    assert_eq!(finished.phase, Phase::Failed);
    assert!(finished.command_started_clock_ms.is_none());
    assert_eq!(
        finished.trace.diagnostic.code,
        Some(ix_build::wire::Code::SupervisionLost)
    );
    let message = finished.trace.diagnostic.message.as_deref().unwrap_or("");
    assert!(message.contains("watchdog_record_changed"), "{message}");
    assert!(message.contains("retryable"), "{message}");
    assert!(message.contains("killed=not-started/true"), "{message}");
    assert_eq!(
        state
            .events
            .iter()
            .filter(|event| event.request_id == id && event.trace.diagnostic.code.is_some())
            .count(),
        1
    );
    assert!(!store.path.join("failures.jsonl").exists());
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-472.
#[test]
fn cleanup_eperm_stream_is_deduplicated_and_never_claims_supervision_loss() -> Result<()> {
    let mut diagnostics = CleanupSignalDiagnostics::default();
    let mut messages = Vec::new();
    for _ in 0..100 {
        messages.extend(diagnostics.observe(nix::errno::Errno::EPERM, false, false));
    }
    assert_eq!(messages.len(), 1);
    assert!(messages[0].contains("group still exiting"));
    assert!(!messages[0].contains("supervision_lost"));
    assert!(
        diagnostics
            .observe(nix::errno::Errno::EPERM, true, true)
            .is_none()
    );
    let expired = diagnostics
        .observe(nix::errno::Errno::EPERM, true, false)
        .ok_or_else(|| {
            Error::new(
                ErrorCode::State,
                "missing live group after grace diagnostic",
            )
        })?;
    assert!(expired.contains("remains after termination grace"));
    assert!(!expired.contains("supervision_lost"));
    assert!(
        diagnostics
            .observe(nix::errno::Errno::EPERM, true, false)
            .is_none()
    );
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-622.
#[test]
fn birth_drift_fix_reads_current_state_without_rewriting_identity_fields() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = store(root.path())?;
    let id = queued(&store)?;
    let identity = ProcessIdentity {
        pid: 42,
        started_seconds: 100,
    };
    claim_worker(&store, &id, &identity)?;
    let (before, _) = store.snapshot()?;
    let claim = crate::model::WorkerClaim {
        protocol: 2,
        store_id: before.store_id.clone(),
        request_id: id.clone(),
        generation: 1,
        launcher: identity.clone(),
        pid_namespace: None,
        worker: Some(identity.clone()),
    };
    store.write_claim(&claim)?;
    let bytes = std::fs::read(store.path.join("state.json"))?;
    let claims = std::fs::read(store.path.join(format!("{}.launch.json", id.0)))?;
    let (loaded, _) = store.snapshot()?;
    assert_eq!(loaded.find(&id)?.worker.as_ref(), Some(&identity));
    let loaded_claim = store
        .claim(&id)?
        .ok_or_else(|| Error::new(ErrorCode::State, "claim absent"))?;
    assert_eq!(
        serde_json::to_value(&loaded_claim)?,
        serde_json::to_value(&claim)?
    );
    assert_eq!(
        serde_json::to_value(&identity)?,
        serde_json::json!({"pid":42,"started_seconds":100})
    );
    assert_eq!(std::fs::read(store.path.join("state.json"))?, bytes);
    assert_eq!(
        std::fs::read(store.path.join(format!("{}.launch.json", id.0)))?,
        claims
    );
    Ok(())
}
