// SPDX-License-Identifier: MIT
//! Private, bounded, atomic state protected by one operating-system lock.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ix_trace_rs::implements;

use crate::config::Config;
use crate::error::{Error, ErrorCode, Result};
use crate::model::{RequestId, RequestNotice, State, WorkerClaim};
use crate::process::{IdentityState, Processes};

mod birth_tokens;
mod coexistence;

pub(crate) const READER_VERSION: u32 = 3;

const STATE_LIMIT: u64 = 32 * 1024 * 1024;
const METRICS_FILE: &str = "metrics.json";

/// Decode compatibility before the request payload, so future fields do not
/// turn a required upgrade into a misleading payload/serde failure.
/// Provenance: SWM-427, SWM-428. Trace: FR-005-AC-4
pub(crate) fn check_state_header(bytes: &[u8], reader: u32) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Header {
        schema_version: u32,
        #[serde(default = "legacy_reader")]
        min_reader_version: u32,
    }
    fn legacy_reader() -> u32 {
        1
    }
    let header: Header = serde_json::from_slice(bytes)?;
    check_version(header.schema_version, header.min_reader_version, reader)
}

fn check_version(schema: u32, minimum: u32, reader: u32) -> Result<()> {
    if !(1..=2).contains(&schema) || minimum > reader || minimum == 0 {
        return Err(Error::new(
            ErrorCode::StoreVersion,
            format!(
                "store schema={} min_reader_version={} reader_version={reader}; upgrade ix-build before reading this store",
                schema, minimum
            ),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

impl Store {
    /// Provenance: SWM-515.
    pub(crate) fn queue_hold(&self) -> Result<Option<crate::queue::Hold>> {
        match self
            .read_member::<crate::queue::Mode>("queue-hold.json", 4096)?
            .unwrap_or_default()
        {
            crate::queue::Mode::Open => Ok(None),
            crate::queue::Mode::Held { mut hold } => {
                if hold.reason == "install_drain"
                    && crate::runtime::now_ms()? >= hold.deadline_ms
                    && !self.path.join("install-transaction.json").try_exists()?
                {
                    Ok(None)
                } else {
                    if let Some(meta) = self
                        .read_member::<crate::queue::HoldMetadata>("queue-hold.meta.json", 4096)?
                        && meta.id == hold.id
                    {
                        hold.holder = meta.holder;
                    }
                    Ok(Some(hold))
                }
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

    /// Shared grant guard, excluded by install-tools' exclusive drain hold.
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
    pub(crate) fn read_member<T: serde::de::DeserializeOwned>(
        &self,
        name: &str,
        limit: u64,
    ) -> Result<Option<T>> {
        if name.contains('/') {
            return Err(Error::new(ErrorCode::State, "invalid store member"));
        }
        self.reject_link(name)?;
        match File::open(self.path.join(name)) {
            Ok(file) => {
                if file.metadata()?.len() > limit {
                    return Err(Error::new(
                        ErrorCode::State,
                        "store member exceeds size limit",
                    ));
                }
                let mut bytes = Vec::new();
                file.take(limit).read_to_end(&mut bytes)?;
                if name == "state.json" {
                    check_state_header(&bytes, READER_VERSION)?;
                }
                Ok(Some(crate::record::from_slice(&bytes)?))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    #[implements("FR-005-AC-4")]
    pub(crate) fn snapshot(&self) -> Result<(State, Config)> {
        let config = Config::read(&self.config_path)?;
        let coexisting = self.coexisting()?;
        if !coexisting
            && let Ok(Some(snapshot)) =
                self.read_member::<Snapshot>("snapshot.json", STATE_LIMIT * 2 + 4096)
            && FileStamp::read(&self.path.join("state.json")).ok().as_ref()
                == Some(&snapshot.source_state)
            && FileStamp::read(&self.path.join(self.metrics_file()?)).ok()
                == snapshot.source_metrics
        {
            let mut state = snapshot.state;
            state.metrics = snapshot.metrics;
            check_version(state.schema_version, state.min_reader_version, 3)?;
            if state.host != config.host {
                return Err(Error::new(
                    ErrorCode::State,
                    "unsupported schema or different host/configuration",
                ));
            }
            state.validate(&config)?;
            return Ok((state, config));
        }
        self.reject_link("state.json")?;
        if !self.path.join("state.json").try_exists()? {
            let recovered = self.recover_missing_state_snapshot(&config)?;
            if !self.path.join("state.json").try_exists()? {
                if let Some(state) = recovered {
                    eprintln!(
                        "ix-build: state.json is missing; reading last cached snapshot store_id={}",
                        state.store_id
                    );
                    return Ok((state, config));
                }
            }
            if self.has_persisted_state_evidence(true, false)? {
                return Err(self.missing_state_error());
            }
        }
        // Legacy writers can still finish running commands during a handoff.
        // Read metrics first, then the atomic state file, and reconcile only
        // when all intervening events remain available (including pruning).
        for _ in 0..3 {
            let mut metrics = load_metrics(&self.path.join(self.metrics_file()?))?;
            let history = metrics.has_history();
            let mut state = match self.read_member::<State>("state.json", STATE_LIMIT)? {
                Some(state) => state,
                None => State {
                    schema_version: 1,
                    min_reader_version: 1,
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
            check_version(state.schema_version, state.min_reader_version, 3)?;
            if state.host != config.host {
                return Err(Error::new(
                    ErrorCode::State,
                    "unsupported schema or different host/configuration",
                ));
            }
            if !history && state.pruned_events > 0 {
                return Err(Error::new(
                    ErrorCode::State,
                    "metrics ledger missing after pruning; restore metrics.json from backup",
                ));
            }
            metrics.bind_store(&state.store_id);
            if !coexisting && !metrics.can_reconcile(&state) {
                continue;
            }
            if coexisting {
                let extra = coexistence::Extensions::load(self, &state)?;
                extra.apply(&mut state);
                metrics.allow_legacy_gaps(&state)?;
            }
            metrics.reconcile_events(&state.events, state.next_event)?;
            state.metrics = metrics;
            state.validate(&config)?;
            return Ok((state, config));
        }
        Err(Error::new(
            ErrorCode::State,
            "state/metrics snapshot changed during recovery",
        ))
    }

    #[implements("FR-005-AC-4")]
    fn recover_missing_state_snapshot(&self, config: &Config) -> Result<Option<State>> {
        if self.coexisting()? {
            return Ok(None);
        }
        let Some(snapshot) =
            self.read_member::<Snapshot>("snapshot.json", STATE_LIMIT * 2 + 4096)?
        else {
            return Ok(None);
        };
        let metrics_path = self.path.join(self.metrics_file()?);
        let metrics_stamp = match FileStamp::read(&metrics_path) {
            Ok(stamp) => Some(stamp),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if metrics_stamp != snapshot.source_metrics {
            return Err(Error::new(
                ErrorCode::State,
                "state file is missing and the cached snapshot no longer matches the metrics ledger",
            ));
        }
        let mut state = snapshot.state;
        state.metrics = snapshot.metrics;
        check_version(
            state.schema_version,
            state.min_reader_version,
            READER_VERSION,
        )?;
        if state.host != config.host {
            return Err(Error::new(
                ErrorCode::State,
                "cached state snapshot belongs to a different host/configuration",
            ));
        }
        state.validate(config)?;
        Ok(Some(state))
    }

    #[implements("FR-005-AC-4")]
    fn has_persisted_state_evidence(
        &self,
        include_lock: bool,
        ignore_pending: bool,
    ) -> Result<bool> {
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_str(), Some("policy.json" | "host-namespace.json"))
                || (!include_lock && name == "lock")
                || (ignore_pending && name == "initialized.pending")
            {
                continue;
            }
            return Ok(true);
        }
        Ok(false)
    }

    #[implements("FR-005-AC-4")]
    fn ensure_initialized_marker(&self, store_id: &str) -> Result<()> {
        if let Some(existing) = self.read_member::<String>("initialized.json", 4096)? {
            if existing != store_id {
                return Err(Error::new(
                    ErrorCode::State,
                    "store initialization marker belongs to a different queue",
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

    #[implements("FR-005-AC-4")]
    fn missing_state_error(&self) -> Error {
        Error::new(
            ErrorCode::State,
            format!(
                "state file {} is missing while durable store evidence remains; refusing to create a fresh queue",
                self.path.join("state.json").display()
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
        if self.coexisting()? {
            return Ok(());
        }
        let mut snapshot_state = serde_json::to_value(state)?;
        if let Some(previous) = self.read_member::<serde_json::Value>("state.json", STATE_LIMIT)? {
            birth_tokens::preserve(&previous, &mut snapshot_state)?;
        }
        let snapshot = Snapshot {
            state: &snapshot_state,
            metrics: &state.metrics,
            source_state: FileStamp::read(&self.path.join("state.json"))?,
            source_metrics: FileStamp::read(&self.path.join(self.metrics_file()?)).ok(),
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
                    "invalid store initialization marker",
                ));
            }
        };
        if !self.path.join("state.json").try_exists()? && !fresh_initialization {
            if !self.has_persisted_state_evidence(true, false)? {
                self.write_atomic("initialized.pending", &serde_json::to_vec("fresh")?)?;
                fresh_initialization = true;
            }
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
        let (mut state, state_was_initialized) = match File::open(self.path.join("state.json")) {
            Ok(file) => {
                if file.metadata()?.len() > STATE_LIMIT {
                    return Err(Error::new(ErrorCode::State, "state exceeds size limit"));
                }
                let mut bytes = Vec::new();
                file.take(STATE_LIMIT).read_to_end(&mut bytes)?;
                check_state_header(&bytes, READER_VERSION)?;
                (crate::record::from_slice(&bytes)?, true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(state) = self.recover_missing_state_snapshot(&config)? {
                    eprintln!(
                        "ix-build: state.json is missing; restoring last cached snapshot store_id={}",
                        state.store_id
                    );
                    (state, true)
                } else if self
                    .has_persisted_state_evidence(!fresh_initialization, fresh_initialization)?
                {
                    return Err(self.missing_state_error());
                } else {
                    (
                        State {
                            schema_version: 2,
                            min_reader_version: 2,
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
        check_version(state.schema_version, state.min_reader_version, 3)?;
        if state.host != config.host {
            return Err(Error::new(
                ErrorCode::State,
                "unsupported schema or different host/configuration",
            ));
        }
        if state_was_initialized {
            self.ensure_initialized_marker(&state.store_id)?;
            self.clear_initialization_pending()?;
        }
        state.schema_version = 2;
        state.min_reader_version = 3;
        let coexisting = self.coexisting()?;
        let mut extensions = coexisting
            .then(|| coexistence::Extensions::load(self, &state))
            .transpose()?;
        if let Some(extra) = &mut extensions {
            extra.apply(&mut state);
            extra.retain(&state);
            extra.capture(&state);
        }
        // The random store ID and host identify the queue, not the location
        // from which a lane happened to read identical host policy.
        let policy_path_changed = state.config_path != self.config_path;
        state.config_path = self.config_path.clone();
        let metrics_path = self.path.join(self.metrics_file()?);
        state.metrics = load_metrics(&metrics_path)?;
        let metrics_before = serde_json::to_vec(&state.metrics)?;
        let metrics_identity_changed = state.metrics.bind_store(&state.store_id);
        if coexisting {
            let mut metrics = std::mem::take(&mut state.metrics);
            metrics.allow_legacy_gaps(&state)?;
            state.metrics = metrics;
        }
        if !coexisting && !state.metrics.can_reconcile(&state) {
            return Err(Error::new(
                ErrorCode::State,
                "metrics ledger has a gap; restore metrics.json from backup",
            ));
        }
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
        // Existing terminal records also expose the new diagnostic contract.
        // Unknown historical measurements stay explicitly unavailable.
        let mut terminal_diagnostics = std::collections::BTreeMap::new();
        for request in state
            .requests
            .iter_mut()
            .filter(|request| request.phase.terminal())
        {
            if request.trace.diagnostic.code.is_none()
                && request.phase != crate::model::Phase::Succeeded
            {
                request.trace.diagnostic = crate::diagnostics::for_request(
                    request,
                    &config,
                    request.ended_clock_ms.unwrap_or(clock),
                );
            }
            terminal_diagnostics.insert(request.id.0.clone(), request.trace.diagnostic.clone());
        }
        for event in state
            .events
            .iter_mut()
            .filter(|event| event.state.terminal())
        {
            if event.trace.diagnostic.code.is_none()
                && let Some(diagnostic) = terminal_diagnostics.get(&event.request_id.0)
            {
                event.trace.diagnostic = diagnostic.clone();
            }
        }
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
                    matches!(claim.protocol, 1 | 2)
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
        let before = if coexisting {
            ix_build::wire::persistence::to_vec(&state)?
        } else {
            serde_json::to_vec(&state)?
        };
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
        let bytes = if coexisting {
            ix_build::wire::persistence::to_vec(&state)?
        } else {
            serde_json::to_vec(&state)?
        };
        if let Some(extra) = &mut extensions {
            extra.capture(&state);
            extra.save(self)?;
        }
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
                self.write_atomic(self.metrics_file()?, &metrics_bytes)?;
            }
            if state_changed {
                self.write_atomic("state.json", &bytes)?;
            }
        } else {
            if state_changed {
                self.write_atomic("state.json", &bytes)?;
            }
            if metrics_changed
                && let Err(error) = self.write_atomic(self.metrics_file()?, &metrics_bytes)
            {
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
        let preserved;
        let bytes = if matches!(name, "state.json" | "state-v2.json")
            && let Some(previous) = self.read_member::<serde_json::Value>(name, STATE_LIMIT * 2)?
        {
            let mut current: serde_json::Value = serde_json::from_slice(bytes)?;
            birth_tokens::preserve(&previous, &mut current)?;
            preserved = serde_json::to_vec(&current)?;
            preserved.as_slice()
        } else {
            bytes
        };
        let limit = match name {
            "state.json" => Some(STATE_LIMIT),
            "state-v2.json" => Some(STATE_LIMIT * 2),
            _ => None,
        };
        if limit.is_some_and(|limit| u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit) {
            return Err(Error::new(
                ErrorCode::State,
                "preserved state exceeds size limit",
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
            let durable = matches!(
                name,
                "state.json"
                    | METRICS_FILE
                    | "state-v2.json"
                    | "metrics-v2.json"
                    | "coexistence.json"
            ) || name.ends_with(".launch.json");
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
                "state member is not a regular file",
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
            Error::new(ErrorCode::State, "state directory does not exist")
        } else {
            error.into()
        }
    })?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(Error::new(
            ErrorCode::State,
            "state directory must be private and not a symlink",
        ));
    }
    path.canonicalize().map_err(Into::into)
}

fn load_metrics(path: &Path) -> Result<crate::metrics::MetricsState> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || metadata.len() > STATE_LIMIT {
        return Err(Error::new(
            ErrorCode::State,
            "invalid metrics ledger file; restore metrics.json from backup",
        ));
    }
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take(STATE_LIMIT).read_to_end(&mut bytes)?;
    crate::record::from_slice(&bytes).map_err(Into::into)
}

#[cfg(test)]
mod version_tests {
    use super::*;
    use ix_trace_rs::trace;

    #[test]
    fn state_reader_refuses_future_schema_before_decoding_request_payload() -> Result<()> {
        for bytes in [
            br#"{"schema_version":2,"min_reader_version":3,"requests":"future-layout"}"#.as_slice(),
            br#"{"schema_version":99,"min_reader_version":1}"#.as_slice(),
        ] {
            assert_eq!(
                check_state_header(bytes, 2).err().map(|e| e.code),
                Some(ErrorCode::StoreVersion)
            );
        }
        assert_eq!(
            check_state_header(br#"{"schema_version":2,"min_reader_version":2}"#, 1)
                .err()
                .map(|e| e.code),
            Some(ErrorCode::StoreVersion)
        );
        check_state_header(br#"{"schema_version":1}"#, 2)?;
        Ok(())
    }

    #[test]
    fn state_cached_snapshot_refuses_a_newer_minimum_reader_with_the_same_code() -> Result<()> {
        let root = tempfile::tempdir()?;
        let policy = root.path().join("policy.json");
        std::fs::write(&policy, serde_json::to_vec(&Config::default())?)?;
        let store = Store::open(&root.path().join("state"), &policy)?;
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
    fn missing_state_recovers_the_active_request_from_its_snapshot() -> Result<()> {
        let root = tempfile::tempdir()?;
        let policy = root.path().join("policy.json");
        std::fs::write(&policy, serde_json::to_vec(&Config::default())?)?;
        let store = Store::open(&root.path().join("state"), &policy)?;
        let request_id = crate::runtime::enqueue(
            &store,
            "peter@draco:test",
            "SWM-611",
            1,
            0,
            Some("block"),
            &["cargo".to_owned(), "check".to_owned()],
        )?;
        let (before, _) = store.snapshot()?;
        let store_id = before.store_id.clone();
        assert!(
            before
                .requests
                .iter()
                .any(|request| request.id == request_id)
        );

        std::fs::remove_file(store.path.join("state.json"))?;

        let (recovered, _) = store.snapshot()?;
        assert_eq!(recovered.store_id, store_id);
        assert!(
            recovered
                .requests
                .iter()
                .any(|request| request.id == request_id)
        );
        store.transaction(|_, _| Ok(()))?;
        let (restored, _) = store.snapshot()?;
        assert_eq!(restored.store_id, store_id);
        assert!(
            restored
                .requests
                .iter()
                .any(|request| request.id == request_id)
        );
        assert!(store.path.join("state.json").is_file());
        Ok(())
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn missing_state_without_a_snapshot_refuses_to_seed_an_empty_queue() -> Result<()> {
        let root = tempfile::tempdir()?;
        let policy = root.path().join("policy.json");
        std::fs::write(&policy, serde_json::to_vec(&Config::default())?)?;
        let store = Store::open(&root.path().join("state"), &policy)?;
        crate::runtime::enqueue(
            &store,
            "peter@draco:test",
            "SWM-611",
            1,
            0,
            Some("block"),
            &["cargo".to_owned(), "check".to_owned()],
        )?;
        for entry in std::fs::read_dir(&store.path)? {
            let entry = entry?;
            if entry.file_name() != "lock" {
                std::fs::remove_file(entry.path())?;
            }
        }

        assert_eq!(
            store.snapshot().err().map(|error| error.code),
            Some(ErrorCode::State)
        );
        assert_eq!(
            store
                .transaction(|_, _| Ok(()))
                .err()
                .map(|error| error.code),
            Some(ErrorCode::State)
        );
        assert!(!store.path.join("state.json").exists());
        Ok(())
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn failed_first_transaction_does_not_mark_an_empty_store_initialized() -> Result<()> {
        let root = tempfile::tempdir()?;
        let policy = root.path().join("policy.json");
        std::fs::write(&policy, serde_json::to_vec(&Config::default())?)?;
        let store = Store::open(&root.path().join("state"), &policy)?;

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
}
