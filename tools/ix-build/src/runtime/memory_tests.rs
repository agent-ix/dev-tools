// SPDX-License-Identifier: MIT
//! Isolated admission regressions for pressure gates and measured reservations.

use super::*;

fn fixture(root: &Path) -> Result<Store> {
    let policy = Config {
        host: "fixture".into(),
        capacity_units: 4,
        maximum_units: 4,
        cargo_build_jobs: Some(4),
        rust_test_threads: Some(4),
        memory_budget_bytes: Some(40_000_000_000),
        // These fixtures exercise pressure/history with a deliberately large cap.
        max_request_memory: Some(32_000_000_000),
        memory_reserve_per_job_bytes: 1_000_000_000,
        memory_reserve_per_job_by_class: std::collections::BTreeMap::new(),
        memory_limit_per_job_bytes: 8_000_000_000,
        disk_path: root.into(),
        disk_reserve_bytes: 0,
        max_queued_per_owner: Some(100),
        ..Config::default()
    };
    let path = root.join("policy.json");
    std::fs::write(&path, serde_json::to_vec(&policy)?)?;
    Store::open(&root.join("state"), &path)
}

fn command(store: &Store) -> Result<RequestId> {
    enqueue(
        store,
        "fixture",
        "SWM-478",
        1,
        2,
        Some("point"),
        &["cargo".into(), "check".into(), "-j".into(), "4".into()],
    )
}

fn sample(config: &Config) -> HostSample {
    HostSample {
        host: config.host.clone(),
        observed_at_ms: 100,
        memory_available_bytes: Some(8_000_000_000),
        memory_available_error: None,
        disk_available_bytes: 100_000_000_000,
        load_one: 0.0,
        memory_pressure: crate::memory_pressure::MemoryPressure {
            full_avg60: Some(20.0),
            some_avg10: Some(20.0),
            swap_used_fraction: Some(0.5),
            swap_io_rate: Some(1024.0),
            swap_io_window_pending: false,
        },
    }
}

/// Trace: FR-005-AC-1, FR-005-AC-4, FR-015-AC-8
#[test]
fn psi_gates_queue_the_same_request_and_live_edits_allow_admission_at_exact_boundaries()
-> Result<()> {
    for (field, value, reason) in [
        (
            "memory_pressure_full_avg60_max",
            serde_json::json!(19.99),
            "psi_memory_full",
        ),
        (
            "memory_pressure_some_avg10_max",
            serde_json::json!(19.99),
            "psi_memory_some",
        ),
        (
            "swap_io_rate_max",
            serde_json::json!(1023.99),
            "swap_io_rate",
        ),
        (
            "memory_available_floor_bytes",
            serde_json::json!(8_000_000_001_u64),
            "memory_available_floor",
        ),
    ] {
        let root = tempfile::tempdir()?;
        let store = fixture(root.path())?;
        let id = command(&store)?;
        let identity = Processes::self_identity()?;
        let fence = store.transaction(|state, _| {
            let row = state.find_mut(&id)?;
            row.worker = Some(identity.clone());
            row.worker_generation = 1;
            Ok(WorkerFence {
                identity,
                generation: 1,
            })
        })?;
        let original = std::fs::read(&store.config_path)?;
        let mut changed: serde_json::Value = serde_json::from_slice(&original)?;
        changed[field] = value;
        std::fs::write(&store.config_path, serde_json::to_vec(&changed)?)?;
        let attempt = || {
            admit_worker_at(
                &store,
                &id,
                &fence,
                &AtomicBool::new(false),
                100,
                100,
                |config, _| Some(sample(config)),
            )
        };
        assert!(matches!(attempt()?, Admission::Waiting));
        let (state, _) = store.snapshot()?;
        assert_eq!(state.find(&id)?.phase, Phase::Queued);
        assert_eq!(state.find(&id)?.reason.as_deref(), Some(reason));
        let blocks = &state.find(&id)?.trace.blocked_reasons;
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].reason, reason);
        assert_eq!(blocks[0].seconds, 0.0);
        std::fs::write(&store.config_path, &original)?;
        assert!(matches!(attempt()?, Admission::Granted));
        let (state, _) = store.snapshot()?;
        let granted = state.find(&id)?;
        assert_eq!(granted.phase, Phase::Running);
        assert_eq!(granted.memory_cap_bytes, Some(32_000_000_000));
        assert_eq!(granted.memory_reservation_bytes, Some(4_000_000_000));
        assert!(granted.active_blocked_reasons.is_empty());
    }
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn psi_rss_history_survives_reopen_and_pruning_and_controls_granted_reservation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = fixture(root.path())?;
    let first = command(&store)?;
    store.transaction(|state, config| {
        grant_request(state, config, &first, 100, 100)?;
        let running = state.find_mut(&first)?;
        running.peak_rss_bytes = Some(12_000_000_001);
        // Enforcement evidence is a different metric and must not be learned as RSS.
        running.measured_memory_bytes = Some(99_000_000_000);
        state.finish(
            &first,
            Completion {
                code: Some(0),
                ..Default::default()
            },
            config,
            200,
            200,
        )?;
        state.finish(&first, Completion::default(), config, 300, 300)?;
        state.requests.clear();
        Ok(())
    })?;
    let reopened = Store::open(&store.path, &store.config_path)?;
    let second = command(&reopened)?;
    reopened.transaction(|state, config| {
        assert_eq!(state.memory_history.per_job("point", config), 3_000_000_001);
        assert_eq!(state.memory_history.per_job("block", config), 1_000_000_000);
        assert_eq!(
            admission_reservation(state, state.find(&second)?, config, 1)?,
            12_000_000_004
        );
        state.find_mut(&second)?.worker = Some(Processes::self_identity()?);
        state.find_mut(&second)?.worker_generation = 1;
        grant_request(state, config, &second, 300, 300)?;
        assert_eq!(
            state.find(&second)?.memory_reservation_bytes,
            Some(12_000_000_004)
        );
        assert_eq!(state.find(&second)?.memory_cap_bytes, Some(32_000_000_000));
        Ok(())
    })?;
    let report = status_at(&reopened, 300, 300)?;
    assert_eq!(
        report.memory_reserve_per_job_effective["point"],
        3_000_000_001
    );
    assert_eq!(
        report.memory_slice,
        crate::build_slice::name(&report.store_id)
    );
    assert_eq!(report.memory_slice_limit_bytes, Some(40_000_000_000));
    Ok(())
}

/// Trace: FR-005-AC-1, FR-005-AC-4
#[test]
fn psi_floor_applies_in_both_modes_and_status_reports_observed_pressure() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = fixture(root.path())?;
    let mut config = Config::read(&store.config_path)?;
    for mode in [
        crate::config::MemoryAdmissionMode::LeaseAccounted,
        crate::config::MemoryAdmissionMode::LiveAvailable,
    ] {
        config.memory_admission = mode;
        config.memory_per_unit_bytes = 1;
        config.memory_reserve_bytes = 0;
        let mut observation = sample(&config);
        observation.memory_pressure = Default::default();
        assert_eq!(observation.block_reason(&config, 100, 0, 1), None);
        observation.memory_available_bytes = Some(7_999_999_999);
        assert_eq!(
            observation.block_reason(&config, 100, 0, 1),
            Some("memory_available_floor")
        );
    }
    let path = root.path().join("sample.json");
    let mut observation = sample(&config);
    observation.memory_pressure = crate::memory_pressure::MemoryPressure {
        full_avg60: Some(0.0),
        some_avg10: Some(0.0),
        swap_used_fraction: Some(0.0),
        swap_io_rate: Some(0.0),
        swap_io_window_pending: false,
    };
    std::fs::write(&path, serde_json::to_vec(&observation)?)?;
    config.sample_file = Some(path);
    std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
    let report = status_at(&store, 100, 100)?;
    assert_eq!(report.memory_pressure_status, "available");
    Ok(())
}

/// Trace: FR-005-AC-1, FR-005-AC-4
#[test]
fn psi_policy_refuses_invalid_thresholds_and_window_sizes() {
    for (key, value) in [
        ("memory_pressure_full_avg60_max", serde_json::json!(-0.1)),
        ("memory_pressure_some_avg10_max", serde_json::json!(100.1)),
        ("swap_used_fraction_max", serde_json::json!(1.01)),
        ("swap_io_rate_max", serde_json::json!(-0.1)),
        ("swap_io_window_ms", serde_json::json!(999)),
        ("swap_io_window_ms", serde_json::json!(60_001)),
        ("memory_rss_window_requests", serde_json::json!(0)),
        ("memory_rss_window_requests", serde_json::json!(1001)),
    ] {
        let mut raw = serde_json::json!({"host":"fixture","capacity_units":1,"maximum_units":1});
        raw[key] = value;
        let config: Config = serde_json::from_value(raw)
            .unwrap_or_else(|error| panic!("fixture decode failed: {error}"));
        assert!(config.validate().is_err(), "invalid {key} accepted");
    }
}

/// Trace: FR-005-AC-1, FR-005-AC-4, FR-015-AC-8. Provenance: SWM-502.
#[test]
fn swap_full_quiet_admits_with_status_warning_and_each_active_signal_blocks() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = fixture(root.path())?;
    let id = command(&store)?;
    let fence = store.transaction(|state, _| {
        let identity = Processes::self_identity()?;
        let row = state.find_mut(&id)?;
        row.worker = Some(identity.clone());
        row.worker_generation = 1;
        Ok(WorkerFence {
            identity,
            generation: 1,
        })
    })?;
    let mut config = Config::read(&store.config_path)?;
    let path = root.path().join("sample.json");
    config.sample_file = Some(path.clone());
    for mode in [
        crate::config::MemoryAdmissionMode::LeaseAccounted,
        crate::config::MemoryAdmissionMode::LiveAvailable,
    ] {
        config.memory_admission = mode;
        config.memory_per_unit_bytes = 1;
        config.memory_reserve_bytes = 0;
        std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
        for (full, some, rate, available, reason) in [
            (0.0, 0.0, 1024.01, 8_000_000_000, "swap_io_rate"),
            (20.01, 0.0, 0.0, 8_000_000_000, "psi_memory_full"),
            (0.0, 20.01, 0.0, 8_000_000_000, "psi_memory_some"),
            (0.0, 0.0, 0.0, 7_999_999_999, "swap_used_fraction"),
        ] {
            let mut observed = sample(&config);
            observed.memory_pressure.full_avg60 = Some(full);
            observed.memory_pressure.some_avg10 = Some(some);
            observed.memory_pressure.swap_io_rate = Some(rate);
            observed.memory_pressure.swap_used_fraction = Some(1.0);
            observed.memory_available_bytes = Some(available);
            std::fs::write(&path, serde_json::to_vec(&observed)?)?;
            assert!(matches!(
                admit_worker_at(
                    &store,
                    &id,
                    &fence,
                    &AtomicBool::new(false),
                    100,
                    100,
                    |_, _| Some(observed.clone())
                )?,
                Admission::Waiting
            ));
            let report = status_at(&store, 100, 100)?;
            assert!(report.memory_pressure_warnings.is_empty());
            let (state, _) = store.snapshot()?;
            let row = state.find(&id)?;
            assert_eq!(row.phase, Phase::Queued);
            assert_eq!(row.reason.as_deref(), Some(reason));
            assert!(row.active_blocked_reasons.iter().any(|r| r == reason));
        }
    }
    let mut quiet = sample(&config);
    // Live admission also covers the 32 GB expected peak plus its 8 GB floor.
    quiet.memory_available_bytes = Some(40_000_000_000);
    quiet.memory_pressure.swap_used_fraction = Some(1.0);
    quiet.memory_pressure.swap_io_rate = Some(1024.0);
    std::fs::write(&path, serde_json::to_vec(&quiet)?)?;
    let report = status_at(&store, 100, 100)?;
    assert_eq!(report.memory_pressure_warnings.len(), 1);
    let warning = &report.memory_pressure_warnings[0];
    assert_eq!(warning.reason, "swap_occupied_quiet");
    assert_eq!(warning.value, 1.0);
    assert_eq!(warning.limit, 0.5);
    assert!(matches!(
        admit_worker_at(
            &store,
            &id,
            &fence,
            &AtomicBool::new(false),
            100,
            100,
            |_, _| Some(quiet)
        )?,
        Admission::Granted
    ));
    let (state, _) = store.snapshot()?;
    assert_eq!(state.find(&id)?.phase, Phase::Running);
    assert!(state.find(&id)?.active_blocked_reasons.is_empty());
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn psi_rss_rolling_p95_uses_recorded_peaks_and_never_lowers_the_configured_floor() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = fixture(root.path())?;
    let mut config = Config::read(&store.config_path)?;
    config.memory_reserve_per_job_bytes = 100;
    std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
    let record = |peak| -> Result<()> {
        let id = command(&store)?;
        store.transaction(|state, policy| {
            let request = state.find_mut(&id)?;
            request.peak_rss_bytes = Some(peak);
            request.memory_parallelism = Some(4);
            state.finish(
                &id,
                Completion {
                    code: Some(0),
                    ..Default::default()
                },
                policy,
                100,
                100,
            )
        })
    };
    for n in 1..=20 {
        record(n * 40)?;
    }
    // 20 per-job samples 10..200: nearest rank p95 is the nineteenth, 190.
    assert_eq!(
        store.snapshot()?.0.memory_history.per_job("point", &config),
        190
    );
    assert_eq!(
        store.snapshot()?.0.memory_history.per_job("block", &config),
        100
    );
    record(4000)?;
    assert_eq!(
        store.snapshot()?.0.memory_history.per_job("point", &config),
        200
    );
    config.memory_rss_window_requests = 1;
    assert_eq!(
        store.snapshot()?.0.memory_history.per_job("point", &config),
        1000
    );
    config.memory_rss_window_requests = 20;
    for _ in 0..20 {
        record(4)?;
    }
    assert_eq!(
        store.snapshot()?.0.memory_history.per_job("point", &config),
        100
    );
    let history = serde_json::to_value(store.snapshot()?.0.memory_history)?;
    assert_eq!(history["point"].as_array().map(Vec::len), Some(20));
    Ok(())
}

fn omit_legacy_allocation(store: &Store) -> Result<()> {
    let path = store.path.join("state.json");
    let mut raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let request = raw["requests"][0]
        .as_object_mut()
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture request missing"))?;
    for key in [
        "memory_parallelism",
        "memory_cap_bytes",
        "memory_reservation_bytes",
        "memory_limit_key",
        "memory_cargo_jobs",
        "memory_rust_test_threads",
    ] {
        request.remove(key);
    }
    std::fs::write(&path, serde_json::to_vec(&raw)?)?;
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn psi_legacy_json_omissions_receive_real_reservations_and_caps_before_grant() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = fixture(root.path())?;
    let id = command(&store)?;
    omit_legacy_allocation(&store)?;
    store.transaction(|state, config| {
        assert!(state.find(&id)?.memory_parallelism.is_none());
        assert!(state.find(&id)?.memory_cap_bytes.is_none());
        assert_eq!(
            admission_reservation(state, state.find(&id)?, config, 1)?,
            4_000_000_000
        );
        assert_eq!(
            state.admission_reason(&id, config, Some(&sample(config)), 100, 100)?,
            None
        );
        assert!(!refuse_impossible_request(state, config, &id, 100, 100)?);
        state.find_mut(&id)?.worker = Some(Processes::self_identity()?);
        state.find_mut(&id)?.worker_generation = 1;
        grant_request(state, config, &id, 100, 100)?;
        let row = state.find(&id)?;
        assert_eq!(row.memory_cap_bytes, Some(32_000_000_000));
        assert_eq!(row.memory_reservation_bytes, Some(4_000_000_000));
        assert_eq!(row.memory_parallelism, Some(4));
        assert_eq!(
            row.lease_record
                .as_ref()
                .and_then(|record| record.cargo_build_jobs),
            Some(4)
        );
        Ok(())
    })?;
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn psi_legacy_missing_caps_are_refused_if_impossible_and_fixed_legacy_caps_are_preserved()
-> Result<()> {
    for fixed in [false, true] {
        let root = tempfile::tempdir()?;
        let store = fixture(root.path())?;
        let id = command(&store)?;
        omit_legacy_allocation(&store)?;
        let mut config = Config::read(&store.config_path)?;
        config.memory_budget_bytes = Some(3_000_000_000);
        std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
        store.transaction(|state, config| {
            if fixed {
                let row = state.find_mut(&id)?;
                row.memory_cap_bytes = Some(2_500_000_000);
                row.memory_reservation_bytes = Some(2_000_000_000);
                row.worker = Some(Processes::self_identity()?);
                row.worker_generation = 1;
                assert_eq!(
                    admission_reservation(state, state.find(&id)?, config, 1)?,
                    2_000_000_000
                );
                assert!(!refuse_impossible_request(state, config, &id, 100, 100)?);
                grant_request(state, config, &id, 100, 100)?;
                assert_eq!(state.find(&id)?.memory_cap_bytes, Some(2_500_000_000));
                assert_eq!(
                    state.find(&id)?.memory_reservation_bytes,
                    Some(2_000_000_000)
                );
                assert!(state.find(&id)?.memory_parallelism.is_none());
            } else {
                assert!(refuse_impossible_request(state, config, &id, 100, 100)?);
                assert_eq!(state.find(&id)?.phase, Phase::Failed);
                assert_eq!(
                    state.find(&id)?.trace.diagnostic.code,
                    Some(ix_build::wire::Code::RefusedMemoryBudget)
                );
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8
#[test]
fn psi_precommand_recovery_normalizes_uncapped_allocations_only_when_budget_fits() -> Result<()> {
    for fits in [true, false] {
        let root = tempfile::tempdir()?;
        let store = fixture(root.path())?;
        let other = command(&store)?;
        let id = command(&store)?;
        let mut config = Config::read(&store.config_path)?;
        config.memory_budget_bytes = Some(if fits { 40_000_000_000 } else { 7_000_000_000 });
        std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
        store.transaction(|state, config| {
            for current in [&other, &id] {
                state.find_mut(current)?.worker = Some(Processes::self_identity()?);
                state.find_mut(current)?.worker_generation = 1;
            }
            grant_request(state, config, &other, 100, 100)?;
            let row = state.find_mut(&id)?;
            row.phase = Phase::Running;
            row.started_at_ms = Some(100);
            row.started_clock_ms = Some(100);
            row.memory_cap_bytes = None;
            row.memory_reservation_bytes = None;
            row.memory_parallelism = None;
            row.memory_limit_key = None;
            assert_eq!(normalize_uncapped_launch(state, config, &id)?, fits);
            let row = state.find(&id)?;
            if fits {
                assert_eq!(row.memory_cap_bytes, Some(32_000_000_000));
                assert_eq!(row.memory_reservation_bytes, Some(4_000_000_000));
                assert_eq!(row.memory_parallelism, Some(4));
                assert_eq!(state.memory_used(config), 8_000_000_000);
            } else {
                assert!(row.memory_cap_bytes.is_none());
                assert_eq!(state.memory_used(config), 4_000_000_000);
                assert_eq!(
                    row.lease_record
                        .as_ref()
                        .map(|record| record.memory_enforcement),
                    Some(MemoryEnforcement::Refused)
                );
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn psi_recovery_never_retargets_an_already_started_uncapped_command() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = fixture(root.path())?;
    let id = command(&store)?;
    store.transaction(|state, config| {
        let row = state.find_mut(&id)?;
        row.phase = Phase::Running;
        row.started_at_ms = Some(100);
        row.started_clock_ms = Some(100);
        row.command_started_clock_ms = Some(101);
        row.worker = Some(Processes::self_identity()?);
        row.worker_generation = 1;
        row.memory_cap_bytes = None;
        row.memory_reservation_bytes = None;
        row.memory_parallelism = None;
        let before = serde_json::to_value(&*row)?;
        assert!(!normalize_uncapped_launch(state, config, &id)?);
        assert_eq!(serde_json::to_value(state.find(&id)?)?, before);
        Ok(())
    })?;
    Ok(())
}

/// Trace: FR-005-AC-1, FR-005-AC-4. Provenance: SWM-529.
#[test]
fn unreadable_memory_status_is_explicit_and_admission_retains_other_gates() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = fixture(root.path())?;
    let mut config = Config::read(&store.config_path)?;
    let path = root.path().join("sample.json");
    let mut observation = sample(&config);
    observation.memory_available_bytes = None;
    observation.memory_available_error = Some("vm_stat failed: fixture cause".into());
    observation.memory_pressure.swap_used_fraction = Some(1.0);
    observation.memory_pressure.swap_io_rate = Some(0.0);
    config.sample_file = Some(path.clone());
    std::fs::write(&store.config_path, serde_json::to_vec(&config)?)?;
    std::fs::write(&path, serde_json::to_vec(&observation)?)?;
    let report = status_at(&store, 100, 100)?;
    assert!(report.memory_pressure_status.starts_with("unreadable:"));
    assert!(report.memory_pressure_status.contains("fixture cause"));
    let json = serde_json::to_value(report)?;
    assert!(json["memory_available_bytes"].is_null());

    let id = command(&store)?;
    store.transaction(|state, config| {
        assert_eq!(
            state.admission_reason(&id, config, Some(&observation), 100, 100)?,
            None
        );
        assert!(
            state
                .block_observations(&id, config, Some(&observation), 100, 100)?
                .is_empty()
        );
        let mut limited = config.clone();
        limited.memory_budget_bytes = Some(1);
        assert_eq!(
            state.admission_reason(&id, &limited, Some(&observation), 100, 100)?,
            Some("memory_budget")
        );
        observation.memory_pressure.swap_io_rate = Some(1025.0);
        assert_eq!(
            state.admission_reason(&id, config, Some(&observation), 100, 100)?,
            Some("swap_io_rate")
        );
        let reasons = state.block_observations(&id, config, Some(&observation), 100, 100)?;
        assert_eq!(reasons.len(), 1);
        assert_eq!(reasons[0].reason, "swap_io_rate");
        Ok(())
    })?;
    observation.memory_available_bytes = Some(20_300_005_376);
    observation.memory_available_error = None;
    std::fs::write(&path, serde_json::to_vec(&observation)?)?;
    let json = serde_json::to_value(status_at(&store, 100, 100)?)?;
    assert_eq!(json["memory_available_bytes"], 20_300_005_376_u64);
    Ok(())
}
