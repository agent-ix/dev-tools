// SPDX-License-Identifier: MIT
//! Validated host policy and observed resources.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ix_trace_rs::implements;
use serde::{Deserialize, Serialize};
use sysinfo::{Disks, MemoryRefreshKind, System};

use crate::error::{Error, ErrorCode, Result};

/// Class vocabulary shared by policy and persisted requests.
pub(crate) const SUPPORTED_CLASSES: [&str; 6] = [
    "must-fix",
    "point",
    "block",
    "periodic",
    "arch-test",
    "kani",
];

pub(crate) const MAX_REQUESTS: usize = 100_000;
pub(crate) const SAMPLE_MAX_AGE_MS: u64 = 5_000;
pub(crate) const HEARTBEAT_MAX_AGE_MS: u64 = 10_000;
pub(crate) const POLL_INTERVAL_MS: u64 = 250;

/// Policy for admitting build leases against host memory.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemoryAdmissionMode {
    /// Compare live available memory with per-unit leases and reserve.
    LiveAvailable,
    /// Charge each active lease's fixed memory cap against a configured budget.
    #[default]
    LeaseAccounted,
}

impl MemoryAdmissionMode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::LiveAvailable => "live_available",
            Self::LeaseAccounted => "lease_accounted",
        }
    }
}

/// Action to take when a Linux user systemd scope cannot be started.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OnMissingCgroup {
    /// Fail the lease without starting its command.
    Refuse,
    /// Enforce the configured cap with the process-group RSS watchdog.
    #[default]
    RssWatchdog,
}

/// Per-host cache permission; shared modes always retain local fallback.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
    /// Local cache enabled; remote access disabled until policy enables it.
    #[default]
    Local,
    /// Permit the configured shared remote, retaining local fallback.
    Shared,
}

/// Role used to join cache-server disk/network panels to host telemetry.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CacheRole {
    /// Build host consuming a cache.
    #[default]
    Client,
    /// Host serving the cache; does not imply an exposed client-count metric.
    Server,
}

/// Whether an admitted build may publish artifacts to the configured remote.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CachePublish {
    /// Shared caches are read-only unless publication is explicitly enabled.
    #[default]
    Never,
    /// Push successful, unchanged builds of the configured main revision.
    AutoMain,
}

fn publish_never(value: &CachePublish) -> bool {
    *value == CachePublish::Never
}
fn main_ref_default(value: &str) -> bool {
    value == "refs/remotes/origin/main"
}
fn push_timeout_default(value: &u64) -> bool {
    *value == 60
}

/// Cache policy shared by request environments and telemetry.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct CachePolicy {
    /// Total cache observation budget; 5 seconds on Linux, 15 elsewhere.
    pub observation_timeout_ms: u64,
    /// Enable the per-request kache wrapper when its binary passes a bounded health check.
    pub enabled: bool,
    /// Optional executable path, resolved relative to the host policy file.
    pub executable: Option<PathBuf>,
    /// Local is the default; shared access requires an explicit policy change.
    #[serde(deserialize_with = "deserialize_cache_mode")]
    pub mode: CacheMode,
    /// Server or client role; never inferred from a host name.
    #[serde(deserialize_with = "deserialize_cache_role")]
    pub cache_role: CacheRole,
    /// Optional recent read-only full stats snapshot, instead of an extra CLI call.
    pub remote_report_file: Option<PathBuf>,
    /// Optional recent doctor JSON snapshot used for remote reachability evidence.
    pub remote_status_file: Option<PathBuf>,
    /// Automatic publication policy; defaults to never.
    #[serde(skip_serializing_if = "publish_never")]
    pub publish: CachePublish,
    /// Explicit kache configuration used by automatic publishers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish_config: Option<PathBuf>,
    /// Local tracking reference checked without fetching during admission.
    #[serde(skip_serializing_if = "main_ref_default")]
    pub main_ref: String,
    /// Allowed publisher hosts; an empty list permits any opted-in host.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub publisher_hosts: Vec<String>,
    /// Maximum time for the optional post-build push.
    #[serde(skip_serializing_if = "push_timeout_default")]
    pub push_timeout_secs: u64,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            observation_timeout_ms: if cfg!(target_os = "linux") {
                5_000
            } else {
                15_000
            },
            enabled: true,
            executable: None,
            mode: CacheMode::Local,
            cache_role: CacheRole::Client,
            remote_report_file: None,
            remote_status_file: None,
            publish: CachePublish::Never,
            publish_config: None,
            main_ref: "refs/remotes/origin/main".into(),
            publisher_hosts: Vec::new(),
            push_timeout_secs: 60,
        }
    }
}

impl CachePolicy {
    pub(crate) fn resolve_paths(&mut self, directory: &Path) -> Result<()> {
        if !(1..=60_000).contains(&self.observation_timeout_ms) {
            return Err(Error::new(
                ErrorCode::Configuration,
                "cache.observation_timeout_ms must be in 1..=60000",
            ));
        }
        let directory = if directory.is_absolute() {
            directory.to_owned()
        } else {
            std::env::current_dir()?.join(directory)
        };
        for path in [
            &mut self.executable,
            &mut self.remote_report_file,
            &mut self.remote_status_file,
            &mut self.publish_config,
        ]
        .into_iter()
        .flatten()
        {
            if path.is_relative() {
                *path = directory.join(&*path);
            }
        }
        Ok(())
    }
    pub(crate) fn executable_or(
        &self,
        fallback: impl FnOnce() -> Option<PathBuf>,
    ) -> Option<PathBuf> {
        self.executable.clone().or_else(fallback)
    }
    pub(crate) fn shared_enabled(&self) -> bool {
        self.mode != CacheMode::Local
    }
    pub(crate) fn mode_label(&self) -> &'static str {
        match self.mode {
            CacheMode::Local => "local",
            CacheMode::Shared => "shared",
        }
    }
    pub(crate) fn role_label(&self) -> &'static str {
        match self.cache_role {
            CacheRole::Client => "client",
            CacheRole::Server => "server",
        }
    }
    pub(crate) fn apply(&self, command: &mut std::process::Command) {
        let explicit = command
            .get_envs()
            .find(|(key, _)| *key == "KACHE_LOCAL_ONLY");
        let caller = match explicit {
            Some((_, value)) => value.map(std::ffi::OsStr::to_owned),
            None => std::env::var_os("KACHE_LOCAL_ONLY"),
        };
        let caller_local = caller
            .as_deref()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
        if self.shared_enabled() && !caller_local {
            command.env("KACHE_LOCAL_ONLY", "false");
        } else if !caller_local {
            command.env("KACHE_LOCAL_ONLY", "true");
        }
        // Compiler daemons remain read-only; eligible requests push explicitly.
        command.env("KACHE_REMOTE_READONLY", "1");
    }
    pub(crate) fn append_info(&self, text: &mut String, host: &str) {
        text.push_str(&format!("# HELP ix_build_cache_policy_info Host cache permissions and role.\n# TYPE ix_build_cache_policy_info gauge\nix_build_cache_policy_info{{host=\"{}\",cache_role=\"{}\",cache_mode=\"{}\"}} 1\n", crate::metrics::escape_label(host), self.role_label(), self.mode_label()));
    }
}

fn deserialize_cache_mode<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<CacheMode, D::Error> {
    CacheMode::deserialize(deserializer)
        .map_err(|error| serde::de::Error::custom(format!("cache.mode (local or shared): {error}")))
}
fn deserialize_cache_role<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<CacheRole, D::Error> {
    CacheRole::deserialize(deserializer).map_err(|error| {
        serde::de::Error::custom(format!("cache.cache_role (client or server): {error}"))
    })
}

/// Admission policy. Every capacity and limit is explicitly configured.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// Stable host label attached to telemetry.
    pub host: String,
    /// Cache mode, role, and optional read-only observation files.
    pub cache: CachePolicy,
    /// Currently enabled resource units; may shrink without killing work.
    pub capacity_units: u32,
    /// Maximum feasible request size, independent of temporary shrink.
    pub maximum_units: u32,
    /// Maximum queued requests per owner; absent uses ceil(maximum_units / 4).
    pub max_queued_per_owner: Option<u32>,
    /// Concurrent units per owner while another owner waits; absent derives a fair share.
    pub owner_running_share: Option<u32>,
    /// Explicit temporary directory override; default uses a short directory on the build disk.
    pub tmpdir: Option<PathBuf>,
    /// Maximum request hard cap; absent uses half the effective build budget.
    pub max_request_memory: Option<u64>,
    /// Expected peak as a percentage of each hard cap, from 1 through 100.
    pub memory_expected_peak_percent: u32,
    /// Maximum summed hard caps as a percentage of the build budget (100..=200).
    pub memory_cap_overcommit_percent: u32,
    /// Locally measured RAM, never an operator or persisted setting.
    #[serde(skip)]
    pub(crate) total_memory_bytes: u64,
    /// Maximum Linux memory PSI full avg60 percent for new leases.
    pub memory_pressure_full_avg60_max: f64,
    /// Maximum Linux memory PSI some avg10 percent for new leases.
    pub memory_pressure_some_avg10_max: f64,
    /// Swap occupancy threshold; blocks only together with RAM below the floor.
    pub swap_used_fraction_max: f64,
    /// Maximum combined swap-in/out pages per second over a completed window.
    pub swap_io_rate_max: f64,
    /// Duration of each swap activity measurement window, in milliseconds.
    pub swap_io_window_ms: u64,
    /// Minimum live available RAM required in either admission mode.
    pub memory_available_floor_bytes: u64,
    /// Recent completed requests per class used for nearest-rank p95 RSS.
    pub memory_rss_window_requests: usize,
    /// Percent added to measured peaks when sizing a request from history.
    pub memory_history_headroom_percent: u32,
    /// Percent added to measured peaks when reserving memory for admission.
    pub memory_history_reserve_headroom_percent: u32,
    /// Nearest-rank percentile of measured peaks reserved for admission, before headroom.
    pub memory_history_reserve_percentile: u32,
    /// Measured runs a kind needs before history sizes it; more than the window turns sizing off.
    pub memory_history_min_runs: usize,
    /// Largest retained peak, as a multiple of the percentile peak, that the percentile may stand for.
    pub memory_history_spread_limit: u32,
    /// Days a peak larger than every later one is retained after the window has passed it.
    pub memory_history_peak_days: u32,
    /// Smallest hard cap and reservation computed from history.
    pub memory_history_min_bytes: u64,
    /// Kinds, counted once per job count, whose history is retained.
    pub memory_history_kinds: usize,
    /// Percent added to a killed run's cap for the next run of its kind.
    pub memory_kill_raise_percent: u32,
    /// Ticket team key or repository whose requests rank first within their class.
    pub first_project: Option<String>,
    /// Memory budget charged for each resource unit.
    pub memory_per_unit_bytes: u64,
    /// Free memory kept outside build leases.
    pub memory_reserve_bytes: u64,
    /// Filesystem space kept outside build leases.
    pub disk_reserve_bytes: u64,
    /// Directory whose filesystem is measured.
    pub disk_path: PathBuf,
    /// Maximum observed one-minute host load for new admission.
    pub maximum_load: f64,
    /// Aging step; a request reserves its turn after (maximum priority + 1) steps.
    pub aging_ms: u64,
    /// Wait before the oldest eligible request reserves capacity across all classes.
    pub max_wait_ms: u64,
    /// Maximum wall duration of any running command.
    /// Maximum interval without new captured command output before cancellation.
    pub hold_ms: u64,
    /// Maximum time policy writers retry a contended lock.
    pub policy_writer_wait_ms: u64,
    /// Grace after SIGTERM before SIGKILL.
    pub termination_grace_ms: u64,
    /// Consecutive wholly unavailable command-tree samples before supervision is lost.
    pub memory_sample_failure_limit: u32,
    /// Optional host-agent JSON measurement; absent uses local live telemetry.
    pub sample_file: Option<PathBuf>,
    /// Maximum cargo jobs for an otherwise idle host, divided by active leased units.
    #[serde(default)]
    pub cargo_build_jobs: Option<u32>,
    /// Rust test thread count set for each leased command.
    #[serde(default)]
    pub rust_test_threads: Option<u32>,
    /// Incremental compilation setting inherited by each leased command when configured.
    #[serde(default)]
    pub cargo_incremental: Option<bool>,
    /// Root under which owner-specific Cargo target directories are created.
    #[serde(default)]
    pub target_root: Option<PathBuf>,
    /// Delete a target directory when its measured size exceeds this limit.
    #[serde(default)]
    pub max_bytes: Option<u64>,
    /// Named priority classes and their numeric scheduler priorities.
    pub priority_classes: BTreeMap<String, u32>,
    /// Real Cargo executable used by the optional PATH shim.
    #[serde(default)]
    pub real_cargo: Option<PathBuf>,
    /// Optional shell command run after submitted requests reach a terminal state.
    #[serde(default)]
    pub completion_notification_command: Option<String>,
    /// Selects live available-memory admission or fixed lease accounting.
    #[serde(default)]
    pub memory_admission: MemoryAdmissionMode,
    /// Total build memory budget for `lease_accounted` admission.
    pub memory_budget_bytes: Option<u64>,
    /// Admission reservation per Cargo job or resource unit.
    pub memory_reserve_per_job_bytes: u64,
    /// Enforced hard memory limit per Cargo job or resource unit.
    pub memory_limit_per_job_bytes: u64,
    /// Per-class per-job hard memory limits.
    #[serde(default)]
    pub memory_per_job_by_class: BTreeMap<String, u64>,
    /// Optional admission reservation overrides, independent of hard limits.
    #[serde(default)]
    pub memory_reserve_per_job_by_class: BTreeMap<String, u64>,
    /// Maximum lease size accepted for each class.
    #[serde(default)]
    pub memory_cap_by_class: BTreeMap<String, u64>,
    /// Action when a Linux systemd scope is unavailable.
    #[serde(default)]
    pub on_missing_cgroup: OnMissingCgroup,
}

impl Default for Config {
    /// Trace: FR-005-AC-4, FR-011-AC-7. Provenance: SWM-444.
    fn default() -> Self {
        let system = memory_system();
        let total_memory = system.total_memory();
        let memory_reserve_bytes = total_memory / 4;
        let memory_budget_bytes = memory_budget_after_reserve(total_memory, memory_reserve_bytes);
        let priority_classes = BTreeMap::from([
            ("must-fix".to_owned(), 3),
            ("point".to_owned(), 2),
            ("block".to_owned(), 1),
            ("periodic".to_owned(), 0),
            ("arch-test".to_owned(), 2),
            ("kani".to_owned(), 0),
        ]);
        Self {
            host: "localhost".to_owned(),
            cache: CachePolicy::default(),
            capacity_units: 1,
            maximum_units: 1,
            max_queued_per_owner: None,
            owner_running_share: None,
            tmpdir: None,
            max_request_memory: None,
            memory_expected_peak_percent: 50,
            memory_cap_overcommit_percent: 100,
            total_memory_bytes: total_memory,
            memory_pressure_full_avg60_max: 20.0,
            memory_pressure_some_avg10_max: 20.0,
            swap_used_fraction_max: 0.5,
            swap_io_rate_max: 1024.0,
            swap_io_window_ms: 10_000,
            memory_available_floor_bytes: 8_000_000_000,
            memory_rss_window_requests: 20,
            memory_history_headroom_percent: 50,
            memory_history_reserve_headroom_percent: 50,
            memory_history_reserve_percentile: 50,
            memory_history_min_runs: 3,
            memory_history_spread_limit: 3,
            memory_history_peak_days: 7,
            memory_history_min_bytes: 2_000_000_000,
            memory_history_kinds: 256,
            memory_kill_raise_percent: 100,
            first_project: None,
            memory_per_unit_bytes: 0,
            memory_reserve_bytes,
            disk_reserve_bytes: 0,
            disk_path: PathBuf::from("."),
            maximum_load: 8.0,
            aging_ms: 60_000,
            max_wait_ms: 1_200_000,
            hold_ms: 5_400_000,
            policy_writer_wait_ms: 10_000,
            termination_grace_ms: 10_000,
            memory_sample_failure_limit: 8,
            sample_file: None,
            cargo_build_jobs: None,
            rust_test_threads: None,
            cargo_incremental: None,
            target_root: None,
            max_bytes: None,
            priority_classes,
            real_cargo: None,
            completion_notification_command: None,
            memory_admission: MemoryAdmissionMode::LeaseAccounted,
            memory_budget_bytes,
            memory_reserve_per_job_bytes: 3_000_000_000,
            memory_limit_per_job_bytes: 8_000_000_000,
            memory_per_job_by_class: BTreeMap::new(),
            memory_reserve_per_job_by_class: BTreeMap::from([
                ("block".to_owned(), 1_250_000_000),
                ("must-fix".to_owned(), 1_250_000_000),
                ("point".to_owned(), 750_000_000),
            ]),
            memory_cap_by_class: BTreeMap::new(),
            on_missing_cgroup: OnMissingCgroup::RssWatchdog,
        }
    }
}

fn memory_budget_after_reserve(total_memory: u64, memory_reserve: u64) -> Option<u64> {
    total_memory
        .checked_sub(memory_reserve)
        .filter(|budget| *budget > 0)
}

impl Config {
    pub(crate) fn owner_queue_cap(&self) -> u32 {
        self.max_queued_per_owner
            .unwrap_or(self.maximum_units.div_ceil(4).max(1))
    }

    /// An allocation must also fit the live gates on an otherwise idle host.
    /// Implements: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-572.
    pub(crate) fn request_memory_cap(&self) -> Option<u64> {
        let configured = self
            .max_request_memory
            .or_else(|| self.build_memory_limit().map(|budget| budget / 2))?;
        if self.memory_admission != MemoryAdmissionMode::LiveAvailable {
            return Some(configured);
        }
        let reserve = self
            .memory_reserve_bytes
            .max(self.memory_available_floor_bytes);
        let idle_peak_cap = u128::from(self.total_memory_bytes.saturating_sub(reserve)) * 100
            / u128::from(self.memory_expected_peak_percent.max(1));
        Some(
            configured
                .min(self.memory_cap_sum_limit())
                .min(u64::try_from(idle_peak_cap).unwrap_or(u64::MAX)),
        )
    }

    /// Keep the host reserve even when a configured budget exceeds physical RAM.
    /// Implements: FR-005-AC-4. Provenance: SWM-559.
    pub(crate) fn build_memory_limit(&self) -> Option<u64> {
        let physical = self
            .total_memory_bytes
            .saturating_sub(self.memory_reserve_bytes);
        Some(self.memory_budget_bytes.unwrap_or(physical).min(physical))
    }

    pub(crate) fn expected_memory_peak(&self, cap: u64) -> u64 {
        let bytes = (u128::from(cap) * u128::from(self.memory_expected_peak_percent)).div_ceil(100);
        u64::try_from(bytes).unwrap_or(u64::MAX)
    }

    pub(crate) fn memory_cap_sum_limit(&self) -> u64 {
        let bytes = u128::from(self.build_memory_limit().unwrap_or(0))
            * u128::from(self.memory_cap_overcommit_percent)
            / 100;
        u64::try_from(bytes).unwrap_or(u64::MAX)
    }
    #[allow(clippy::field_reassign_with_default)]
    /// Trace: FR-011-AC-7. Provenance: SWM-444.
    pub(crate) fn measured_default() -> Result<Self> {
        let mut config = Self::default();
        config.host = System::host_name().unwrap_or_else(|| "localhost".to_owned());
        let cores = std::thread::available_parallelism()
            .map_err(|error| Error::new(ErrorCode::Configuration, error.to_string()))?;
        let cores = u32::try_from(cores.get()).map_err(|_| {
            Error::new(
                ErrorCode::Configuration,
                "host core count exceeds policy range",
            )
        })?;
        config.apply_hardware(cores, memory_system().total_memory())?;

        let disks = Disks::new_with_refreshed_list();
        let home = crate::writable::home();
        let disk_path = crate::build_disk::default_root(home.as_deref(), &disks)?;
        let disk = disks
            .list()
            .iter()
            .filter(|disk| disk_path.starts_with(disk.mount_point()))
            .max_by_key(|disk| disk.mount_point().components().count())
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::Configuration,
                    "cannot measure disk free space for `disk_reserve_bytes`",
                )
            })?;
        config.disk_path = disk_path;
        config.target_root = Some(config.disk_path.join("targets"));
        config.disk_reserve_bytes = disk.available_space() / 10;
        config.validate()?;
        Ok(config)
    }

    /// Apply generic hardware defaults before any operator overrides.
    /// Trace: FR-005-AC-4, FR-011-AC-7.
    pub(crate) fn apply_hardware(&mut self, cores: u32, total_memory: u64) -> Result<()> {
        self.total_memory_bytes = total_memory;
        let cores = cores.max(1);
        self.capacity_units = cores;
        self.maximum_units = cores;
        self.maximum_load = f64::from(cores) * 2.0;
        self.memory_reserve_bytes = total_memory / 4;
        let budget = memory_budget_after_reserve(total_memory, self.memory_reserve_bytes)
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::Configuration,
                    "cannot measure host memory for `memory_budget_bytes`",
                )
            })?;
        self.memory_budget_bytes = Some(budget);
        let request_cap = budget / 2;
        self.memory_limit_per_job_bytes = self.memory_limit_per_job_bytes.min(request_cap.max(1));
        self.memory_reserve_per_job_bytes = self
            .memory_reserve_per_job_bytes
            .min(self.memory_limit_per_job_bytes);
        for reserve in self.memory_reserve_per_job_by_class.values_mut() {
            *reserve = (*reserve).min(self.memory_limit_per_job_bytes);
        }
        let safe_jobs = (request_cap / self.memory_limit_per_job_bytes).max(1);
        self.cargo_build_jobs = Some(cores.min(u32::try_from(safe_jobs).unwrap_or(u32::MAX)));
        Ok(())
    }

    pub(crate) fn read(path: &Path) -> Result<Self> {
        Self::from_slice(path, &std::fs::read(path)?)
    }

    /// Decode one policy snapshot; unknown keys are an error naming the file.
    /// Trace: FR-011-AC-7. Provenance: SWM-444, SWM-436, SWM-515.
    pub(crate) fn from_slice(path: &Path, bytes: &[u8]) -> Result<Self> {
        let mut config: Self = crate::record::decode(
            bytes,
            path,
            ErrorCode::Configuration,
            ErrorCode::Configuration,
            "",
        )?;
        let directory = path
            .parent()
            .ok_or_else(|| Error::new(ErrorCode::Configuration, "policy path has no directory"))?;
        if config.disk_path.is_relative() {
            config.disk_path = directory.join(&config.disk_path);
        }
        if let Some(sample) = &mut config.sample_file
            && sample.is_relative()
        {
            *sample = directory.join(&*sample);
        }
        if let Some(target_root) = &mut config.target_root
            && target_root.is_relative()
        {
            *target_root = directory.join(&*target_root);
        }
        if let Some(real_cargo) = &mut config.real_cargo
            && real_cargo.is_relative()
        {
            *real_cargo = directory.join(&*real_cargo);
        }
        config.cache.resolve_paths(directory)?;
        config.validate()?;
        Ok(config)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let invalid = |field: &str, detail: &str| {
            Error::new(
                ErrorCode::Configuration,
                format!("invalid policy field `{field}`: {detail}"),
            )
        };
        if self.cache.push_timeout_secs == 0 || self.cache.push_timeout_secs > 3600 {
            return Err(invalid(
                "cache.push_timeout_secs",
                "must be between 1 and 3600",
            ));
        }
        if !crate::cache_publish::valid_main_ref(&self.cache.main_ref) {
            return Err(invalid(
                "cache.main_ref",
                "must be a full Git reference of at most 256 bytes",
            ));
        }
        if self.cache.publish == CachePublish::AutoMain && self.cache.publish_config.is_none() {
            return Err(invalid(
                "cache.publish_config",
                "required for auto_main publication",
            ));
        }
        if self.host.is_empty() || self.host.len() > 128 {
            return Err(invalid("host", "must contain 1 to 128 characters"));
        }
        if self.owner_running_share == Some(0) {
            return Err(invalid("owner_running_share", "must be positive when set"));
        }
        if self.max_queued_per_owner == Some(0) {
            return Err(invalid("max_queued_per_owner", "must be positive when set"));
        }
        if self.max_request_memory == Some(0) {
            return Err(invalid("max_request_memory", "must be positive when set"));
        }
        if !(1..=100).contains(&self.memory_expected_peak_percent) {
            return Err(invalid(
                "memory_expected_peak_percent",
                "must be between 1 and 100",
            ));
        }
        if !(100..=200).contains(&self.memory_cap_overcommit_percent) {
            return Err(invalid(
                "memory_cap_overcommit_percent",
                "must be between 100 and 200",
            ));
        }
        if self.maximum_units == 0 || self.capacity_units > self.maximum_units {
            return Err(invalid(
                "maximum_units",
                "must be positive and at least capacity_units",
            ));
        }
        if !self.maximum_load.is_finite() || self.maximum_load <= 0.0 {
            return Err(invalid("maximum_load", "must be finite and positive"));
        }
        if self.aging_ms == 0
            || (u64::from(self.max_priority()) + 1)
                .checked_mul(self.aging_ms)
                .is_none()
        {
            return Err(invalid(
                "aging_ms",
                "must be positive and fit the priority range",
            ));
        }
        if self.max_wait_ms == 0 {
            return Err(invalid("max_wait_ms", "must be positive"));
        }
        for (key, value, maximum) in [
            (
                "memory_pressure_full_avg60_max",
                self.memory_pressure_full_avg60_max,
                100.0,
            ),
            (
                "memory_pressure_some_avg10_max",
                self.memory_pressure_some_avg10_max,
                100.0,
            ),
            ("swap_used_fraction_max", self.swap_used_fraction_max, 1.0),
        ] {
            if !value.is_finite() || !(0.0..=maximum).contains(&value) {
                return Err(invalid(
                    key,
                    "must be finite and within the measurement range",
                ));
            }
        }
        if !(1..=1000).contains(&self.memory_rss_window_requests) {
            return Err(invalid(
                "memory_rss_window_requests",
                "must be between 1 and 1000",
            ));
        }
        for (key, value, range) in [
            (
                "memory_history_headroom_percent",
                self.memory_history_headroom_percent,
                0..=1000,
            ),
            (
                "memory_history_reserve_percentile",
                self.memory_history_reserve_percentile,
                1..=100,
            ),
            (
                "memory_history_reserve_headroom_percent",
                self.memory_history_reserve_headroom_percent,
                0..=1000,
            ),
            (
                "memory_history_spread_limit",
                self.memory_history_spread_limit,
                1..=1000,
            ),
            (
                "memory_history_peak_days",
                self.memory_history_peak_days,
                0..=365,
            ),
            (
                "memory_kill_raise_percent",
                self.memory_kill_raise_percent,
                1..=1000,
            ),
        ] {
            if !range.contains(&value) {
                return Err(invalid(
                    key,
                    &format!("must be between {} and {}", range.start(), range.end()),
                ));
            }
        }
        if self.memory_history_min_runs == 0 {
            return Err(invalid("memory_history_min_runs", "must be positive"));
        }
        if self.memory_history_min_bytes == 0 {
            return Err(invalid("memory_history_min_bytes", "must be positive"));
        }
        if !(1..=4096).contains(&self.memory_history_kinds) {
            return Err(invalid(
                "memory_history_kinds",
                "must be between 1 and 4096",
            ));
        }
        if self
            .first_project
            .as_ref()
            .is_some_and(|name| name.trim().is_empty() || name.len() > 128)
        {
            return Err(invalid(
                "first_project",
                "must contain 1 to 128 characters when set",
            ));
        }
        if !self.swap_io_rate_max.is_finite() || self.swap_io_rate_max < 0.0 {
            return Err(invalid(
                "swap_io_rate_max",
                "must be finite and nonnegative",
            ));
        }
        if !(1000..=60_000).contains(&self.swap_io_window_ms) {
            return Err(invalid(
                "swap_io_window_ms",
                "must be between 1000 and 60000",
            ));
        }
        if self.hold_ms == 0 {
            return Err(invalid("hold_ms", "must be positive"));
        }
        if self
            .completion_notification_command
            .as_ref()
            .is_some_and(|command| {
                command.trim().is_empty() || command.len() > 32_768 || command.contains('\0')
            })
        {
            return Err(invalid(
                "completion_notification_command",
                "must be nonempty and at most 32768 bytes",
            ));
        }
        if self.memory_sample_failure_limit == 0 {
            return Err(invalid("memory_sample_failure_limit", "must be positive"));
        }
        if self.policy_writer_wait_ms == 0 || self.policy_writer_wait_ms > 86_400_000 {
            return Err(invalid("policy_writer_wait_ms", "must be 1..=86400000"));
        }
        if self.termination_grace_ms == 0
            || std::time::Instant::now()
                .checked_add(std::time::Duration::from_millis(self.termination_grace_ms))
                .is_none()
        {
            return Err(invalid(
                "termination_grace_ms",
                "must be positive and representable",
            ));
        }
        if self.cargo_build_jobs.is_some_and(|jobs| jobs == 0) {
            return Err(invalid("cargo_build_jobs", "must be positive when set"));
        }
        if self.rust_test_threads.is_some_and(|threads| threads == 0) {
            return Err(invalid("rust_test_threads", "must be positive when set"));
        }
        if self.max_bytes.is_some() && self.target_root.is_none() {
            return Err(invalid("target_root", "is required when max_bytes is set"));
        }
        if self
            .priority_classes
            .iter()
            .any(|(name, _)| !SUPPORTED_CLASSES.contains(&name.as_str()))
        {
            return Err(invalid("priority_classes", "contains an unknown class"));
        }
        if self.memory_limit_per_job_bytes == 0 {
            return Err(invalid("memory_limit_per_job_bytes", "must be positive"));
        }
        if self.memory_reserve_per_job_bytes == 0 {
            return Err(invalid("memory_reserve_per_job_bytes", "must be positive"));
        }
        if self
            .memory_reserve_per_job_by_class
            .iter()
            .any(|(class, bytes)| !self.priority_classes.contains_key(class) || *bytes == 0)
        {
            return Err(invalid(
                "memory_reserve_per_job_by_class",
                "requires known classes and positive reservations",
            ));
        }
        for class in SUPPORTED_CLASSES {
            let reservation = self
                .memory_reserve_per_job_by_class
                .get(class)
                .copied()
                .unwrap_or(self.memory_reserve_per_job_bytes);
            let limit = self
                .memory_per_job_by_class
                .get(class)
                .copied()
                .unwrap_or(self.memory_limit_per_job_bytes);
            if reservation > limit {
                return Err(invalid(
                    "memory_reserve_per_job_bytes",
                    "effective reservation must not exceed the per-job hard limit",
                ));
            }
        }
        if self
            .memory_per_job_by_class
            .iter()
            .any(|(class, estimate)| {
                !SUPPORTED_CLASSES.contains(&class.as_str())
                    || *estimate == 0
                    || self
                        .memory_cap_by_class
                        .get(class)
                        .is_some_and(|class_cap| *estimate > *class_cap)
            })
        {
            return Err(invalid(
                "memory_per_job_by_class",
                "estimates must be positive and no larger than the class memory cap",
            ));
        }
        if self
            .memory_cap_by_class
            .iter()
            .any(|(name, cap)| !SUPPORTED_CLASSES.contains(&name.as_str()) || *cap == 0)
        {
            return Err(invalid(
                "memory_cap_by_class",
                "contains an unknown class or zero cap",
            ));
        }
        match self.memory_admission {
            MemoryAdmissionMode::LiveAvailable => {
                if self.memory_per_unit_bytes == 0 {
                    return Err(invalid(
                        "memory_per_unit_bytes",
                        "must be positive in live_available mode",
                    ));
                }
                if u64::from(self.maximum_units)
                    .checked_mul(self.memory_per_unit_bytes)
                    .is_none()
                {
                    return Err(invalid(
                        "memory_per_unit_bytes",
                        "overflows the maximum unit budget",
                    ));
                }
            }
            MemoryAdmissionMode::LeaseAccounted => {
                let budget = self.memory_budget_bytes.unwrap_or_default();
                if budget == 0 {
                    return Err(invalid(
                        "memory_budget_bytes",
                        "must be positive in lease_accounted mode",
                    ));
                }
                if self.memory_cap_by_class.values().any(|cap| *cap > budget) {
                    return Err(invalid(
                        "memory_cap_by_class",
                        "a cap exceeds memory_budget_bytes",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Whether policy ranks this request's project first within its class. A project is
    /// the team key of the ticket or the repository name.
    #[implements("FR-017-AC-5")]
    pub(crate) fn is_first_project(&self, request: &crate::model::Request) -> bool {
        self.first_project.as_ref().is_some_and(|project| {
            let team = request
                .ticket
                .rsplit_once('-')
                .map_or(request.ticket.as_str(), |(team, _)| team);
            project.eq_ignore_ascii_case(team)
                || project.eq_ignore_ascii_case(&request.telemetry.repo)
        })
    }

    pub(crate) fn max_priority(&self) -> u32 {
        self.priority_classes.values().copied().max().unwrap_or(0)
    }

    pub(crate) fn sample(&self, now: u64) -> Result<HostSample> {
        self.sample_with_memory(now, available_memory)
    }

    fn sample_with_memory(
        &self,
        now: u64,
        read_memory: impl FnOnce() -> Result<u64>,
    ) -> Result<HostSample> {
        self.sample_with_readers(now, read_memory, || {
            crate::memory_pressure::MemoryPressure::read(Path::new("/proc"))
        })
    }

    /// Implements: FR-005-AC-1. Provenance: SWM-529.
    fn sample_with_readers(
        &self,
        now: u64,
        read_memory: impl FnOnce() -> Result<u64>,
        read_pressure: impl FnOnce() -> Result<crate::memory_pressure::MemoryPressure>,
    ) -> Result<HostSample> {
        if let Some(path) = &self.sample_file {
            let mut sample: HostSample =
                serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(path)?))?;
            if !sample.memory_pressure.complete() {
                sample.memory_pressure.supplement(read_pressure()?);
            }
            return Ok(sample);
        }
        let path = self.disk_path.canonicalize()?;
        let disks = Disks::new_with_refreshed_list();
        let disk = disks
            .list()
            .iter()
            .filter(|disk| path.starts_with(disk.mount_point()))
            .max_by_key(|disk| disk.mount_point().components().count())
            .ok_or_else(|| Error::new(ErrorCode::Configuration, "disk telemetry unavailable"))?;
        let (memory_available_bytes, memory_available_error) = match read_memory() {
            Ok(bytes) => (Some(bytes), None),
            Err(error) if !cfg!(target_os = "macos") => return Err(error),
            Err(error) => (None, Some(error.to_string())),
        };
        Ok(HostSample {
            host: self.host.clone(),
            observed_at_ms: now,
            memory_available_bytes,
            memory_available_error,
            disk_available_bytes: disk.available_space(),
            load_one: System::load_average().one,
            memory_pressure: read_pressure()?,
        })
    }
}

fn memory_system() -> System {
    // Policy deserialization also calls Default while holding the state lock.
    // Neither it nor local sampling needs a host-wide process enumeration.
    let mut system = System::new();
    system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
    system
}

#[cfg(not(target_os = "macos"))]
/// Implements: FR-005-AC-1. Provenance: SWM-529.
fn available_memory() -> Result<u64> {
    let system = memory_system();
    if system.total_memory() == 0 {
        return Err(Error::new(
            ErrorCode::Configuration,
            "memory telemetry unavailable",
        ));
    }
    Ok(system.available_memory())
}

#[cfg(target_os = "macos")]
/// Implements: FR-005-AC-1. Provenance: SWM-529.
fn available_memory() -> Result<u64> {
    let output = std::process::Command::new("/usr/bin/vm_stat")
        .env("LC_ALL", "C")
        .output()?;
    if !output.status.success() {
        return Err(Error::new(
            ErrorCode::Configuration,
            format!(
                "vm_stat failed: {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    crate::macos_memory::parse_vm_stat(&String::from_utf8_lossy(&output.stdout))
}

/// Host-agent sample accepted by the same path as local measurements.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostSample {
    /// Kernel stall and swap measurements; absent fields skip unavailable gates.
    #[serde(default)]
    pub memory_pressure: crate::memory_pressure::MemoryPressure,
    /// Host identity must match the configured host.
    pub host: String,
    /// Unix UTC timestamp in milliseconds.
    pub observed_at_ms: u64,
    /// Available RAM before the lease charge; null when the measurement failed.
    pub memory_available_bytes: Option<u64>,
    /// Cause when local available RAM could not be read; other gates still apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_available_error: Option<String>,
    /// Available bytes on the configured build filesystem.
    pub disk_available_bytes: u64,
    /// Observed one-minute host load.
    pub load_one: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BlockReason {
    Probe,
    HostLoad,
    TargetDisk,
    Memory,
    Swap,
    Compressor,
    Operator,
}

impl BlockReason {
    const PRECEDENCE: [Self; 7] = [
        Self::Probe,
        Self::HostLoad,
        Self::TargetDisk,
        Self::Memory,
        Self::Swap,
        Self::Compressor,
        Self::Operator,
    ];

    fn select(reasons: &[Self]) -> Option<Self> {
        Self::PRECEDENCE
            .into_iter()
            .find(|candidate| reasons.contains(candidate))
    }

    fn admission_reason(self) -> &'static str {
        match self {
            Self::Probe => "host_sample_invalid_or_stale",
            Self::HostLoad => "host_load",
            Self::TargetDisk => "disk_reserve",
            Self::Memory => "memory_reserve",
            Self::Swap => "swap_reserve",
            Self::Compressor => "compressor_reserve",
            Self::Operator => "operator_hold",
        }
    }
}

impl HostSample {
    /// Implements: FR-005-AC-1, FR-005-AC-4. Provenance: SWM-529.
    pub(crate) fn block_reason(
        &self,
        config: &Config,
        now: u64,
        leased: u32,
        requested: u32,
    ) -> Option<&'static str> {
        let sample_is_invalid = (self.memory_available_bytes.is_none()
            && self.memory_available_error.is_none())
            || !self.memory_pressure.valid()
            || self.host != config.host
            || self.observed_at_ms > now
            || now.saturating_sub(self.observed_at_ms) > SAMPLE_MAX_AGE_MS;
        let mut reasons = Vec::with_capacity(4);
        if sample_is_invalid {
            reasons.push(BlockReason::Probe);
        } else {
            if !self.load_one.is_finite()
                || self.load_one < 0.0
                || self.load_one >= config.maximum_load
            {
                reasons.push(BlockReason::HostLoad);
            }
            if self.disk_available_bytes < config.disk_reserve_bytes {
                reasons.push(BlockReason::TargetDisk);
            }
            if let Some(reason) = BlockReason::select(&reasons) {
                return Some(reason.admission_reason());
            }
            if let Some(reason) = self
                .memory_pressure
                .block_reason(config, self.memory_available_bytes)
            {
                return Some(reason);
            }
            if self
                .memory_available_bytes
                .is_some_and(|bytes| bytes < config.memory_available_floor_bytes)
            {
                return Some("memory_available_floor");
            }
            if config.memory_admission == MemoryAdmissionMode::LiveAvailable {
                let needed = u64::from(leased)
                    .saturating_add(u64::from(requested))
                    .saturating_mul(config.memory_per_unit_bytes)
                    .saturating_add(config.memory_reserve_bytes);
                if self
                    .memory_available_bytes
                    .is_some_and(|bytes| bytes < needed)
                {
                    reasons.push(BlockReason::Memory);
                }
            }
        }
        BlockReason::select(&reasons).map(BlockReason::admission_reason)
    }
}
#[cfg(test)]
mod tests {
    /// Trace: FR-005-AC-4, FR-011-AC-7.
    #[test]
    fn hardware_defaults_use_literal_formula_oracles() -> Result<()> {
        for (cores, ram, units, reserve, budget, jobs, load) in [
            (
                16,
                64_000_000_000,
                16,
                16_000_000_000,
                48_000_000_000,
                3,
                32.0,
            ),
            (
                32,
                20_000_000_000,
                32,
                5_000_000_000,
                15_000_000_000,
                1,
                64.0,
            ),
            (2, 7_000_000_003, 2, 1_750_000_000, 5_250_000_003, 1, 4.0),
            (0, 1_000_000_000, 1, 250_000_000, 750_000_000, 1, 2.0),
        ] {
            let mut policy = Config::default();
            policy.apply_hardware(cores, ram)?;
            assert_eq!(policy.capacity_units, units);
            assert_eq!(policy.maximum_units, units);
            assert_eq!(policy.memory_reserve_bytes, reserve);
            assert_eq!(policy.memory_budget_bytes, Some(budget));
            assert_eq!(policy.cargo_build_jobs, Some(jobs));
            assert_eq!(policy.maximum_load, load);
        }
        assert!(Config::default().apply_hardware(4, 0).is_err());
        Ok(())
    }

    /// Provenance: SWM-401. Trace: FR-005-AC-1
    #[test]
    fn owner_cap_scales_from_maximum_not_enabled_capacity() {
        for (units, expected) in [(1, 1), (8, 2), (32, 8), (33, 9)] {
            let mut policy = super::Config {
                maximum_units: units,
                capacity_units: 0,
                ..super::Config::default()
            };
            assert_eq!(policy.owner_queue_cap(), expected);
            policy.max_queued_per_owner = Some(3);
            assert_eq!(policy.owner_queue_cap(), 3);
            policy.max_queued_per_owner = Some(0);
            assert!(policy.validate().is_err());
        }
    }
    use super::*;

    /// Provenance: SWM-379. Trace: FR-005-AC-4
    #[test]
    fn generated_policy_separates_reservation_from_cap_and_sizes_jobs_within_budget() -> Result<()>
    {
        let mut policy = Config::default();
        policy.apply_hardware(16, 64_000_000_000)?;
        assert_eq!(policy.memory_limit_per_job_bytes, 8_000_000_000);
        assert_eq!(policy.memory_reserve_per_job_bytes, 3_000_000_000);
        assert_eq!(
            policy.memory_reserve_per_job_by_class["block"],
            1_250_000_000
        );
        assert_eq!(
            policy.memory_reserve_per_job_by_class["must-fix"],
            1_250_000_000
        );
        assert_eq!(policy.memory_reserve_per_job_by_class["point"], 750_000_000);
        let budget = policy
            .memory_budget_bytes
            .ok_or_else(|| Error::new(ErrorCode::Configuration, "missing measured budget"))?;
        let expected = u64::from(policy.capacity_units).min((budget / 2 / 8_000_000_000).max(1));
        assert_eq!(policy.cargo_build_jobs.map(u64::from), Some(expected));
        Ok(())
    }

    #[test]
    fn default_policy_hold_limit_is_ninety_minutes() {
        assert_eq!(Config::default().hold_ms, 5_400_000);
    }

    fn config() -> Result<Config> {
        let mut config: Config = serde_json::from_str(include_str!("../policy.example.json"))?;
        config.memory_admission = MemoryAdmissionMode::LiveAvailable;
        config.memory_available_floor_bytes = 0;
        Ok(config)
    }

    /// Provenance: SWM-396. Trace: FR-005-AC-1
    #[test]
    fn local_lease_sample_reports_available_memory_within_real_host_ram() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut policy = config()?;
        policy.memory_admission = MemoryAdmissionMode::LeaseAccounted;
        policy.disk_path = root.path().to_path_buf();
        policy.sample_file = None;
        let mut memory = System::new();
        memory.refresh_memory_specifics(sysinfo::MemoryRefreshKind::nothing().with_ram());
        assert!(memory.total_memory() > 0);
        let sample = policy.sample(100)?;
        assert!(
            sample
                .memory_available_bytes
                .is_some_and(|bytes| bytes > 0 && bytes <= memory.total_memory()),
            "available memory must be a host measurement, got {:?}",
            sample.memory_available_bytes
        );
        Ok(())
    }

    /// Provenance: SWM-396. Trace: FR-005-AC-1
    #[test]
    fn memory_reader_does_not_populate_a_host_process_table() {
        let memory = memory_system();
        assert!(memory.total_memory() > 0);
        assert!(memory.processes().is_empty());
    }

    /// Provenance: SWM-396. Trace: FR-005-AC-1
    #[test]
    fn measured_available_memory_is_reported_without_changing_reservation_admission() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        for (mode, blocked) in [
            (MemoryAdmissionMode::LeaseAccounted, None),
            (MemoryAdmissionMode::LiveAvailable, Some("memory_reserve")),
        ] {
            let mut policy = config()?;
            policy.disk_path = root.path().to_path_buf();
            policy.sample_file = None;
            policy.disk_reserve_bytes = 0;
            policy.maximum_load = 1_000_000.0;
            policy.memory_reserve_bytes = 100;
            policy.memory_per_unit_bytes = 100;
            policy.memory_admission = mode;
            let sample = policy.sample_with_memory(100, || Ok(23))?;
            assert_eq!(sample.memory_available_bytes, Some(23));
            assert_eq!(sample.block_reason(&policy, 100, 0, 1), blocked);
        }
        Ok(())
    }

    /// Provenance: SWM-396. Trace: FR-005-AC-1
    #[test]
    #[cfg(target_os = "macos")]
    fn unreadable_available_memory_skips_only_availability_gates() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut policy = config()?;
        policy.disk_path = root.path().to_path_buf();
        policy.sample_file = None;
        policy.memory_available_floor_bytes = u64::MAX;
        policy.maximum_load = f64::MAX;
        policy.disk_reserve_bytes = 0;
        let sample = policy.sample_with_readers(
            100,
            || {
                Err(Error::new(
                    ErrorCode::Configuration,
                    "injected missing memory",
                ))
            },
            || Ok(crate::memory_pressure::MemoryPressure::default()),
        )?;
        assert_eq!(sample.memory_available_bytes, None);
        assert!(
            sample
                .memory_available_error
                .as_deref()
                .is_some_and(|cause| cause.contains("injected missing memory"))
        );
        for mode in [
            MemoryAdmissionMode::LeaseAccounted,
            MemoryAdmissionMode::LiveAvailable,
        ] {
            policy.memory_admission = mode;
            assert_eq!(sample.block_reason(&policy, 100, 0, 1), None);
            policy.disk_reserve_bytes = u64::MAX;
            assert_eq!(
                sample.block_reason(&policy, 100, 0, 1),
                Some("disk_reserve")
            );
            policy.disk_reserve_bytes = 0;
            let mut pressured = sample.clone();
            pressured.memory_pressure.full_avg60 = Some(100.0);
            assert_eq!(
                pressured.block_reason(&policy, 100, 0, 1),
                Some("psi_memory_full")
            );
        }
        Ok(())
    }

    /// Trace: FR-005-AC-1. Provenance: SWM-529.
    #[test]
    #[cfg(not(target_os = "macos"))]
    fn linux_unavailable_memory_remains_a_sample_error() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut policy = config()?;
        policy.disk_path = root.path().to_path_buf();
        policy.sample_file = None;
        let error = policy
            .sample_with_memory(100, || {
                Err(Error::new(
                    ErrorCode::Configuration,
                    "injected missing memory",
                ))
            })
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "unreadable Linux sample was accepted"))?;
        assert_eq!(error.code, ErrorCode::Configuration);
        assert_eq!(error.message.as_ref(), "injected missing memory");
        Ok(())
    }

    /// Provenance: SWM-396. Trace: FR-005-AC-1
    #[test]
    fn external_sample_preserves_its_measurement_without_reading_local_memory() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("sample.json");
        std::fs::write(&path, br#"{"host":"fixture","observed_at_ms":100,"memory_available_bytes":23,"disk_available_bytes":1000,"load_one":0}"#)?;
        let mut policy = config()?;
        policy.sample_file = Some(path);
        let sample = policy.sample_with_memory(100, || {
            Err(Error::new(
                ErrorCode::State,
                "local memory must not be read",
            ))
        })?;
        assert_eq!(sample.host, "fixture");
        assert_eq!(sample.observed_at_ms, 100);
        assert_eq!(sample.memory_available_bytes, Some(23));
        Ok(())
    }

    #[test]
    fn missing_memory_admission_field_defaults_to_lease_accounted() -> Result<()> {
        let mut value: serde_json::Value =
            serde_json::from_str(include_str!("../policy.example.json"))?;
        value
            .as_object_mut()
            .ok_or_else(|| Error::new(ErrorCode::Configuration, "policy fixture is not an object"))?
            .remove("memory_admission");
        let config: Config = serde_json::from_value(value)?;

        assert_eq!(config.memory_admission, MemoryAdmissionMode::LeaseAccounted);
        Ok(())
    }

    #[test]
    fn three_field_policy_uses_defaults_and_validates() -> Result<()> {
        let config: Config =
            serde_json::from_str(r#"{"host":"build-host","capacity_units":1,"maximum_units":1}"#)?;
        assert_eq!(config.memory_admission, MemoryAdmissionMode::LeaseAccounted);
        assert_eq!(config.on_missing_cgroup, OnMissingCgroup::RssWatchdog);
        assert_eq!(config.priority_classes.get("periodic"), Some(&0));
        assert_eq!(config.max_wait_ms, 1_200_000);
        config.validate()
    }

    /// Trace: FR-005-AC-4. Provenance: SWM-601.
    #[test]
    fn max_wait_policy_accepts_positive_override_and_rejects_zero() -> Result<()> {
        let mut config: Config = serde_json::from_str(
            r#"{"host":"build-host","capacity_units":1,"maximum_units":1,"max_wait_ms":50}"#,
        )?;
        assert_eq!(config.max_wait_ms, 50);
        config.validate()?;
        config.max_wait_ms = 0;
        assert!(config.validate().is_err());
        Ok(())
    }

    #[test]
    fn default_memory_budget_subtracts_the_reserve_from_measured_ram() {
        const GIB: u64 = 1_000_000_000;
        assert_eq!(
            memory_budget_after_reserve(62 * GIB, 8 * GIB),
            Some(54 * GIB)
        );
        assert_eq!(memory_budget_after_reserve(8 * GIB, 8 * GIB), None);
    }

    #[test]
    fn example_policy_selects_lease_accounted_with_a_valid_cap_budget() -> Result<()> {
        let config: Config = serde_json::from_str(include_str!("../policy.example.json"))?;

        assert_eq!(config.memory_admission, MemoryAdmissionMode::LeaseAccounted);
        assert_eq!(config.memory_budget_bytes, Some(17_179_869_184));
        assert_eq!(config.memory_limit_per_job_bytes, 8_000_000_000);
        assert_eq!(config.memory_reserve_per_job_bytes, 3_000_000_000);
        config.validate()
    }

    #[test]
    fn lease_accounted_does_not_require_per_unit_or_reserve_values() -> Result<()> {
        let mut value: serde_json::Value =
            serde_json::from_str(include_str!("../policy.example.json"))?;
        let object = value.as_object_mut().ok_or_else(|| {
            Error::new(ErrorCode::Configuration, "policy fixture is not an object")
        })?;
        object.remove("memory_per_unit_bytes");
        object.remove("memory_reserve_bytes");
        object.remove("memory_budget_bytes");
        let config: Config = serde_json::from_value(value)?;
        assert_eq!(config.memory_per_unit_bytes, 0);
        assert!(config.memory_reserve_bytes > 0);
        assert!(config.memory_budget_bytes.is_some_and(|budget| budget > 0));
        config.validate()
    }

    /// Trace: FR-015-AC-11
    #[test]
    fn admission_reason_uses_documented_precedence_for_available_probes() -> Result<()> {
        let mut policy = config()?;
        policy.memory_reserve_bytes = 1_000;
        policy.disk_reserve_bytes = 1_000;

        let mut sample = HostSample {
            host: policy.host.clone(),
            observed_at_ms: 100,
            memory_available_bytes: Some(0),
            memory_available_error: None,
            disk_available_bytes: 0,
            memory_pressure: crate::memory_pressure::MemoryPressure {
                full_avg60: Some(0.0),
                some_avg10: Some(0.0),
                swap_used_fraction: Some(0.0),
                swap_io_rate: Some(0.0),
                swap_io_window_pending: false,
            },
            load_one: f64::MAX,
        };
        sample.host = "different-host".to_owned();
        assert_eq!(
            sample.block_reason(&policy, 100, 0, 1),
            Some("host_sample_invalid_or_stale")
        );

        sample.host.clone_from(&policy.host);
        assert_eq!(sample.block_reason(&policy, 100, 0, 1), Some("host_load"));

        sample.load_one = 0.0;
        assert_eq!(
            sample.block_reason(&policy, 100, 0, 1),
            Some("disk_reserve")
        );

        sample.disk_available_bytes = 1_000;
        assert_eq!(
            sample.block_reason(&policy, 100, 0, 1),
            Some("memory_reserve")
        );
        Ok(())
    }

    /// Trace: FR-015-AC-11
    #[test]
    fn all_seven_block_reasons_have_the_documented_precedence() {
        let candidates = [
            BlockReason::Operator,
            BlockReason::Compressor,
            BlockReason::Swap,
            BlockReason::Memory,
            BlockReason::TargetDisk,
            BlockReason::HostLoad,
            BlockReason::Probe,
        ];
        for (index, expected) in BlockReason::PRECEDENCE.into_iter().enumerate() {
            assert_eq!(
                BlockReason::select(&candidates[..=6 - index]),
                Some(expected)
            );
        }
    }
    /// Trace: FR-005-AC-1, FR-005-AC-4
    #[test]
    fn external_samples_supplement_missing_pressure_from_the_local_kernel_fixture() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("pressure"))?;
        std::fs::write(
            root.path().join("pressure/memory"),
            "some avg10=30 avg60=0\nfull avg10=0 avg60=40\n",
        )?;
        std::fs::write(
            root.path().join("meminfo"),
            "SwapTotal: 1000 kB\nSwapFree: 200 kB\n",
        )?;
        let path = root.path().join("sample.json");
        std::fs::write(&path, br#"{"host":"fixture","observed_at_ms":100,"memory_available_bytes":9000000000,"disk_available_bytes":100000000000,"load_one":0}"#)?;
        let policy = Config {
            host: "fixture".into(),
            sample_file: Some(path.clone()),
            ..Config::default()
        };
        let sample = policy.sample_with_readers(
            100,
            || panic!("external RAM is authoritative"),
            || crate::memory_pressure::MemoryPressure::read(root.path()),
        )?;
        assert_eq!(sample.memory_pressure.full_avg60, Some(40.0));
        assert_eq!(sample.memory_pressure.some_avg10, Some(30.0));
        assert_eq!(sample.memory_pressure.swap_used_fraction, Some(0.8));
        assert_eq!(
            sample.block_reason(&policy, 100, 0, 1),
            Some("psi_memory_full")
        );
        std::fs::write(&path, serde_json::to_vec(&sample)?)?;
        let same = policy.sample_with_readers(
            100,
            || panic!("external RAM"),
            || panic!("complete external pressure is authoritative"),
        )?;
        assert_eq!(same.memory_pressure.full_avg60, Some(40.0));
        let absent = tempfile::tempdir()?;
        std::fs::write(&path, br#"{"host":"fixture","observed_at_ms":100,"memory_available_bytes":9000000000,"disk_available_bytes":100000000000,"load_one":0}"#)?;
        let sample = policy.sample_with_readers(
            100,
            || panic!("external RAM"),
            || crate::memory_pressure::MemoryPressure::read(absent.path()),
        )?;
        assert_eq!(
            crate::memory_pressure::MemoryPressure::status(Some(&sample.memory_pressure)),
            "skipped: kernel memory PSI interface absent from sample"
        );
        Ok(())
    }
}

#[cfg(test)]
mod writer_wait_policy_tests {
    use super::*;
    /// Trace: FR-011-AC-7. Provenance: SWM-504.
    #[test]
    fn policy_writer_wait_defaults_to_ten_seconds_and_rejects_unbounded_values() -> Result<()> {
        let path = Path::new("policy.json");
        assert_eq!(
            Config::from_slice(path, b"{}")?.policy_writer_wait_ms,
            10_000
        );
        for bytes in [
            b"{\"policy_writer_wait_ms\":0}".as_slice(),
            b"{\"policy_writer_wait_ms\":86400001}",
            b"{\"policy_writer_wait_ms\":\"100\"}",
            b"{\"install_drain_timeout_ms\":1200000}",
        ] {
            assert!(Config::from_slice(path, bytes).is_err());
        }
        Ok(())
    }
}

#[cfg(test)]
mod memory_sample_policy_tests {
    use super::*;

    /// Provenance: SWM-554 (3). Trace: FR-005-AC-4
    #[test]
    fn missing_failure_limit_defaults_to_eight_and_zero_is_rejected() -> Result<()> {
        let mut config: Config = serde_json::from_str(include_str!("../policy.example.json"))?;
        assert_eq!(config.memory_sample_failure_limit, 8);
        config.memory_sample_failure_limit = 0;
        let error = config
            .validate()
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "expected invalid limit"))?;
        assert!(error.message.contains("memory_sample_failure_limit"));
        config.memory_sample_failure_limit = 3;
        config.validate()?;
        Ok(())
    }
}

#[cfg(test)]
mod overcommit_tests {
    use super::*;

    /// Trace: FR-005-AC-4, FR-011-AC-7. Provenance: SWM-559.
    #[test]
    fn partial_policies_get_safe_defaults_and_fraction_limits_are_bounded() -> Result<()> {
        let config = Config::from_slice(Path::new("/fixture/policy.json"), br#"{"memory_admission":"live_available","memory_per_unit_bytes":100,"memory_budget_bytes":null}"#)?;
        assert_eq!(config.memory_expected_peak_percent, 50);
        assert_eq!(config.memory_cap_overcommit_percent, 100);
        assert!(config.total_memory_bytes > 0);
        assert!(config.request_memory_cap().is_some_and(|cap| cap > 0));
        for (key, bad) in [
            ("memory_expected_peak_percent", 0),
            ("memory_expected_peak_percent", 101),
            ("memory_cap_overcommit_percent", 99),
            ("memory_cap_overcommit_percent", 201),
        ] {
            let mut raw = serde_json::to_value(&config)?;
            raw[key] = bad.into();
            assert!(
                Config::from_slice(
                    Path::new("/fixture/policy.json"),
                    &serde_json::to_vec(&raw)?
                )
                .is_err(),
                "{key}={bad}"
            );
        }
        Ok(())
    }

    /// Trace: FR-005-AC-4. Provenance: SWM-559.
    #[test]
    fn slice_and_request_bounds_preserve_host_reserve_with_or_without_a_budget() {
        let mut config = Config {
            total_memory_bytes: 64_000,
            memory_reserve_bytes: 16_000,
            memory_budget_bytes: Some(100_000),
            ..Config::default()
        };
        assert_eq!(config.build_memory_limit(), Some(48_000));
        assert_eq!(config.request_memory_cap(), Some(24_000));
        assert_eq!(config.memory_cap_sum_limit(), 48_000);
        config.memory_budget_bytes = None;
        assert_eq!(config.build_memory_limit(), Some(48_000));
        assert_eq!(config.request_memory_cap(), Some(24_000));
        config.memory_budget_bytes = Some(20_000);
        assert_eq!(config.build_memory_limit(), Some(20_000));
        assert_eq!(config.request_memory_cap(), Some(10_000));
        config.max_request_memory = Some(30_000);
        assert_eq!(config.request_memory_cap(), Some(30_000));
        config.memory_reserve_bytes = 64_001;
        assert_eq!(config.build_memory_limit(), Some(0));
        config.max_request_memory = None;
        assert_eq!(config.request_memory_cap(), Some(0));
    }

    /// Trace: FR-005-AC-4. Provenance: SWM-559.
    #[test]
    fn fraction_math_rounds_peaks_up_and_never_wraps() {
        let mut config = Config {
            memory_expected_peak_percent: 50,
            total_memory_bytes: u64::MAX,
            memory_reserve_bytes: 0,
            memory_budget_bytes: None,
            memory_cap_overcommit_percent: 200,
            ..Config::default()
        };
        assert_eq!(config.expected_memory_peak(101), 51);
        assert_eq!(config.expected_memory_peak(u64::MAX), 1_u64 << 63);
        assert_eq!(config.memory_cap_sum_limit(), u64::MAX);
        config.memory_expected_peak_percent = 100;
        assert_eq!(config.expected_memory_peak(u64::MAX), u64::MAX);
    }

    /// Trace: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-572.
    #[test]
    fn live_request_ceiling_fits_idle_cap_sum_and_growth_without_changing_policy() {
        let mut config = Config {
            total_memory_bytes: 64_000_000_000,
            memory_reserve_bytes: 20_000_000_000,
            memory_available_floor_bytes: 8_000_000_000,
            memory_budget_bytes: None,
            max_request_memory: Some(64_000_000_000),
            memory_admission: MemoryAdmissionMode::LiveAvailable,
            ..Config::default()
        };
        // Cap sum: 64 - 20 = 44 GB, even with a 64 GB configured ceiling.
        assert_eq!(config.request_memory_cap(), Some(44_000_000_000));
        assert_eq!(config.max_request_memory, Some(64_000_000_000));
        config.memory_cap_overcommit_percent = 200;
        config.memory_expected_peak_percent = 100;
        // Cap-sum permits 88 GB, but idle growth still permits only 44 GB.
        assert_eq!(config.request_memory_cap(), Some(44_000_000_000));
        config.memory_available_floor_bytes = 30_000_000_000;
        assert_eq!(config.request_memory_cap(), Some(34_000_000_000));
        config.memory_expected_peak_percent = 50;
        assert_eq!(config.request_memory_cap(), Some(64_000_000_000));
        config.memory_available_floor_bytes = 64_000_000_001;
        assert_eq!(config.request_memory_cap(), Some(0));
        config.memory_admission = MemoryAdmissionMode::LeaseAccounted;
        assert_eq!(config.request_memory_cap(), Some(64_000_000_000));
    }
}
