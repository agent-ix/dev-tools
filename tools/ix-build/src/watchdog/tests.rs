// SPDX-License-Identifier: MIT
//! Controlled command birth and descendant fork after a process snapshot.

use super::*;
use crate::model::ProcessIdentity;

/// Trace: FR-005-AC-4. Provenance: SWM-650.
#[test]
fn watchdog_startup_timeout_commits_before_waiting_for_ready() -> Result<()> {
    let root = tempfile::tempdir()?;
    let policy = root.path().join("policy.json");
    std::fs::write(&policy, include_bytes!("../../policy.example.json"))?;
    let store = Store::open(&root.path().join("state"), &policy)?;
    let id = crate::runtime::enqueue(&store, "owner", "SWM-650", 1, 0, None, &["true".into()])?;
    let worker = ProcessIdentity {
        pid: 10_000,
        started_seconds: 1,
    };
    let watchdog = ProcessIdentity {
        pid: 20_000,
        started_seconds: 1,
    };
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.phase = Phase::Running;
        request.worker = Some(worker);
        request.watchdog = Some(watchdog);
        request.worker_generation = 1;
        request.started_at_ms = Some(100);
        request.started_clock_ms = Some(100);
        request.command_started_clock_ms = Some(100);
        request.hold_deadline_clock_ms = Some(200);
        Ok(())
    })?;

    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        assert_eq!(
            observe_hold_state(request, 200, 100, 0, None),
            HoldDecision::Expired
        );
        Ok(())
    })?;

    assert_eq!(
        store.snapshot()?.0.find(&id)?.stop,
        Some(StopReason::TimedOut)
    );
    Ok(())
}

/// Provenance: SWM-400. Trace: FR-005-AC-2, FR-005-AC-4
#[test]
fn orphan_without_client_or_command_releases_lease_in_one_poll() -> Result<()> {
    for (control, done) in [
        ("orphan", true),
        ("live-client", false),
        ("drifted-live-client", !cfg!(target_os = "linux")),
        ("reused-client", true),
        ("live-command", false),
        ("launched-orphan", true),
        ("successful-command", true),
        ("foreign-client", false),
        ("kernel-occupied", false),
    ] {
        let root = tempfile::tempdir()?;
        let policy = root.path().join("policy.json");
        std::fs::write(&policy, include_bytes!("../../policy.example.json"))?;
        let store = Store::open(&root.path().join("state"), &policy)?;
        let id =
            crate::runtime::enqueue(&store, "owner", "SWM-400", 1, 0, None, &["cargo".into()])?;
        let worker = ProcessIdentity {
            pid: 10_000,
            started_seconds: 1,
        };
        let watchdog = ProcessIdentity {
            pid: 20_000,
            started_seconds: 1,
        };
        store.transaction(|state, _| {
            let row = state.find_mut(&id)?;
            row.client = Some(ProcessIdentity {
                pid: 2_000_000_000,
                started_seconds: 1,
            });
            if control == "foreign-client" {
                row.client_pid_namespace = Some("foreign-namespace".into());
            }
            if matches!(control, "launched-orphan" | "successful-command") {
                row.command_started_clock_ms = Some(60);
                row.lease_record = Some(crate::model::LeaseRecord {
                    command: Some(ProcessIdentity {
                        pid: 2_000_000_001,
                        started_seconds: 1,
                    }),
                    ..crate::model::LeaseRecord::default()
                });
                if control == "successful-command" {
                    row.command_finished = Some(crate::model::CommandOutcome {
                        code: Some(0),
                        signal: None,
                    });
                }
            }
            row.worker = Some(worker.clone());
            row.watchdog = Some(watchdog.clone());
            row.worker_generation = 1;
            row.phase = Phase::Running;
            row.started_at_ms = Some(50);
            row.started_clock_ms = Some(50);
            Ok(())
        })?;
        let decision = observe_at(
            &store,
            &id,
            1,
            &worker,
            &watchdog,
            100,
            100,
            || {
                let mut rows = vec![
                    (
                        worker.clone(),
                        worker.pid,
                        vec![id.0.clone(), "worker".into()],
                    ),
                    (
                        watchdog.clone(),
                        watchdog.pid,
                        vec![id.0.clone(), "watchdog".into()],
                    ),
                ];
                if matches!(
                    control,
                    "live-client" | "drifted-live-client" | "reused-client"
                ) {
                    rows.push((
                        ProcessIdentity {
                            pid: 2_000_000_000,
                            started_seconds: match control {
                                "drifted-live-client" => 2,
                                "reused-client" => 3,
                                _ => 1,
                            },
                        },
                        2_000_000_000,
                        vec!["caller".into()],
                    ));
                }
                if control == "live-command" {
                    rows.push((
                        ProcessIdentity {
                            pid: 20_001,
                            started_seconds: 1,
                        },
                        20_000,
                        vec!["rustc".into()],
                    ));
                }
                Processes::test_snapshot(rows)
            },
            |_| Ok(control != "kernel-occupied"),
        )?;
        assert_eq!(matches!(decision, Decision::Done), done, "{control}");
        let (state, _) = store.snapshot()?;
        assert_eq!(state.used(), u32::from(!done), "{control}");
        assert_eq!(
            state.find(&id)?.trace.diagnostic.code,
            (done && control != "successful-command")
                .then_some(ix_build::wire::Code::SupervisionLost),
            "{control}"
        );
    }
    Ok(())
}

/// Provenance: SWM-380. Trace: FR-005-AC-2
#[test]
fn watchdog_startup_pins_the_admitted_store_and_policy_paths() -> Result<()> {
    let root = tempfile::tempdir()?;
    let policy = root.path().join("policy.json");
    std::fs::write(&policy, include_bytes!("../../policy.example.json"))?;
    let store = Store::open(&root.path().join("state"), &policy)?;
    let command = startup_command(&store, &RequestId("store-a:r7".into()), 3)?;
    let actual: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        actual,
        [
            "--state".to_owned(),
            store.path.display().to_string(),
            "--config".to_owned(),
            policy.canonicalize()?.display().to_string(),
            "watchdog".to_owned(),
            "store-a:r7".to_owned(),
            "3".to_owned()
        ]
    );
    Ok(())
}

#[test]
fn only_rss_watchdog_enforcement_uses_the_process_rss_cap() {
    assert_eq!(
        rss_fallback_cap(MemoryEnforcement::RssWatchdog, Some(100)),
        Some(100)
    );
    assert_eq!(rss_fallback_cap(MemoryEnforcement::RssWatchdog, None), None);
    assert_eq!(
        rss_fallback_cap(MemoryEnforcement::SystemdScope, Some(100)),
        None
    );
}

fn simulated_processes(
    id: &RequestId,
    watchdog: &ProcessIdentity,
    command_members: u32,
) -> Processes {
    let watchdog_arguments = vec![id.0.clone(), "watchdog".to_owned()];
    let mut rows = vec![(watchdog.clone(), watchdog.pid, watchdog_arguments)];
    rows.extend((0..command_members).map(|index| {
        let command = ProcessIdentity {
            pid: watchdog.pid + index + 1,
            started_seconds: 1,
        };
        (command, watchdog.pid, vec!["cargo-command".to_owned()])
    }));
    Processes::test_snapshot(rows)
}

fn scenario(command_members: u32) -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = root.path().join("policy.json");
    std::fs::write(&config, include_bytes!("../../policy.example.json"))?;
    let store = Store::open(&root.path().join("state"), &config)?;
    let id = crate::runtime::enqueue(
        &store,
        "test:team:lead",
        "TEST-1",
        1,
        0,
        None,
        &["unused".into()],
    )?;
    let worker = ProcessIdentity {
        pid: 10_000,
        started_seconds: 1,
    };
    let watchdog = ProcessIdentity {
        pid: 20_000,
        started_seconds: 1,
    };
    let now = crate::runtime::now_ms()?;
    let clock = crate::runtime::clock_ms()?;
    store.transaction_with_clock(
        || Ok((now, clock)),
        |state, _, _, _| {
            let request = state.find_mut(&id)?;
            request.worker = Some(worker.clone());
            request.worker_generation = 1;
            request.watchdog = Some(watchdog.clone());
            request.phase = Phase::Running;
            request.started_at_ms = Some(now);
            request.started_clock_ms = Some(clock);
            Ok(())
        },
    )?;

    // The first process snapshot predates the command birth. The kernel probe
    // still reports the group occupied, so the lease remains charged.
    let decision = observe_at(
        &store,
        &id,
        1,
        &worker,
        &watchdog,
        now,
        clock,
        || simulated_processes(&id, &watchdog, 0),
        |_| Ok(false),
    )?;
    let occupied =
        store.transaction_with_clock(|| Ok((now, clock)), |state, _, _, _| Ok(state.used()))?;
    assert_eq!(
        occupied, 1,
        "a missed live command released occupied capacity"
    );
    assert!(
        matches!(decision, Decision::Observe { .. }),
        "a missed live command completed the lease"
    );

    let with_command = observe_at(
        &store,
        &id,
        1,
        &worker,
        &watchdog,
        now,
        clock,
        || simulated_processes(&id, &watchdog, command_members),
        |_| Ok(true),
    )?;
    assert!(matches!(with_command, Decision::Observe { .. }));

    let after_exit = observe_at(
        &store,
        &id,
        1,
        &worker,
        &watchdog,
        now,
        clock,
        || simulated_processes(&id, &watchdog, 0),
        |group| Ok(group == watchdog.pid),
    )?;
    assert!(matches!(after_exit, Decision::Done));
    store.transaction_with_clock(
        || Ok((now, clock)),
        |state, _, _, _| {
            assert_eq!(state.used(), 0);
            Ok(())
        },
    )
}

/// Trace: FR-005-AC-2, FR-005-AC-4
#[test]
fn missed_command_birth_cannot_release_occupied_watchdog_lease() -> Result<()> {
    scenario(1)
}

/// Trace: FR-005-AC-2, FR-005-AC-4
#[test]
fn missed_descendant_fork_and_parent_exit_cannot_release_occupied_watchdog_lease() -> Result<()> {
    scenario(2)
}

/// Provenance: SWM-554 (3). Trace: FR-005-AC-4
#[test]
fn memory_failures_require_consecutive_polls_and_fallback_still_enforces_cap() -> Result<()> {
    let mut request = crate::metrics::tests::request(1, "fixture".into(), Phase::Running);
    let failure = || {
        Err(Error::new(
            ErrorCode::State,
            "pid=17 errno=Some(13) tried smaps_rollup,status,stat",
        ))
    };
    observe_memory_result(&mut request, failure(), 1024, 3)?;
    observe_memory_result(&mut request, failure(), 1024, 3)?;
    assert_eq!(request.memory_sample_failures, 2);
    assert_eq!(request.stop, None);
    observe_memory_result(
        &mut request,
        Ok(crate::model::MemorySample {
            bytes: 512,
            metric: crate::model::MemoryMetric::RssAnon,
            contributors: vec![],
        }),
        1024,
        3,
    )?;
    assert_eq!(request.memory_sample_failures, 0);
    observe_memory_result(&mut request, failure(), 1024, 3)?;
    observe_memory_result(&mut request, failure(), 1024, 3)?;
    let error = observe_memory_result(&mut request, failure(), 1024, 3)
        .err()
        .ok_or_else(|| Error::new(ErrorCode::State, "expected supervision loss"))?;
    assert!(error.message.contains("3 consecutive"));
    assert!(
        error
            .message
            .contains("policy.memory_sample_failure_limit=3")
    );
    assert!(error.message.contains("pid=17 errno=Some(13)"));
    observe_memory_result(
        &mut request,
        Ok(crate::model::MemorySample {
            bytes: 2048,
            metric: crate::model::MemoryMetric::RssAnon,
            contributors: vec![],
        }),
        1024,
        3,
    )?;
    assert_eq!(request.stop, Some(StopReason::MemoryCap));
    assert_eq!(request.measured_memory_bytes, Some(2048));
    assert_eq!(request.memory_sample_failures, 0);
    Ok(())
}

/// Provenance: SWM-380. Trace: FR-005-AC-4
#[test]
fn transient_memory_sample_failure_retries_fresh_census_and_enforces_cap() -> Result<()> {
    let mut request = crate::metrics::tests::request(1, "fixture".into(), Phase::Running);
    request.memory_sample_failures = 7;
    let mut attempts = 0;
    let sample = sample_with_retry(
        Err(Error::new(
            ErrorCode::State,
            "transient process census unavailable",
        )),
        || {
            attempts += 1;
            Ok(crate::model::MemorySample {
                bytes: 2048,
                metric: crate::model::MemoryMetric::RssAnon,
                contributors: vec![],
            })
        },
    )?;

    observe_memory_result(&mut request, Ok(sample), 1024, 8)?;

    assert_eq!(attempts, 1);
    assert_eq!(request.memory_sample_failures, 0);
    assert_eq!(request.measured_memory_bytes, Some(2048));
    assert_eq!(request.stop, Some(StopReason::MemoryCap));
    Ok(())
}

/// Provenance: SWM-554 (1), (3). Trace: FR-005-AC-4
#[test]
fn completed_command_missing_from_census_does_not_exhaust_one_poll_limit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config_path = root.path().join("policy.json");
    let mut config: Config = serde_json::from_str(include_str!("../../policy.example.json"))?;
    config.memory_sample_failure_limit = 1;
    std::fs::write(&config_path, serde_json::to_vec(&config)?)?;
    let store = Store::open(&root.path().join("state"), &config_path)?;
    let id = crate::runtime::enqueue(&store, "fixture", "SWM-554", 1, 0, None, &["true".into()])?;
    let worker = ProcessIdentity {
        pid: 10_000,
        started_seconds: 1,
    };
    let watchdog = ProcessIdentity {
        pid: 20_000,
        started_seconds: 1,
    };
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.worker = Some(worker.clone());
        request.worker_generation = 1;
        request.watchdog = Some(watchdog.clone());
        request.phase = Phase::Running;
        request.started_at_ms = Some(crate::runtime::now_ms()?);
        request.started_clock_ms = Some(crate::runtime::clock_ms()?);
        request.memory_cap_bytes = Some(1024);
        request.lease_record = Some(crate::model::LeaseRecord {
            command: Some(ProcessIdentity {
                pid: 2_000_000_000,
                started_seconds: 1,
            }),
            memory_enforcement: MemoryEnforcement::RssWatchdog,
            ..Default::default()
        });
        Ok(())
    })?;
    let decision = observe(
        &store,
        &id,
        1,
        &worker,
        &watchdog,
        || {
            Processes::test_snapshot([
                (
                    worker.clone(),
                    worker.pid,
                    vec![id.0.clone(), "worker".into()],
                ),
                (
                    watchdog.clone(),
                    watchdog.pid,
                    vec![id.0.clone(), "watchdog".into()],
                ),
            ])
        },
        |_| Ok(true),
    )?;
    assert!(matches!(decision, Decision::Observe { stop: false, .. }));
    store.transaction(|state, _| {
        let request = state.find(&id)?;
        assert_eq!(request.memory_sample_failures, 0);
        assert!(request.supervision_detail.is_none());
        Ok(())
    })
}

/// Provenance: SWM-554 (2). Trace: FR-005-AC-4
#[test]
fn smaller_fallback_sample_retains_its_metric_without_replacing_peak() -> Result<()> {
    use crate::model::{LeaseRecord, MemoryMetric, MemorySample, ProcessMemory};
    let mut request = crate::metrics::tests::request(1, "fixture".into(), Phase::Running);
    request.lease_record = Some(LeaseRecord::default());
    observe_memory_sample(
        &mut request,
        MemorySample {
            bytes: 1_048_576,
            metric: MemoryMetric::PssAnon,
            contributors: vec![ProcessMemory {
                pid: 17,
                bytes: 1_048_576,
                metric: Some(MemoryMetric::PssAnon),
            }],
        },
        2_097_152,
    );
    observe_memory_sample(
        &mut request,
        MemorySample {
            bytes: 524_288,
            metric: MemoryMetric::Rss,
            contributors: vec![ProcessMemory {
                pid: 17,
                bytes: 524_288,
                metric: Some(MemoryMetric::RssAnon),
            }],
        },
        2_097_152,
    );
    let record = request
        .lease_record
        .ok_or_else(|| Error::new(ErrorCode::State, "lease missing"))?;
    assert_eq!(
        record.memory_sample.map(|sample| sample.bytes),
        Some(1_048_576)
    );
    let latest = record
        .latest_memory_sample
        .ok_or_else(|| Error::new(ErrorCode::State, "latest missing"))?;
    assert_eq!(latest.bytes, 524_288);
    assert_eq!(latest.metric, MemoryMetric::Rss);
    assert_eq!(
        latest.contributors.first().and_then(|row| row.metric),
        Some(MemoryMetric::RssAnon)
    );
    let wire = serde_json::to_value(latest)?;
    assert_eq!(wire["metric"], "rss");
    assert_eq!(wire["contributors"][0]["metric"], "rss_anon");
    Ok(())
}

/// Provenance: SWM-554 (3). Trace: FR-005-AC-4
#[cfg(target_os = "linux")]
#[test]
fn moved_live_command_with_no_readable_memory_still_exhausts_failure_limit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config_path = root.path().join("policy.json");
    let mut config: Config = serde_json::from_str(include_str!("../../policy.example.json"))?;
    config.memory_sample_failure_limit = 1;
    std::fs::write(&config_path, serde_json::to_vec(&config)?)?;
    let store = Store::open(&root.path().join("state"), &config_path)?;
    let id = crate::runtime::enqueue(&store, "fixture", "SWM-554", 1, 0, None, &["true".into()])?;
    let worker = ProcessIdentity {
        pid: 10_000,
        started_seconds: 1,
    };
    let watchdog = ProcessIdentity {
        pid: 20_000,
        started_seconds: 1,
    };
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.worker = Some(worker.clone());
        request.worker_generation = 1;
        request.watchdog = Some(watchdog.clone());
        request.phase = Phase::Running;
        request.started_at_ms = Some(crate::runtime::now_ms()?);
        request.started_clock_ms = Some(crate::runtime::clock_ms()?);
        request.memory_cap_bytes = Some(1024);
        request.lease_record = Some(crate::model::LeaseRecord {
            command: Some(ProcessIdentity {
                pid: u32::MAX,
                started_seconds: 1,
            }),
            memory_enforcement: MemoryEnforcement::RssWatchdog,
            ..Default::default()
        });
        Ok(())
    })?;
    let decision = observe(
        &store,
        &id,
        1,
        &worker,
        &watchdog,
        || {
            Processes::test_snapshot([
                (
                    ProcessIdentity {
                        pid: u32::MAX,
                        started_seconds: 1,
                    },
                    u32::MAX,
                    vec!["moved-command".into()],
                ),
                (
                    worker.clone(),
                    worker.pid,
                    vec![id.0.clone(), "worker".into()],
                ),
                (
                    watchdog.clone(),
                    watchdog.pid,
                    vec![id.0.clone(), "watchdog".into()],
                ),
            ])
        },
        |_| Ok(true),
    );
    let error = decision.err().ok_or_else(|| {
        Error::new(
            ErrorCode::State,
            "expected failure for unreadable moved root",
        )
    })?;
    assert!(
        error
            .message
            .contains("policy.memory_sample_failure_limit=1"),
        "{error}"
    );
    assert!(error.message.contains("pid=4294967295"), "{error}");
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-622.
#[cfg(target_os = "linux")]
#[test]
fn birth_drift_does_not_exhaust_watchdog_memory_samples() -> Result<()> {
    let root = tempfile::tempdir()?;
    let policy = root.path().join("policy.json");
    std::fs::write(&policy, include_bytes!("../../policy.example.json"))?;
    let store = Store::open(&root.path().join("state"), &policy)?;
    let id = crate::runtime::enqueue(&store, "owner", "SWM-622", 1, 0, None, &["cargo".into()])?;
    let worker = ProcessIdentity {
        pid: 10_000,
        started_seconds: 100,
    };
    let watchdog = ProcessIdentity {
        pid: 20_000,
        started_seconds: 100,
    };
    let command = ProcessIdentity {
        pid: std::process::id(),
        started_seconds: 100,
    };
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.worker = Some(worker.clone());
        request.worker_generation = 1;
        request.watchdog = Some(watchdog.clone());
        request.phase = Phase::Running;
        request.started_at_ms = Some(50);
        request.started_clock_ms = Some(50);
        request.command_started_clock_ms = Some(50);
        request.memory_cap_bytes = Some(u64::MAX);
        request.lease_record = Some(crate::model::LeaseRecord {
            command: Some(command.clone()),
            memory_enforcement: MemoryEnforcement::RssWatchdog,
            ..Default::default()
        });
        Ok(())
    })?;
    for poll in 0..9 {
        let decision = observe_at(
            &store,
            &id,
            1,
            &worker,
            &watchdog,
            100 + poll,
            100 + poll,
            || {
                Processes::test_snapshot([
                    (
                        worker.clone(),
                        worker.pid,
                        vec![id.0.clone(), "worker".into()],
                    ),
                    (
                        watchdog.clone(),
                        watchdog.pid,
                        vec![id.0.clone(), "watchdog".into()],
                    ),
                    (
                        ProcessIdentity {
                            started_seconds: 101,
                            ..command.clone()
                        },
                        watchdog.pid,
                        vec!["command".into()],
                    ),
                ])
            },
            |_| Ok(false),
        )?;
        assert!(
            matches!(decision, Decision::Observe { stop: false, .. }),
            "poll {poll}"
        );
    }
    let (state, _) = store.snapshot()?;
    let request = state.find(&id)?;
    assert_eq!(request.phase, Phase::Running);
    assert_eq!(request.stop, None);
    assert_eq!(request.memory_sample_failures, 0);
    assert!(
        request
            .lease_record
            .as_ref()
            .and_then(|r| r.latest_memory_sample.as_ref())
            .is_some()
    );
    Ok(())
}
