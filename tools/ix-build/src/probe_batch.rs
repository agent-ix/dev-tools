// SPDX-License-Identifier: MIT
//! Ordered fresh-process probe batches that remain inside an outer ix-build run.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ix_trace_rs::implements;
use serde::{Deserialize, Serialize};
use sysinfo::System;

use crate::error::{Error, ErrorCode, Result};
use crate::model::RequestId;
use crate::store::Store;
use crate::{process, runtime};

const MAX_PROBES: usize = 30;
const MAX_MANIFEST_BYTES: u64 = 1_048_576;
const BATCH_RECORD: &str = "batch.json";

#[cfg(test)]
static PROBE_GROUP_WAIT_OBSERVED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema_version: u32,
    probes: Vec<Probe>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Probe {
    round: String,
    variant: String,
    argv: Vec<String>,
    cwd: PathBuf,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ProbeStatus {
    NotStarted,
    Starting,
    Running,
    Succeeded,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, Serialize)]
struct LoadAverage {
    one: f64,
    five: f64,
    fifteen: f64,
}

impl LoadAverage {
    fn current() -> Self {
        let load = System::load_average();
        Self {
            one: load.one,
            five: load.five,
            fifteen: load.fifteen,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ProbeRecord {
    ordinal: usize,
    round: String,
    variant: String,
    argv: Vec<String>,
    cwd: PathBuf,
    env_keys: Vec<String>,
    status: ProbeStatus,
    stdout: String,
    stderr: String,
    started_at: Option<String>,
    ended_at: Option<String>,
    load_before: Option<LoadAverage>,
    load_after: Option<LoadAverage>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    interruption_signal: Option<i32>,
    error: Option<String>,
}

impl ProbeRecord {
    fn new(ordinal: usize, probe: &Probe) -> Self {
        Self {
            ordinal,
            round: probe.round.clone(),
            variant: probe.variant.clone(),
            argv: probe.argv.clone(),
            cwd: probe.cwd.clone(),
            env_keys: probe.env.keys().cloned().collect(),
            status: ProbeStatus::NotStarted,
            stdout: format!("probe-{ordinal:03}.stdout"),
            stderr: format!("probe-{ordinal:03}.stderr"),
            started_at: None,
            ended_at: None,
            load_before: None,
            load_after: None,
            exit_code: None,
            signal: None,
            interruption_signal: None,
            error: None,
        }
    }
}

#[derive(Debug, Serialize)]
struct BatchRecord {
    schema_version: u32,
    request_id: String,
    status: String,
    probes: Vec<ProbeRecord>,
}

struct SignalTracker {
    terminated: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
    registrations: Vec<signal_hook::SigId>,
}

impl SignalTracker {
    fn install() -> Result<Self> {
        let terminated = Arc::new(AtomicBool::new(false));
        let interrupted = Arc::new(AtomicBool::new(false));
        let registrations = vec![
            signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&terminated))
                .map_err(Error::from)?,
            signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&interrupted))
                .map_err(Error::from)?,
        ];
        Ok(Self {
            terminated,
            interrupted,
            registrations,
        })
    }

    fn signal(&self) -> Option<i32> {
        if self.terminated.load(Ordering::Relaxed) {
            Some(signal_hook::consts::SIGTERM)
        } else if self.interrupted.load(Ordering::Relaxed) {
            Some(signal_hook::consts::SIGINT)
        } else {
            None
        }
    }
}

impl Drop for SignalTracker {
    fn drop(&mut self) {
        for id in self.registrations.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

#[implements(
    "FR-016-AC-1",
    "FR-016-AC-2",
    "FR-016-AC-3",
    "FR-016-AC-4",
    "FR-016-AC-5"
)]
pub(crate) fn run(manifest_path: &Path, output_dir: &Path) -> Result<i32> {
    let (request_id, command_group) = verify_live_admission()?;
    run_batch(
        manifest_path,
        output_dir,
        request_id,
        command_group,
        std::process::id(),
    )
}

#[implements("FR-016-AC-5")]
fn verify_live_admission() -> Result<(String, u32)> {
    let request_id = std::env::var("IX_BUILD_REQUEST_ID").map_err(|_| {
        Error::new(
            ErrorCode::Request,
            "outer ix-build request id is unavailable",
        )
    })?;
    if request_id.is_empty() {
        return Err(Error::new(
            ErrorCode::Request,
            "outer ix-build request id is empty",
        ));
    }
    let state_path = std::env::var_os("IX_BUILD_LEASE_STATE")
        .map(PathBuf::from)
        .ok_or_else(|| {
            Error::new(
                ErrorCode::Request,
                "outer ix-build lease state is unavailable",
            )
        })?;
    let config_path = std::env::var_os("IX_BUILD_CONFIG")
        .map(PathBuf::from)
        .ok_or_else(|| {
            Error::new(
                ErrorCode::Request,
                "outer ix-build configuration is unavailable",
            )
        })?;
    let store = Store::open_existing(&state_path, &config_path)?;
    let executable = std::env::current_exe()?.to_string_lossy().into_owned();
    let verification_command = [executable, "--version".to_owned()];
    if runtime::nested_command(&store, &verification_command)?.is_none() {
        return Err(Error::new(
            ErrorCode::Request,
            "probe-batch is outside a live admitted ix-build command tree",
        ));
    }
    let (state, _) = store.snapshot()?;
    let request = state.find(&RequestId(request_id.clone()))?;
    let command_group = request
        .lease_record
        .as_ref()
        .and_then(|record| record.command.as_ref())
        .map(|identity| identity.pid)
        .ok_or_else(|| Error::new(ErrorCode::Request, "outer command identity is unavailable"))?;
    if command_group != std::process::id()
        || u32::try_from(nix::unistd::getpgrp().as_raw()).ok() != Some(command_group)
    {
        return Err(Error::new(
            ErrorCode::Request,
            "probe-batch must be the direct command in the live ix-build request",
        ));
    }
    Ok((request_id, command_group))
}

#[implements("FR-016-AC-1", "FR-016-AC-2", "FR-016-AC-4")]
fn run_batch(
    manifest_path: &Path,
    output_dir: &Path,
    request_id: String,
    command_group: u32,
    runner_pid: u32,
) -> Result<i32> {
    let manifest = read_manifest(manifest_path)?;
    validate_manifest(&manifest)?;
    let mut record = BatchRecord {
        schema_version: 1,
        request_id,
        status: "running".to_owned(),
        probes: manifest
            .probes
            .iter()
            .enumerate()
            .map(|(index, probe)| ProbeRecord::new(index + 1, probe))
            .collect(),
    };

    let signals = SignalTracker::install()?;
    create_output_directory(output_dir)?;
    write_record(output_dir, &record)?;

    for (index, probe) in manifest.probes.iter().enumerate() {
        if signals.signal().is_some() {
            record.status = "interrupted".to_owned();
            break;
        }
        let result = run_one_probe(
            output_dir,
            probe,
            &mut record,
            index,
            &signals,
            command_group,
            runner_pid,
        );
        write_record(output_dir, &record)?;
        match result {
            ProbeStatus::Succeeded => {}
            ProbeStatus::Failed => {
                record.status = "failed".to_owned();
                break;
            }
            ProbeStatus::Interrupted => {
                record.status = "interrupted".to_owned();
                break;
            }
            ProbeStatus::NotStarted | ProbeStatus::Starting | ProbeStatus::Running => {
                return Err(Error::new(
                    ErrorCode::State,
                    "probe runner returned a nonterminal child status",
                ));
            }
        }
    }

    if record.status == "running" {
        record.status = "succeeded".to_owned();
    }
    write_record(output_dir, &record)?;
    println!(
        "request={} status={} record={}",
        record.request_id,
        record.status,
        output_dir.join(BATCH_RECORD).display()
    );
    Ok(if record.status == "succeeded" { 0 } else { 1 })
}

fn read_manifest(path: &Path) -> Result<Manifest> {
    let metadata = fs::metadata(path)?;
    if metadata.len() > MAX_MANIFEST_BYTES {
        return Err(Error::new(
            ErrorCode::Request,
            "probe manifest exceeds 1048576 bytes",
        ));
    }
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(Into::into)
}

#[implements("FR-016-AC-3")]
fn validate_manifest(manifest: &Manifest) -> Result<()> {
    if manifest.schema_version != 1 {
        return Err(Error::new(
            ErrorCode::Request,
            "probe manifest schema_version must be 1",
        ));
    }
    if manifest.probes.is_empty() || manifest.probes.len() > MAX_PROBES {
        return Err(Error::new(
            ErrorCode::Request,
            "probe batch must contain between 1 and 30 probes",
        ));
    }
    for (index, probe) in manifest.probes.iter().enumerate() {
        let ordinal = index + 1;
        if probe.round.trim().is_empty() || probe.variant.trim().is_empty() {
            return Err(Error::new(
                ErrorCode::Request,
                format!("probe {ordinal} round and variant must be nonempty"),
            ));
        }
        if probe.argv.is_empty() || probe.argv[0].is_empty() {
            return Err(Error::new(
                ErrorCode::Request,
                format!("probe {ordinal} argv must start with a nonempty executable"),
            ));
        }
        if probe.argv.iter().any(|arg| arg.contains('\0')) {
            return Err(Error::new(
                ErrorCode::Request,
                format!("probe {ordinal} argv may not contain NUL bytes"),
            ));
        }
        if !probe.cwd.is_dir() {
            return Err(Error::new(
                ErrorCode::Request,
                format!("probe {ordinal} cwd must be an existing directory"),
            ));
        }
        for (key, value) in &probe.env {
            if key.is_empty()
                || key.contains('=')
                || key.contains('\0')
                || value.contains('\0')
                || key.starts_with("IX_BUILD_")
            {
                return Err(Error::new(
                    ErrorCode::Request,
                    format!("probe {ordinal} has an invalid or reserved environment key"),
                ));
            }
        }
    }
    Ok(())
}

fn create_output_directory(path: &Path) -> Result<()> {
    fs::create_dir(path).map_err(|error| {
        Error::new(
            ErrorCode::Request,
            format!("probe output directory must be new and creatable: {error}"),
        )
    })?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[implements("FR-016-AC-1", "FR-016-AC-2", "FR-016-AC-4")]
fn run_one_probe(
    output_dir: &Path,
    probe: &Probe,
    batch: &mut BatchRecord,
    index: usize,
    signals: &SignalTracker,
    command_group: u32,
    runner_pid: u32,
) -> ProbeStatus {
    let mut record = batch.probes[index].clone();
    let stdout_path = output_dir.join(&record.stdout);
    let stderr_path = output_dir.join(&record.stderr);
    let stdout = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stdout_path)
    {
        Ok(file) => file,
        Err(error) => {
            record.status = ProbeStatus::Failed;
            record.error = Some(format!("cannot create stdout artifact: {:?}", error.kind()));
            record.ended_at = Some(timestamp());
            batch.probes[index] = record.clone();
            return record.status;
        }
    };
    let stderr = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stderr_path)
    {
        Ok(file) => file,
        Err(error) => {
            record.status = ProbeStatus::Failed;
            record.error = Some(format!("cannot create stderr artifact: {:?}", error.kind()));
            record.ended_at = Some(timestamp());
            batch.probes[index] = record.clone();
            return record.status;
        }
    };

    record.load_before = Some(LoadAverage::current());
    record.started_at = Some(timestamp());
    record.status = ProbeStatus::Starting;
    batch.probes[index] = record.clone();
    if write_record(output_dir, batch).is_err() {
        record.status = ProbeStatus::Failed;
        record.error = Some("cannot persist starting row".to_owned());
        record.ended_at = Some(timestamp());
        batch.probes[index] = record.clone();
        return record.status;
    }
    let mut command = Command::new(&probe.argv[0]);
    command
        .args(&probe.argv[1..])
        .current_dir(&probe.cwd)
        .envs(&probe.env)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));

    let group_baseline = process::Processes::read()
        .group_member_pids(command_group)
        .unwrap_or_default();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            record.status = ProbeStatus::Failed;
            record.error = Some(format!("cannot start probe: {:?}", error.kind()));
            record.ended_at = Some(timestamp());
            record.load_after = Some(LoadAverage::current());
            batch.probes[index] = record.clone();
            return record.status;
        }
    };
    record.status = ProbeStatus::Running;
    batch.probes[index] = record.clone();
    if write_record(output_dir, batch).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        record.status = ProbeStatus::Interrupted;
        record.error = Some("cannot persist running row".to_owned());
        record.ended_at = Some(timestamp());
        batch.probes[index] = record.clone();
        return record.status;
    }

    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if let Some(signal) = signals.signal() {
                    let signal = if signal == signal_hook::consts::SIGTERM {
                        nix::sys::signal::Signal::SIGTERM
                    } else {
                        nix::sys::signal::Signal::SIGINT
                    };
                    if let Ok(pid) = i32::try_from(child.id()) {
                        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal);
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                record.error = Some(format!("waiting for probe failed: {:?}", error.kind()));
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    record.interruption_signal = signals.signal();
    let mut status = match exit_status {
        Some(status) => record_status(status, &mut record),
        None => {
            record.status = ProbeStatus::Interrupted;
            record
                .interruption_signal
                .get_or_insert(signal_hook::consts::SIGTERM);
            record.status
        }
    };
    if wait_for_probe_group(command_group, runner_pid, &group_baseline) {
        record.status = ProbeStatus::Failed;
        record.error = Some(
            "probe left background processes after exit; stopped the batch until the admitted command group was clear"
                .to_owned(),
        );
        status = record.status;
    }
    record.ended_at = Some(timestamp());
    record.load_after = Some(LoadAverage::current());
    batch.probes[index] = record.clone();
    status
}

#[implements("FR-016-AC-1", "FR-016-AC-4")]
fn wait_for_probe_group(group: u32, runner_pid: u32, baseline: &[u32]) -> bool {
    let mut excluding = baseline.to_vec();
    if !excluding.contains(&runner_pid) {
        excluding.push(runner_pid);
    }
    let processes = process::Processes::read();
    let had_remaining_processes = processes.group_has_live_members_excluding(group, &excluding);
    #[cfg(test)]
    PROBE_GROUP_WAIT_OBSERVED.store(had_remaining_processes, Ordering::Release);
    if had_remaining_processes {
        while process::Processes::read().group_has_live_members_excluding(group, &excluding) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    had_remaining_processes
}

fn record_status(status: ExitStatus, record: &mut ProbeRecord) -> ProbeStatus {
    record.exit_code = status.code();
    record.signal = status.signal();
    if record.interruption_signal.is_some() || record.signal.is_some() {
        record.status = ProbeStatus::Interrupted;
    } else if status.success() {
        record.status = ProbeStatus::Succeeded;
    } else {
        record.status = ProbeStatus::Failed;
    }
    record.status
}

fn timestamp() -> String {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, duration.subsec_nanos())
        .map(|timestamp| timestamp.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

fn write_record(output_dir: &Path, record: &BatchRecord) -> Result<()> {
    let record_path = output_dir.join(BATCH_RECORD);
    let temp_path = output_dir.join(format!(".batch.json.{}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(record)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temp_path)?;
    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    fs::rename(&temp_path, &record_path)?;
    File::open(output_dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};

    use serde_json::json;

    use super::{Duration, MAX_PROBES, Manifest, ProbeStatus, run_batch, validate_manifest};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn run_batch_for_test(
        manifest_path: &Path,
        output_dir: &Path,
        request_id: &str,
    ) -> super::Result<i32> {
        static BATCH_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let _guard = BATCH_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        run_batch(
            manifest_path,
            output_dir,
            request_id.to_owned(),
            u32::try_from(nix::unistd::getpgrp().as_raw()).unwrap_or_default(),
            std::process::id(),
        )
    }

    fn probe(round: &str, variant: &str, argv: Vec<String>, cwd: &Path) -> serde_json::Value {
        json!({
            "round": round,
            "variant": variant,
            "argv": argv,
            "cwd": cwd,
            "env": {}
        })
    }

    /// Trace: FR-016-AC-3.
    #[test]
    fn validates_batch_bounds_before_launch() -> TestResult {
        let temp = tempfile::tempdir()?;
        let mut value = json!({"schema_version": 1, "probes": []});
        let empty: Manifest = serde_json::from_value(value.clone())?;
        assert!(validate_manifest(&empty).is_err());

        value["probes"] = json!(
            (0..=MAX_PROBES)
                .map(|index| probe(
                    "round-1",
                    if index % 2 == 0 { "A" } else { "B" },
                    vec!["/bin/true".to_owned()],
                    temp.path()
                ))
                .collect::<Vec<_>>()
        );
        let oversized: Manifest = serde_json::from_value(value)?;
        assert!(validate_manifest(&oversized).is_err());
        Ok(())
    }

    /// Trace: FR-016-AC-1, FR-016-AC-2, FR-016-AC-5.
    #[test]
    fn launches_fresh_children_sequentially_and_records_each_stream() -> TestResult {
        let temp = tempfile::tempdir()?;
        let output = temp.path().join("out");
        let marker = temp.path().join("first-finished");
        let started = temp.path().join("first-started");
        let release = temp.path().join("release-first");
        let first = probe(
            "round-1",
            "A",
            vec![
                "/bin/sh".into(),
                "-c".into(),
                format!(
                    "touch '{}'; while [ ! -f '{}' ]; do sleep 0.01; done; echo $$; echo first >&2; touch '{}'",
                    started.display(),
                    release.display(),
                    marker.display()
                ),
            ],
            temp.path(),
        );
        let second = probe(
            "round-1",
            "B",
            vec![
                "/bin/sh".into(),
                "-c".into(),
                format!(
                    "test -f '{}' && echo $$ && echo second >&2",
                    marker.display()
                ),
            ],
            temp.path(),
        );
        let manifest_path = temp.path().join("manifest.json");
        fs::write(
            &manifest_path,
            serde_json::to_vec(&json!({"schema_version": 1, "probes": [first, second]}))?,
        )?;
        let runner_manifest = manifest_path.clone();
        let runner_output = output.clone();
        let runner = std::thread::spawn(move || {
            run_batch_for_test(&runner_manifest, &runner_output, "test-request")
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !started.exists() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(
            started.exists(),
            "first child did not start before deadline"
        );
        fs::write(&release, "go")?;
        let result = runner
            .join()
            .map_err(|_| std::io::Error::other("batch runner thread panicked"))?;
        assert_eq!(result?, 0);
        assert!(output.join("probe-001.stdout").is_file());
        assert_eq!(
            fs::read_to_string(output.join("probe-001.stderr"))?,
            "first\n"
        );
        assert_eq!(
            fs::read_to_string(output.join("probe-002.stderr"))?,
            "second\n"
        );
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("batch.json"))?)?;
        assert_eq!(record["request_id"], "test-request");
        assert_eq!(record["probes"][0]["variant"], "A");
        assert_eq!(record["probes"][1]["variant"], "B");
        assert_eq!(record["probes"][0]["status"], "succeeded");
        let first_pid = fs::read_to_string(output.join("probe-001.stdout"))?;
        let second_pid = fs::read_to_string(output.join("probe-002.stdout"))?;
        assert_ne!(first_pid.trim(), second_pid.trim());
        assert!(record["probes"][0]["load_before"]["one"].is_number());
        assert!(record["probes"][0]["load_after"]["one"].is_number());
        let permissions = fs::metadata(&output)?.permissions().mode() & 0o777;
        assert_eq!(permissions, 0o700);
        Ok(())
    }

    /// Trace: FR-016-AC-3.
    #[test]
    fn refuses_to_overwrite_existing_output_directory() -> TestResult {
        let temp = tempfile::tempdir()?;
        let output = temp.path().join("existing");
        fs::create_dir(&output)?;
        fs::write(output.join("keep"), "unchanged")?;
        let manifest_path = temp.path().join("manifest.json");
        fs::write(
            &manifest_path,
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "probes": [probe("r1", "A", vec!["/bin/true".into()], temp.path())]
            }))?,
        )?;
        let result = run_batch_for_test(&manifest_path, &output, "test-request");
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(output.join("keep"))?, "unchanged");
        Ok(())
    }

    /// Trace: FR-016-AC-4.
    #[test]
    fn preserves_failed_row_and_explicit_not_started_rows_without_retry() -> TestResult {
        let temp = tempfile::tempdir()?;
        let output = temp.path().join("out");
        let marker = temp.path().join("must-not-run");
        let manifest_path = temp.path().join("manifest.json");
        let probes = vec![
            probe(
                "round-1",
                "A",
                vec!["/bin/sh".into(), "-c".into(), "echo first".into()],
                temp.path(),
            ),
            probe(
                "round-1",
                "B",
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "echo failed >&2; exit 9".into(),
                ],
                temp.path(),
            ),
            probe(
                "round-2",
                "A",
                vec![
                    "/usr/bin/touch".into(),
                    marker.to_string_lossy().into_owned(),
                ],
                temp.path(),
            ),
        ];
        fs::write(
            &manifest_path,
            serde_json::to_vec(&json!({"schema_version": 1, "probes": probes}))?,
        )?;
        let result = run_batch_for_test(&manifest_path, &output, "test-request");
        assert_eq!(result?, 1);
        assert!(!marker.exists());
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("batch.json"))?)?;
        assert_eq!(record["status"], "failed");
        assert_eq!(record["probes"][0]["status"], "succeeded");
        assert_eq!(record["probes"][1]["status"], "failed");
        assert_eq!(record["probes"][1]["exit_code"], 9);
        assert_eq!(record["probes"][2]["status"], "not_started");
        assert_eq!(
            fs::read_to_string(output.join("probe-002.stderr"))?,
            "failed\n"
        );
        Ok(())
    }

    /// Trace: FR-016-AC-4.
    #[test]
    fn records_child_signal_and_stops_following_probes() -> TestResult {
        let temp = tempfile::tempdir()?;
        let output = temp.path().join("out");
        let marker = temp.path().join("must-not-run");
        let manifest_path = temp.path().join("manifest.json");
        let probes = vec![
            probe(
                "round-1",
                "A",
                vec!["/bin/sh".into(), "-c".into(), "kill -TERM $$".into()],
                temp.path(),
            ),
            probe(
                "round-1",
                "B",
                vec![
                    "/usr/bin/touch".into(),
                    marker.to_string_lossy().into_owned(),
                ],
                temp.path(),
            ),
        ];
        fs::write(
            &manifest_path,
            serde_json::to_vec(&json!({"schema_version": 1, "probes": probes}))?,
        )?;
        let result = run_batch_for_test(&manifest_path, &output, "test-request");
        assert_eq!(result?, 1);
        assert!(!marker.exists());
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("batch.json"))?)?;
        assert_eq!(record["probes"][0]["status"], "interrupted");
        assert_eq!(record["probes"][0]["signal"], signal_hook::consts::SIGTERM);
        assert_eq!(record["probes"][1]["status"], "not_started");
        Ok(())
    }

    /// Trace: FR-016-AC-1, FR-016-AC-4.
    #[test]
    fn waits_for_background_processes_before_stopping_the_batch() -> TestResult {
        let temp = tempfile::tempdir()?;
        let output = temp.path().join("out");
        let direct_pid_path = temp.path().join("direct-pid");
        let started = temp.path().join("background-started");
        let release = temp.path().join("background-release");
        let marker = temp.path().join("background-finished");
        let later_probe_marker = temp.path().join("later-probe-ran");
        let manifest_path = temp.path().join("manifest.json");
        let probes = vec![
            probe(
                "round-1",
                "A",
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    format!(
                        "echo $$ > '{}'; (/bin/sh -c 'touch \"$1\"; while [ ! -f \"$2\" ]; do sleep 0.01; done; touch \"$3\"' sh '{}' '{}' '{}') >/dev/null 2>&1 </dev/null & exit 0",
                        direct_pid_path.display(),
                        started.display(),
                        release.display(),
                        marker.display()
                    ),
                ],
                temp.path(),
            ),
            probe(
                "round-1",
                "B",
                vec![
                    "/usr/bin/touch".into(),
                    later_probe_marker.to_string_lossy().into_owned(),
                ],
                temp.path(),
            ),
        ];
        fs::write(
            &manifest_path,
            serde_json::to_vec(&json!({"schema_version": 1, "probes": probes}))?,
        )?;
        let runner_manifest = manifest_path.clone();
        let runner_output = output.clone();
        super::PROBE_GROUP_WAIT_OBSERVED.store(false, std::sync::atomic::Ordering::Release);
        let runner = std::thread::spawn(move || {
            run_batch_for_test(&runner_manifest, &runner_output, "test-request")
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !started.exists() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        let started_in_time = started.exists();
        let direct_pid = fs::read_to_string(&direct_pid_path)
            .ok()
            .and_then(|pid| pid.trim().parse::<i32>().ok());
        while direct_pid.is_some_and(|pid| {
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
        }) && std::time::Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        let direct_exited = direct_pid.is_some_and(|pid| {
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
                == Err(nix::errno::Errno::ESRCH)
        });
        while !super::PROBE_GROUP_WAIT_OBSERVED.load(std::sync::atomic::Ordering::Acquire)
            && std::time::Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        let wait_observed =
            super::PROBE_GROUP_WAIT_OBSERVED.load(std::sync::atomic::Ordering::Acquire);
        let later_probe_started_early = later_probe_marker.exists();
        fs::write(&release, "go")?;
        let result = runner
            .join()
            .map_err(|_| std::io::Error::other("batch runner thread panicked"))?;
        assert!(
            started_in_time,
            "background process did not start before deadline"
        );
        assert!(
            direct_exited,
            "direct probe process did not exit before release"
        );
        assert!(wait_observed, "batch did not wait for background work");
        assert!(
            !later_probe_started_early,
            "next probe overlapped background work"
        );
        assert_eq!(result?, 1);
        assert!(marker.exists());
        assert!(!later_probe_marker.exists());
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("batch.json"))?)?;
        assert_eq!(record["probes"][0]["exit_code"], 0);
        assert_eq!(record["probes"][0]["status"], "failed");
        assert!(
            record["probes"][0]["error"]
                .as_str()
                .is_some_and(|error| error.contains("background processes"))
        );
        assert_eq!(record["probes"][1]["status"], "not_started");
        Ok(())
    }

    /// Trace: FR-016-AC-2.
    #[test]
    fn writes_requested_environment_and_working_directory() -> TestResult {
        let temp = tempfile::tempdir()?;
        let output = temp.path().join("out");
        let manifest_path = temp.path().join("manifest.json");
        let mut child = probe(
            "round-1",
            "A",
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '%s:%s' \"$PWD\" \"$PROBE_VALUE\"".into(),
            ],
            temp.path(),
        );
        child["env"] = json!({"PROBE_VALUE": "kept"});
        fs::write(
            &manifest_path,
            serde_json::to_vec(&json!({"schema_version": 1, "probes": [child]}))?,
        )?;
        let result = run_batch_for_test(&manifest_path, &output, "test-request");
        assert_eq!(result?, 0);
        assert_eq!(
            fs::read_to_string(output.join("probe-001.stdout"))?,
            format!("{}:kept", temp.path().display())
        );
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("batch.json"))?)?;
        assert_eq!(record["probes"][0]["env_keys"], json!(["PROBE_VALUE"]));
        assert!(matches!(
            record["probes"][0]["status"].as_str(),
            Some("succeeded")
        ));
        assert_eq!(
            record["probes"][0]["status"],
            serde_json::to_value(ProbeStatus::Succeeded)?
        );
        Ok(())
    }
}
