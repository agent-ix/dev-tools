// SPDX-License-Identifier: MIT
//! Installation drain interleavings against a real locked store and artifact.
use super::*;
use crate::model::{Completion, Phase, RequestId};
use crate::store::Store;

struct Fixture {
    _root: tempfile::TempDir,
    store: Store,
    artifact: PathBuf,
    home: PathBuf,
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-575.
#[test]
fn dropping_install_hold_unlocks_even_with_inherited_descriptor_copies() -> Result<()> {
    let fixture = Fixture::new()?;
    let hold = install_admission_hold(&fixture.store.path, Some(Duration::from_secs(5)))?;
    // A cloned descriptor shares the open file description exactly as a fork
    // does, without a timing-dependent subprocess launch in this regression.
    let admission_copy = hold
        .admission
        .as_ref()
        .ok_or_else(|| Error::new(ErrorCode::State, "admission lock missing"))?
        .try_clone()?;
    let state_copy = hold
        .state
        .as_ref()
        .ok_or_else(|| Error::new(ErrorCode::State, "state lock missing"))?
        .try_clone()?;
    assert!(fixture.store.try_admission_lock()?.is_none());
    assert!(fixture.store.try_lock_member("lock")?.is_none());
    drop(hold);
    assert!(fixture.store.queue_hold()?.is_none());
    assert!(fixture.store.try_admission_lock()?.is_some());
    assert!(fixture.store.try_lock_member("lock")?.is_some());
    drop((admission_copy, state_copy));
    Ok(())
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let policy = root.path().join("policy.json");
        std::fs::write(
            &policy,
            serde_json::to_vec(&Config {
                max_queued_per_owner: Some(10),
                ..Config::default()
            })?,
        )?;
        let store = Store::open(&root.path().join("shared"), &policy)?;
        let artifact = root.path().join("artifact");
        std::fs::write(&artifact, b"new artifact")?;
        let home = root.path().join("home");
        std::fs::create_dir_all(home.join(".local/bin"))?;
        std::fs::write(home.join(".local/bin/ix-build"), b"old artifact")?;
        Ok(Self {
            _root: root,
            store,
            artifact,
            home,
        })
    }

    fn enqueue(&self) -> Result<RequestId> {
        crate::runtime::enqueue(
            &self.store,
            "drain-fixture",
            "SWM-429",
            1,
            0,
            None,
            &["true".into()],
        )
    }

    fn install(
        &self,
        timeout: Duration,
        prepare: impl FnOnce() -> Result<()>,
        finish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.install_mode(Some(timeout), prepare, finish)
    }

    fn install_mode(
        &self,
        timeout: Option<Duration>,
        prepare: impl FnOnce() -> Result<()>,
        finish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        install_tools_owned(
            &self.home,
            &self.artifact,
            None,
            &self.store.path,
            "fixture-rollout",
            None,
            "1111111111111111111111111111111111111111",
            timeout,
            || Ok(Config::default()),
            prepare,
            finish,
            |election, _| {
                assert!(self.store.try_admission_lock()?.is_none());
                assert!(self.store.try_lock_member("lock")?.is_none());
                assert!(self.store.try_lock_member("scheduler.lock")?.is_none());
                drop(election);
                Ok(None)
            },
        )
    }
}

/// Trace: FR-011-AC-7. Provenance: SWM-532.
#[test]
fn installer_publication_acquires_under_short_lock_churn_without_changing_leases() -> Result<()> {
    for name in ["admission.lock", "lock"] {
        let fixture = Fixture::new()?;
        let id = fixture.enqueue()?;
        fixture.store.transaction(|state, _| {
            let request = state
                .requests
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or_else(|| Error::new(ErrorCode::State, "fixture request missing"))?;
            request.phase = Phase::Running;
            request.worker = Some(crate::process::Processes::self_identity()?);
            request.worker_generation = 1;
            request.started_at_ms = Some(crate::runtime::now_ms()?);
            request.started_clock_ms = Some(crate::runtime::clock_ms()?);
            Ok(())
        })?;
        let before = std::fs::read(fixture.store.path.join("state.json"))?;
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (ready, started) = std::sync::mpsc::channel();
        std::thread::scope(|scope| -> Result<()> {
            let churn = scope.spawn(|| -> Result<()> {
                let holder = fixture.store.open_lock_member(name)?;
                holder.lock()?;
                ready
                    .send(())
                    .map_err(|_| Error::new(ErrorCode::State, "fixture disconnected"))?;
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(2));
                    holder.unlock()?;
                    holder.lock()?;
                }
                Ok(())
            });
            started
                .recv_timeout(Duration::from_secs(2))
                .map_err(|_| Error::new(ErrorCode::State, "fixture not ready"))?;
            let result = transaction::Checked::new(&fixture.home, &fixture.store.path)?
                .share(Some(Duration::from_secs(10)));
            stop.store(true, std::sync::atomic::Ordering::Release);
            // Release both publication locks before joining the churner.
            let acquired = result.is_ok();
            drop(result);
            churn
                .join()
                .map_err(|_| Error::new(ErrorCode::State, "fixture panicked"))??;
            assert!(acquired, "installer starved on {name}");
            Ok(())
        })?;
        assert_eq!(
            std::fs::read(fixture.store.path.join("state.json"))?,
            before
        );
        assert!(fixture.store.try_admission_lock()?.is_some());
    }
    Ok(())
}

/// Provenance: SWM-515.
#[test]
fn installer_hold_is_readable_by_previous_strict_parser_and_optional_previous_binary() -> Result<()>
{
    // This frozen parser deliberately preserves v0.3.9's field list and strictness.
    #[derive(Deserialize)]
    #[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
    enum PreviousMode {
        Held { hold: PreviousHold },
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PreviousHold {
        id: String,
        since_ms: u64,
        alert_after_ms: u64,
        reason: String,
        deadline_ms: u64,
    }
    let root = tempfile::tempdir()?;
    let policy = root.path().join("policy.json");
    std::fs::write(
        &policy,
        include_bytes!("../../tests/fixtures/v0.3.9/policy.json"),
    )?;
    let store = Store::open(&root.path().join("state"), &policy)?;
    // Exercise the same production hold constructor used by transaction::Checked::hold.
    let guard = begin_hold(&store.path, Some(Duration::from_secs(60)))?;
    let bytes = std::fs::read(store.path.join("queue-hold.json"))?;
    let PreviousMode::Held { hold } = serde_json::from_slice(&bytes)?;
    assert_eq!(hold.reason, "install_drain");
    assert!(!hold.id.is_empty());
    assert!(hold.since_ms > 0);
    assert_eq!(hold.deadline_ms - hold.since_ms, hold.alert_after_ms);
    let current = store
        .queue_hold()?
        .ok_or_else(|| std::io::Error::other("missing installer hold"))?;
    assert_eq!(current.id, hold.id);
    assert!(current.holder.contains("pid="));
    let mut incompatible: serde_json::Value = serde_json::from_slice(&bytes)?;
    incompatible["hold"]["holder"] = "regression".into();
    assert!(serde_json::from_value::<PreviousMode>(incompatible).is_err());
    if let Some(binary) = std::env::var_os("IX_BUILD_PREVIOUS_BINARY") {
        let output = Command::new(binary)
            .args(["status", "--state"])
            .arg(&store.path)
            .arg("--config")
            .arg(&store.config_path)
            .output()?;
        assert!(
            output.status.success(),
            "previous binary rejected installer record: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let status: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(status["queue_hold"]["id"], hold.id);
        eprintln!(
            "previous binary read production installer hold {} in scratch state",
            hold.id
        );
    }
    // Stale metadata is never attached to another hold.
    store.write_atomic(
        "queue-hold.meta.json",
        br#"{"id":"stale","holder":"wrong"}"#,
    )?;
    assert!(store.queue_hold()?.is_some_and(|h| h.holder.is_empty()));
    drop(guard);
    assert!(store.queue_hold()?.is_none());
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-436.
#[test]
fn install_refuses_a_host_namespace_escape_without_writing_the_target() -> Result<()> {
    let fixture = Fixture::new()?;
    let outside = crate::writable::private_directory(&fixture._root.path().join("outside"))?;
    std::fs::write(outside.join("policy.json"), b"preserve outside policy")?;
    std::fs::create_dir_all(fixture.home.join(".ix"))?;
    symlink(&outside, fixture.home.join(".ix/ix-build"))?;
    let state = std::fs::read_dir(&fixture.store.path)?.count();
    let result = fixture.install_mode(
        None,
        || panic!("escape must fail before preparation"),
        || panic!("escape must fail before publication"),
    );
    assert!(result.is_err_and(|error| error.code == ErrorCode::State));
    assert_eq!(
        std::fs::read(outside.join("policy.json"))?,
        b"preserve outside policy"
    );
    assert_eq!(std::fs::read_dir(&outside)?.count(), 1);
    assert_eq!(std::fs::read_dir(&fixture.store.path)?.count(), state);
    assert_eq!(
        std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
        b"old artifact"
    );
    assert!(fixture.store.queue_hold()?.is_none());
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-436.
#[test]
fn first_rename_shares_busy_store_and_preserves_live_legacy_callers_on_rerun() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let fixture = Fixture::new()?;
    let running = fixture.enqueue()?;
    let queued = fixture.enqueue()?;
    fixture.store.transaction(|state, _| {
        let request = state.find_mut(&running)?;
        request.phase = Phase::Running;
        request.worker = Some(crate::process::Processes::self_identity()?);
        request.worker_generation = 1;
        request.started_at_ms = Some(crate::runtime::now_ms()?);
        request.started_clock_ms = Some(crate::runtime::clock_ms()?);
        Ok(())
    })?;
    std::fs::write(
        fixture.home.join(".local/bin/locked-build"),
        b"legacy artifact",
    )?;
    let state_before = std::fs::read(fixture.store.path.join("state.json"))?;
    let policy_before = std::fs::read(&fixture.store.config_path)?;
    let inode = std::fs::metadata(fixture.store.path.join("lock"))?.ino();
    let scheduler = fixture.store.try_lock_member("scheduler.lock")?;
    assert!(scheduler.is_some());
    for _ in 0..2 {
        fixture.install(Duration::from_millis(200), || Ok(()), || Ok(()))?;
        assert_eq!(
            std::fs::read(fixture.store.path.join("state.json"))?,
            state_before
        );
        assert_eq!(std::fs::read(&fixture.store.config_path)?, policy_before);
        assert_eq!(
            std::fs::metadata(fixture.store.path.join("lock"))?.ino(),
            inode
        );
        let (state, _) = fixture.store.snapshot()?;
        assert_eq!(state.find(&running)?.phase, Phase::Running);
        assert_eq!(state.find(&queued)?.phase, Phase::Queued);
        assert!(state.find(&running)?.client.is_some());
        assert!(fixture.store.queue_hold()?.is_none());
        assert!(fixture.store.try_admission_lock()?.is_some());
    }
    assert!(!first_rename_required(&fixture.home, &fixture.store.path)?);
    assert!(fixture.store.coexisting()?);
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-436.
#[test]
fn busy_rename_rollback_preserves_store_and_legacy_caller() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.enqueue()?;
    std::fs::write(
        fixture.home.join(".local/bin/locked-build"),
        b"legacy artifact",
    )?;
    let before = std::fs::read(fixture.store.path.join("state.json"))?;
    let scheduler = fixture.store.try_lock_member("scheduler.lock")?;
    assert!(
        fixture
            .install(
                Duration::from_millis(200),
                || Ok(()),
                || Err(Error::new(ErrorCode::Io, "rollback fixture"))
            )
            .is_err()
    );
    assert_eq!(
        std::fs::read(fixture.store.path.join("state.json"))?,
        before
    );
    assert_eq!(
        std::fs::read(fixture.home.join(".local/bin/locked-build"))?,
        b"legacy artifact"
    );
    assert_eq!(
        std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
        b"old artifact"
    );
    // Conversion is additive: rollback restores commands, never rewinds state.
    assert!(fixture.store.coexisting()?);
    assert!(fixture.store.path.join("state-v2.json").exists());
    assert!(fixture.store.queue_hold()?.is_none());
    assert!(fixture.store.try_lock_member("lock")?.is_some());
    drop(scheduler);
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-436.
#[test]
#[ignore = "requires deployed legacy and candidate executables; isolated store, no host installation"]
fn busy_rename_with_real_legacy_binary() -> Result<()> {
    let legacy = std::env::var_os("IX_BUILD_LEGACY_BIN")
        .ok_or_else(|| Error::new(ErrorCode::State, "legacy fixture executable required"))?;
    for executable in std::env::split_paths(&legacy) {
        real_legacy_roundtrip(&executable)?;
    }
    Ok(())
}

fn real_legacy_roundtrip(legacy: &Path) -> Result<()> {
    let candidate = std::env::var_os("IX_BUILD_CANDIDATE_BIN")
        .ok_or_else(|| Error::new(ErrorCode::State, "candidate fixture executable required"))?;
    let mut fixture = Fixture::new()?;
    fixture.store.config_path = fixture.store.path.join("policy.json");
    std::fs::copy(candidate, &fixture.artifact)?;
    let old = fixture.home.join(".local/bin/locked-build");
    std::fs::copy(legacy, &old)?;
    let policy = br#"{"host":"coexistence-fixture","capacity_units":4,"maximum_units":4,"maximum_load":100000,"disk_path":"/tmp","disk_reserve_bytes":0,"memory_reserve_bytes":0,"hold_ms":30000,"termination_grace_ms":100,"memory_budget_bytes":16000000000,"memory_reserve_per_job_bytes":1000000,"memory_limit_per_job_bytes":1000000000}"#;
    std::fs::write(&fixture.store.config_path, policy)?;
    let output = std::fs::File::create(fixture._root.path().join("legacy-output"))?;
    let mut caller = Command::new(&old)
        .arg("--state")
        .arg(&fixture.store.path)
        .arg("--config")
        .arg(&fixture.store.config_path)
        .args([
            "run",
            "--owner",
            "legacy-fixture",
            "--ticket",
            "SWM-436",
            "--class",
            "must-fix",
            "--",
            "/usr/bin/sleep",
            "10",
        ])
        .stdout(output.try_clone()?)
        .stderr(output)
        .spawn()?;
    let started = Instant::now();
    let legacy_schema = loop {
        if let Ok((state, _)) = fixture.store.snapshot()
            && state
                .requests
                .iter()
                .any(|r| r.phase == Phase::Running && r.lease_record.is_some())
        {
            break state.schema_version;
        }
        assert!(
            caller.try_wait()?.is_none(),
            "legacy fixture exited before admission"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "legacy fixture admission timed out"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    fixture.install(
        Duration::from_secs(1),
        || Ok(()),
        || {
            assert!(
                caller.try_wait()?.is_none(),
                "legacy caller must remain live during swap"
            );
            Ok(())
        },
    )?;
    let new = fixture.home.join(".local/bin/ix-build");
    let durable_policy =
        crate::writable::validated_host_root(Some(&fixture.home))?.join("policy.json");
    assert!(!std::fs::symlink_metadata(&durable_policy)?.is_symlink());
    assert_eq!(
        fixture.store.config_path.canonicalize()?,
        durable_policy.canonicalize()?
    );
    assert_eq!(std::fs::read(&durable_policy)?, policy);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let edited = Command::new(&new)
            .arg("--state")
            .arg(&fixture.store.path)
            .arg("--config")
            .arg(&durable_policy)
            .args(["policy", "set", "memory_budget_bytes", "15000000000"])
            .output()?;
        if edited.status.success() {
            break;
        }
        // The CLI deliberately uses a nonblocking writer; a live legacy
        // heartbeat can own the short state lock. Retry only that stable code.
        assert_eq!(edited.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&edited.stderr)
                .contains(ix_build::wire::Code::InvalidTransition.as_str()),
            "{}",
            String::from_utf8_lossy(&edited.stderr)
        );
        assert!(
            Instant::now() < deadline,
            "policy writer did not become available"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        caller.try_wait()?.is_none(),
        "legacy caller must survive the live policy edit"
    );
    let edited_bytes = std::fs::read(&durable_policy)?;
    let edited_json: serde_json::Value = serde_json::from_slice(&edited_bytes)?;
    let original_json: serde_json::Value = serde_json::from_slice(policy)?;
    assert_eq!(
        edited_json.as_object().map(|v| v.len()),
        original_json.as_object().map(|v| v.len())
    );
    assert_eq!(edited_json["memory_budget_bytes"], 15_000_000_000_u64);
    let result = Command::new(&new)
        .arg("--state")
        .arg(&fixture.store.path)
        .arg("--config")
        .arg(&durable_policy)
        .args([
            "run",
            "--owner",
            "new-fixture",
            "--ticket",
            "SWM-436",
            "--class",
            "must-fix",
            "--",
            "/usr/bin/false",
        ])
        .output()?;
    assert_eq!(
        result.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stderr).contains("IB_COMMAND_EXIT"));
    assert!(
        caller.wait()?.success(),
        "{}",
        std::fs::read_to_string(fixture._root.path().join("legacy-output"))?
    );
    let (state, _) = fixture.store.snapshot()?;
    assert!(
        state
            .requests
            .iter()
            .any(|r| r.owner == "legacy-fixture" && r.phase == Phase::Succeeded)
    );
    assert!(
        state
            .requests
            .iter()
            .any(|r| r.owner == "new-fixture" && r.phase == Phase::Failed)
    );
    assert_eq!(std::fs::read(&fixture.store.config_path)?, edited_bytes);
    let durable: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.store.path.join("state.json"))?)?;
    // A surviving legacy writer may republish its own supported schema (bc3
    // writes v2; an older binary writes v1). New writes project to v1.
    let written_schema = durable["schema_version"].as_u64().unwrap_or(u64::MAX);
    assert!((1..=u64::from(legacy_schema)).contains(&written_schema));
    if written_schema == 1 {
        assert!(durable.get("min_reader_version").is_none());
    }
    // The same inode still hosts legacy-readable durable records after new writes.
    let status = Command::new(legacy)
        .arg("--state")
        .arg(&fixture.store.path)
        .arg("--config")
        .arg(&fixture.store.config_path)
        .arg("status")
        .output()?;
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-431.
#[test]
fn failed_compatibility_symlink_rolls_back_the_binary_and_releases_the_hold() -> Result<()> {
    let fixture = Fixture::new()?;
    std::fs::create_dir(fixture.home.join(".local/bin/locked-build"))?;
    assert!(fixture.install_mode(None, || Ok(()), || Ok(())).is_err());
    assert_eq!(
        std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
        b"old artifact"
    );
    assert!(fixture.home.join(".local/bin/locked-build").is_dir());
    assert!(!fixture.store.path.join("rename-ix-build").exists());
    assert!(fixture.store.queue_hold()?.is_none());
    assert!(fixture.store.try_admission_lock()?.is_some());
    std::fs::remove_dir(fixture.home.join(".local/bin/locked-build"))?;
    fixture.install_mode(None, || Ok(()), || Ok(()))?;
    assert_eq!(
        std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
        b"new artifact"
    );
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-604.
#[test]
fn install_preflight_precedes_normal_hold_and_drain_idle_check() -> Result<()> {
    for drain in [false, true] {
        let fixture = Fixture::new()?;
        let running = fixture.enqueue()?;
        fixture.store.transaction(|state, _| {
            let request = state.find_mut(&running)?;
            request.phase = Phase::Running;
            request.worker = Some(crate::process::Processes::self_identity()?);
            request.worker_generation = 1;
            request.started_at_ms = Some(crate::runtime::now_ms()?);
            request.started_clock_ms = Some(crate::runtime::clock_ms()?);
            Ok(())
        })?;
        let prepared = std::cell::Cell::new(false);
        fixture.install_mode(
            drain.then_some(Duration::from_millis(500)),
            || {
                assert!(fixture.store.queue_hold()?.is_none());
                assert!(fixture.store.try_admission_lock()?.is_some());
                assert!(
                    fixture.store.try_lock_member("lock")?.is_some(),
                    "preflight blocked running completion"
                );
                assert!(!fixture.store.path.join("install-transaction.json").exists());
                fixture.store.transaction(|state, config| {
                    assert_eq!(state.find(&running)?.phase, Phase::Running);
                    state.finish(
                        &running,
                        Completion {
                            code: Some(0),
                            ..Completion::default()
                        },
                        config,
                        crate::runtime::now_ms()?,
                        crate::runtime::clock_ms()?,
                    )
                })?;
                prepared.set(true);
                Ok(())
            },
            || {
                assert!(prepared.get());
                assert!(fixture.store.try_lock_member("lock")?.is_none());
                assert_eq!(
                    std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
                    b"new artifact"
                );
                Ok(())
            },
        )?;
        assert!(prepared.get());
        assert!(fixture.store.queue_hold()?.is_none());
    }
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-604.
#[test]
fn install_preflight_failure_does_not_hold_ordinary_admission_and_resumes_drain() -> Result<()> {
    for drain in [false, true] {
        let fixture = Fixture::new()?;
        let result = fixture.install_mode(
            drain.then_some(Duration::from_secs(1)),
            || {
                assert!(fixture.store.queue_hold()?.is_none());
                assert!(fixture.store.try_lock_member("lock")?.is_some());
                Err(Error::new(ErrorCode::Io, "preflight failed"))
            },
            || panic!("preflight failure must prevent swap"),
        );
        assert!(result.is_err_and(|error| error.message.as_ref() == "preflight failed"));
        assert!(fixture.store.queue_hold()?.is_none());
        assert!(fixture.store.try_admission_lock()?.is_some());
        assert_eq!(
            std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
            b"old artifact"
        );
        assert!(!fixture.store.path.join("install-transaction.json").exists());
        assert!(!fixture.store.path.join("queue-hold.json").exists());
    }
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-604.
#[test]
fn compatible_install_keeps_long_running_leases_and_scheduler_without_a_hold() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    for timeout in [None, Some(Duration::from_millis(200))] {
        let fixture = Fixture::new()?;
        let running = fixture.enqueue()?;
        fixture.enqueue()?;
        fixture.store.transaction(|state, _| {
            let request = state.find_mut(&running)?;
            request.phase = Phase::Running;
            request.worker = Some(crate::process::Processes::self_identity()?);
            request.worker_generation = 1;
            request.started_at_ms = Some(crate::runtime::now_ms()?);
            request.started_clock_ms = Some(crate::runtime::clock_ms()?);
            Ok(())
        })?;
        let before = std::fs::read(fixture.store.path.join("state.json"))?;
        let policy = std::fs::read(&fixture.store.config_path)?;
        let inode = std::fs::metadata(fixture.store.path.join("lock"))?.ino();
        let scheduler = fixture.store.try_lock_member("scheduler.lock")?;
        assert!(scheduler.is_some());
        // Repeat to exercise ordinary upgrades, rather than first-rename compatibility.
        for _ in 0..2 {
            fixture.install_mode(
                timeout,
                || {
                    assert!(fixture.store.try_admission_lock()?.is_some());
                    Ok(())
                },
                || {
                    assert!(fixture.store.queue_hold()?.is_none());
                    assert!(!fixture.store.path.join("queue-hold.json").exists());
                    assert_eq!(
                        std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
                        b"new artifact"
                    );
                    Ok(())
                },
            )?;
            assert_eq!(
                std::fs::read(fixture.store.path.join("state.json"))?,
                before
            );
            assert_eq!(std::fs::read(&fixture.store.config_path)?, policy);
            assert_eq!(
                std::fs::metadata(fixture.store.path.join("lock"))?.ino(),
                inode
            );
            assert!(fixture.store.try_lock_member("scheduler.lock")?.is_none());
            assert!(fixture.store.try_admission_lock()?.is_some());
            assert!(fixture.store.queue_hold()?.is_none());
        }
    }
    Ok(())
}

/// Provenance: SWM-429. Trace: FR-011-AC-7, FR-005-AC-4
#[test]
fn install_drain_releases_hold_on_failures_before_and_after_binary_swap() -> Result<()> {
    for fail_after_swap in [false, true] {
        let fixture = Fixture::new()?;
        fixture.enqueue()?;
        let failure = || Err(Error::new(ErrorCode::Io, "fixture installation failed"));
        let result = fixture.install(
            Duration::from_secs(1),
            || {
                assert!(fixture.store.try_admission_lock()?.is_some());
                if fail_after_swap { Ok(()) } else { failure() }
            },
            || {
                assert!(fixture.store.try_admission_lock()?.is_none());
                failure()
            },
        );
        assert!(result.is_err_and(|error| error.message.as_ref() == "fixture installation failed"));
        assert!(fixture.store.try_admission_lock()?.is_some());
        assert!(fixture.store.try_lock_member("lock")?.is_some());
        assert_eq!(
            std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
            b"old artifact"
        );
        assert_eq!(fixture.store.snapshot()?.0.requests[0].phase, Phase::Queued);
        assert!(!fixture.home.join(".ix/ix-build/install.json").exists());
    }
    Ok(())
}

/// Provenance: SWM-429. Trace: FR-011-AC-7, FR-005-AC-4
#[test]
fn install_drain_bounds_state_lock_wait_and_fails_closed_on_corrupt_state() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.enqueue()?;
    let writer = fixture.store.try_lock_member("lock")?;
    let result = fixture.install(Duration::from_millis(40), || Ok(()), || Ok(()));
    assert!(result.is_err_and(|error| {
        error
            .message
            .contains("timed out acquiring state publication locks")
    }));
    assert!(fixture.store.try_admission_lock()?.is_some());
    drop(writer);
    std::fs::write(fixture.store.path.join("state.json"), b"invalid state")?;
    assert!(
        fixture
            .install(Duration::from_secs(1), || Ok(()), || Ok(()))
            .is_err()
    );
    assert!(fixture.store.try_admission_lock()?.is_some());
    assert_eq!(
        std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
        b"old artifact"
    );
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-604.
#[test]
fn incompatible_upgrade_refuses_before_swap_without_a_hold() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.enqueue()?;
    let mut state = serde_json::to_value(fixture.store.snapshot()?.0)?;
    state["min_reader_version"] = 999.into();
    let before = serde_json::to_vec(&state)?;
    std::fs::write(fixture.store.path.join("state.json"), &before)?;
    let error = fixture
        .install(Duration::from_millis(200), || Ok(()), || Ok(()))
        .err()
        .ok_or_else(|| Error::new(ErrorCode::State, "future store accepted"))?;
    assert_eq!(error.code, ErrorCode::StoreVersion);
    assert_eq!(
        std::fs::read(fixture.store.path.join("state.json"))?,
        before
    );
    assert_eq!(
        std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
        b"old artifact"
    );
    assert!(fixture.store.try_lock_member("admission.lock")?.is_some());
    assert!(!fixture.store.path.join("queue-hold.json").exists());
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-604.
#[test]
fn ordinary_install_obeys_policy_publication_timeout_without_a_hold() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.enqueue()?;
    let mut config = Config::read(&fixture.store.config_path)?;
    config.install_drain_timeout_ms = 40;
    std::fs::write(
        fixture.store.path.join("policy.json"),
        serde_json::to_vec(&config)?,
    )?;
    let writer = fixture.store.try_lock_member("lock")?;
    let before = Instant::now();
    let result = fixture.install_mode(None, || Ok(()), || Ok(()));
    assert!(result.is_err_and(|e| {
        e.message
            .contains("timed out acquiring state publication locks")
    }));
    assert!(before.elapsed() < Duration::from_secs(2));
    assert!(fixture.store.try_admission_lock()?.is_some());
    assert!(!fixture.store.path.join("queue-hold.json").exists());
    assert_eq!(
        std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
        b"old artifact"
    );
    drop(writer);
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-604.
#[test]
fn ordinary_live_install_rollback_preserves_old_policy_readers() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let legacy = fixture.home.join(".config/ix-build/policy.json");
    std::fs::create_dir_all(
        legacy
            .parent()
            .ok_or_else(|| Error::new(ErrorCode::State, "fixture parent"))?,
    )?;
    std::fs::copy(&fixture.store.config_path, &legacy)?;
    fixture.store = Store::open(&fixture.store.path, &legacy)?;
    fixture.enqueue()?;
    std::fs::write(fixture.store.path.join("rename-ix-build"), b"1\n")?;
    assert!(
        fixture
            .install_mode(
                None,
                || Ok(()),
                || Err(Error::new(ErrorCode::Io, "rollback fixture"))
            )
            .is_err()
    );
    fixture.store.transaction(|state, _| {
        assert_eq!(state.requests[0].phase, Phase::Queued);
        Ok(())
    })?;
    assert_eq!(
        std::fs::read(&legacy)?,
        std::fs::read(&fixture.store.config_path)?
    );
    assert_eq!(
        std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
        b"old artifact"
    );
    assert!(fixture.store.queue_hold()?.is_none());
    Ok(())
}

/// Provenance: SWM-429. Trace: FR-011-AC-7, FR-005-AC-4
#[test]
fn compatible_install_preserves_older_scheduler_and_queued_worker() -> Result<()> {
    for legacy_scheduler in [true, false] {
        let fixture = Fixture::new()?;
        let id = fixture.enqueue()?;
        let guard = if legacy_scheduler {
            fixture.store.try_lock_member("scheduler.lock")?
        } else {
            let identity = crate::process::Processes::self_identity()?;
            fixture.store.transaction(|state, _| {
                let request = state.find_mut(&id)?;
                request.worker = Some(identity.clone());
                request.worker_generation = 1;
                fixture.store.write_claim(&crate::model::WorkerClaim {
                    protocol: 1,
                    store_id: state.store_id.clone(),
                    request_id: id.clone(),
                    generation: 1,
                    launcher: identity.clone(),
                    pid_namespace: crate::process::pid_namespace()?,
                    worker: Some(identity.clone()),
                })
            })?;
            fixture
                .store
                .try_lock_member(&format!("{}.spawn.lock", id.0))?
        };
        let before = std::fs::read(fixture.store.path.join("state.json"))?;
        let result = fixture.install(Duration::from_secs(1), || Ok(()), || Ok(()));
        result?;
        assert_eq!(
            std::fs::read(fixture.store.path.join("state.json"))?,
            before
        );
        assert_eq!(
            std::fs::read(fixture.home.join(".local/bin/ix-build"))?,
            b"new artifact"
        );
        assert!(fixture.store.try_admission_lock()?.is_some());
        assert!(fixture.store.queue_hold()?.is_none());
        drop(guard);
    }
    Ok(())
}

/// Provenance: SWM-429. Trace: FR-011-AC-7, FR-005-AC-4
#[test]
fn install_drain_keeps_durable_hold_after_installer_is_killed_until_explicit_resume() -> Result<()>
{
    let fixture = Fixture::new()?;
    let ready = fixture._root.path().join("ready");
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "install::drain_tests::install_drain_hold_subprocess",
            "--ignored",
            "--test-threads=4",
        ])
        .env("IX_DRAIN_FIXTURE_STATE", &fixture.store.path)
        .env("IX_DRAIN_FIXTURE_READY", &ready)
        .stdout(std::process::Stdio::null())
        .spawn()?;
    let started = Instant::now();
    while !ready.exists() && started.elapsed() < Duration::from_secs(3) {
        if child.try_wait()?.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let was_ready = ready.exists();
    let held = fixture.store.try_admission_lock()?.is_none();
    let _ = child.kill();
    child.wait()?;
    assert!(
        was_ready && held,
        "installer fixture failed to acquire hold"
    );
    assert!(fixture.store.try_admission_lock()?.is_none());
    assert!(fixture.store.try_lock_member("scheduler.lock")?.is_some());
    assert!(fixture.store.try_lock_member("lock")?.is_some());
    crate::queue::resume(&fixture.store)?;
    assert!(fixture.store.try_admission_lock()?.is_some());
    Ok(())
}

/// Provenance: SWM-429. Trace: FR-011-AC-7, FR-005-AC-4
#[test]
#[ignore = "owned installer child for abrupt-exit lock cleanup test"]
fn install_drain_hold_subprocess() -> Result<()> {
    let shared = std::env::var_os("IX_DRAIN_FIXTURE_STATE")
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture state missing"))?;
    let _hold = install_admission_hold(Path::new(&shared), Some(Duration::from_secs(1)))?;
    let ready = std::env::var_os("IX_DRAIN_FIXTURE_READY")
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture ready missing"))?;
    std::fs::write(ready, b"held")?;
    loop {
        std::thread::park();
    }
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-504.
#[test]
fn drain_policy_bounds_the_single_deadline_and_status_names_waited_on_requests() -> Result<()> {
    let fixture = Fixture::new()?;
    let running = fixture.enqueue()?;
    fixture.store.transaction(|state, _| {
        let request = state.find_mut(&running)?;
        request.phase = Phase::Running;
        request.worker = Some(crate::process::Processes::self_identity()?);
        request.worker_generation = 1;
        request.started_at_ms = Some(crate::runtime::now_ms()?);
        request.started_clock_ms = Some(crate::runtime::clock_ms()?);
        Ok(())
    })?;
    let mut config = Config::read(&fixture.store.config_path)?;
    config.install_drain_timeout_ms = 100;
    std::fs::write(&fixture.store.config_path, serde_json::to_vec(&config)?)?;
    std::fs::write(
        fixture.store.path.join("policy.json"),
        serde_json::to_vec(&config)?,
    )?;
    let hold = begin_hold(&fixture.store.path, Some(Duration::from_secs(60)))?;
    let durable = fixture
        .store
        .queue_hold()?
        .ok_or_else(|| Error::new(ErrorCode::State, "missing hold"))?;
    assert_eq!(
        durable.deadline_ms - durable.since_ms,
        durable.alert_after_ms
    );
    assert_eq!(hold.deadline, Some(durable.deadline_ms));
    assert!(durable.alert_after_ms <= 100);
    let report = crate::runtime::status(&fixture.store)?;
    assert_eq!(report.queue_hold_waiting_for, vec![running.0]);
    assert!(report.queue_hold_age_ms.is_some());
    assert!(report.queue_hold.is_some_and(|h| h.holder.contains("pid=")));
    let result = wait_idle(hold, &fixture.store.path, Some(Duration::from_secs(60)));
    assert!(result.is_err_and(|error| {
        error
            .message
            .contains("drain aborted, retry in a quiet window")
    }));
    assert!(fixture.store.queue_hold()?.is_none());
    assert!(fixture.store.try_admission_lock()?.is_some());
    assert_eq!(
        std::fs::read_to_string(fixture.store.path.join("queue-hold.json"))?,
        "{\"state\":\"open\"}"
    );
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-504.
#[test]
fn drain_interrupt_signals_release_the_hold_and_exit_nonzero() -> Result<()> {
    for signal in [
        nix::sys::signal::Signal::SIGINT,
        nix::sys::signal::Signal::SIGTERM,
    ] {
        let fixture = Fixture::new()?;
        let ready = fixture._root.path().join("signal-ready");
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "install::drain_tests::drain_signal_subprocess",
                "--ignored",
                "--test-threads=4",
            ])
            .env("IX_DRAIN_FIXTURE_STATE", &fixture.store.path)
            .env("IX_DRAIN_FIXTURE_READY", &ready)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let started = Instant::now();
        while !ready.exists() && started.elapsed() < Duration::from_secs(5) {
            if child.try_wait()?.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if !ready.exists() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::new(ErrorCode::State, "signal fixture not ready"));
        }
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(
                i32::try_from(child.id())
                    .map_err(|e| Error::new(ErrorCode::State, e.to_string()))?,
            ),
            signal,
        )
        .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
        let started = Instant::now();
        while child.try_wait()?.is_none() && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        if child.try_wait()?.is_none() {
            let _ = child.kill();
        }
        let output = child.wait_with_output()?;
        assert!(!output.status.success());
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            text.contains("drain aborted, retry in a quiet window"),
            "{text}"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.store.path.join("queue-hold.json"))?,
            "{\"state\":\"open\"}"
        );
        assert!(fixture.store.try_admission_lock()?.is_some());
    }
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-504.
#[test]
#[ignore = "owned subprocess for signal cleanup test"]
fn drain_signal_subprocess() -> Result<()> {
    let shared = std::env::var_os("IX_DRAIN_FIXTURE_STATE")
        .ok_or_else(|| Error::new(ErrorCode::State, "state missing"))?;
    let hold = begin_hold(Path::new(&shared), Some(Duration::from_secs(30)))?;
    let ready = std::env::var_os("IX_DRAIN_FIXTURE_READY")
        .ok_or_else(|| Error::new(ErrorCode::State, "ready missing"))?;
    std::fs::write(ready, b"ready")?;
    loop {
        hold.check()?;
        std::thread::sleep(Duration::from_millis(5));
    }
}
