// SPDX-License-Identifier: MIT
//! Deterministic admission oracles against injected clock and host samples.

use super::*;

use ix_trace_rs::trace;

/// Trace: FR-005-AC-4. Provenance: SWM-580.
#[test]
fn aged_owner_share_blocked_head_does_not_reserve_against_other_owners() -> Result<()> {
    let mut config = policy();
    config.capacity_units = 16;
    config.owner_running_share = Some(2);
    config.max_wait_ms = 400;
    let mut running = request(1, 0, 2, 0);
    running.owner = "busy".into();
    running.phase = Phase::Running;
    running.started_at_ms = Some(100);
    let mut aged = request(2, 1, 1, 0);
    aged.owner = "busy".into();
    let mut other = request(3, 2, 1, 450);
    other.owner = "other".into();
    let mut state = state(vec![running, aged, other]);
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&sample()), 500, 500)?,
        Some("owner_share")
    );
    assert_eq!(
        state.admission_reason(&RequestId("r3".into()), &config, Some(&sample()), 500, 500)?,
        None
    );
    // Once its owner falls below share, the aged request wins even though
    // the other owner has never had a grant. It then fits all safety gates.
    state.requests[0].units = 1;
    assert_eq!(state.next(&config, 500).map(|r| r.sequence), Some(2));
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&sample()), 500, 500)?,
        None
    );
    Ok(())
}

/// Trace: FR-005-AC-4, FR-005-AC-7. Provenance: SWM-581.
#[test]
fn observed_exit_outranks_supervision_loss_diagnostic() -> Result<()> {
    for code in [0, 75] {
        let mut running = request(1, 0, 1, 0);
        running.phase = Phase::Running;
        running.reason = Some("supervision_lost".into());
        running.supervision_detail = Some("spawn parking helper: NotFound".into());
        let mut state = state(vec![running]);
        state.finish(
            &RequestId("r1".into()),
            Completion {
                code: Some(code),
                signal: None,
                reason: None,
            },
            &policy(),
            500,
            500,
        )?;
        let finished = state.find(&RequestId("r1".into()))?;
        assert_eq!(finished.exit_code, Some(code));
        assert_eq!(
            finished.trace.diagnostic.code,
            if code == 0 {
                None
            } else {
                Some(ix_build::wire::Code::CommandExit)
            }
        );
        if code == 0 {
            assert_eq!(finished.phase, Phase::Succeeded);
            assert_eq!(finished.trace.diagnostic.killed, None);
        }
        assert_eq!(
            finished.supervision_detail.as_deref(),
            Some("spawn parking helper: NotFound")
        );
    }
    Ok(())
}

/// Provenance: SWM-380. Trace: FR-005-AC-4
#[test]
fn stable_boot_identity_prevents_timestamp_drift_from_expiring_live_leases() {
    let mut state = state(Vec::new());
    state.boot_id = Some("kernel-boot-a".into());
    state.boot_time = 100;
    assert!(!state.rebooted(Some("kernel-boot-a"), 112));
    assert!(state.rebooted(Some("kernel-boot-b"), 100));
    state.boot_id = None;
    assert!(!state.rebooted(Some("kernel-boot-a"), 112));
    assert!(!state.rebooted(None, 112));
    assert!(state.rebooted(None, 700));
}

pub(crate) fn policy() -> Config {
    let mut config = Config::default();
    config.host = "test-host".into();
    config.memory_available_floor_bytes = 0;
    config.capacity_units = 2;
    config.maximum_units = 4;
    config.memory_per_unit_bytes = 100;
    config.memory_reserve_bytes = 100;
    config.disk_reserve_bytes = 100;
    config.disk_path = PathBuf::from("/");
    config.maximum_load = 10.0;
    config.aging_ms = 100;
    config.hold_ms = 1000;
    config.termination_grace_ms = 100;
    config.memory_admission = crate::config::MemoryAdmissionMode::LiveAvailable;
    config.memory_budget_bytes = None;
    config.total_memory_bytes = 128_000_000_000;
    config.max_request_memory = Some(u64::MAX);
    config.memory_limit_per_job_bytes = 100;
    config.memory_reserve_per_job_bytes = 100;
    config.memory_reserve_per_job_by_class.clear();
    config
}

fn sample() -> HostSample {
    HostSample {
        host: "test-host".into(),
        observed_at_ms: 500,
        memory_available_bytes: Some(10_000),
        memory_available_error: None,
        disk_available_bytes: 10_000,
        memory_pressure: crate::memory_pressure::MemoryPressure {
            full_avg60: Some(0.0),
            some_avg10: Some(0.0),
            swap_used_fraction: Some(0.0),
            swap_io_rate: Some(0.0),
            swap_io_window_pending: false,
        },
        load_one: 0.0,
    }
}

fn request(sequence: u64, priority: u32, units: u32, time: u64) -> Request {
    Request {
        parent_request: None,
        cache_intent: Default::default(),
        telemetry: Default::default(),
        client: None,
        client_pid_namespace: None,
        detached: false,
        supervision_detail: None,
        memory_sample_failures: 0,
        trace: Default::default(),
        command_started_clock_ms: None,
        blocked_at_clock_ms: None,
        active_blocked_reasons: Vec::new(),
        peak_rss_bytes: None,
        measured_memory_bytes: None,
        pid_namespace: None,
        id: RequestId(format!("r{sequence}")),
        sequence,
        owner: "owner".into(),
        ticket: "TEST-1".into(),
        units,
        priority,
        class: "periodic".to_owned(),
        memory_cap_bytes: Some(100),
        memory_reservation_bytes: None,
        memory_limit_key: Some("request.memory_bytes".into()),
        memory_cargo_jobs: None,
        memory_rust_test_threads: None,
        memory_parallelism: 1,
        caller_cargo_build_jobs: None,
        caller_rust_test_threads: None,
        caller_cargo_incremental: None,
        caller_cargo_target_dir: None,
        lease_record: None,
        enqueued_at_ms: time,
        enqueued_clock_ms: time,
        started_at_ms: None,
        started_clock_ms: None,
        hold_deadline_clock_ms: None,
        hold_output_bytes: 0,
        hold_extensions: 0,
        hold_cpu_time_ms: 0,
        ended_at_ms: None,
        ended_clock_ms: None,
        heartbeat_at_ms: None,
        worker: None,
        worker_generation: 0,
        watchdog: None,
        command_finished: None,
        phase: Phase::Queued,
        stop: None,
        exit_code: None,
        signal: None,
        reason: None,
        command: vec!["/usr/bin/true".into()],
        completion_notification_command: None,
        completion_notification_claimed: false,
        cwd: PathBuf::from("/"),
    }
}

fn state(requests: Vec<Request>) -> State {
    State {
        min_reader_version: 1,
        schema_version: 1,
        store_id: "store".into(),
        config_path: PathBuf::from("/policy"),
        host: "test-host".into(),
        boot_time: 1,
        boot_id: None,
        next_sequence: 100,
        next_event: 1,
        pruned_events: 0,
        memory_history: Default::default(),
        metrics: MetricsState::default(),
        requests,
        events: Vec::new(),
    }
}

/// Trace: FR-005-AC-8
#[test]
fn stable_boot_identity_and_timestamp_jitter_never_expire_healthy_leases() {
    let mut state = state(vec![request(1, 0, 1, 0)]);
    state.requests[0].phase = Phase::Running;
    state.boot_time = 10_000;
    for boot in [0, 10_001, 9_999, 10_090, 9_910] {
        assert!(!state.rebooted(None, boot));
    }
    assert!(state.rebooted(None, 10_600));
    assert!(state.rebooted(None, 9_400));
    state.boot_time = 0;
    assert!(!state.rebooted(None, 10_000));
    state.boot_time = 10_000;
    // First observation of a boot UUID without declaring the existing host rebooted.
    assert!(!state.rebooted(Some("boot-a"), 10_600));
    state.boot_id = Some("boot-a".to_owned());
    assert!(!state.rebooted(Some("boot-a"), 10_600));
    assert!(state.rebooted(Some("boot-b"), 10_000));
    assert_eq!(state.requests[0].phase, Phase::Running);
}

/// Trace: FR-005-AC-1, FR-005-AC-8
#[test]
fn host_c_memory_backfill_is_bounded_and_never_overcommits() -> Result<()> {
    let mut config = policy();
    config.capacity_units = 8;
    config.memory_admission = MemoryAdmissionMode::LeaseAccounted;
    config.memory_budget_bytes = Some(49_400_000_000);
    let mut requests = vec![
        request(1, 0, 1, 0),
        request(2, 0, 1, 0),
        request(3, 2, 1, 0),
        request(4, 0, 1, 1),
    ];
    for r in &mut requests[..3] {
        r.memory_cap_bytes = Some(24_000_000_000);
    }
    requests[0].phase = Phase::Running;
    requests[1].phase = Phase::Running;
    requests[3].memory_cap_bytes = Some(6_000_000_000);
    let mut state = state(requests);
    // Literal fixture figures: 49.4 - 48 = 1.4 GB, so 6 GB cannot fit.
    assert_eq!(
        state.admission_reason(&RequestId("r4".into()), &config, Some(&sample()), 500, 10)?,
        Some("fifo_or_priority_reservation")
    );
    assert_eq!(
        config.memory_budget_bytes.unwrap_or(0) - state.memory_used(&config),
        1_400_000_000
    );
    // A 24 GB lease ends; a 30 GB head cannot fit, but the 6 GB backfill can.
    state.requests[0].phase = Phase::Succeeded;
    state.requests[2].memory_cap_bytes = Some(30_000_000_000);
    assert_eq!(
        state.admission_reason(&RequestId("r3".into()), &config, Some(&sample()), 500, 10)?,
        Some("memory_budget")
    );
    assert_eq!(
        state.admission_reason(&RequestId("r4".into()), &config, Some(&sample()), 500, 10)?,
        None
    );
    assert_eq!(
        state.admission_reason(&RequestId("r4".into()), &config, Some(&sample()), 500, 400)?,
        None
    );
    assert_eq!(
        state.admission_reason(
            &RequestId("r4".into()),
            &config,
            Some(&sample()),
            500,
            config.max_wait_ms
        )?,
        Some("fifo_or_priority_reservation")
    );
    Ok(())
}

/// Trace: FR-005-AC-4, FR-005-AC-8. Provenance: SWM-604.
#[test]
fn lease_accounted_aged_head_allows_fitting_backfill_until_hard_max_wait() -> Result<()> {
    let mut config = policy();
    config.capacity_units = 8;
    config.maximum_units = 8;
    config.aging_ms = 15_000; // Four priority levels reserve the head after 60 s.
    config.hold_ms = 14_400_000;
    config.memory_admission = MemoryAdmissionMode::LeaseAccounted;
    config.memory_budget_bytes = Some(51_539_607_552); // 48 GiB, displayed as 51.5 GB.
    let mut running = request(1, 0, 1, 0);
    running.phase = Phase::Running;
    running.owner = "long-job".into();
    running.started_clock_ms = Some(0);
    running.memory_cap_bytes = Some(38_824_509_440); // Displayed as 38.8 GB.
    let mut head = request(2, 2, 1, 0);
    head.owner = "head".into();
    head.memory_cap_bytes = Some(12_884_901_888); // Explicit 12 GiB, not decimal GB.
    let mut small = request(3, 0, 1, 1);
    small.owner = "backfill".into();
    let mut state = state(vec![running, head, small]);
    let host = sample();
    // Hand calculation: 51,539,607,552 - 38,824,509,440 = 12,715,098,112.
    // The 12 GiB head misses by 169,803,776 bytes (0.17 GB).
    assert_eq!(state.memory_used(&config), 38_824_509_440);
    for cap in [10_737_418_240, 8_589_934_592] {
        // 10.7 and 8.6 GB.
        state.requests[2].memory_cap_bytes = Some(cap);
        for clock in [59_999, 60_000, config.max_wait_ms - 1] {
            assert_eq!(state.next(&config, clock).map(|r| r.sequence), Some(2));
            assert_eq!(
                state.admission_reason(
                    &RequestId("r2".into()),
                    &config,
                    Some(&host),
                    500,
                    clock
                )?,
                Some("memory_budget")
            );
            assert_eq!(
                state.admission_reason(
                    &RequestId("r3".into()),
                    &config,
                    Some(&host),
                    500,
                    clock
                )?,
                None
            );
            assert!(38_824_509_440 + cap <= 51_539_607_552);
            assert!(
                !state
                    .block_observations(&RequestId("r3".into()), &config, Some(&host), 500, clock)?
                    .iter()
                    .any(|b| b.reason == "priority_reservation")
            );
        }
        assert_eq!(
            state.admission_reason(
                &RequestId("r3".into()),
                &config,
                Some(&host),
                500,
                config.max_wait_ms
            )?,
            Some("fifo_or_priority_reservation")
        );
    }
    // Other gates remain authoritative even during the backfill window.
    state.requests[2].memory_cap_bytes = Some(13_000_000_000);
    assert_eq!(
        state.admission_reason(&RequestId("r3".into()), &config, Some(&host), 500, 60_000)?,
        Some("fifo_or_priority_reservation")
    );
    state.requests[0].phase = Phase::Succeeded;
    assert_eq!(
        state.admission_reason(
            &RequestId("r2".into()),
            &config,
            Some(&host),
            500,
            config.max_wait_ms
        )?,
        None
    );
    Ok(())
}

/// Trace: FR-005-AC-1, FR-005-AC-8
#[test]
fn must_fix_precedes_aged_block_or_point_before_max_wait() -> Result<()> {
    let config = policy();
    for class in ["block", "point"] {
        let mut old = request(1, 2, 1, 0);
        old.class = class.to_owned();
        let mut urgent = request(2, 3, 1, 9_999);
        urgent.class = "must-fix".to_owned();
        let state = state(vec![old, urgent]);
        assert_eq!(state.next(&config, 10_000).map(|r| r.sequence), Some(2));
        assert_eq!(
            state.admission_reason(
                &RequestId("r2".into()),
                &config,
                Some(&sample()),
                500,
                10_000
            )?,
            None
        );
    }
    Ok(())
}

/// Trace: FR-005-AC-4, FR-005-AC-8. Provenance: SWM-601.
#[test]
fn max_wait_reserves_next_capacity_ahead_of_a_steady_must_fix_stream() -> Result<()> {
    const GB: u64 = 1_000_000_000;
    for mode in [
        MemoryAdmissionMode::LiveAvailable,
        MemoryAdmissionMode::LeaseAccounted,
    ] {
        for class in ["point", "block", "periodic"] {
            let mut config = policy();
            config.capacity_units = 8;
            config.maximum_units = 8;
            config.total_memory_bytes = 112 * GB;
            config.memory_reserve_bytes = 8 * GB;
            config.memory_budget_bytes = Some(104 * GB);
            config.memory_admission = mode;
            config.aging_ms = 60_000;
            let mut requests = Vec::new();
            for sequence in 1..=6 {
                let mut running = request(sequence, 3, 1, 0);
                running.phase = Phase::Running;
                running.class = "must-fix".into();
                running.owner = format!("running-{sequence}");
                running.memory_cap_bytes = Some(16 * GB);
                requests.push(running);
            }
            let mut old = request(7, 0, 1, 0);
            old.class = class.into();
            old.owner = "waiting".into();
            old.memory_cap_bytes = Some(12 * GB);
            requests.push(old);
            for sequence in 8..=19 {
                let mut urgent = request(sequence, 3, 1, config.max_wait_ms - 1);
                urgent.class = "must-fix".into();
                urgent.owner = format!("urgent-{sequence}");
                urgent.memory_cap_bytes = Some(16 * GB);
                requests.push(urgent);
            }
            let mut state = state(requests);
            let mut host = sample();
            host.memory_available_bytes = Some(112 * GB);
            assert_eq!(
                state
                    .next(&config, config.max_wait_ms - 1)
                    .map(|r| r.sequence),
                Some(8)
            );
            assert_eq!(
                state.next(&config, config.max_wait_ms).map(|r| r.sequence),
                Some(7)
            );
            assert_eq!(
                state.queue_position(&RequestId("r7".into()), &config, config.max_wait_ms),
                Some(1)
            );
            // Six 16 GB caps leave 8 GB; the old 12 GB request still cannot fit.
            assert_eq!(
                state.admission_reason(
                    &RequestId("r7".into()),
                    &config,
                    Some(&host),
                    500,
                    config.max_wait_ms
                )?,
                Some(if mode == MemoryAdmissionMode::LiveAvailable {
                    "memory_cap_sum"
                } else {
                    "memory_budget"
                })
            );
            // A smaller urgent request cannot backfill once the reservation is due.
            state.requests[7].memory_cap_bytes = Some(4 * GB);
            assert_eq!(
                state.admission_reason(
                    &RequestId("r8".into()),
                    &config,
                    Some(&host),
                    500,
                    config.max_wait_ms
                )?,
                Some("fifo_or_priority_reservation")
            );
            // One 16 GB lease ends: 80 + 12 = 92 <= 104 GB. The oldest gets it.
            state.requests[0].phase = Phase::Succeeded;
            assert_eq!(
                state.admission_reason(
                    &RequestId("r7".into()),
                    &config,
                    Some(&host),
                    500,
                    config.max_wait_ms
                )?,
                None
            );
            // Resource gates still apply to the reserved request.
            host.load_one = config.maximum_load;
            assert_eq!(
                state.admission_reason(
                    &RequestId("r7".into()),
                    &config,
                    Some(&host),
                    500,
                    config.max_wait_ms
                )?,
                Some("host_load")
            );
            host.load_one = 0.0;
            host.disk_available_bytes = 0;
            assert_eq!(
                state.admission_reason(
                    &RequestId("r7".into()),
                    &config,
                    Some(&host),
                    500,
                    config.max_wait_ms
                )?,
                Some("disk_reserve")
            );
            host.disk_available_bytes = 10_000;
            config.capacity_units = 5;
            assert_eq!(
                state.admission_reason(
                    &RequestId("r7".into()),
                    &config,
                    Some(&host),
                    500,
                    config.max_wait_ms
                )?,
                Some("capacity_occupied")
            );
        }
    }
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-601.
#[test]
fn max_wait_shorter_than_aging_stops_backfill_and_uses_oldest_eligible_sequence() -> Result<()> {
    let mut config = policy();
    config.max_wait_ms = 50;
    config.memory_admission = MemoryAdmissionMode::LeaseAccounted;
    config.memory_budget_bytes = Some(100);
    let mut large = request(1, 0, 1, 0);
    large.memory_cap_bytes = Some(200);
    let mut urgent = request(2, 3, 1, 25);
    urgent.class = "must-fix".into();
    let mut state = state(vec![large, urgent]);
    assert_eq!(state.next(&config, 49).map(|r| r.sequence), Some(2));
    assert_eq!(state.next(&config, 50).map(|r| r.sequence), Some(1));
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&sample()), 500, 50)?,
        Some("fifo_or_priority_reservation")
    );
    assert_eq!(state.next(&config, 100).map(|r| r.sequence), Some(1));
    state.requests[0].units = config.capacity_units + 1;
    assert_eq!(state.next(&config, 100).map(|r| r.sequence), Some(2));
    state.requests[0].units = 1;
    state.requests[0].stop = Some(StopReason::Cancelled);
    assert_eq!(state.next(&config, 100).map(|r| r.sequence), Some(2));
    Ok(())
}

/// Trace: FR-005-AC-8, FR-015-AC-3
#[test]
fn successful_command_with_degraded_supervision_keeps_real_exit_status() -> Result<()> {
    let mut running = request(1, 0, 1, 0);
    running.phase = Phase::Running;
    let mut state = state(vec![running]);
    state.finish(
        &RequestId("r1".into()),
        Completion {
            code: Some(0),
            signal: None,
            reason: Some("supervisor_lost"),
        },
        &policy(),
        500,
        500,
    )?;
    assert_eq!(state.requests[0].phase, Phase::Succeeded);
    assert_eq!(state.requests[0].exit_code, Some(0));
    assert_eq!(
        state.requests[0].reason.as_deref(),
        Some("supervision_degraded")
    );
    assert_eq!(state.events[0].trace.diagnostic.code, None);
    assert_eq!(state.events[0].trace.diagnostic.killed, None);
    Ok(())
}

/// Trace: FR-015-AC-3
#[test]
fn queue_trace_measures_each_state_and_overlapping_blockers() {
    use ix_build::wire::BlockObservation;
    let mut request = request(1, 0, 1, 1_000);
    request.trace.queue_depth_at_enqueue = 3;
    request.trace.requested_jobs = Some(8);
    request.trace.requested_memory_bytes = Some(48_000_000_000);
    request.observe_blocks(
        vec![
            BlockObservation {
                reason: "memory_budget".into(),
                value: 54.0,
                limit: 49.4,
                seconds: 0.0,
            },
            BlockObservation {
                reason: "units".into(),
                value: 9.0,
                limit: 8.0,
                seconds: 0.0,
            },
        ],
        1_000,
    );
    request.observe_blocks(Vec::new(), 4_000);
    request.phase = Phase::Running;
    request.started_at_ms = Some(4_000);
    request.started_clock_ms = Some(4_000);
    request.trace.running_at_ms = Some(4_500);
    request.command_started_clock_ms = Some(4_500);
    request.ended_at_ms = Some(6_500);
    request.ended_clock_ms = Some(6_500);
    request.memory_cap_bytes = Some(24_000_000_000);
    request.lease_record = Some(LeaseRecord {
        cargo_build_jobs: Some(4),
        ..Default::default()
    });
    let trace = request.trace_snapshot(99_999);
    assert_eq!(
        (
            trace.queued_seconds,
            trace.admitted_seconds,
            trace.running_seconds
        ),
        (3.0, 0.5, 2.0)
    );
    assert_eq!(
        (trace.requested_jobs, trace.granted_jobs),
        (Some(8), Some(4))
    );
    assert_eq!(
        (trace.requested_memory_bytes, trace.granted_memory_bytes),
        (Some(48_000_000_000), Some(24_000_000_000))
    );
    assert_eq!(
        trace
            .blocked_reasons
            .iter()
            .map(|r| r.seconds)
            .collect::<Vec<_>>(),
        [3.0, 3.0]
    );
}

/// Trace: FR-005-AC-8, FR-015-AC-3
#[test]
fn every_terminal_path_has_code_limit_measurement_and_roundtrips() -> Result<()> {
    use ix_build::wire::Code;
    let cases = [
        (
            Some(StopReason::MemoryCap),
            None,
            Some(9),
            None,
            Code::RssCap,
        ),
        (
            Some(StopReason::TimedOut),
            None,
            Some(9),
            None,
            Code::HoldTimeout,
        ),
        (
            Some(StopReason::Cancelled),
            None,
            Some(15),
            None,
            Code::Cancelled,
        ),
        (None, None, Some(15), None, Code::ExternalSignal),
        (None, Some(101), None, None, Code::CommandExit),
        (
            None,
            None,
            None,
            Some("supervisor_lost"),
            Code::SupervisionLost,
        ),
        (
            None,
            None,
            None,
            Some("host_rebooted"),
            Code::SupervisionLost,
        ),
        (
            None,
            None,
            None,
            Some("memory_cap_unavailable"),
            Code::RefusedCapUnavailable,
        ),
        (None, None, Some(9), Some("rss_cap"), Code::OomKilled),
    ];
    for (stop, code, signal, reason, expected) in cases {
        let mut running = request(1, 0, 1, 10);
        running.phase = Phase::Running;
        running.stop = stop;
        running.started_at_ms = Some(20);
        running.started_clock_ms = Some(20);
        running.memory_cap_bytes = Some(24_000_000_000);
        running.memory_limit_key = Some("policy.memory_limit_per_job_bytes*parallelism".into());
        running.measured_memory_bytes = Some(25_000_000_000);
        running.watchdog = Some(ProcessIdentity {
            pid: 42,
            started_seconds: 7,
        });
        running.lease_record = Some(LeaseRecord {
            memory_enforcement: if expected == Code::OomKilled {
                MemoryEnforcement::SystemdScope
            } else if expected == Code::RefusedCapUnavailable {
                MemoryEnforcement::Refused
            } else {
                MemoryEnforcement::RssWatchdog
            },
            ..Default::default()
        });
        let mut state = state(vec![running]);
        state.finish(
            &RequestId("r1".into()),
            Completion {
                code,
                signal,
                reason,
            },
            &policy(),
            500,
            500,
        )?;
        let diagnostic = &state.events[0].trace.diagnostic;
        assert_eq!(diagnostic.code, Some(expected));
        assert!(
            diagnostic.limit_key.is_some()
                && diagnostic.limit_value.is_some()
                && diagnostic.measured_value.is_some()
        );
        let message = diagnostic.message.as_deref().unwrap_or("");
        let expected_line = match expected {
            Code::RssCap => {
                "ix-build: IB_RSS_CAP request=r1 limit=policy.memory_limit_per_job_bytes*parallelism=24000000000 measured=25000000000 (rss_bytes) killed=pgid:42/true"
            }
            Code::OomKilled => {
                "ix-build: IB_OOM_KILLED request=r1 limit=policy.memory_limit_per_job_bytes*parallelism=24000000000 measured=>=1 (cgroup oom_kill counter) killed=pgid:42/true"
            }
            Code::HoldTimeout => {
                "ix-build: IB_HOLD_TIMEOUT request=r1 limit=policy.hold_ms=1000 measured=480 (output_or_cpu_inactivity_ms) killed=pgid:42/true"
            }
            Code::Cancelled => {
                "ix-build: IB_CANCELLED request=r1 limit=policy.run_permitted=true measured=false (cancelled by caller) killed=pgid:42/true"
            }
            Code::ExternalSignal => {
                "ix-build: IB_EXTERNAL_SIGNAL request=r1 limit=policy.external_signals=none measured=15 (terminated by signal 15 from outside ix-build) killed=pgid:42/true"
            }
            Code::CommandExit => {
                "ix-build: IB_COMMAND_EXIT request=r1 limit=policy.success_exit_code=0 measured=101 (command exit status) killed=pgid:42/true"
            }
            Code::SupervisionLost if code == Some(0) => {
                "ix-build: IB_SUPERVISION_LOST request=r1 limit=policy.supervision_required=true measured=degraded (supervision degraded; command exited 0) killed=pgid:42/true"
            }
            Code::SupervisionLost => {
                "ix-build: IB_SUPERVISION_LOST request=r1 limit=policy.supervision_required=true measured=false (worker=unavailable watchdog=42; command exit status not observed) killed=pgid:42/true"
            }
            Code::RefusedCapUnavailable => {
                "ix-build: IB_REFUSED_CAP_UNAVAILABLE request=r1 limit=policy.on_missing_cgroup=rss_watchdog measured=unavailable (required memory cap backend) killed=not-started/true"
            }
            _ => {
                return Err(Error::new(
                    ErrorCode::State,
                    "missing hand-written termination oracle",
                ));
            }
        };
        if matches!(expected, Code::RssCap | Code::OomKilled) {
            assert_eq!(
                message.split_once("; cap source=").map(|parts| parts.0),
                Some(expected_line)
            );
            assert!(message.contains("increase"));
        } else {
            assert_eq!(message, expected_line);
        }
        assert!(
            message.starts_with("ix-build: IB_")
                && message.contains(" limit=")
                && message.contains(" measured=")
                && message.contains(" killed="),
            "{message}"
        );
        assert_eq!(state.requests[0].trace.finished_at_ms, Some(500));
        let bytes = serde_json::to_vec(&state)?;
        let recovered: State = serde_json::from_slice(&bytes)?;
        assert_eq!(
            recovered.events[0].trace.diagnostic.message,
            diagnostic.message
        );
        assert_eq!(recovered.requests[0].trace.diagnostic.code, Some(expected));
    }
    Ok(())
}

#[test]
fn hold_timeout_reason_names_limit_value_and_policy_field() {
    assert_eq!(
        hold_timeout_reason(5_400_000),
        "hold_timeout: command produced no captured output or process CPU progress for policy hold_ms=5400000 ms; change the inactivity limit in policy hold_ms"
    );
}

/// Trace: FR-005-AC-4. Provenance: SWM-650.
#[test]
fn hold_deadline_extends_once_for_new_output_then_expires_when_output_stalls() {
    let mut request = request(1, 0, 1, 100);
    request.phase = Phase::Running;
    request.started_clock_ms = Some(100);
    request.hold_deadline_clock_ms = Some(1_100);

    assert_eq!(
        request.observe_hold_deadline(1_099, 1_000, 0, Some(0)),
        HoldDecision::Waiting
    );
    assert_eq!(
        request.observe_hold_deadline(1_100, 1_000, 12, Some(0)),
        HoldDecision::Extended
    );
    assert_eq!(request.hold_deadline_clock_ms, Some(2_100));
    assert_eq!(request.hold_output_bytes, 12);
    assert_eq!(request.hold_extensions, 1);
    assert_eq!(
        request.observe_hold_deadline(2_100, 1_000, 12, Some(0)),
        HoldDecision::Expired
    );
}

/// Trace: FR-005-AC-4. Provenance: SWM-650.
#[test]
fn hold_deadline_extends_for_silent_cpu_progress() {
    let mut request = request(1, 0, 1, 100);
    request.phase = Phase::Running;
    request.started_clock_ms = Some(100);
    request.hold_deadline_clock_ms = Some(1_100);

    assert_eq!(
        request.observe_hold_deadline(1_100, 1_000, 0, Some(9)),
        HoldDecision::Expired
    );
    assert_eq!(
        request.observe_hold_deadline(1_100, 1_000, 0, Some(10)),
        HoldDecision::Extended
    );
    assert_eq!(request.hold_deadline_clock_ms, Some(2_100));
    assert_eq!(request.hold_output_bytes, 0);
    assert_eq!(request.hold_cpu_time_ms, 10);
    assert_eq!(request.hold_extensions, 1);
    assert_eq!(
        request.observe_hold_deadline(2_100, 1_000, 0, Some(10)),
        HoldDecision::Expired
    );
}

/// Trace: FR-005-AC-4. Provenance: SWM-650.
#[test]
fn hold_deadline_starts_with_the_command_not_the_lease_grant() {
    let mut request = request(1, 0, 1, 100);
    request.phase = Phase::Running;
    request.started_clock_ms = Some(100);

    assert_eq!(
        request.observe_hold_deadline(5_000, 1_000, 0, Some(0)),
        HoldDecision::Waiting
    );
    request.command_started_clock_ms = Some(5_000);
    assert_eq!(
        request.observe_hold_deadline(5_999, 1_000, 0, Some(0)),
        HoldDecision::Waiting
    );
    assert_eq!(
        request.observe_hold_deadline(6_000, 1_000, 0, Some(0)),
        HoldDecision::Expired
    );
}

/// Trace: FR-005-AC-1, FR-005-AC-2
#[test]
fn equal_priority_is_fifo_and_priority_wins_before_reservation() {
    let config = policy();
    let mut state = state(vec![request(1, 0, 1, 0), request(2, 0, 1, 0)]);
    assert_eq!(
        state.next(&config, 1).map(|request| request.sequence),
        Some(1)
    );
    state.requests.push(request(3, 2, 1, 1));
    assert_eq!(
        state.next(&config, 1).map(|request| request.sequence),
        Some(3)
    );
}

/// Trace: FR-015-AC-3
#[test]
fn queue_wait_event_uses_monotonic_age_after_reboot_recovery() -> Result<()> {
    let config = policy();
    let mut queued = request(1, 0, 1, 1_000);
    queued.enqueued_clock_ms = 20;
    queued.phase = Phase::Running;
    queued.started_at_ms = Some(6_080);
    queued.started_clock_ms = Some(100);
    let mut state = state(vec![queued]);
    state.boot_time = 5;
    state.event(&RequestId("r1".into()), &config, 6_080, 100)?;
    assert_eq!(state.events[0].wait_ms, 80);
    Ok(())
}

/// Trace: FR-015-AC-3
#[test]
fn queue_wait_event_uses_monotonic_age_despite_wall_clock_step() -> Result<()> {
    let config = policy();
    let mut queued = request(1, 0, 1, 6_000);
    queued.enqueued_clock_ms = 100;
    queued.phase = Phase::Running;
    queued.started_at_ms = Some(999_999_999);
    queued.started_clock_ms = Some(250);
    let mut state = state(vec![queued]);
    state.boot_time = 5;
    state.event(&RequestId("r1".into()), &config, 999_999_999, 250)?;
    assert_eq!(state.events[0].wait_ms, 150);
    Ok(())
}

/// Trace: FR-005-AC-1, FR-005-AC-8
#[test]
fn large_old_request_reserves_total_capacity_under_sustained_priority_arrivals() -> Result<()> {
    let mut config = policy();
    config.aging_ms = 60_000;
    let seventy_minutes = 4_200_000;
    let mut running = request(1, 0, 1, 0);
    running.phase = Phase::Running;
    let mut state = state(vec![running, request(2, 0, 2, 0)]);
    for sequence in 3..100 {
        state
            .requests
            .push(request(sequence, 2, 1, seventy_minutes - 1));
    }
    assert_eq!(
        state
            .next(&config, seventy_minutes)
            .map(|request| request.sequence),
        Some(2)
    );
    assert_eq!(
        state.admission_reason(
            &RequestId("r2".into()),
            &config,
            Some(&sample()),
            500,
            seventy_minutes
        )?,
        Some("capacity_occupied")
    );
    assert_eq!(
        state.admission_reason(
            &RequestId("r3".into()),
            &config,
            Some(&sample()),
            500,
            seventy_minutes
        )?,
        Some("fifo_or_priority_reservation")
    );
    state
        .requests
        .get_mut(0)
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture missing"))?
        .phase = Phase::Succeeded;
    assert_eq!(
        state.admission_reason(
            &RequestId("r2".into()),
            &config,
            Some(&sample()),
            500,
            seventy_minutes
        )?,
        None
    );
    Ok(())
}

/// Trace: FR-005-AC-2, FR-005-AC-3
#[test]
fn capacity_shrink_retains_occupancy_and_suspends_infeasible_reservation() -> Result<()> {
    let mut config = policy();
    let mut running = request(1, 0, 2, 0);
    running.phase = Phase::Running;
    let state = state(vec![running, request(2, 0, 2, 0), request(3, 1, 1, 1)]);
    config.capacity_units = 1;
    assert_eq!(state.used(), 2);
    assert_eq!(
        state.next(&config, 1000).map(|request| request.sequence),
        Some(3)
    );
    assert_eq!(
        state.admission_reason(&RequestId("r3".into()), &config, Some(&sample()), 500, 1000)?,
        Some("capacity_occupied")
    );
    config.capacity_units = 2;
    assert_eq!(
        state.next(&config, 1000).map(|request| request.sequence),
        Some(2)
    );
    Ok(())
}

/// Trace: FR-005-AC-3
#[test]
fn missing_stale_wrong_host_and_resource_pressure_refuse_admission() -> Result<()> {
    let config = policy();
    let state = state(vec![request(1, 0, 1, 0)]);
    let id = RequestId("r1".into());
    assert_eq!(
        state.admission_reason(&id, &config, None, 500, 0)?,
        Some("host_sample_unavailable")
    );
    let mut input = sample();
    input.observed_at_ms = 0;
    assert_eq!(
        state.admission_reason(
            &id,
            &config,
            Some(&input),
            crate::config::SAMPLE_MAX_AGE_MS + 1,
            0
        )?,
        Some("host_sample_invalid_or_stale")
    );
    input = sample();
    input.host = "other".into();
    assert_eq!(
        input.block_reason(&config, 500, 0, 1),
        Some("host_sample_invalid_or_stale")
    );
    input = sample();
    input.disk_available_bytes = 99;
    assert_eq!(input.block_reason(&config, 500, 0, 1), Some("disk_reserve"));
    input = sample();
    input.memory_available_bytes = Some(199);
    assert_eq!(
        input.block_reason(&config, 500, 0, 1),
        Some("memory_reserve")
    );
    input = sample();
    input.load_one = config.maximum_load;
    assert_eq!(input.block_reason(&config, 500, 0, 1), Some("host_load"));
    Ok(())
}

#[test]
fn lease_accounted_admission_uses_caps_without_reading_available_memory() -> Result<()> {
    let mut config = policy();
    config.memory_admission = crate::config::MemoryAdmissionMode::LeaseAccounted;
    config.memory_budget_bytes = Some(1_000);

    let mut running = request(1, 0, 1, 0);
    running.phase = Phase::Running;
    running.memory_cap_bytes = Some(650);
    let mut queued = request(2, 0, 1, 0);
    queued.memory_cap_bytes = Some(350);
    let mut state = state(vec![running, queued]);
    let mut sample = sample();
    sample.memory_available_bytes = Some(0);

    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&sample), 500, 500,)?,
        None
    );
    state.find_mut(&RequestId("r2".into()))?.memory_cap_bytes = Some(351);
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&sample), 500, 500,)?,
        Some("memory_budget")
    );
    Ok(())
}

/// Trace: FR-005-AC-5, FR-005-AC-7
#[test]
fn terminal_status_and_transition_telemetry_preserve_exit_and_signal() -> Result<()> {
    let config = policy();
    let mut request = request(1, 2, 1, 10);
    request.started_clock_ms = Some(20);
    request.started_at_ms = Some(20);
    request.phase = Phase::Running;
    let mut state = state(vec![request]);
    state.finish(
        &RequestId("r1".into()),
        Completion {
            code: Some(75),
            ..Completion::default()
        },
        &config,
        30,
        30,
    )?;
    let request = state.find(&RequestId("r1".into()))?;
    assert_eq!(request.phase, Phase::Failed);
    assert_eq!(request.exit_code, Some(75));
    let event = state
        .events
        .first()
        .ok_or_else(|| Error::new(ErrorCode::State, "missing event"))?;
    assert_eq!(event.wait_ms, 10);
    assert_eq!(event.hold_ms, Some(10));
    assert_eq!(event.free_units, 2);
    assert_eq!(event.event_id, "store:e1");
    let encoded = serde_json::to_string(event)?;
    assert!(!encoded.contains("/usr/bin/true"));
    Ok(())
}

/// Provenance: SWM-494. Trace: FR-005-AC-4
#[test]
fn owner_share_admits_waiting_owner_before_flood_and_stays_work_conserving() -> Result<()> {
    let config = policy();
    let mut flood = request(1, 0, 1, 0);
    flood.owner = "flood".into();
    flood.phase = Phase::Running;
    let mut queued = request(2, 0, 1, 0);
    queued.owner = "flood".into();
    let mut other = request(3, 0, 1, 0);
    other.owner = "other".into();
    let mut state = state(vec![flood, queued, other]);
    assert_eq!(state.next(&config, 500).map(|r| r.sequence), Some(3));
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&sample()), 500, 500)?,
        Some("owner_share")
    );
    assert_eq!(
        state.admission_reason(&RequestId("r3".into()), &config, Some(&sample()), 500, 500)?,
        None
    );
    assert!(
        state
            .block_observations(&RequestId("r2".into()), &config, Some(&sample()), 500, 500)?
            .iter()
            .any(|r| r.reason == "owner_share")
    );
    state.requests.remove(2);
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&sample()), 500, 500)?,
        None
    );
    Ok(())
}

/// Provenance: SWM-494. Trace: FR-005-AC-4
#[test]
fn owner_share_allows_first_large_request_and_respects_configured_share() {
    let mut config = policy();
    config.capacity_units = 4;
    config.owner_running_share = Some(1);
    let mut one = request(1, 0, 2, 0);
    one.owner = "one".into();
    let mut two = request(2, 0, 1, 0);
    two.owner = "two".into();
    let mut state = state(vec![one, two]);
    assert_eq!(state.next(&config, 500).map(|r| r.sequence), Some(1));
    state.requests[0].phase = Phase::Running;
    let mut more = request(3, 0, 1, 0);
    more.owner = "one".into();
    state.requests.push(more);
    assert_eq!(state.next(&config, 500).map(|r| r.sequence), Some(2));
}

/// Provenance: SWM-494. Trace: FR-005-AC-4
#[test]
fn owner_share_reserves_capacity_for_large_waiter() -> Result<()> {
    let config = policy();
    let mut first = request(1, 0, 1, 0);
    first.owner = "busy".into();
    first.phase = Phase::Running;
    first.started_at_ms = Some(1);
    first.started_clock_ms = Some(1);
    let mut more = request(2, 0, 1, 0);
    more.owner = "busy".into();
    let mut waiting = request(3, 0, 2, 0);
    waiting.owner = "waiting".into();
    let mut state = state(vec![first, more, waiting]);
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&sample()), 500, 300)?,
        Some("owner_share")
    );
    assert_eq!(
        state.admission_reason(&RequestId("r3".into()), &config, Some(&sample()), 500, 300)?,
        Some("capacity_occupied")
    );
    state.requests[0].phase = Phase::Succeeded;
    assert_eq!(
        state.admission_reason(&RequestId("r3".into()), &config, Some(&sample()), 500, 300)?,
        None
    );
    Ok(())
}

/// Provenance: SWM-494. Trace: FR-005-AC-4
#[test]
fn owner_turn_uses_grant_time_instead_of_enqueue_order() {
    let config = policy();
    let mut old_a = request(1, 0, 1, 0);
    old_a.owner = "a".into();
    old_a.phase = Phase::Succeeded;
    old_a.started_clock_ms = Some(200);
    old_a.started_at_ms = Some(200);
    let mut old_b = request(100, 0, 1, 0);
    old_b.owner = "b".into();
    old_b.phase = Phase::Succeeded;
    old_b.started_clock_ms = Some(100);
    old_b.started_at_ms = Some(100);
    let mut a = request(2, 0, 1, 0);
    a.owner = "a".into();
    let mut b = request(101, 0, 1, 0);
    b.owner = "b".into();
    let state = state(vec![old_a, old_b, a, b]);
    assert_eq!(
        state.next(&config, 300).map(|r| r.id.0.as_str()),
        Some("r101")
    );
}

/// Provenance: SWM-494. Trace: FR-005-AC-4
#[test]
fn owner_turn_uses_ledger_order_across_reboot_and_wall_clock_step() -> Result<()> {
    let config = policy();
    let mut old = request(1, 0, 1, 0);
    old.owner = "a".into();
    old.phase = Phase::Running;
    old.started_at_ms = Some(900_000);
    old.started_clock_ms = Some(800_000);
    let mut recent = request(2, 0, 1, 0);
    recent.owner = "b".into();
    recent.phase = Phase::Running;
    recent.started_at_ms = Some(100);
    recent.started_clock_ms = Some(10);
    let mut a = request(3, 0, 1, 0);
    a.owner = "a".into();
    let mut b = request(4, 0, 1, 0);
    b.owner = "b".into();
    let mut state = state(vec![old, recent, a, b]);
    state.event(&RequestId("r1".into()), &config, 900_000, 800_000)?;
    state.event(&RequestId("r2".into()), &config, 100, 10)?;
    state.requests[0].phase = Phase::Succeeded;
    state.requests[1].phase = Phase::Succeeded;
    assert_eq!(
        state.next(&config, 500).map(|r| r.id.0.as_str()),
        Some("r3")
    );
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-559.
#[trace("FR-005-AC-4")]
#[test]
fn live_growth_headroom_uses_current_usage_and_preserves_the_reserve() -> Result<()> {
    let mut config = policy();
    config.memory_expected_peak_percent = 100;
    config.total_memory_bytes = 1000;
    config.memory_budget_bytes = Some(900);
    config.memory_reserve_bytes = 100;
    config.memory_cap_overcommit_percent = 200;
    let mut running = request(1, 0, 1, 0);
    running.phase = Phase::Running;
    running.memory_cap_bytes = Some(400);
    running.lease_record = Some(LeaseRecord {
        latest_memory_sample: Some(MemorySample {
            contributors: Vec::new(),
            bytes: 100,
            metric: MemoryMetric::Rss,
        }),
        ..Default::default()
    });
    let mut queued = request(2, 0, 1, 0);
    queued.memory_cap_bytes = Some(200);
    queued.memory_limit_key = Some("request.memory_bytes".into());
    let mut state = state(vec![running, queued]);
    let mut host = sample();
    host.memory_available_bytes = Some(600);
    // (400 - 100) + 200 + 100 = 600: equality admits.
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&host), 500, 500)?,
        None
    );
    host.memory_available_bytes = Some(599);
    let blocks =
        state.block_observations(&RequestId("r2".into()), &config, Some(&host), 500, 500)?;
    let growth = blocks
        .iter()
        .find(|b| b.reason == "memory_growth_headroom")
        .ok_or_else(|| Error::new(ErrorCode::State, "missing growth blocker"))?;
    assert_eq!((growth.value, growth.limit), (600.0, 599.0));
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&host), 500, 500)?,
        Some("memory_growth_headroom")
    );
    // Growth uses physical available memory once, rather than charging it twice.
    state.requests[0]
        .lease_record
        .as_mut()
        .ok_or_else(|| Error::new(ErrorCode::State, "missing lease"))?
        .latest_memory_sample
        .as_mut()
        .ok_or_else(|| Error::new(ErrorCode::State, "missing sample"))?
        .bytes = 300;
    host.memory_available_bytes = Some(400);
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&host), 500, 500)?,
        None
    );
    // Unreadable/missing samples reserve the entire expected peak.
    state.requests[0].memory_sample_failures = 1;
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&host), 500, 500)?,
        Some("memory_growth_headroom")
    );
    state.requests[0].memory_sample_failures = 0;
    state.requests[0].lease_record = None;
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&host), 500, 500)?,
        Some("memory_growth_headroom")
    );
    // Explicitly opting into a 50% expected peak gives 200 + 100 + 100 = 400.
    config.memory_expected_peak_percent = 50;
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&host), 500, 500)?,
        None
    );
    host.memory_available_bytes = None;
    host.memory_available_error = Some("unreadable".into());
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&host), 500, 500)?,
        Some("memory_growth_headroom")
    );
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-572.
#[test]
fn live_memory_backfill_fits_both_bounds_and_stops_at_the_reservation_deadline() -> Result<()> {
    const GB: u64 = 1_000_000_000;
    let mut config = policy();
    config.total_memory_bytes = 64 * GB;
    config.memory_reserve_bytes = 20 * GB;
    config.capacity_units = 8;
    config.maximum_units = 8;
    let mut first = request(1, 0, 1, 0);
    first.phase = Phase::Running;
    first.memory_cap_bytes = Some(12 * GB);
    first.lease_record = Some(LeaseRecord {
        latest_memory_sample: Some(MemorySample {
            bytes: 2 * GB,
            metric: MemoryMetric::Rss,
            contributors: Vec::new(),
        }),
        ..Default::default()
    });
    let mut second = first.clone();
    second.id = RequestId("r2".into());
    second.sequence = 2;
    let mut head = request(3, 2, 1, 0);
    head.memory_cap_bytes = Some(40 * GB);
    let mut small = request(4, 0, 1, 1);
    small.memory_cap_bytes = Some(20 * GB);
    let mut state = state(vec![first, second, head, small]);
    let mut host = sample();
    host.memory_available_bytes = Some(39_600_000_000);
    // Head: caps 24 + 40 = 64 > 44; growth 4 + 4 + 20 + 20 = 48 > 39.6.
    let blocks =
        state.block_observations(&RequestId("r3".into()), &config, Some(&host), 500, 10)?;
    assert!(
        blocks
            .iter()
            .any(|b| b.reason == "memory_cap_sum" && b.value == 64e9 && b.limit == 44e9)
    );
    assert!(
        blocks
            .iter()
            .any(|b| b.reason == "memory_growth_headroom" && b.value == 48e9 && b.limit == 39.6e9)
    );
    // Backfill: caps 24 + 20 = 44; growth 4 + 4 + 10 + 20 = 38 <= 39.6.
    assert_eq!(
        state.admission_reason(&RequestId("r4".into()), &config, Some(&host), 500, 10)?,
        None
    );
    host.memory_available_bytes = Some(38 * GB - 1);
    assert_eq!(
        state.admission_reason(&RequestId("r4".into()), &config, Some(&host), 500, 10)?,
        Some("memory_growth_headroom")
    );
    host.memory_available_bytes = Some(38 * GB);
    assert_eq!(
        state.admission_reason(&RequestId("r4".into()), &config, Some(&host), 500, 10)?,
        None
    );
    state.requests[3].memory_cap_bytes = Some(20 * GB + 1);
    assert_eq!(
        state.admission_reason(&RequestId("r4".into()), &config, Some(&host), 500, 10)?,
        Some("memory_cap_sum")
    );
    state.requests[3].memory_cap_bytes = Some(20 * GB);
    let deadline = (u64::from(config.max_priority()) + 1) * config.aging_ms;
    assert_eq!(
        state.admission_reason(
            &RequestId("r4".into()),
            &config,
            Some(&host),
            500,
            deadline - 1
        )?,
        None
    );
    assert_eq!(
        state.admission_reason(&RequestId("r4".into()), &config, Some(&host), 500, deadline)?,
        Some("fifo_or_priority_reservation")
    );
    // Ending running leases releases the bounded reservation and lets the head run.
    state.requests[0].phase = Phase::Succeeded;
    state.requests[1].phase = Phase::Succeeded;
    host.memory_available_bytes = Some(64 * GB);
    assert_eq!(
        state.admission_reason(&RequestId("r3".into()), &config, Some(&host), 500, deadline)?,
        None
    );
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-559.
#[test]
fn live_cap_sum_has_an_independent_numeric_limit_even_after_builds_grow() -> Result<()> {
    let mut config = policy();
    config.total_memory_bytes = 1000;
    config.memory_budget_bytes = Some(900);
    config.memory_reserve_bytes = 100;
    config.memory_expected_peak_percent = 1;
    let mut first = request(1, 0, 1, 0);
    first.phase = Phase::Running;
    first.memory_cap_bytes = Some(500);
    let mut second = request(2, 0, 1, 0);
    second.memory_cap_bytes = Some(401);
    let state = state(vec![first, second]);
    let blocks =
        state.block_observations(&RequestId("r2".into()), &config, Some(&sample()), 500, 500)?;
    let cap = blocks
        .iter()
        .find(|b| b.reason == "memory_cap_sum")
        .ok_or_else(|| Error::new(ErrorCode::State, "missing cap blocker"))?;
    assert_eq!((cap.value, cap.limit), (901.0, 900.0));
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&sample()), 500, 500)?,
        Some("memory_cap_sum")
    );
    config.memory_cap_overcommit_percent = 101; // floor(900 * 1.01) = 909.
    assert_eq!(
        state.admission_reason(&RequestId("r2".into()), &config, Some(&sample()), 500, 500)?,
        None
    );
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-559.
#[test]
fn live_incident_ten_large_caps_cannot_grow_together_on_a_64_gb_host() -> Result<()> {
    const GB: u64 = 1_000_000_000;
    let mut config = policy();
    config.total_memory_bytes = 64 * GB;
    config.capacity_units = 10;
    config.maximum_units = 10;
    config.memory_budget_bytes = Some(52 * GB);
    config.memory_reserve_bytes = 12 * GB;
    // An owner explicitly permits a single large build. The default would refuse it.
    config.max_request_memory = Some(52 * GB);
    let requests = (1..=10)
        .map(|n| {
            let mut r = request(n, 0, 1, 0);
            r.memory_cap_bytes = Some(52 * GB);
            r
        })
        .collect();
    let mut state = state(requests);
    let mut host = sample();
    host.memory_available_bytes = Some(64 * GB);
    let mut admitted = 0;
    for n in 1..=10 {
        let id = RequestId(format!("r{n}"));
        if state
            .admission_reason(&id, &config, Some(&host), 500, 500)?
            .is_none()
        {
            state.find_mut(&id)?.phase = Phase::Running;
            admitted += 1;
        }
    }
    assert_eq!(admitted, 1);
    for usage in [0, 20 * GB, 52 * GB] {
        host.memory_available_bytes = Some(64 * GB - usage);
        state.requests[0].lease_record = Some(LeaseRecord {
            latest_memory_sample: Some(MemorySample {
                contributors: Vec::new(),
                bytes: usage,
                metric: MemoryMetric::Rss,
            }),
            ..Default::default()
        });
        assert_eq!(
            state.admission_reason(&RequestId("r2".into()), &config, Some(&host), 500, 500)?,
            Some(if usage == 52 * GB {
                "memory_reserve"
            } else {
                "memory_cap_sum"
            })
        );
    }
    config.max_request_memory = None;
    assert_eq!(config.request_memory_cap(), Some(26 * GB));
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-572.
#[test]
fn live_mitigated_five_running_builds_allow_growth_blocked_head_backfill() -> Result<()> {
    const GB: u64 = 1_000_000_000;
    let mut config = policy();
    config.total_memory_bytes = 64 * GB;
    config.memory_reserve_bytes = 12 * GB;
    config.capacity_units = 16;
    config.maximum_units = 16;
    config.memory_expected_peak_percent = 40;
    config.memory_cap_overcommit_percent = 150;
    let mut requests = Vec::new();
    for n in 1..=5 {
        let mut r = request(n, 0, 1, 0);
        r.phase = Phase::Running;
        r.memory_cap_bytes = Some(12 * GB);
        r.lease_record = Some(LeaseRecord {
            latest_memory_sample: Some(MemorySample {
                bytes: GB,
                metric: MemoryMetric::Rss,
                contributors: Vec::new(),
            }),
            ..Default::default()
        });
        requests.push(r);
    }
    let mut head = request(6, 2, 1, 0);
    head.memory_cap_bytes = Some(18 * GB);
    requests.push(head);
    let mut small = request(7, 0, 1, 1);
    small.memory_cap_bytes = Some(8 * GB);
    requests.push(small);
    let state = state(requests);
    let mut host = sample();
    host.memory_available_bytes = Some(35 * GB);
    // Cap sum: 60 + 18 = 78 == (64 - 12) * 1.5, so only growth blocks.
    // Unused growth: 5 * (4.8 - 1) + 7.2 + 12 = 38.2 GB > 35 GB.
    assert_eq!(
        state.admission_reason(&RequestId("r6".into()), &config, Some(&host), 500, 10)?,
        Some("memory_growth_headroom")
    );
    let blocks =
        state.block_observations(&RequestId("r6".into()), &config, Some(&host), 500, 10)?;
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        (&*blocks[0].reason, blocks[0].value, blocks[0].limit),
        ("memory_growth_headroom", 38.2e9, 35e9)
    );
    // Smaller candidate: 60 + 8 = 68 <= 78; 19 + 3.2 + 12 = 34.2 <= 35.
    assert_eq!(
        state.admission_reason(&RequestId("r7".into()), &config, Some(&host), 500, 10)?,
        None
    );
    let deadline = (u64::from(config.max_priority()) + 1) * config.aging_ms;
    assert_eq!(
        state.admission_reason(&RequestId("r7".into()), &config, Some(&host), 500, deadline)?,
        Some("fifo_or_priority_reservation")
    );
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-571.
#[test]
fn parent_exit_withdraws_queued_children_without_touching_unrelated_requests() -> Result<()> {
    let mut parent = request(1, 0, 1, 0);
    parent.phase = Phase::Running;
    let mut child = request(2, 0, 1, 0);
    child.parent_request = Some(parent.id.clone());
    let unrelated = request(3, 0, 1, 0);
    let parent_id = parent.id.clone();
    let child_id = child.id.clone();
    let other_id = unrelated.id.clone();
    let mut state = state(vec![parent, child, unrelated]);
    state.finish(
        &parent_id,
        Completion {
            code: Some(0),
            signal: None,
            reason: None,
        },
        &policy(),
        10,
        10,
    )?;
    assert_eq!(state.find(&child_id)?.phase, Phase::Cancelled);
    assert_eq!(state.find(&child_id)?.reason.as_deref(), Some("cancelled"));
    assert_eq!(state.find(&other_id)?.phase, Phase::Queued);
    Ok(())
}

fn classed(sequence: u64, class: &str, priority: u32, owner: &str) -> Request {
    let mut row = request(sequence, priority, 1, 0);
    row.class = class.into();
    row.owner = owner.into();
    row
}

fn order(state: &State, config: &Config, clock: u64) -> Vec<u64> {
    let positions = state.queue_positions(config, clock);
    let mut rows: Vec<_> = state
        .requests
        .iter()
        .filter(|r| r.phase == Phase::Queued)
        .map(|r| (positions.get(&r.id.0).copied(), r.sequence))
        .collect();
    rows.sort_unstable();
    rows.into_iter().map(|(_, sequence)| sequence).collect()
}

#[trace("FR-017-AC-5")]
#[test]
fn waiting_requests_go_by_class_then_first_project_then_owner_turn_then_arrival() {
    let mut config = policy();
    config.owner_running_share = Some(2);
    // Owner `recent` was granted last, so its same-class work goes after `idle`'s.
    let mut granted = classed(1, "point", 2, "recent");
    granted.phase = Phase::Succeeded;
    granted.started_at_ms = Some(50);
    let rows = vec![
        granted,
        classed(2, "periodic", 0, "never"),
        classed(3, "block", 1, "recent"),
        classed(4, "block", 1, "idle"),
        classed(5, "block", 1, "idle"),
        classed(6, "point", 2, "recent"),
        classed(7, "must-fix", 3, "recent"),
    ];
    let mut state = state(rows);
    assert_eq!(order(&state, &config, 10), [7, 6, 4, 5, 3, 2]);
    assert_eq!(state.next(&config, 10).map(|r| r.sequence), Some(7));
    // The first project leads its own class only, by ticket team or by repository.
    config.first_project = Some("swm".into());
    state.requests[2].ticket = "SWM-1017".into();
    assert_eq!(order(&state, &config, 10), [7, 6, 3, 4, 5, 2]);
    state.requests[2].ticket = "TEST-1".into();
    state.requests[4].telemetry.repo = "SWM".into();
    assert_eq!(order(&state, &config, 10), [7, 6, 5, 4, 3, 2]);
}

#[trace("FR-017-AC-6")]
#[test]
fn an_aged_low_class_request_outranks_newer_first_project_and_must_fix_work() {
    let mut config = policy();
    config.max_wait_ms = 1_000;
    config.first_project = Some("SWM".into());
    let mut first = classed(2, "point", 2, "first");
    first.ticket = "SWM-1".into();
    first.enqueued_clock_ms = 399;
    let mut urgent = classed(3, "must-fix", 3, "first");
    urgent.enqueued_clock_ms = 399;
    let state = state(vec![classed(1, "periodic", 0, "other"), first, urgent]);
    // Four 100 ms aging steps reserve the turn below must-fix; the maximum wait leads all.
    assert_eq!(order(&state, &config, 399), [3, 2, 1]);
    assert_eq!(order(&state, &config, 400), [3, 1, 2]);
    assert_eq!(order(&state, &config, 1_000), [1, 3, 2]);
}
