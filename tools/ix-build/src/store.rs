// SPDX-License-Identifier: MIT
//! Private, bounded, atomic state protected by one operating-system lock.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use ix_trace_rs::implements;

use crate::config::Config;
use crate::error::{Error, ErrorCode, Result, reset_advice};
use crate::model::{RequestId, RequestNotice, State, WorkerClaim};
use crate::process::{IdentityState, Processes};

/// The one store format this reader writes and accepts.
pub(crate) const SCHEMA: u32 = 3;
/// The one reader version this reader writes and accepts.
pub(crate) const READER_VERSION: u32 = 3;

const STATE_LIMIT: u64 = 32 * 1024 * 1024;
const METRICS_FILE: &str = "metrics.json";
const REFUSALS_FILE: &str = "admission-refusals.json";

/// Check the store format before decoding the request payload, so a different
/// layout is reported as a version problem rather than as a serde failure.
/// Provenance: SWM-427, SWM-428, SWM-717. Trace: FR-005-AC-4
pub(crate) fn check_state_header(bytes: &[u8], path: &Path) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Header {
        schema_version: u32,
        min_reader_version: u32,
    }
    let advice = path.parent().map(reset_advice).unwrap_or_default();
    let header: Header = serde_json::from_slice(bytes).map_err(|error| {
        Error::new(
            ErrorCode::StoreVersion,
            format!(
                "state file {} has no schema_version/min_reader_version header ({error}); this ix-build reads schema_version={SCHEMA} min_reader_version={READER_VERSION}{advice}",
                path.display()
            ),
        )
    })?;
    check_version(header.schema_version, header.min_reader_version, path)
}

fn check_version(schema: u32, minimum: u32, path: &Path) -> Result<()> {
    if schema == SCHEMA && minimum == READER_VERSION {
        return Ok(());
    }
    let advice = path.parent().map(reset_advice).unwrap_or_default();
    let newer = schema > SCHEMA || minimum > READER_VERSION;
    Err(Error::new(
        ErrorCode::StoreVersion,
        format!(
            "state file {} has schema_version={schema} min_reader_version={minimum}; this ix-build reads schema_version={SCHEMA} min_reader_version={READER_VERSION}{}{advice}",
            path.display(),
            if newer {
                " (the store is newer than this binary: upgrade ix-build, or reset the store)"
            } else {
                ""
            }
        ),
    ))
}

/// Header check and strict decode of one `state.json` payload.
pub(crate) fn decode_state(bytes: &[u8], path: &Path) -> Result<State> {
    check_state_header(bytes, path)?;
    crate::record::from_slice(bytes, path)
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FileStamp {
    device: u64,
    inode: u64,
    length: u64,
    modified_ns: Option<u64>,
}

impl FileStamp {
    fn read(path: &Path) -> std::io::Result<Self> {
        let meta = fs::metadata(path)?;
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
            length: meta.len(),
            modified_ns: meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|age| u64::try_from(age.as_nanos()).ok()),
        })
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot<S = State, M = crate::metrics::MetricsState> {
    state: S,
    metrics: M,
    source_state: FileStamp,
    source_metrics: Option<FileStamp>,
}

pub(crate) struct Store {
    pub path: PathBuf,
    pub config_path: PathBuf,
}

/// Health of the queue store, reported by `status` and the exporter.
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct StoreHealth {
    /// Store directory.
    pub path: PathBuf,
    /// Whether admission can use the store right now.
    pub available: bool,
    /// Whether `state.json` exists.
    pub state_file_present: bool,
    /// Files other than `state.json` found in the store.
    pub other_files: Vec<String>,
    /// Why the store is unavailable, with the next step; absent when healthy.
    pub problem: Option<String>,
}

/// Align the counter ledger with the retained events, counting what it lost.
fn rebaseline(state: &mut State, ledger: &Path) -> Result<()> {
    let mut metrics = std::mem::take(&mut state.metrics);
    let dropped = metrics.rebaseline(state);
    state.metrics = metrics;
    if let Some(dropped) = dropped? {
        warn_rebaselined(ledger, dropped);
    }
    Ok(())
}

static REBASELINE_WARNED: AtomicBool = AtomicBool::new(false);

fn warn_rebaselined(path: &Path, dropped: u64) {
    if !REBASELINE_WARNED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "ix-build: metrics ledger {} did not match the retained events; rebaselined at the current event ({dropped} observations counted as ix_build_telemetry_dropped_total cause=ledger_rebaselined). Builds continue.",
            path.display()
        );
    }
}

impl Store {
    /// Provenance: SWM-515.
    pub(crate) fn queue_hold(&self) -> Result<Option<crate::queue::Hold>> {
        match self
            .read_member::<crate::queue::Mode>("queue-hold.json", 4096)?
            .unwrap_or_default()
        {
            crate::queue::Mode::Open => Ok(None),
            crate::queue::Mode::Held { mut hold } => {
                if let Some(meta) =
                    self.read_member::<crate::queue::HoldMetadata>("queue-hold.meta.json", 4096)?
                    && meta.id == hold.id
                {
                    hold.holder = meta.holder;
                }
                Ok(Some(hold))
            }
        }
    }
    /// Installed successor used by callers that survived an executable swap.
    /// Provenance: SWM-429. Trace: FR-011-AC-7, FR-005-AC-4
    pub(crate) fn service_binary(&self) -> Result<PathBuf> {
        Ok(self
            .read_member::<PathBuf>("service-binary.json", 32_768)?
            .unwrap_or(std::env::current_exe()?))
    }

    /// Publishes the replacement path before lifting admission.
    /// Provenance: SWM-429. Trace: FR-011-AC-7, FR-005-AC-4
    pub(crate) fn publish_service_binary(&self, binary: &Path) -> Result<()> {
        self.write_atomic("service-binary.json", &serde_json::to_vec(binary)?)
    }

    /// Shared grant guard, excluded by install-tools' exclusive publication lock.
    /// Provenance: SWM-429. Trace: FR-005-AC-4, FR-011-AC-7
    pub(crate) fn try_admission_lock(&self) -> Result<Option<File>> {
        self.reject_link("admission.lock")?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(self.path.join("admission.lock"))?;
        match file.try_lock_shared() {
            Ok(()) => {
                if self.queue_hold()?.is_some() {
                    Ok(None)
                } else {
                    Ok(Some(file))
                }
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    pub(crate) fn try_lock_member(&self, name: &str) -> Result<Option<File>> {
        let file = self.open_lock_member(name)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    pub(crate) fn open_lock_member(&self, name: &str) -> Result<File> {
        if name.contains('/') || name == "." || name == ".." {
            return Err(Error::new(ErrorCode::State, "invalid store member"));
        }
        self.reject_link(name)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(self.path.join(name))?;
        Ok(file)
    }

    pub(crate) fn inherited_or_try_lock(&self, name: &str) -> Result<Option<File>> {
        use std::os::fd::AsFd;
        self.reject_link(name)?;
        let stdin: File = std::io::stdin().as_fd().try_clone_to_owned()?.into();
        if let (Ok(input), Ok(expected)) = (stdin.metadata(), fs::metadata(self.path.join(name)))
            && input.dev() == expected.dev()
            && input.ino() == expected.ino()
        {
            return match stdin.try_lock() {
                Ok(()) => Ok(Some(stdin)),
                Err(std::fs::TryLockError::WouldBlock) => Ok(None),
                Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
            };
        }
        self.try_lock_member(name)
    }

    pub(crate) fn write_claim(&self, claim: &WorkerClaim) -> Result<()> {
        self.write_atomic(
            &format!("{}.launch.json", claim.request_id.0),
            &serde_json::to_vec(claim)?,
        )
    }

    pub(crate) fn claim(&self, id: &RequestId) -> Result<Option<WorkerClaim>> {
        self.read_member(&format!("{}.launch.json", id.0), 16_384)
    }

    pub(crate) fn notice(&self, id: &RequestId) -> Result<Option<RequestNotice>> {
        self.read_member(&format!("{}.notice.json", id.0), 16_384)
    }

    /// Provenance: SWM-515.
    /// Provenance: SWM-515.
    pub(crate) fn read_member<T: serde::de::DeserializeOwned>(
        &self,
        name: &str,
        limit: u64,
    ) -> Result<Option<T>> {
        if name.contains('/') {
            return Err(Error::new(ErrorCode::State, "invalid store member"));
        }
        self.reject_link(name)?;
        let path = self.path.join(name);
        match File::open(&path) {
            Ok(file) => {
                if file.metadata()?.len() > limit {
                    return Err(Error::new(
                        ErrorCode::State,
                        format!(
                            "store member {} exceeds its size limit{}",
                            path.display(),
                            reset_advice(&self.path)
                        ),
                    ));
                }
                let mut bytes = Vec::new();
                file.take(limit).read_to_end(&mut bytes)?;
                if name == "state.json" {
                    check_state_header(&bytes, &path)?;
                }
                Ok(Some(crate::record::from_slice(&bytes, &path)?))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Whether the queue store can admit work, without writing anything.
    /// Implements: FR-005-AC-4. Provenance: SWM-717.
    #[implements("FR-005-AC-4")]
    pub(crate) fn health(&self) -> StoreHealth {
        let state_path = self.path.join("state.json");
        let state_file_present = state_path.try_exists().unwrap_or(false);
        let other_files = self.evidence_files(true, false).unwrap_or_default();
        let problem = match self.snapshot() {
            Ok(_) => None,
            Err(error) => Some(error.message.into_string()),
        };
        StoreHealth {
            path: self.path.clone(),
            available: problem.is_none(),
            state_file_present,
            other_files,
            problem,
        }
    }

    /// Admission refusals caused by the store itself, by stable code. Best effort:
    /// a counter that cannot be written must not hide the refusal that caused it.
    pub(crate) fn refusal_counts(&self) -> std::collections::BTreeMap<String, u64> {
        fs::read(self.path.join(REFUSALS_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn note_refusal(&self, code: ErrorCode) {
        let name = match code {
            ErrorCode::StoreVersion => ix_build::wire::Code::StoreVersion,
            _ => ix_build::wire::Code::StateUnavailable,
        }
        .as_str();
        let mut counts = self.refusal_counts();
        *counts.entry(name.to_owned()).or_default() += 1;
        if let Ok(bytes) = serde_json::to_vec(&counts) {
            let _ = self.write_atomic(REFUSALS_FILE, &bytes);
        }
    }

    #[implements("FR-005-AC-4")]
    pub(crate) fn snapshot(&self) -> Result<(State, Config)> {
        let config = Config::read(&self.config_path)?;
        if let Ok(Some(snapshot)) =
            self.read_member::<Snapshot>("snapshot.json", STATE_LIMIT * 2 + 4096)
            && FileStamp::read(&self.path.join("state.json")).ok().as_ref()
                == Some(&snapshot.source_state)
            && FileStamp::read(&self.path.join(METRICS_FILE)).ok() == snapshot.source_metrics
        {
            let mut state = snapshot.state;
            state.metrics = snapshot.metrics;
            self.check_loaded(&state, &config)?;
            return Ok((state, config));
        }
        self.reject_link("state.json")?;
        if !self.path.join("state.json").try_exists()? {
            let recovered = self.recover_missing_state_snapshot(&config)?;
            if !self.path.join("state.json").try_exists()?
                && let Some(state) = recovered
            {
                eprintln!(
                    "ix-build: state.json is missing; reading last cached snapshot store_id={}",
                    state.store_id
                );
                return Ok((state, config));
            }
            let evidence = self.evidence_files(true, false)?;
            if !evidence.is_empty() {
                return Err(self.missing_state_error(&evidence));
            }
        }
        // A writer may publish state and the counter ledger between these two
        // reads; re-read when they disagree and only then rebaseline in memory.
        let mut attempt = 0;
        loop {
            attempt += 1;
            let metrics_path = self.path.join(METRICS_FILE);
            let mut metrics = load_metrics(&metrics_path);
            let mut state = match self.read_member::<State>("state.json", STATE_LIMIT)? {
                Some(state) => state,
                None => State {
                    schema_version: SCHEMA,
                    min_reader_version: READER_VERSION,
                    store_id: "00000000000000000000000000000000".to_owned(),
                    config_path: self.config_path.clone(),
                    host: config.host.clone(),
                    boot_time: sysinfo::System::boot_time(),
                    boot_id: crate::process::boot_id(),
                    next_sequence: 1,
                    next_event: 1,
                    pruned_events: 0,
                    memory_history: Default::default(),
                    metrics: Default::default(),
                    requests: Vec::new(),
                    events: Vec::new(),
                },
            };
            self.check_loaded(&state, &config)?;
            metrics.bind_store(&state.store_id);
            if attempt < 3 && metrics.gap(&state) > 0 {
                continue;
            }
            if let Some(dropped) = metrics.rebaseline(&state)? {
                warn_rebaselined(&metrics_path, dropped);
            }
            metrics.reconcile_events(&state.events, state.next_event)?;
            state.metrics = metrics;
            state.validate(&config)?;
            return Ok((state, config));
        }
    }

    /// One schema, one host: anything else is refused with the file and the next step.
    fn check_loaded(&self, state: &State, config: &Config) -> Result<()> {
        check_version(
            state.schema_version,
            state.min_reader_version,
            &self.path.join("state.json"),
        )?;
        if state.host != config.host {
            return Err(Error::new(
                ErrorCode::State,
                format!(
                    "state file {} belongs to host `{}` but policy {} names host `{}`{}",
                    self.path.join("state.json").display(),
                    state.host,
                    self.config_path.display(),
                    config.host,
                    reset_advice(&self.path)
                ),
            ));
        }
        Ok(())
    }

    #[implements("FR-005-AC-4")]
    fn recover_missing_state_snapshot(&self, config: &Config) -> Result<Option<State>> {
        let Some(snapshot) =
            self.read_member::<Snapshot>("snapshot.json", STATE_LIMIT * 2 + 4096)?
        else {
            return Ok(None);
        };
        let metrics_path = self.path.join(METRICS_FILE);
        let metrics_stamp = match FileStamp::read(&metrics_path) {
            Ok(stamp) => Some(stamp),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let mut state = snapshot.state;
        state.metrics = snapshot.metrics;
        self.check_loaded(&state, config)?;
        if metrics_stamp != snapshot.source_metrics {
            // The ledger is a counter sidecar; the cached queue is still the queue.
            rebaseline(&mut state, &metrics_path)?;
        }
        state.validate(config)?;
        Ok(Some(state))
    }

    /// Names of files that show a queue existed here. Lock files and pending
    /// markers can be excluded when a fresh store is being initialized.
    #[implements("FR-005-AC-4")]
    fn evidence_files(&self, include_lock: bool, ignore_pending: bool) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(
                name.to_str(),
                Some("policy.json" | "policy-ledger.json" | "host-namespace.json")
            ) || name.to_string_lossy().starts_with("policy-backup-")
                || name.to_string_lossy().ends_with(".next")
                || (!include_lock && name == "lock")
                || (ignore_pending && name == "initialized.pending")
            {
                continue;
            }
            names.push(name.to_string_lossy().into_owned());
        }
        names.sort();
        Ok(names)
    }

    #[implements("FR-005-AC-4")]
    fn ensure_initialized_marker(&self, store_id: &str) -> Result<()> {
        if let Some(existing) = self.read_member::<String>("initialized.json", 4096)? {
            if existing != store_id {
                return Err(Error::new(
                    ErrorCode::State,
                    format!(
                        "initialization marker {} belongs to a different queue{}",
                        self.path.join("initialized.json").display(),
                        reset_advice(&self.path)
                    ),
                ));
            }
            return Ok(());
        }
        self.write_atomic("initialized.json", &serde_json::to_vec(store_id)?)
    }

    #[implements("FR-005-AC-4")]
    fn clear_initialization_pending(&self) -> Result<()> {
        self.reject_link("initialized.pending")?;
        match fs::remove_file(self.path.join("initialized.pending")) {
            Ok(()) => File::open(&self.path)?.sync_all()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    /// The fresh-queue guard: list what was found instead of seeding an empty queue.
    #[implements("FR-005-AC-4")]
    fn missing_state_error(&self, evidence: &[String]) -> Error {
        Error::new(
            ErrorCode::State,
            format!(
                "state file {} is missing while other store files remain ({}); refusing to create a fresh queue over them{}",
                self.path.join("state.json").display(),
                evidence.join(", "),
                reset_advice(&self.path)
            ),
        )
    }

    pub(crate) fn repair_notices(&self, state: &State) {
        for request in &state.requests {
            let expected = request.notice(&state.store_id);
            if request.phase.terminal()
                && !self
                    .path
                    .join(format!("{}.notice.json", request.id.0))
                    .is_file()
            {
                continue;
            }
            if self.notice(&request.id).ok().flatten().as_ref() != Some(&expected)
                && let Err(error) =
                    serde_json::to_vec(&expected)
                        .map_err(Error::from)
                        .and_then(|bytes| {
                            self.write_atomic(&format!("{}.notice.json", request.id.0), &bytes)
                        })
            {
                eprintln!("ix-build: request notification unavailable: {error}");
            }
        }
    }
    fn publish_snapshot(&self, state: &State) -> Result<()> {
        let snapshot = Snapshot {
            state,
            metrics: &state.metrics,
            source_state: FileStamp::read(&self.path.join("state.json"))?,
            source_metrics: FileStamp::read(&self.path.join(METRICS_FILE)).ok(),
        };
        self.write_atomic("snapshot.json", &serde_json::to_vec(&snapshot)?)
    }
    pub(crate) fn open(path: &Path, config_path: &Path) -> Result<Self> {
        match fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
        {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        Ok(Self {
            path: validate_state_directory(path)?,
            config_path: config_path.canonicalize()?,
        })
    }

    /// Inspect an existing directory, including an as-yet empty store.
    /// Implements: FR-011-AC-7, FR-005-AC-1. Provenance: SWM-600.
    pub(crate) fn inspect(path: &Path, config_path: &Path) -> Result<Self> {
        Ok(Self {
            path: validate_state_directory(path)?,
            config_path: config_path.canonicalize()?,
        })
    }

    pub(crate) fn open_existing(path: &Path, config_path: &Path) -> Result<Self> {
        let directory = validate_state_directory(path)?;
        let state_path = path.join("state.json");
        let state_metadata = fs::symlink_metadata(&state_path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Error::new(ErrorCode::State, "metrics state file does not exist")
            } else {
                error.into()
            }
        })?;
        if !state_metadata.is_file() {
            return Err(Error::new(ErrorCode::State, "state file is not regular"));
        }
        Ok(Self {
            path: directory,
            config_path: config_path.canonicalize()?,
        })
    }

    pub(crate) fn transaction<T>(
        &self,
        operation: impl FnOnce(&mut State, &Config) -> Result<T>,
    ) -> Result<T> {
        self.transaction_with_clock(
            || Ok((crate::runtime::now_ms()?, crate::runtime::clock_ms()?)),
            |state, config, _, _| operation(state, config),
        )
    }

    /// Implements: FR-005-AC-4. Provenance: SWM-622.
    #[implements("FR-005-AC-4")]
    pub(crate) fn transaction_with_clock<T>(
        &self,
        read_clock: impl FnMut() -> Result<(u64, u64)>,
        operation: impl FnOnce(&mut State, &Config, u64, u64) -> Result<T>,
    ) -> Result<T> {
        let result = self.commit_transaction(read_clock, operation);
        if let Err(error) = &result
            && matches!(error.code, ErrorCode::State | ErrorCode::StoreVersion)
        {
            self.note_refusal(error.code);
        }
        result
    }

    fn commit_transaction<T>(
        &self,
        mut read_clock: impl FnMut() -> Result<(u64, u64)>,
        operation: impl FnOnce(&mut State, &Config, u64, u64) -> Result<T>,
    ) -> Result<T> {
        self.reject_link("initialized.pending")?;
        let pending_marker = self.read_member::<String>("initialized.pending", 4096)?;
        let mut fresh_initialization = match pending_marker.as_deref() {
            None => false,
            Some("fresh") => true,
            Some(_) => {
                return Err(Error::new(
                    ErrorCode::State,
                    format!(
                        "initialization marker {} is invalid{}",
                        self.path.join("initialized.pending").display(),
                        reset_advice(&self.path)
                    ),
                ));
            }
        };
        if !self.path.join("state.json").try_exists()?
            && !fresh_initialization
            && self.evidence_files(true, false)?.is_empty()
        {
            self.write_atomic("initialized.pending", &serde_json::to_vec("fresh")?)?;
            fresh_initialization = true;
        }
        self.reject_link("lock")?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(self.path.join("lock"))?;
        lock.lock()?;
        let config = Config::read(&self.config_path)?;
        self.reject_link("state.json")?;
        let state_path = self.path.join("state.json");
        let (mut state, state_was_initialized) = match File::open(&state_path) {
            Ok(file) => {
                if file.metadata()?.len() > STATE_LIMIT {
                    return Err(Error::new(
                        ErrorCode::State,
                        format!(
                            "state file {} exceeds its size limit{}",
                            state_path.display(),
                            reset_advice(&self.path)
                        ),
                    ));
                }
                let mut bytes = Vec::new();
                file.take(STATE_LIMIT).read_to_end(&mut bytes)?;
                (decode_state(&bytes, &state_path)?, true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(state) = self.recover_missing_state_snapshot(&config)? {
                    eprintln!(
                        "ix-build: state.json is missing; restoring last cached snapshot store_id={}",
                        state.store_id
                    );
                    (state, true)
                } else {
                    let evidence =
                        self.evidence_files(!fresh_initialization, fresh_initialization)?;
                    if !evidence.is_empty() {
                        return Err(self.missing_state_error(&evidence));
                    }
                    (
                        State {
                            schema_version: SCHEMA,
                            min_reader_version: READER_VERSION,
                            store_id: random_id()?,
                            config_path: self.config_path.clone(),
                            host: config.host.clone(),
                            boot_time: sysinfo::System::boot_time(),
                            boot_id: crate::process::boot_id(),
                            next_sequence: 1,
                            next_event: 1,
                            pruned_events: 0,
                            memory_history: Default::default(),
                            metrics: crate::metrics::MetricsState::default(),
                            requests: Vec::new(),
                            events: Vec::new(),
                        },
                        false,
                    )
                }
            }
            Err(error) => return Err(error.into()),
        };
        self.check_loaded(&state, &config)?;
        if state_was_initialized {
            self.ensure_initialized_marker(&state.store_id)?;
            self.clear_initialization_pending()?;
        }
        // The random store ID and host identify the queue, not the location
        // from which a lane happened to read identical host policy.
        let policy_path_changed = state.config_path != self.config_path;
        state.config_path = self.config_path.clone();
        let metrics_path = self.path.join(METRICS_FILE);
        state.metrics = load_metrics(&metrics_path);
        let metrics_before = serde_json::to_vec(&state.metrics)?;
        let metrics_identity_changed = state.metrics.bind_store(&state.store_id);
        // Admission never depends on the counter ledger: a missing, unreadable or
        // gapped ledger is rebaselined at the current event and the loss is counted.
        rebaseline(&mut state, &metrics_path)?;
        if state.rebooted(
            crate::process::boot_id().as_deref(),
            sysinfo::System::boot_time(),
        ) {
            let last_host_poll_at_ms = state
                .requests
                .iter()
                .filter(|request| request.phase == crate::model::Phase::Queued)
                .filter_map(|request| request.heartbeat_at_ms)
                .max();
            state.metrics.finish_for_reboot(
                sysinfo::System::boot_time().saturating_mul(1_000),
                last_host_poll_at_ms,
                crate::config::POLL_INTERVAL_MS,
            )?;
        }
        let (now, clock) = read_clock()?;
        let mut processes = None;
        let store_id = state.store_id.clone();
        let queued_workers: Vec<_> = state
            .requests
            .iter()
            .filter(|request| request.phase == crate::model::Phase::Queued)
            .filter_map(|request| request.worker.as_ref().map(|worker| worker.pid))
            .collect();
        state.metrics.expire_stale_block(
            &state.requests,
            now,
            clock,
            crate::config::POLL_INTERVAL_MS,
            |request| {
                let Some(worker) = request.worker.as_ref() else {
                    return false;
                };
                if self.claim(&request.id).ok().flatten().is_some_and(|claim| {
                    claim.protocol == 2
                        && claim.store_id == store_id
                        && claim.generation == request.worker_generation
                        && crate::process::same_process(claim.worker.as_ref(), Some(worker))
                }) && matches!(
                    self.try_lock_member(&format!("{}.spawn.lock", request.id.0)),
                    Ok(None)
                ) {
                    return true;
                }
                let current_processes =
                    processes.get_or_insert_with(|| Processes::read_workers(&queued_workers));
                matches!(
                    current_processes.identity(worker, &request.id),
                    IdentityState::Matching | IdentityState::Unavailable
                )
            },
        )?;
        state
            .metrics
            .reconcile_events(&state.events, state.next_event)?;
        state.validate(&config)?;
        let before = serde_json::to_vec(&state)?;
        let before_notices: std::collections::BTreeMap<_, _> = state
            .requests
            .iter()
            .map(|request| (request.id.0.clone(), request.notice(&state.store_id)))
            .collect();
        let previous_pruned = state.pruned_events;
        let (operation_now, operation_clock) = read_clock()?;
        let output = operation(&mut state, &config, operation_now, operation_clock)?;
        state
            .metrics
            .reconcile_events(&state.events, state.next_event)?;
        let (now, clock) = read_clock()?;
        if !state
            .requests
            .iter()
            .any(|request| request.phase == crate::model::Phase::Queued)
        {
            state.metrics.close_block(clock, now)?;
        }
        state.validate(&config)?;
        let bytes = serde_json::to_vec(&state)?;
        let metrics_bytes = serde_json::to_vec(&state.metrics)?;
        let state_changed =
            policy_path_changed || bytes != before || !self.path.join("state.json").try_exists()?;
        let metrics_changed = metrics_identity_changed || metrics_bytes != metrics_before;
        if !state_changed && !metrics_changed {
            if let Err(error) = self.publish_snapshot(&state) {
                eprintln!("ix-build: status snapshot unavailable: {error}");
            }
            return Ok(output);
        }
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > STATE_LIMIT {
            return Err(Error::new(
                ErrorCode::State,
                "state size limit reached; prune terminal requests",
            ));
        }
        if previous_pruned != state.pruned_events {
            if metrics_changed {
                self.write_atomic(METRICS_FILE, &metrics_bytes)?;
            }
            if state_changed {
                self.write_atomic("state.json", &bytes)?;
            }
        } else {
            if state_changed {
                self.write_atomic("state.json", &bytes)?;
            }
            if metrics_changed && let Err(error) = self.write_atomic(METRICS_FILE, &metrics_bytes) {
                eprintln!("ix-build: metrics sidecar update failed: {error}");
            }
        }
        if !state_was_initialized {
            self.ensure_initialized_marker(&state.store_id)?;
            self.clear_initialization_pending()?;
        }
        if let Err(error) = self.publish_snapshot(&state) {
            eprintln!("ix-build: status snapshot unavailable: {error}");
        }
        for request in &state.requests {
            let notice = request.notice(&state.store_id);
            if before_notices.get(&request.id.0) != Some(&notice)
                && let Err(error) =
                    serde_json::to_vec(&notice)
                        .map_err(Error::from)
                        .and_then(|bytes| {
                            self.write_atomic(&format!("{}.notice.json", request.id.0), &bytes)
                        })
            {
                eprintln!("ix-build: request notification unavailable: {error}");
            }
        }
        File::open(&self.path)?.sync_all()?;
        Ok(output)
    }

    /// Implements: FR-005-AC-4. Provenance: SWM-622.
    pub(crate) fn write_atomic(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let limit = match name {
            "state.json" => Some(STATE_LIMIT),
            _ => None,
        };
        if limit.is_some_and(|limit| u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit) {
            return Err(Error::new(
                ErrorCode::State,
                "state exceeds its size limit; prune terminal requests",
            ));
        }
        // Notifications can be repaired concurrently with a canonical commit.
        // Each publication needs its own temporary inode before atomic rename.
        let next = format!("{name}.{}.next", random_id()?);
        self.reject_link(&next)?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(self.path.join(&next))?;
        let result: std::io::Result<()> = (|| {
            file.write_all(bytes)?;
            // Reconstructible caches need atomic visibility, not disk flushes.
            let durable =
                matches!(name, "state.json" | METRICS_FILE) || name.ends_with(".launch.json");
            if durable {
                file.sync_all()?;
            }
            fs::rename(self.path.join(&next), self.path.join(name))?;
            if durable {
                File::open(&self.path)?.sync_all()?;
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(self.path.join(next));
        }
        result.map_err(Into::into)
    }

    fn reject_link(&self, name: &str) -> Result<()> {
        match fs::symlink_metadata(self.path.join(name)) {
            Ok(metadata) if !metadata.is_file() => Err(Error::new(
                ErrorCode::State,
                format!(
                    "store member {} is not a regular file{}",
                    self.path.join(name).display(),
                    reset_advice(&self.path)
                ),
            )),
            Ok(_) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

pub(crate) fn random_id() -> Result<String> {
    let mut bytes = [0_u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn validate_state_directory(path: &Path) -> Result<PathBuf> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Error::new(
                ErrorCode::State,
                format!("state directory {} does not exist", path.display()),
            )
        } else {
            error.into()
        }
    })?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(Error::new(
            ErrorCode::State,
            format!(
                "state directory {} must be a private (mode 0700) directory and not a symlink",
                path.display()
            ),
        ));
    }
    path.canonicalize().map_err(Into::into)
}

/// The counter ledger is a sidecar, never a precondition of admission: a missing
/// or unreadable file yields an empty ledger, which `rebaseline` then aligns.
fn load_metrics(path: &Path) -> crate::metrics::MetricsState {
    let read = || -> Result<Option<crate::metrics::MetricsState>> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() || metadata.len() > STATE_LIMIT {
            return Err(Error::new(ErrorCode::State, "not a regular bounded file"));
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(STATE_LIMIT)
            .read_to_end(&mut bytes)?;
        crate::record::from_slice(&bytes, path).map(Some)
    };
    match read() {
        Ok(Some(metrics)) => metrics,
        Ok(None) => Default::default(),
        Err(error) => {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "ix-build: metrics ledger {} is unreadable ({}); starting a new ledger",
                    path.display(),
                    error.message
                );
            }
            Default::default()
        }
    }
}

#[cfg(test)]
mod version_tests {
    use super::*;
    use ix_trace_rs::trace;

    fn fixture(root: &Path) -> Result<Store> {
        let policy = root.join("policy.json");
        std::fs::write(&policy, serde_json::to_vec(&Config::default())?)?;
        Store::open(&root.join("state"), &policy)
    }

    fn enqueue(store: &Store) -> Result<()> {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let owner = format!(
            "peter@draco:test{}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        crate::runtime::enqueue(
            store,
            &owner,
            "SWM-611",
            1,
            0,
            Some("block"),
            &["cargo".to_owned(), "check".to_owned()],
        )?;
        Ok(())
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn state_header_refuses_any_other_schema_and_names_the_file_and_reset() {
        let path = Path::new("/store/state.json");
        for bytes in [
            br#"{"schema_version":2,"min_reader_version":3,"requests":"future-layout"}"#.as_slice(),
            br#"{"schema_version":99,"min_reader_version":1}"#.as_slice(),
            br#"{"schema_version":3,"min_reader_version":4}"#.as_slice(),
            br#"{"schema_version":1}"#.as_slice(),
        ] {
            let error = check_state_header(bytes, path).err();
            assert_eq!(
                error.as_ref().map(|e| e.code),
                Some(ErrorCode::StoreVersion)
            );
            let message = error.map(|e| e.message).unwrap_or_default();
            assert!(message.contains("/store/state.json"), "{message}");
            assert!(message.contains("ix-build reset"), "{message}");
        }
        assert!(
            check_state_header(br#"{"schema_version":3,"min_reader_version":3}"#, path).is_ok()
        );
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn cached_snapshot_of_another_schema_is_refused_with_the_same_code() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = fixture(root.path())?;
        store.transaction(|_, _| Ok(()))?;
        let mut cache: serde_json::Value =
            serde_json::from_slice(&std::fs::read(store.path.join("snapshot.json"))?)?;
        cache["state"]["min_reader_version"] = 4.into();
        std::fs::write(
            store.path.join("snapshot.json"),
            serde_json::to_vec(&cache)?,
        )?;
        assert_eq!(
            store.snapshot().err().map(|e| e.code),
            Some(ErrorCode::StoreVersion)
        );
        Ok(())
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn unknown_field_in_state_names_the_file_and_points_to_reset() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = fixture(root.path())?;
        enqueue(&store)?;
        let path = store.path.join("state.json");
        let mut state: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        state["requests"][0]["surprise"] = true.into();
        std::fs::write(&path, serde_json::to_vec(&state)?)?;
        let error = store
            .transaction(|_, _| Ok(()))
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "unknown field accepted"))?;
        assert!(
            error.message.contains(&path.display().to_string()),
            "{}",
            error.message
        );
        assert!(error.message.contains("surprise"), "{}", error.message);
        assert!(
            error.message.contains("ix-build reset"),
            "{}",
            error.message
        );
        Ok(())
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn missing_state_recovers_the_active_request_from_its_snapshot() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = fixture(root.path())?;
        enqueue(&store)?;
        let (before, _) = store.snapshot()?;
        let store_id = before.store_id.clone();
        let request_id = before.requests[0].id.clone();

        std::fs::remove_file(store.path.join("state.json"))?;

        let (recovered, _) = store.snapshot()?;
        assert_eq!(recovered.store_id, store_id);
        assert!(recovered.requests.iter().any(|r| r.id == request_id));
        store.transaction(|_, _| Ok(()))?;
        let (restored, _) = store.snapshot()?;
        assert_eq!(restored.store_id, store_id);
        assert!(restored.requests.iter().any(|r| r.id == request_id));
        assert!(store.path.join("state.json").is_file());
        Ok(())
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn missing_state_without_a_snapshot_refuses_and_lists_the_evidence_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = fixture(root.path())?;
        enqueue(&store)?;
        for entry in std::fs::read_dir(&store.path)? {
            let entry = entry?;
            if !matches!(entry.file_name().to_str(), Some("lock" | "metrics.json")) {
                std::fs::remove_file(entry.path())?;
            }
        }
        for error in [
            store.snapshot().err(),
            store.transaction(|_, _| Ok(())).err(),
        ] {
            let error = error.ok_or_else(|| Error::new(ErrorCode::State, "seeded a queue"))?;
            assert_eq!(error.code, ErrorCode::State);
            assert!(error.message.contains("metrics.json"), "{}", error.message);
            assert!(
                error.message.contains(&store.path.display().to_string()),
                "{}",
                error.message
            );
            assert!(
                error.message.contains("ix-build reset"),
                "{}",
                error.message
            );
        }
        assert!(!store.path.join("state.json").exists());
        Ok(())
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn failed_first_transaction_does_not_mark_an_empty_store_initialized() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = fixture(root.path())?;

        assert_eq!(
            store
                .transaction(|_, _| {
                    Err::<(), _>(Error::new(ErrorCode::Request, "expected failure"))
                })
                .err()
                .map(|error| error.code),
            Some(ErrorCode::Request)
        );
        assert!(!store.path.join("initialized.json").exists());
        assert!(store.path.join("initialized.pending").is_file());
        store.transaction(|_, _| Ok(()))?;
        assert!(store.path.join("initialized.json").is_file());
        assert!(!store.path.join("initialized.pending").exists());
        Ok(())
    }

    /// Replay of the 2026-12-04 draco store: the temp cleaner removed the counter
    /// ledger and locks while events had already been pruned.
    #[test]
    #[trace("FR-005-AC-4")]
    fn pruned_events_without_a_ledger_rebaseline_and_admission_succeeds() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = fixture(root.path())?;
        for _ in 0..3 {
            enqueue(&store)?;
        }
        // Prune every event, as a long-lived store does, then lose the ledger.
        store.transaction(|state, _| {
            state.pruned_events = state.events.len() as u64;
            state.events.clear();
            Ok(())
        })?;
        for member in ["metrics.json", "snapshot.json", "lock", "admission.lock"] {
            let _ = std::fs::remove_file(store.path.join(member));
        }
        // Reading and admitting both work; neither refuses over the ledger.
        let (state, _) = store.snapshot()?;
        assert!(state.pruned_events > 0);
        enqueue(&store)?;
        let (state, config) = store.snapshot()?;
        let families = state.metrics.snapshot_with_policy(&state, &config, 0, 0)?;
        let dropped = families
            .telemetry
            .iter()
            .find(|family| family.name == "ix_build_telemetry_dropped_total")
            .map(|family| format!("{:?}", family.samples))
            .unwrap_or_default();
        assert!(dropped.contains("ledger_rebaselined"), "{dropped}");
        Ok(())
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn deleting_any_member_but_state_does_not_stop_admission() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = fixture(root.path())?;
        enqueue(&store)?;
        let members: Vec<_> = std::fs::read_dir(&store.path)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<_>>()?;
        for member in members {
            if member == "state.json" {
                continue;
            }
            let store = fixture_reopen(root.path())?;
            let path = store.path.join(&member);
            if path.is_file() {
                std::fs::remove_file(&path)?;
            }
            enqueue(&store).map_err(|error| {
                Error::new(
                    ErrorCode::State,
                    format!("admission stopped after deleting {member:?}: {error}"),
                )
            })?;
        }
        Ok(())
    }

    fn fixture_reopen(root: &Path) -> Result<Store> {
        Store::open(&root.join("state"), &root.join("policy.json"))
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn refusals_are_counted_by_stable_code_and_health_reports_the_problem() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = fixture(root.path())?;
        enqueue(&store)?;
        assert!(store.health().available);
        std::fs::write(store.path.join("state.json"), b"{\"schema_version\":2}")?;
        assert!(store.transaction(|_, _| Ok(())).is_err());
        let health = store.health();
        assert!(!health.available);
        assert!(health.problem.is_some_and(|p| p.contains("ix-build reset")));
        assert_eq!(store.refusal_counts().get("IB_STORE_VERSION"), Some(&1));
        Ok(())
    }
}
