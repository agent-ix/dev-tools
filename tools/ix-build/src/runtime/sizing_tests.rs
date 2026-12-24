// SPDX-License-Identifier: MIT
//! Sizes from measured history, raises after kills, their reporting, and a recorded replay.

use ix_build::wire::SizeBasis;
use ix_trace_rs::trace;

use super::*;
use crate::config::MemoryAdmissionMode;
use crate::memory_history::MemoryHistory;
use crate::model::State;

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
        memory_kill_raise_percent: 50,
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
}

/// Grant a request, end it, and return the cap and reservation it was granted.
fn run(store: &Store, id: &RequestId, end: End) -> Result<(u64, u64)> {
    store.transaction(|state, config| {
        let now = 100 + state.next_event;
        grant_request(state, config, id, now, now)?;
        let request = state.find_mut(id)?;
        let granted = (
            request.memory_cap_bytes.unwrap_or(0),
            request.memory_reservation_bytes.unwrap_or(0),
        );
        let code = match end {
            End::Peak(bytes) => {
                request.peak_rss_bytes = Some(bytes);
                Some(0)
            }
            End::Killed | End::NestedKill => {
                request.stop = Some(StopReason::MemoryCap);
                request.peak_rss_bytes = Some(GB);
                if let Some(record) = &mut request.lease_record {
                    record.memory_scope = Some("own.scope".into());
                    record.oom_scope = Some(
                        if matches!(end, End::Killed) {
                            "own.scope"
                        } else {
                            "nested.scope"
                        }
                        .into(),
                    );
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

#[trace("FR-017-AC-1", "FR-017-AC-3")]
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
    config.memory_history_reserve_percentile = 100;
    save(&store, &config)?;
    let edited = submit(&store, CHECK, None)?;
    let decision = size(&store, &edited)?;
    assert_eq!(decision.granted_memory_bytes, Some(6_600_000_000));
    assert_eq!(decision.reserved_memory_bytes, Some(6_600_000_000));
    config.max_request_memory = Some(5 * GB);
    save(&store, &config)?;
    assert_eq!(size(&store, &edited)?.granted_memory_bytes, Some(5 * GB));
    // More required runs than the retained window turns history sizing off.
    config.memory_history_min_runs = config.memory_rss_window_requests + 1;
    config.max_request_memory = Some(20 * GB);
    save(&store, &config)?;
    assert_eq!(size(&store, &edited)?.basis, SizeBasis::PolicyDefault);
    Ok(())
}

#[trace("FR-017-AC-1")]
#[test]
fn peaks_measured_with_fewer_jobs_scale_until_a_run_covers_the_job_count() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    let two_jobs: &[&str] = &["cargo", "check", "-j", "2"];
    for _ in 0..3 {
        let id = submit(&store, two_jobs, None)?;
        run(&store, &id, End::Peak(3 * GB))?;
    }
    // Four jobs from two-job runs: 3 GB * 4/2 + 50%.
    let wide = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &wide, End::Peak(4 * GB))?.0, 9 * GB);
    // The four-job run is a direct bound now: 4 GB + 50%.
    let again = submit(&store, CHECK, None)?;
    assert_eq!(size(&store, &again)?.granted_memory_bytes, Some(6 * GB));
    // Fewer jobs never assume less than a wider run used.
    let narrow = submit(&store, two_jobs, None)?;
    assert_eq!(size(&store, &narrow)?.granted_memory_bytes, Some(6 * GB));
    Ok(())
}

#[trace("FR-017-AC-2")]
#[test]
fn a_kill_raises_the_next_run_of_that_kind_and_a_nested_kill_does_not() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, config) = fixture(root.path())?;
    learn(&store, &[2 * GB, 2 * GB, 2 * GB])?;
    let nested = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &nested, End::NestedKill)?.0, 3 * GB);
    let first = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &first, End::Killed)?.0, 3 * GB);
    // 3 GB + 50%, held in full by admission because the newest evidence is a kill.
    let second = submit(&store, CHECK, None)?;
    assert_eq!(size(&store, &second)?.basis, SizeBasis::RaisedAfterKill);
    let raised = run(&store, &second, End::Killed)?;
    assert_eq!(raised, (4_500_000_000, 4_500_000_000));
    let third = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &third, End::Peak(5 * GB))?.0, 6_750_000_000);
    // Repeated kills stop at the policy maximum.
    for _ in 0..4 {
        let id = submit(&store, CHECK, None)?;
        run(&store, &id, End::Killed)?;
    }
    let bounded = submit(&store, CHECK, None)?;
    assert_eq!(
        size(&store, &bounded)?.granted_memory_bytes,
        config.max_request_memory
    );
    Ok(())
}

#[trace("FR-017-AC-2")]
#[test]
fn one_kill_raises_a_kind_that_has_too_few_runs_to_be_sized() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, _) = fixture(root.path())?;
    let first = submit(&store, CHECK, None)?;
    assert_eq!(run(&store, &first, End::Killed)?.0, 16 * GB);
    // The 16 GB default + 50%, bounded by the 20 GB maximum.
    let second = submit(&store, CHECK, None)?;
    let decision = size(&store, &second)?;
    assert_eq!(decision.basis, SizeBasis::RaisedAfterKill);
    assert_eq!(decision.granted_memory_bytes, Some(20 * GB));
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
        memory_available_bytes: Some(4 * GB),
        memory_available_error: None,
        disk_available_bytes: GB,
        load_one: 0.0,
        memory_pressure: Default::default(),
    };
    let (state, _) = store.snapshot()?;
    let clock = state.find(&sized)?.enqueued_clock_ms;
    // 2 GB + 50% expected and the 1 GB floor exactly fit the 4 GB available.
    assert_eq!(
        state.admission_reason(&sized, &config, Some(&sample), 100, clock)?,
        None
    );
    sample.memory_available_bytes = Some(4 * GB - 1);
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

#[trace("FR-017-AC-1")]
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

#[trace("FR-017-AC-1")]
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
    command: String,
    jobs: u32,
    peak: u64,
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
                command: next()?.to_owned(),
                jobs: next()?.parse().map_err(|_| invalid())?,
                peak: next()?.parse::<u64>().map_err(|_| invalid())? * 1_000_000,
            })
        })
        .collect()
}

/// A queued request with the identity and job count of a recorded lease.
fn replayed(state: &mut State, template: &Request, row: &Recorded) -> Request {
    let mut request = template.clone();
    request.sequence = state.next_sequence;
    state.next_sequence += 1;
    request.id = RequestId(format!("{}:r{}", state.store_id, request.sequence));
    request.owner = format!("lane-{}", request.sequence);
    request.class = row.class.clone();
    request.telemetry.repo = row.repository.clone();
    request.telemetry.subcommand = row.command.clone();
    request.command = vec!["build".into()];
    request.units = row.jobs;
    request
}

/// Finish a replayed lease with its recorded peak, or as a kill when that exceeds its cap.
fn complete(state: &mut State, config: &Config, request: Request, row: &Recorded) -> Result<bool> {
    let id = request.id.clone();
    let now = 100 + request.sequence;
    state.requests = vec![request];
    grant_request(state, config, &id, now, now)?;
    let request = state.find_mut(&id)?;
    let killed = request.memory_cap_bytes.is_some_and(|cap| row.peak > cap);
    request.peak_rss_bytes = Some(row.peak.min(request.memory_cap_bytes.unwrap_or(row.peak)));
    if killed {
        request.stop = Some(StopReason::MemoryCap);
    }
    let completion = Completion {
        code: (!killed).then_some(0),
        ..Default::default()
    };
    state.finish(&id, completion, config, now, now)?;
    state.requests.clear();
    state.events.clear();
    Ok(killed)
}

#[trace("FR-017-AC-9")]
#[test]
fn recorded_replay_admits_more_measured_than_flat_builds_and_covers_every_peak() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (store, mut config) = fixture(root.path())?;
    config.capacity_units = 48;
    config.maximum_units = 48;
    config.total_memory_bytes = 66 * GB;
    config.memory_reserve_bytes = 14 * GB;
    config.memory_budget_bytes = Some(52 * GB);
    config.max_request_memory = Some(16 * GB);
    config.memory_history_min_bytes = 2 * GB;
    config.memory_per_unit_bytes = GB;
    let seed = submit(&store, &["build"], None)?;
    let (mut state, _) = store.snapshot()?;
    let mut template = state.find(&seed)?.clone();
    template.memory_cap_bytes = None;
    template.memory_reservation_bytes = None;
    template.memory_limit_key = None;
    let rows = recorded()?;

    // In order, each lease sized only from the leases before it: a peak that outgrows its
    // history is killed and raises its kind. These are the leases that would have rerun.
    state.memory_history = MemoryHistory::default();
    let mut kills = 0;
    for row in &rows {
        let request = replayed(&mut state, &template, row);
        kills += usize::from(complete(&mut state, &config, request, row)?);
    }
    assert!(
        kills * 50 <= rows.len(),
        "{kills} of {} leases outgrew their history",
        rows.len()
    );

    // Sized from the whole record, no recorded peak exceeds its kind's cap.
    config.memory_rss_window_requests = 1000;
    state.memory_history = MemoryHistory::default();
    for row in &rows {
        let mut request = replayed(&mut state, &template, row);
        request.memory_cap_bytes = Some(16 * GB);
        request.memory_limit_key = Some(Source::Named.to_string());
        assert!(!complete(&mut state, &config, request, row)?);
    }
    for row in &rows {
        let request = replayed(&mut state, &template, row);
        let cap = allocation(&state, &request, &config, row.jobs)?.cap;
        assert!(row.peak <= cap, "peak {} exceeds cap {cap}", row.peak);
    }

    // Queue the same evenly spaced sample of the record at flat and at measured sizes.
    let sample = HostSample {
        host: config.host.clone(),
        observed_at_ms: 100,
        memory_available_bytes: Some(66 * GB),
        memory_available_error: None,
        disk_available_bytes: GB,
        load_one: 0.0,
        memory_pressure: Default::default(),
    };
    for mode in [
        MemoryAdmissionMode::LeaseAccounted,
        MemoryAdmissionMode::LiveAvailable,
    ] {
        config.memory_admission = mode;
        let mut admitted = [0_usize; 2];
        for (count, flat) in admitted.iter_mut().zip([true, false]) {
            state.requests.clear();
            for row in rows.iter().step_by(rows.len() / 40) {
                let mut request = replayed(&mut state, &template, row);
                if flat {
                    request.memory_cap_bytes = Some(16 * GB);
                    request.memory_reservation_bytes = Some(16 * GB);
                    request.memory_limit_key = Some(Source::Named.to_string());
                }
                state.requests.push(request);
            }
            let clock = template.enqueued_clock_ms;
            while let Some(id) = state.next(&config, clock).map(|r| r.id.clone()) {
                if state
                    .admission_reason(&id, &config, Some(&sample), 100, clock)?
                    .is_some()
                {
                    break;
                }
                grant_request(&mut state, &config, &id, 100, clock)?;
                *count += 1;
            }
        }
        eprintln!(
            "replay mode={mode:?} kills={kills} flat={} measured={}",
            admitted[0], admitted[1]
        );
        assert_eq!(admitted[0], 3, "52 GB holds three 16 GB builds");
        assert!(admitted[1] > admitted[0], "{mode:?}: {admitted:?}");
    }
    Ok(())
}
