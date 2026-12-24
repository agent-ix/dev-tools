// SPDX-License-Identifier: MIT
//! Sizes from measured history, raises after kills, their reporting, and a recorded replay.

use ix_build::wire::SizeBasis;
use ix_trace_rs::trace;

use super::*;
use crate::config::MemoryAdmissionMode;
use crate::memory_history::MemoryHistory;
use crate::model::{MemoryMetric, MemorySample, State};

const GB: u64 = 1_000_000_000;

fn policy(root: &Path) -> Config {
    Config {
        host: "fixture".into(),
        capacity_units: 8,
        maximum_units: 8,
        cargo_build_jobs: Some(4),
        rust_test_threads: Some(4),
        memory_budget_bytes: Some(40 * GB),
        memory_reserve_bytes: 0,
        max_request_memory: Some(20 * GB),
        memory_reserve_per_job_bytes: GB,
        memory_reserve_per_job_by_class: std::collections::BTreeMap::new(),
        memory_limit_per_job_bytes: 4 * GB,
        memory_history_headroom_percent: 50,
        memory_history_reserve_percentile: 50,
        memory_history_min_runs: 3,
        memory_history_min_bytes: GB,
        memory_history_reserve_headroom_percent: 50,
        memory_history_spread_limit: 3,
        memory_history_peak_days: 7,
        memory_kill_raise_percent: 100,
        disk_path: root.into(),
        disk_reserve_bytes: 0,
        max_queued_per_owner: Some(100),
        ..Config::default()
    }
}

fn save(store: &Store, config: &Config) -> Result<()> {
    std::fs::write(&store.config_path, serde_json::to_vec(config)?)?;
    Ok(())
}

fn fixture(root: &Path) -> Result<(Store, Config)> {
    let config = policy(root);
    let path = root.join("policy.json");
    std::fs::write(&path, serde_json::to_vec(&config)?)?;
    Ok((Store::open(&root.join("state"), &path)?, config))
}

fn submit(store: &Store, arguments: &[&str], memory: Option<u64>) -> Result<RequestId> {
    let command: Vec<_> = arguments.iter().map(|part| (*part).to_owned()).collect();
    enqueue_with_memory(
        store,
        "fixture",
        "SWM-1017",
        1,
        2,
        Some("point"),
        &command,
        memory,
    )
}

enum End {
    Peak(u64),
    Killed,
    NestedKill,
    SharedKill,
    UnexplainedKill,
}

/// Grant a request, end it, and return the cap and reservation it was granted.
fn run(store: &Store, id: &RequestId, end: End) -> Result<(u64, u64)> {
    start(store, id)?;
    finish(store, id, end)
}

fn start(store: &Store, id: &RequestId) -> Result<()> {
    store.transaction(|state, config| {
        let now = 100 + state.next_event;
        grant_request(state, config, id, now, now)?;
        // A stored running request has a worker.
        let request = state.find_mut(id)?;
        request.worker = Some(Processes::self_identity()?);
        request.worker_generation = 1;
        Ok(())
    })
}

fn finish(store: &Store, id: &RequestId, end: End) -> Result<(u64, u64)> {
    store.transaction(|state, config| {
        let now = 100 + state.next_event;
        let request = state.find_mut(id)?;
        request.worker = None;
        let granted = (
            request.memory_cap_bytes.unwrap_or(0),
            request.memory_reservation_bytes.unwrap_or(0),
        );
        let code = match end {
            End::Peak(bytes) => {
                request.peak_rss_bytes = Some(bytes);
                Some(0)
            }
            End::Killed | End::NestedKill | End::SharedKill | End::UnexplainedKill => {
                request.stop = Some(StopReason::MemoryCap);
                request.peak_rss_bytes = Some(GB);
                if let Some(record) = &mut request.lease_record {
                    record.memory_scope = Some("own.scope".into());
                    record.oom_scope = Some(
                        if matches!(end, End::NestedKill) {
                            "nested.scope"
                        } else {
                            "own.scope"
                        }
                        .into(),
                    );
                    // The kernel's peak for the scope: at its limit, or well below it.
                    record.memory_sample = match end {
                        End::Killed => Some(granted.0),
                        End::SharedKill => Some(granted.0 / 2),
                        _ => None,
                    }
                    .map(|bytes| MemorySample {
                        bytes,
                        metric: MemoryMetric::CgroupMemoryPeak,
                        contributors: vec![],
                    });
                }
                None
            }
        };
        state.finish(
            id,
            Completion {
                code,
                ..Default::default()
            },
            config,
            now + 1,
            now + 1,
        )?;
        Ok(granted)
    })
}

const CHECK: &[&str] = &["cargo", "check", "-j", "4"];

fn learn(store: &Store, peaks: &[u64]) -> Result<()> {
    for peak in peaks {
        let id = submit(store, CHECK, None)?;
        run(store, &id, End::Peak(*peak))?;
    }
    Ok(())
}

fn size(store: &Store, id: &RequestId) -> Result<ix_build::wire::SizeDecision> {
    status(store)?
        .requests
        .into_iter()
        .find(|request| request.request_id == *id)
        .and_then(|request| request.size)
        .ok_or_else(|| Error::new(ErrorCode::State, "size decision missing"))
}

#[trace("FR-017-AC-1", "FR-017-AC-3", "FR-017-CON-2")]
#[test]
fn unnamed_requests_take_the_policy_default_until_their_kind_has_enough_runs() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, mut config) = fixture(root.path())?;
    // Two runs are one short of the minimum: 4 jobs at the 4 GB default.
    learn(&store, &[4 * GB, 6 * GB])?;
    let early = submit(&store, CHECK, None)?;
    let decision = size(&store, &early)?;
    assert_eq!(decision.basis, SizeBasis::PolicyDefault);
    assert_eq!(decision.granted_memory_bytes, Some(16 * GB));
    assert_eq!(run(&store, &early, End::Peak(5 * GB))?.0, 16 * GB);
    // Peaks 4, 5 and 6 GB: cap 6 GB + 50%, reservation (median) 5 GB + 50%.
    let sized = submit(&store, CHECK, None)?;
    let decision = size(&store, &sized)?;
    assert_eq!((decision.basis, decision.runs), (SizeBasis::History, 3));
    assert_eq!(decision.asked_memory_bytes, None);
    assert_eq!(
        run(&store, &sized, End::Peak(5 * GB))?,
        (9 * GB, 7_500_000_000)
    );
    // Another command shape has its own, empty history.
    let other = submit(&store, &["cargo", "test", "-j", "4"], None)?;
    assert_eq!(size(&store, &other)?.basis, SizeBasis::PolicyDefault);
    // Policy values, reread on each admission, drive the result.
    config.memory_history_headroom_percent = 10;
    config.memory_history_reserve_headroom_percent = 5;
    config.memory_history_reserve_percentile = 100;
    save(&store, &config)?;
    let edited = submit(&store, CHECK, None)?;
    let decision = size(&store, &edited)?;
    assert_eq!(decision.granted_memory_bytes, Some(6_600_000_000));
    assert_eq!(decision.reserved_memory_bytes, Some(6_300_000_000));
    config.max_request_memory = Some(5 * GB);
    save(&store, &config)?;
    assert_eq!(size(&store, &edited)?.granted_memory_bytes, Some(5 * GB));
    // The class cap bounds a measured size below the request maximum.
    config.max_request_memory = Some(20 * GB);
    config.memory_cap_by_class = [("point".to_owned(), 4 * GB)].into();
    save(&store, &config)?;
    assert_eq!(size(&store, &edited)?.granted_memory_bytes, Some(4 * GB));
    config.memory_cap_by_class.clear();
    // More required runs than the retained window turns history sizing off.
    config.memory_history_min_runs = config.memory_rss_window_requests + 1;
    save(&store, &config)?;
    assert_eq!(size(&store, &edited)?.basis, SizeBasis::PolicyDefault);
    Ok(())
}

#[trace("FR-017-AC-15")]
#[test]
fn a_default_above_the_maximum_is_capped_and_admitted_not_refused() -> Result<()> {
    for mode in [
        MemoryAdmissionMode::LeaseAccounted,
        MemoryAdmissionMode::LiveAvailable,
    ] {
        let root = tempfile::tempdir()?;
        let (store, mut config) = fixture(root.path())?;
        // One unit defaults to 32 GB, with 24 GB reserved in lease mode.
        config.memory_admission = mode;
        config.memory_per_unit_bytes = GB;
        config.memory_limit_per_job_bytes = 32 * GB;
        config.memory_reserve_per_job_bytes = 24 * GB;
        config.total_memory_bytes = 64 * GB;
        config.memory_cap_overcommit_percent = 100;
        save(&store, &config)?;
        let id = submit(&store, &["bash", "script"], None)?;
        store.transaction(|state, config| {
            assert!(!refuse_impossible_request(state, config, &id, 100, 100)?);
            Ok(())
        })?;
        assert_eq!(run(&store, &id, End::Peak(GB))?.0, 20 * GB, "{mode:?}");
        let (state, config) = store.snapshot()?;
        let request = state.find(&id)?;
        if mode == MemoryAdmissionMode::LeaseAccounted {
            assert_eq!(request.memory_reservation_bytes, Some(20 * GB));
        }
        let decision = size(&store, &id)?;
        assert_eq!(decision.basis, SizeBasis::PolicyDefaultCapped);
        assert_eq!(
            decision.source,
            "policy.max_request_memory[caps=policy.memory_limit_per_job_bytes*parallelism]"
        );
        let line = crate::sizing::result_line(&state, request, &config, 1_000)?;
        assert!(
            line.contains(" size_basis=policy_default_capped "),
            "{line}"
        );
        // A named size above the maximum is still refused.
        assert!(submit(&store, &["bash", "script"], Some(20 * GB + 1)).is_err());
    }
    Ok(())
}

#[trace("FR-017-AC-13")]
#[test]
fn few_runs_at_the_requested_jobs_do_not_replace_the_scaled_estimate() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    let two_jobs: &[&str] = &["cargo", "check", "-j", "2"];
    for _ in 0..3 {
        let id = submit(&store, two_jobs, None)?;
        run(&store, &id, End::Peak(3 * GB))?;
    }
    // Four jobs from two-job runs: 3 GB * 4/2 + 50%. Small four-job runs change nothing
    // until there are three of them.
    for peak in [GB / 10, 4 * GB, 4 * GB] {
        let id = submit(&store, CHECK, None)?;
        assert_eq!(run(&store, &id, End::Peak(peak))?, (9 * GB, 9 * GB));
    }
    let covered = submit(&store, CHECK, None)?;
    assert_eq!(size(&store, &covered)?.granted_memory_bytes, Some(6 * GB));
    // Fewer jobs never assume less than a wider run used.
    let narrow = submit(&store, two_jobs, None)?;
    assert_eq!(size(&store, &narrow)?.granted_memory_bytes, Some(6 * GB));
    Ok(())
}

#[trace("FR-017-AC-10")]
#[test]
fn a_measured_size_above_the_maximum_is_granted_fewer_jobs() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, mut config) = fixture(root.path())?;
    // The default of 12 GB a job leaves room for one job below the 16 GB maximum.
    config.memory_limit_per_job_bytes = 12 * GB;
    config.max_request_memory = Some(16 * GB);
    save(&store, &config)?;
    let jobs = |id: &RequestId| -> Result<(u32, Option<u32>)> {
        let (state, _) = store.snapshot()?;
        let request = state.find(id)?;
        Ok((request.memory_parallelism, request.memory_cargo_jobs))
    };
    for _ in 0..3 {
        let id = submit(&store, CHECK, None)?;
        assert_eq!(run(&store, &id, End::Peak(5 * GB))?.0, 12 * GB);
        assert_eq!(jobs(&id)?, (1, Some(1)));
    }
    // 5 GB a job + 50% needs 30 GB for four jobs and 22.5 GB for three; two fit in 15 GB.
    let fewer = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &fewer, End::Killed)?.0, 15 * GB);
    assert_eq!(jobs(&fewer)?, (2, Some(2)));
    // Killed there, the kind gets the maximum and one job instead of the same grant again.
    let last = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &last, End::Peak(8 * GB))?.0, 16 * GB);
    assert_eq!(jobs(&last)?, (1, Some(1)));
    Ok(())
}

#[trace("FR-017-AC-10")]
#[test]
fn runs_that_finished_below_the_maximum_keep_their_job_count() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    // 15 GB + 50% is above the 20 GB maximum, yet three runs finished with these jobs.
    learn(&store, &[15 * GB, 15 * GB, 15 * GB])?;
    let id = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &id, End::Peak(15 * GB))?.0, 20 * GB);
    assert_eq!(store.snapshot()?.0.find(&id)?.memory_parallelism, 4);
    Ok(())
}

/// The Cargo jobs a request was granted.
fn jobs(store: &Store, id: &RequestId) -> Result<Option<u32>> {
    Ok(store.snapshot()?.0.find(id)?.memory_cargo_jobs)
}

#[trace("FR-017-AC-2", "FR-017-AC-16")]
#[test]
fn a_killed_cap_is_a_peak_that_small_runs_do_not_clear() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    learn(&store, &[GB; 3])?;
    for killed_cap in [1_500_000_000, 3 * GB] {
        let id = submit(&store, CHECK, None)?;
        assert_eq!(run(&store, &id, End::Killed)?, (killed_cap, killed_cap));
    }
    // The first small run proves the raised size; the other 99 leave both kills outside
    // the 20-run window. One step above 3 GB remains, not the 20 GB maximum.
    learn(&store, &[GB; 100])?;
    let id = submit(&store, CHECK, None)?;
    assert_eq!(size(&store, &id)?.basis, SizeBasis::RaisedAfterKill);
    // 3 GB is within the spread limit of 3 times 1 GB, so the typical peak is reserved.
    assert_eq!(run(&store, &id, End::Peak(GB))?, (6 * GB, 1_500_000_000));
    assert_eq!(jobs(&store, &id)?, Some(4));
    Ok(())
}

#[trace("FR-017-AC-11", "FR-017-AC-16")]
#[test]
fn a_killed_peak_above_the_spread_limit_is_reserved_like_a_measured_one() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    let killed = submit(&store, CHECK, Some(4 * GB))?;
    run(&store, &killed, End::Killed)?;
    learn(&store, &[GB; 100])?;
    let id = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &id, End::Peak(GB))?, (8 * GB, 6 * GB));
    Ok(())
}

#[trace("FR-017-AC-2", "FR-017-AC-16")]
#[test]
fn only_a_later_run_at_the_raised_size_lifts_the_cut_after_a_kill() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    learn(&store, &[8 * GB; 3])?;
    let killed = submit(&store, CHECK, None)?;
    // Two runs start before the kill, one with the old size and one with the maximum.
    let before = submit(&store, CHECK, None)?;
    let before_at_maximum = submit(&store, CHECK, Some(20 * GB))?;
    for id in [&killed, &before, &before_at_maximum] {
        start(&store, id)?;
    }
    assert_eq!(finish(&store, &killed, End::Killed)?.0, 12 * GB);
    let raised = |step: &str| -> Result<()> {
        let id = submit(&store, CHECK, None)?;
        let decision = size(&store, &id)?;
        assert_eq!(decision.basis, SizeBasis::RaisedAfterKill, "{step}");
        assert_eq!(decision.granted_memory_bytes, Some(20 * GB), "{step}");
        assert_eq!(decision.reserved_memory_bytes, Some(20 * GB), "{step}");
        // 24 GB for four jobs is above the maximum, 18 GB for three is not.
        let (mut state, config) = store.snapshot()?;
        grant_request(&mut state, &config, &id, 1_000, 1_000)?;
        assert_eq!(state.find(&id)?.memory_cargo_jobs, Some(3), "{step}");
        Ok(())
    };
    raised("after the kill")?;
    finish(&store, &before, End::Peak(GB))?;
    raised("a run with the old size that started before the kill")?;
    finish(&store, &before_at_maximum, End::Peak(GB))?;
    raised("a run with the maximum that started before the kill")?;
    for _ in 0..3 {
        let small = submit(&store, CHECK, Some(12 * GB))?;
        run(&store, &small, End::Peak(GB))?;
    }
    raised("later runs that named a smaller size")?;
    let rerun = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &rerun, End::Peak(GB))?, (20 * GB, 20 * GB));
    // The size stays raised; the jobs return and the reservation is measured again.
    let after = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &after, End::Peak(GB))?, (20 * GB, 18 * GB));
    assert_eq!(jobs(&store, &after)?, Some(4));
    Ok(())
}

#[trace("FR-017-AC-2")]
#[test]
fn small_runs_between_a_kill_and_its_rerun_do_not_shrink_the_rerun() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    learn(&store, &[GB; 20])?;
    for killed_cap in [1_500_000_000, 3 * GB, 6 * GB] {
        // Other requests of the kind start before the kill and finish after it.
        let mut others = Vec::new();
        for _ in 0..3 {
            others.push(submit(&store, CHECK, None)?);
        }
        let large = submit(&store, CHECK, None)?;
        for id in others.iter().chain([&large]) {
            start(&store, id)?;
        }
        assert_eq!(finish(&store, &large, End::Killed)?.0, killed_cap);
        for id in &others {
            finish(&store, id, End::Peak(GB))?;
        }
        // Three more start after it.
        learn(&store, &[GB; 3])?;
    }
    let rerun = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &rerun, End::Peak(10 * GB))?.0, 12 * GB);
    Ok(())
}

#[trace("FR-017-AC-2")]
#[test]
fn repeated_kills_step_up_to_the_maximum_and_stop_there() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    learn(&store, &[GB; 3])?;
    for (cap, count) in [
        (1_500_000_000, 4),
        (3 * GB, 4),
        (6 * GB, 4),
        (12 * GB, 4),
        // The step to 24 GB is bounded; the job count goes down instead.
        (20 * GB, 3),
        (20 * GB, 1),
        (20 * GB, 1),
    ] {
        let id = submit(&store, CHECK, None)?;
        assert_eq!(run(&store, &id, End::Killed)?, (cap, cap));
        assert_eq!(jobs(&store, &id)?, Some(count), "{cap}");
    }
    Ok(())
}

#[trace("FR-017-AC-12", "FR-017-AC-16")]
#[test]
fn a_killed_peak_leaves_history_like_a_measured_one() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, mut config) = fixture(root.path())?;
    learn(&store, &[GB; 3])?;
    let killed = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &killed, End::Killed)?.0, 1_500_000_000);
    learn(&store, &[GB; 25])?;
    let id = submit(&store, CHECK, None)?;
    assert_eq!(size(&store, &id)?.granted_memory_bytes, Some(3 * GB));
    // With the retention period over, only the window counts.
    config.memory_history_peak_days = 0;
    save(&store, &config)?;
    let decision = size(&store, &id)?;
    assert_eq!(decision.basis, SizeBasis::History);
    assert_eq!(decision.granted_memory_bytes, Some(1_500_000_000));
    // A larger later peak replaces it once both have left the window.
    config.memory_history_peak_days = 7;
    save(&store, &config)?;
    learn(&store, &[1_800_000_000])?;
    learn(&store, &[GB; 25])?;
    let decision = size(&store, &id)?;
    assert_eq!(decision.basis, SizeBasis::History);
    assert_eq!(decision.granted_memory_bytes, Some(2_700_000_000));
    Ok(())
}

#[trace("FR-017-AC-2", "FR-017-CON-2")]
#[test]
fn the_raise_after_a_kill_is_its_own_policy_value() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, mut config) = fixture(root.path())?;
    // Default 2 GB, so the 100% raise decides and not the 50% headroom.
    config.memory_limit_per_job_bytes = GB / 2;
    config.memory_reserve_per_job_bytes = GB / 2;
    save(&store, &config)?;
    learn(&store, &[2 * GB, 2 * GB, 2 * GB])?;
    let first = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &first, End::Killed)?.0, 3 * GB);
    let second = submit(&store, CHECK, None)?;
    assert_eq!(size(&store, &second)?.granted_memory_bytes, Some(6 * GB));
    Ok(())
}

#[trace("FR-017-AC-2", "FR-017-AC-16")]
#[test]
fn one_kill_raises_a_kind_that_has_too_few_runs_to_be_sized() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    let first = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &first, End::Killed)?.0, 16 * GB);
    // The 16 GB default + 100%, bounded by the 20 GB maximum.
    let second = submit(&store, CHECK, None)?;
    let decision = size(&store, &second)?;
    assert_eq!(decision.basis, SizeBasis::RaisedAfterKill);
    assert_eq!(decision.granted_memory_bytes, Some(20 * GB));
    // 32 GB for four jobs is above the maximum; two jobs fit until a run has finished there.
    run(&store, &second, End::Peak(GB))?;
    assert_eq!(jobs(&store, &second)?, Some(2));
    let third = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &third, End::Peak(GB))?.0, 20 * GB);
    assert_eq!(jobs(&store, &third)?, Some(4));
    Ok(())
}

#[trace("FR-017-AC-2")]
#[test]
fn only_a_kill_by_the_runs_own_cap_raises_and_the_result_names_the_cause() -> Result<()> {
    for (end, cause, raised) in [
        (End::NestedKill, "nested_scope", false),
        (End::SharedKill, "shared_limit", false),
        (End::UnexplainedKill, "unknown", false),
        (End::Killed, "own_cap", true),
    ] {
        let root = tempfile::tempdir()?;
        let (store, _) = fixture(root.path())?;
        learn(&store, &[2 * GB, 2 * GB, 2 * GB])?;
        let killed = submit(&store, CHECK, None)?;
        assert_eq!(run(&store, &killed, end)?.0, 3 * GB);
        let (state, config) = store.snapshot()?;
        let line = crate::sizing::result_line(&state, state.find(&killed)?, &config, 1_000)?;
        assert!(line.contains(&format!(" killed_by={cause} ")), "{line}");
        let next = submit(&store, CHECK, None)?;
        let decision = size(&store, &next)?;
        let expected = Some(if raised { 6 * GB } else { 3 * GB });
        assert_eq!(decision.granted_memory_bytes, expected, "{cause}");
        assert_eq!(decision.reserved_memory_bytes, expected, "{cause}");
    }
    Ok(())
}

#[trace("FR-017-AC-11", "FR-017-AC-12", "FR-017-CON-2")]
#[test]
fn a_large_peak_outlives_the_window_and_is_reserved_for_a_spread_kind() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, mut config) = fixture(root.path())?;
    learn(&store, &[8 * GB])?;
    learn(&store, &[GB; 25])?;
    let id = submit(&store, CHECK, None)?;
    // 25 runs of 1 GB filled the 20-run window; 8 GB + 50% still sets both sizes.
    let decision = size(&store, &id)?;
    assert_eq!(decision.granted_memory_bytes, Some(12 * GB));
    assert_eq!(decision.reserved_memory_bytes, Some(12 * GB));
    // A spread limit of 8 accepts the typical 1 GB peak for the reservation.
    config.memory_history_spread_limit = 8;
    save(&store, &config)?;
    let decision = size(&store, &id)?;
    assert_eq!(decision.granted_memory_bytes, Some(12 * GB));
    assert_eq!(decision.reserved_memory_bytes, Some(1_500_000_000));
    // With the retention period over, only the window counts.
    config.memory_history_peak_days = 0;
    save(&store, &config)?;
    assert_eq!(size(&store, &id)?.granted_memory_bytes, Some(1_500_000_000));
    Ok(())
}

#[trace("FR-017-AC-1")]
#[test]
fn a_kind_is_the_class_repository_and_cargo_selection() {
    let kind = |command: &str| {
        let command: Vec<_> = command.split(' ').map(str::to_owned).collect();
        crate::sizing::Kind::new("point", "repo", &command)
            .as_str()
            .to_owned()
    };
    for (command, shape) in [
        ("cargo test -j 4 -- --lib", "test"),
        ("cargo +stable test --workspace", "test+workspace"),
        ("cargo test --all", "test+workspace"),
        ("cargo test --lib -p b -p a", "test+lib+p:a+p:b"),
        ("/bin/cargo test --package=a -pb --lib", "test+lib+p:a+p:b"),
        ("cargo test -p a --test it", "test+p:a+test:it"),
        (
            "env -u X A=1 cargo check --all-targets",
            "check+all-targets",
        ),
        ("timeout -k 5 600 cargo build --bin x/y", "build+bin:x_y"),
        ("nice -n 5 bash run.sh", "exec:bash"),
        ("cargo fmt --all", "fmt+workspace"),
    ] {
        assert_eq!(kind(command), format!("point/repo/{shape}"), "{command}");
    }
    let many = |last: &str| {
        let packages: String = (0..30).map(|n| format!(" -p package-{n}")).collect();
        kind(&format!("cargo test{packages} -p {last}"))
    };
    assert!(many("a").len() < 64, "{}", many("a"));
    assert_ne!(many("a"), many("b"));
}

#[trace("FR-017-AC-14", "FR-017-CON-1")]
#[test]
fn policy_set_adds_only_the_named_key() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("policy.json");
    std::fs::write(&path, r#"{"host":"fixture","first_project":"SWM"}"#)?;
    let store = Store::open(&root.path().join("state"), &path)?;
    crate::policy::set(&store, "aging_ms", "50000")?;
    let written: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(
        written,
        serde_json::json!({"host": "fixture", "first_project": "SWM", "aging_ms": 50000})
    );
    Ok(())
}

#[trace("FR-017-AC-4")]
#[test]
fn a_named_size_overrides_history_and_is_refused_above_the_maximum() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    learn(&store, &[2 * GB, 2 * GB, 2 * GB])?;
    let named = submit(&store, CHECK, Some(7 * GB))?;
    let decision = size(&store, &named)?;
    assert_eq!(decision.basis, SizeBasis::Request);
    assert_eq!(decision.asked_memory_bytes, Some(7 * GB));
    assert_eq!(run(&store, &named, End::Peak(GB))?, (7 * GB, 7 * GB));
    let refused = submit(&store, CHECK, Some(20 * GB + 1))
        .err()
        .and_then(|error| error.failure)
        .ok_or_else(|| Error::new(ErrorCode::State, "oversized request accepted"))?;
    assert_eq!(
        refused.diagnostic.code,
        Some(ix_build::wire::Code::RefusedClassCap)
    );
    assert_eq!(
        refused.diagnostic.limit_key.as_deref(),
        Some("policy.max_request_memory")
    );
    Ok(())
}

#[trace("FR-017-AC-1")]
#[test]
fn live_admission_charges_measured_growth_instead_of_the_per_unit_estimate() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, mut config) = fixture(root.path())?;
    learn(&store, &[2 * GB, 2 * GB, 2 * GB])?;
    let running = submit(&store, CHECK, None)?;
    let sized = submit(&store, CHECK, None)?;
    let unknown = submit(&store, &["cargo", "test", "-j", "4"], None)?;
    config.memory_admission = MemoryAdmissionMode::LiveAvailable;
    config.memory_per_unit_bytes = 10 * GB;
    config.memory_reserve_bytes = 0;
    config.memory_available_floor_bytes = GB;
    config.total_memory_bytes = 64 * GB;
    config.maximum_load = 1.0;
    let mut sample = HostSample {
        host: config.host.clone(),
        observed_at_ms: 100,
        memory_available_bytes: Some(6 * GB),
        memory_available_error: None,
        disk_available_bytes: GB,
        load_one: 0.0,
        memory_pressure: Default::default(),
    };
    let (mut state, _) = store.snapshot()?;
    let clock = state.find(&sized)?.enqueued_clock_ms;
    grant_request(&mut state, &config, &running, 100, clock)?;
    if let Some(record) = &mut state.find_mut(&running)?.lease_record {
        record.latest_memory_sample = Some(MemorySample {
            bytes: GB,
            metric: MemoryMetric::Rss,
            contributors: vec![],
        });
    }
    // The running lease may grow from 1 GB to its 3 GB reservation. With 3 GB expected
    // here and the 1 GB floor, that exactly fits the 6 GB available.
    assert_eq!(
        state.admission_reason(&sized, &config, Some(&sample), 100, clock)?,
        None
    );
    sample.memory_available_bytes = Some(6 * GB - 1);
    assert_eq!(
        state.admission_reason(&sized, &config, Some(&sample), 100, clock)?,
        Some("memory_growth_headroom")
    );
    let blocks = state.block_observations(&unknown, &config, Some(&sample), 100, clock)?;
    assert!(blocks.iter().any(|b| b.reason == "memory_reserve"));
    Ok(())
}

#[trace("FR-017-AC-7")]
#[test]
fn status_and_the_final_result_name_waits_and_the_size_reason() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, config) = fixture(root.path())?;
    learn(&store, &[2 * GB, 2 * GB, 2 * GB])?;
    let id = submit(&store, CHECK, None)?;
    store.transaction(|state, _| {
        let request = state.find_mut(&id)?;
        request.telemetry.repo = "sample".into();
        Ok(())
    })?;
    // The renamed repository is a new kind; give it the same history.
    for _ in 0..3 {
        let run_id = submit(&store, CHECK, None)?;
        store.transaction(|state, _| {
            state.find_mut(&run_id)?.telemetry.repo = "sample".into();
            Ok(())
        })?;
        run(&store, &run_id, End::Peak(2 * GB))?;
    }
    let queued = serde_json::to_value(status(&store)?)?;
    let row = queued["requests"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["request_id"] == id.0))
        .ok_or_else(|| Error::new(ErrorCode::State, "status row missing"))?;
    assert_eq!(
        row["size"],
        serde_json::json!({
            "kind": "point/sample/check",
            "basis": "history",
            "source": "history.measured_peak[runs=3]",
            "runs": 3,
            "asked_memory_bytes": null,
            "granted_memory_bytes": 3 * GB,
            "reserved_memory_bytes": 3 * GB,
            "peak_memory_bytes": null,
        })
    );
    let line = store.transaction(|state, config| {
        let start = state.find(&id)?.enqueued_clock_ms;
        let request = state.find_mut(&id)?;
        request.observe_blocks(
            vec![ix_build::wire::BlockObservation {
                reason: "memory_budget".into(),
                value: 2.0,
                limit: 1.0,
                seconds: 0.0,
            }],
            start,
        );
        grant_request(state, config, &id, 100, start + 4_000)?;
        state.find_mut(&id)?.peak_rss_bytes = Some(GB);
        state.finish(
            &id,
            Completion {
                code: Some(0),
                ..Default::default()
            },
            config,
            200,
            start + 5_000,
        )?;
        crate::sizing::result_line(state, state.find(&id)?, config, start + 5_000)
    })?;
    assert_eq!(
        line,
        format!(
            "result request={} state=succeeded class=point waited=4.0s \
             waited_for=memory_budget:4.0s size_asked=none size_granted=3000000000 \
             size_reserved=3000000000 size_peak=1000000000 size_basis=history size_runs=3 \
             kind=point/sample/check",
            id.0
        )
    );
    // The frozen decision outlives later policy edits.
    save(
        &store,
        &Config {
            memory_history_headroom_percent: 0,
            ..config
        },
    )?;
    assert_eq!(size(&store, &id)?.granted_memory_bytes, Some(3 * GB));
    Ok(())
}

#[trace("FR-017-AC-8")]
#[test]
fn metrics_compare_reserved_and_peak_bytes_by_kind_and_waits_by_class() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    for (peak, memory) in [(GB, 8 * GB), (3 * GB, 4 * GB)] {
        let id = submit(&store, CHECK, Some(memory))?;
        store.transaction(|state, _| {
            let request = state.find_mut(&id)?;
            request.telemetry.repo = "sample".into();
            request.enqueued_clock_ms = 0;
            Ok(())
        })?;
        run(&store, &id, End::Peak(peak))?;
    }
    let text = metrics(&store)?;
    let labels = "{class=\"point\",command=\"check\",host=\"fixture\",repo=\"sample\"}";
    for (name, value) in [
        ("ix_build_kind_finished_leases", 2),
        ("ix_build_kind_reserved_bytes", 6 * GB),
        ("ix_build_kind_peak_bytes", 2 * GB),
    ] {
        assert!(
            text.contains(&format!("{name}{labels} {value}\n")),
            "{name}: {text}"
        );
    }
    assert!(text.contains("ix_build_wait_seconds_count{class=\"point\",host=\"fixture\"} 2\n"));
    Ok(())
}

#[trace("FR-017-CON-1", "FR-017-CON-2")]
#[test]
fn history_keeps_the_released_store_format_and_a_bounded_number_of_kinds() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, mut config) = fixture(root.path())?;
    config.memory_history_kinds = 2;
    save(&store, &config)?;
    for command in ["check", "test", "build"] {
        let id = submit(&store, &["cargo", command, "-j", "4"], None)?;
        store.transaction(|state, _| {
            state.find_mut(&id)?.telemetry.repo = "sample".into();
            Ok(())
        })?;
        run(&store, &id, End::Peak(GB))?;
    }
    let history = serde_json::to_value(store.snapshot()?.0.memory_history)?;
    let keys: Vec<_> = history
        .as_object()
        .map(|entries| entries.keys().cloned().collect())
        .unwrap_or_default();
    assert_eq!(
        keys,
        ["point", "point/sample/build#j4", "point/sample/test#j4"]
    );
    // The fields ix-build 0.2.0 accepts; it refuses a store with any other.
    let fields: Vec<_> = history["point/sample/test#j4"][0]
        .as_object()
        .map(|entry| entry.keys().cloned().collect())
        .unwrap_or_default();
    assert_eq!(
        fields,
        [
            "exit_code",
            "finished_at_ms",
            "generation",
            "per_job",
            "phase",
            "reason",
            "request_id",
            "signal"
        ]
    );
    Ok(())
}

#[trace("FR-017-CON-2")]
#[test]
fn history_policy_values_are_validated() -> Result<()> {
    let root = tempfile::tempdir()?;
    let valid = serde_json::to_value(policy(root.path()))?;
    for (key, value) in [
        ("memory_history_headroom_percent", serde_json::json!(1001)),
        ("memory_history_reserve_percentile", serde_json::json!(0)),
        ("memory_history_reserve_percentile", serde_json::json!(101)),
        ("memory_history_min_runs", serde_json::json!(0)),
        ("memory_history_min_bytes", serde_json::json!(0)),
        ("memory_history_kinds", serde_json::json!(0)),
        ("memory_kill_raise_percent", serde_json::json!(0)),
        (
            "memory_history_reserve_headroom_percent",
            serde_json::json!(1001),
        ),
        ("memory_history_spread_limit", serde_json::json!(0)),
        ("memory_history_peak_days", serde_json::json!(366)),
        ("first_project", serde_json::json!(" ")),
    ] {
        let mut raw = valid.clone();
        raw[key] = value;
        let config: Config = serde_json::from_value(raw)?;
        let error = config.validate().err().map(|error| error.to_string());
        assert!(error.is_some_and(|e| e.contains(key)), "{key} accepted");
    }
    Ok(())
}

struct Recorded {
    class: String,
    repository: String,
    jobs: u32,
    peak: u64,
    command: Vec<String>,
}

fn recorded() -> Result<Vec<Recorded>> {
    let invalid = || Error::new(ErrorCode::State, "invalid recorded peak");
    include_str!("../../tests/fixtures/recorded-peaks.csv")
        .lines()
        .filter(|line| !line.starts_with('#') && !line.starts_with("class,"))
        .map(|line| {
            let mut fields = line.split(',');
            let mut next = || fields.next().ok_or_else(invalid);
            Ok(Recorded {
                class: next()?.to_owned(),
                repository: next()?.to_owned(),
                jobs: next()?.parse().map_err(|_| invalid())?,
                peak: next()?.parse::<u64>().map_err(|_| invalid())? * 1_000_000,
                command: next()?.split(' ').map(str::to_owned).collect(),
            })
        })
        .collect()
}

/// Policy of the recorded host: 66 GB of memory and 48 units.
fn recorded_host(root: &Path) -> Config {
    let per_job = [
        ("arch-test", 8),
        ("block", 12),
        ("kani", 8),
        ("must-fix", 14),
        ("periodic", 16),
        ("point", 12),
    ];
    Config {
        capacity_units: 48,
        maximum_units: 48,
        total_memory_bytes: 66 * GB,
        memory_reserve_bytes: 8 * GB,
        memory_available_floor_bytes: 8 * GB,
        memory_budget_bytes: Some(52 * GB),
        memory_per_unit_bytes: GB,
        memory_expected_peak_percent: 20,
        memory_cap_overcommit_percent: 200,
        max_request_memory: Some(16 * GB),
        memory_reserve_per_job_bytes: 3 * GB,
        memory_limit_per_job_bytes: 8 * GB,
        memory_per_job_by_class: per_job.map(|(c, gb)| (c.to_owned(), gb * GB)).into(),
        memory_history_min_bytes: 2 * GB,
        ..policy(root)
    }
}

/// Leases admitted at once from the replayed queues under one setting.
#[derive(Default)]
struct Admitted {
    leases: usize,
    caps: u64,
    /// Sum of the recorded peaks admitted together, for the queue where it is largest.
    largest_peaks: u64,
    /// What stopped each queue.
    stopped_by: std::collections::BTreeMap<&'static str, usize>,
}

struct Replay {
    state: State,
    template: Request,
}

impl Replay {
    fn new(store: &Store) -> Result<Self> {
        let seed = submit(store, &["build"], None)?;
        let (mut state, _) = store.snapshot()?;
        let mut template = state.find(&seed)?.clone();
        template.memory_cap_bytes = None;
        template.memory_reservation_bytes = None;
        template.memory_limit_key = None;
        state.memory_history = MemoryHistory::default();
        state.requests.clear();
        Ok(Self { state, template })
    }

    fn request(&mut self, row: &Recorded, named: Option<u64>) -> Request {
        let mut request = self.template.clone();
        request.sequence = self.state.next_sequence;
        self.state.next_sequence += 1;
        request.id = RequestId(format!("{}:r{}", self.state.store_id, request.sequence));
        request.owner = format!("lane-{}", request.sequence);
        request.class = row.class.clone();
        request.telemetry.repo = row.repository.clone();
        request.command = row.command.clone();
        request.caller_cargo_build_jobs = Some(row.jobs.to_string());
        request.units = row.jobs;
        if named.is_some() {
            request.memory_cap_bytes = named;
            request.memory_reservation_bytes = named;
            request.memory_limit_key = Some(Source::Named.to_string());
        }
        request
    }

    /// Run one lease to its end; `false` when its peak exceeded the cap it was granted.
    fn attempt(&mut self, config: &Config, row: &Recorded) -> Result<(bool, Request)> {
        let request = self.request(row, None);
        let id = request.id.clone();
        let now = 100 + request.sequence;
        self.state.requests = vec![request];
        grant_request(&mut self.state, config, &id, now, now)?;
        let request = self.state.find_mut(&id)?;
        let cap = request.memory_cap_bytes.unwrap_or(u64::MAX);
        let killed = row.peak > cap;
        request.peak_rss_bytes = Some(row.peak.min(cap));
        if killed {
            request.stop = Some(StopReason::MemoryCap);
        }
        let granted = request.clone();
        let completion = Completion {
            code: (!killed).then_some(0),
            ..Default::default()
        };
        self.state.finish(&id, completion, config, now, now)?;
        self.state.requests.clear();
        self.state.events.clear();
        Ok((!killed, granted))
    }

    /// Queue `rows` on an idle host and admit in order until one has to wait.
    fn admitted(
        &mut self,
        config: &Config,
        rows: &[Recorded],
        named: Option<u64>,
        total: &mut Admitted,
    ) -> Result<()> {
        self.state.requests.clear();
        for row in rows {
            let request = self.request(row, named);
            self.state.requests.push(request);
        }
        let sample = HostSample {
            host: config.host.clone(),
            observed_at_ms: 100,
            memory_available_bytes: Some(config.total_memory_bytes),
            memory_available_error: None,
            disk_available_bytes: GB,
            load_one: 0.0,
            memory_pressure: Default::default(),
        };
        let first = self.state.requests.first().map_or(0, |r| r.sequence);
        let clock = self.template.enqueued_clock_ms;
        let mut peaks = 0;
        while let Some((id, sequence)) = self
            .state
            .next(config, clock)
            .map(|r| (r.id.clone(), r.sequence))
        {
            if let Some(reason) =
                self.state
                    .admission_reason(&id, config, Some(&sample), 100, clock)?
            {
                *total.stopped_by.entry(reason).or_default() += 1;
                break;
            }
            grant_request(&mut self.state, config, &id, 100, clock)?;
            total.leases += 1;
            total.caps += self.state.find(&id)?.memory_cap_bytes.unwrap_or(0);
            let row = usize::try_from(sequence - first).unwrap_or(usize::MAX);
            peaks += rows.get(row).map_or(0, |row| row.peak);
        }
        self.state.requests.clear();
        self.state.events.clear();
        total.largest_peaks = total.largest_peaks.max(peaks);
        Ok(())
    }
}

/// Queues of 40 leases, each following the leases that supplied its history.
const QUEUE: usize = 40;

#[trace("FR-017-AC-9")]
#[test]
fn recorded_replay_bounds_kills_and_admits_more_than_flat_16_gb_not_flat_8_gb() -> Result<()> {
    use MemoryAdmissionMode::{LeaseAccounted, LiveAvailable};

    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    let rows = recorded()?;
    let host = recorded_host(root.path());
    // Reservation headroom and cap overcommit; the first pair is the recorded host's policy.
    for (headroom, overcommit) in [(50, 200), (25, 200), (0, 200), (50, 300), (0, 300)] {
        let config = Config {
            memory_history_reserve_headroom_percent: headroom,
            memory_cap_overcommit_percent: overcommit,
            ..host.clone()
        };
        let sizes = [None, Some(16 * GB), Some(8 * GB)];
        let mut admitted: Vec<_> = [LeaseAccounted, LiveAvailable]
            .into_iter()
            .flat_map(|mode| sizes.map(|named| (mode, named, Admitted::default())))
            .collect();
        let mut replay = Replay::new(&store)?;
        let (mut kills, mut killed, mut sized, mut over, mut capped) = (0, 0, 0, 0, 0);
        for (index, row) in rows.iter().enumerate() {
            if index > 0 && index % 200 == 0 {
                let queue = rows.get(index..index + QUEUE).unwrap_or_default();
                for (mode, named, total) in &mut admitted {
                    let config = Config {
                        memory_admission: *mode,
                        ..config.clone()
                    };
                    replay.admitted(&config, queue, *named, total)?;
                }
            }
            // Sized only from the leases before it, and rerun until it finishes.
            let mut attempts = 0;
            loop {
                let (finished, granted) = replay.attempt(&config, row)?;
                if attempts == 0 {
                    let source = granted.memory_limit_key.as_deref().unwrap_or_default();
                    let measured = source.starts_with("history.");
                    sized += usize::from(measured);
                    over += usize::from(measured && granted.reservation_bytes() < row.peak);
                    capped += usize::from(matches!(Source::parse(source), Source::Capped { .. }));
                }
                if finished {
                    break;
                }
                attempts += 1;
                assert!(attempts <= 2, "a lease was killed {attempts} times");
            }
            kills += attempts;
            killed += usize::from(attempts > 0);
        }
        eprintln!(
            "replay headroom={headroom}% overcommit={overcommit}% leases={} sized={sized} default_capped={capped} over_reservation={over} killed_leases={killed} kills={kills}",
            rows.len()
        );
        for (mode, named, total) in &admitted {
            eprintln!(
                "replay headroom={headroom}% overcommit={overcommit}% {mode:?} size={named:?} admitted={} mean_cap={} largest_peak_sum={} stopped_by={:?}",
                total.leases,
                total.caps / u64::try_from(total.leases.max(1)).unwrap_or(1),
                total.largest_peaks,
                total.stopped_by
            );
        }
        assert!(killed * 50 <= rows.len(), "{killed} leases were killed");
        for mode in admitted.chunks(sizes.len()) {
            let [(_, _, measured), (_, _, flat_16), _] = mode else {
                return Err(Error::new(ErrorCode::State, "missing replay sizes"));
            };
            assert!(measured.leases > flat_16.leases, "{headroom} {overcommit}");
        }
    }
    let above = |size: u64| rows.iter().filter(|row| row.peak > size).count();
    eprintln!(
        "replay flat kills: 16 GB={} 8 GB={}",
        above(16 * GB),
        above(8 * GB)
    );
    Ok(())
}
