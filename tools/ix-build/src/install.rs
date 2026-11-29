// SPDX-License-Identifier: MIT
//! Idempotent host setup and pinned tool-version checks.

mod runtime_check;

use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::error::{Error, ErrorCode, Result};

const TOOL_MANIFEST: &str = include_str!("../tool-versions.json");
const MANIFEST_VERSION: u32 = 1;
const NPM_REGISTRY: &str = "https://registry.npmjs.org/";
const NPM_SCOPE_REGISTRY: &str = "--@agent-ix:registry=https://registry.npmjs.org/";

mod environment;
#[path = "install/transaction.rs"]
mod transaction;

pub(crate) fn recover_transaction(store: &crate::store::Store) -> Result<()> {
    transaction::recover(store)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ToolManifest {
    schema_version: u32,
    tools: Vec<ToolPin>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ToolPin {
    name: String,
    executable: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    npm_package: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct InstalledRecord {
    schema_version: u32,
    #[serde(alias = "locked_build_version")]
    ix_build_version: String,
    policy_path: PathBuf,
    cargo_shim: PathBuf,
    pinned_tools: Vec<ToolPin>,
}

/// Installs the host policy and cargo shim next to an already installed binary.
pub(crate) fn install_tools(
    home: &Path,
    current_exe: &Path,
    search_path: Option<&OsStr>,
    owner: &str,
    transfer_from: Option<&str>,
    drain_timeout: Option<Duration>,
) -> Result<()> {
    if crate::build_info::DIRTY != "false" {
        return Err(Error::new(
            ErrorCode::Configuration,
            "install-tools refuses a dirty or unverifiable source tree; commit the build inputs and rebuild from clean source",
        ));
    }
    let textfile_directory = std::cell::RefCell::new(None);
    let metrics_environment = std::cell::RefCell::new(String::new());
    install_tools_owned(
        home,
        current_exe,
        search_path,
        &crate::writable::shared_root()?,
        owner,
        transfer_from,
        crate::build_info::COMMIT,
        drain_timeout,
        Config::measured_default,
        || {
            let kache = resolve_tool_executable("kache", search_path, Some(home));
            metrics_environment.replace(environment::capture(
                home,
                cfg!(target_os = "macos"),
                kache.as_deref(),
            )?);
            install_npm_packages(&read_manifest(TOOL_MANIFEST)?)?;
            textfile_directory.replace(Some(detect_textfile_directory()?));
            Ok(())
        },
        || {
            let shared = crate::writable::shared_root()?;
            retire_legacy_monitoring(home)?;
            install_monitoring(
                home,
                &home.join(".local/bin/ix-build"),
                &shared,
                &shared.join("policy.json"),
                textfile_directory.borrow().as_deref().ok_or_else(|| {
                    Error::new(ErrorCode::State, "monitoring preflight result missing")
                })?,
            )?;
            let metrics_path = if cfg!(target_os = "macos") {
                home.join("Library/LaunchAgents/com.agent-ix.ix-build-metrics.plist")
            } else {
                home.join(".config/systemd/user/ix-build-metrics.service")
            };
            let body = environment::merge(
                std::fs::read_to_string(&metrics_path)?,
                &metrics_environment.borrow(),
                cfg!(target_os = "macos"),
            );
            write_if_changed(&metrics_path, body.as_bytes(), 0o644)?;
            migrate_metric_file(textfile_directory.borrow().as_deref().ok_or_else(|| {
                Error::new(ErrorCode::State, "monitoring preflight result missing")
            })?)?;
            activate_monitoring(home)
        },
        |election, token| {
            let shared = crate::writable::shared_root()?;
            crate::scheduler::handoff(
                &crate::store::Store {
                    path: shared.clone(),
                    config_path: shared.join("policy.json"),
                },
                &home.join(".local/bin/ix-build"),
                election,
                token,
            )
            .map(Some)
        },
    )
}

#[cfg(test)]
fn install_tools_with_measurement(
    home: &Path,
    current_exe: &Path,
    search_path: Option<&OsStr>,
    shared: &Path,
    measure_policy: impl FnOnce() -> Result<Config>,
) -> Result<()> {
    install_tools_owned(
        home,
        current_exe,
        search_path,
        shared,
        "fixture-rollout",
        None,
        "1111111111111111111111111111111111111111",
        None,
        measure_policy,
        || Ok(()),
        || Ok(()),
        |_, _| Ok(None),
    )
}

#[allow(clippy::too_many_arguments)]
/// Trace: FR-011-AC-7. Provenance: SWM-444.
/// Implements: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-604.
fn install_tools_owned(
    home: &Path,
    current_exe: &Path,
    search_path: Option<&OsStr>,
    shared: &Path,
    owner: &str,
    transfer_from: Option<&str>,
    source: &str,
    drain_timeout: Option<Duration>,
    measure_policy: impl FnOnce() -> Result<Config>,
    prepare: impl FnOnce() -> Result<()>,
    finish: impl FnOnce() -> Result<()>,
    resume: impl FnOnce(std::fs::File, &str) -> Result<Option<std::process::Child>>,
) -> Result<()> {
    crate::writable::migrate_namespace(&home.join(".ix/ix-build"), &home.join(".ix/locked-build"))?;
    let legacy_shared = crate::writable::legacy_shared_path();
    if shared
        == legacy_shared
            .canonicalize()
            .unwrap_or_else(|_| legacy_shared.clone())
    {
        crate::writable::migrate_namespace(
            &legacy_shared.with_file_name(format!("ix-build-{}", nix::unistd::geteuid())),
            &legacy_shared,
        )?;
    }
    let provenance = crate::provenance::InstallGuard::acquire(
        home,
        owner,
        transfer_from,
        source,
        current_exe,
        crate::runtime::now_ms()?,
    )?;
    let manifest = read_manifest(TOOL_MANIFEST)?;
    let installed_path = home.join(".local/bin/ix-build");
    let installed_bin_dir = installed_path.parent().ok_or_else(|| {
        Error::new(
            ErrorCode::Configuration,
            "installed binary path has no parent",
        )
    })?;
    std::fs::create_dir_all(installed_bin_dir)?;
    let config_dir = crate::writable::validated_host_root(Some(home))?;
    let shared = crate::writable::private_directory(shared)?;
    crate::policy::refuse_divergence(&shared.join("policy.json"), &config_dir.join("policy.json"))?;
    for legacy in [
        ".config/locked-build/policy.json",
        ".config/ix-build/policy.json",
    ] {
        crate::policy::refuse_divergence(&shared.join("policy.json"), &home.join(legacy))?;
    }
    let policy_limit = [
        shared.join("policy.json"),
        config_dir.join("policy.json"),
        home.join(".config/locked-build/policy.json"),
        home.join(".config/ix-build/policy.json"),
    ]
    .iter()
    .find(|path| path.exists())
    .map(|path| Config::read(path))
    .transpose()?
    .unwrap_or_default()
    .install_drain_timeout_ms;
    let drain_timeout = Some(
        drain_timeout
            .unwrap_or(Duration::from_secs(30))
            .min(Duration::from_millis(policy_limit)),
    );
    let first_rename = first_rename_required(home, &shared)?;
    let existing = crate::store::Store {
        path: shared.clone(),
        config_path: shared.join("policy.json"),
    };
    if shared.join("state.json").exists() && (first_rename || existing.coexisting()?) {
        prepare()?;
        return install_live_rename(
            home,
            current_exe,
            &shared,
            provenance,
            manifest,
            drain_timeout,
            finish,
        );
    }
    let checked = transaction::Checked::new(home, &shared)?;
    let preflight = || -> Result<Option<Config>> {
        prepare()?;
        if !shared.join("policy.json").exists()
            && !config_dir.join("policy.json").exists()
            && !home.join(".config/ix-build/policy.json").exists()
            && !home.join(".config/locked-build/policy.json").exists()
        {
            Ok(Some(measure_policy()?))
        } else {
            Ok(None)
        }
    };
    // Package installation and discovery cannot freeze admission while draining.
    let measured_policy = preflight()?;
    // Compatible readers share the same store and lock inodes. Executing Unix
    // images survive atomic replacement; neither workers nor the elected
    // scheduler need to exit before publication.
    let idle = checked.share(drain_timeout)?;
    let swapped = idle.swap(current_exe, &installed_path)?;
    // Temporary compatibility command; removed once all lanes confirm migration.
    install_symlink(&installed_path, &home.join(".local/bin/locked-build"))?;
    crate::store::Store {
        path: shared.clone(),
        config_path: shared.join("policy.json"),
    }
    .publish_service_binary(&installed_path)?;
    crate::writable::install_host_namespace(&shared)?;
    let data_dir = home.join(".local/share/dev-tools");
    let shim_dir = home.join(".local/lib/ix-build/shims");
    create_private_dir(&config_dir)?;
    create_private_dir(&data_dir)?;
    create_private_dir(&shim_dir)?;

    let host_policy = config_dir.join("policy.json");
    for path in [
        home.join(".config/locked-build/policy.json"),
        home.join(".config/ix-build/policy.json"),
        host_policy.clone(),
        shared.join("policy.json"),
    ] {
        migrate_memory_fields(&path)?;
    }
    for legacy in [
        ".config/locked-build/policy.json",
        ".config/ix-build/policy.json",
    ] {
        let legacy = home.join(legacy);
        let preserve = shared.join("state.json").exists() && legacy.try_exists()?;
        migrate_policy(&legacy, &host_policy, preserve)?;
    }
    let policy_path = crate::writable::durable_policy(&host_policy, &shared)?;
    if !policy_path.exists() {
        let mut policy = measured_policy.ok_or_else(|| {
            Error::new(
                ErrorCode::Configuration,
                "host policy disappeared after preflight; retry installation",
            )
        })?;
        policy.host = policy.host.to_ascii_lowercase();
        policy.real_cargo = discover_executable(search_path, "cargo", current_exe);
        if policy.target_root.is_none() {
            policy.target_root = Some(config_dir.join("targets"));
        }
        crate::writable::publish_file(&policy_path, &serde_json::to_vec_pretty(&policy)?, false)?;
    }
    Config::read(&policy_path)?;
    // Old workers still open the shared path; point it at the durable file.
    let shared_policy = shared.join("policy.json");
    if std::fs::read_link(&shared_policy).ok().as_deref() != Some(policy_path.as_path()) {
        if shared_policy.exists() && std::fs::read(&shared_policy)? != std::fs::read(&policy_path)?
        {
            crate::writable::publish_file(
                &shared.join("policy.before-host-migration.json"),
                &std::fs::read(&shared_policy)?,
                false,
            )?;
        }
        let next = shared.join(format!(".policy-alias-{}.next", crate::store::random_id()?));
        symlink(&policy_path, &next)?;
        std::fs::rename(next, &shared_policy)?;
    }
    crate::writable::shared_state(&config_dir.join("state"), &shared)?;

    let shim_path = shim_dir.join("cargo");
    install_symlink(&installed_path, &shim_path)?;
    let installed_record = InstalledRecord {
        schema_version: MANIFEST_VERSION,
        ix_build_version: env!("CARGO_PKG_VERSION").to_owned(),
        policy_path: policy_path.clone(),
        cargo_shim: shim_path.clone(),
        pinned_tools: manifest.tools,
    };
    let record_path = data_dir.join("installed.json");
    write_if_changed(
        &record_path,
        &serde_json::to_vec_pretty(&installed_record)?,
        0o600,
    )?;

    let path_line = format!(
        "export PATH=\"{}:$HOME/.local/bin:$PATH\"",
        shell_quote_path(&shim_dir)
    );
    for profile in [".profile", ".bashrc", ".zshrc"] {
        ensure_profile_line(&home.join(profile), &path_line)?;
    }
    let verified = swapped.verify(|| {
        if crate::provenance::artifact_hash(&installed_path)? != provenance.record.artifact_sha256 {
            return Err(Error::new(
                ErrorCode::Configuration,
                "installed binary changed during installation; provenance not published",
            ));
        }
        finish()?;
        crate::policy::baseline(&shared, &shared.join("policy.json"), "install")?;
        crate::store::Store {
            path: shared.clone(),
            config_path: shared.join("policy.json"),
        }
        .write_atomic("rename-ix-build", b"1\n")?;
        provenance.publish()
    })?;
    verified.resume(resume)?;

    println!("installed ix-build {}", env!("CARGO_PKG_VERSION"));
    println!("policy: {}", policy_path.display());
    println!("cargo shim: {}", shim_path.display());
    println!("binary: {}", installed_path.display());
    println!("version record: {}", record_path.display());
    Ok(())
}

fn first_rename_required(home: &Path, shared: &Path) -> Result<bool> {
    match std::fs::read(shared.join("rename-ix-build")) {
        Ok(bytes) if bytes == b"1\n" => Ok(false),
        Ok(_) => Err(Error::new(
            ErrorCode::State,
            "unknown rename migration marker; preserving installation",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(home
            .join(".local/bin/locked-build")
            .symlink_metadata()
            .is_ok()
            || home.join(".ix/locked-build").exists()
            || shared
                == crate::writable::legacy_shared_path()
                    .canonicalize()
                    .unwrap_or_default()),
        Err(error) => Err(error.into()),
    }
}

fn install_live_rename(
    home: &Path,
    source: &Path,
    shared: &Path,
    provenance: crate::provenance::InstallGuard,
    manifest: ToolManifest,
    timeout: Option<Duration>,
    finish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // Alias publication neither moves the store nor hands off its scheduler.
    // Only exclude short state writers while publishing the compatible view.
    let ready = transaction::Checked::new(home, shared)?.share(timeout)?;
    let bytes = std::fs::read(shared.join("state.json"))?;
    crate::store::check_state_header(&bytes, 3)?;
    let state: crate::model::State = crate::record::from_slice(&bytes)?;
    let original_policy = state.config_path.canonicalize()?;
    Config::read(&original_policy)?;
    let installed = home.join(".local/bin/ix-build");
    let store = crate::store::Store {
        path: shared.to_owned(),
        config_path: original_policy.clone(),
    };
    // This additive store capability must survive installer rollback/crash:
    // a caller can observe the replacement as soon as its name is published.
    store.begin_coexistence()?;
    // Like coexistence metadata, relocation is additive before binary
    // publication: rollback must not rewind a subsequent live policy edit.
    let config_dir = crate::writable::validated_host_root(Some(home))?;
    create_private_dir(&config_dir)?;
    if !shared.join("policy.json").try_exists()? {
        crate::writable::install_alias(&shared.join("policy.json"), &original_policy)?;
    }
    let policy = crate::writable::durable_policy(&config_dir.join("policy.json"), shared)?;
    let shared_policy = shared.join("policy.json");
    if shared_policy.canonicalize()? != policy.canonicalize()? {
        if std::fs::read(&shared_policy)? != std::fs::read(&policy)? {
            crate::writable::publish_file(
                &shared.join("policy.before-host-migration.json"),
                &std::fs::read(&shared_policy)?,
                false,
            )?;
        }
        let next = shared.join(format!(".policy-alias-{}.next", crate::store::random_id()?));
        symlink(policy.canonicalize()?, &next)?;
        std::fs::rename(next, &shared_policy)?;
        std::fs::File::open(shared)?.sync_all()?;
    }
    let swapped = ready.swap(source, &installed)?;
    install_symlink(&installed, &home.join(".local/bin/locked-build"))?;
    store.publish_service_binary(&installed)?;
    crate::writable::install_host_namespace(shared)?;
    crate::writable::shared_state(&config_dir.join("state"), shared)?;
    let shim_dir = home.join(".local/lib/ix-build/shims");
    create_private_dir(&shim_dir)?;
    let shim = shim_dir.join("cargo");
    install_symlink(&installed, &shim)?;
    let data = home.join(".local/share/dev-tools");
    create_private_dir(&data)?;
    write_if_changed(
        &data.join("installed.json"),
        &serde_json::to_vec_pretty(&InstalledRecord {
            schema_version: MANIFEST_VERSION,
            ix_build_version: env!("CARGO_PKG_VERSION").into(),
            policy_path: policy,
            cargo_shim: shim,
            pinned_tools: manifest.tools,
        })?,
        0o600,
    )?;
    let path_line = format!(
        "export PATH=\"{}:$HOME/.local/bin:$PATH\"",
        shell_quote_path(&shim_dir)
    );
    for profile in [".profile", ".bashrc", ".zshrc"] {
        ensure_profile_line(&home.join(profile), &path_line)?;
    }
    let verified = swapped.verify(|| {
        if crate::provenance::artifact_hash(&installed)? != provenance.record.artifact_sha256 {
            return Err(Error::new(
                ErrorCode::Configuration,
                "installed artifact changed",
            ));
        }
        finish()?;
        store.write_atomic("rename-ix-build", b"1\n")?;
        provenance.publish()
    })?;
    verified.resume(|_, _| {
        Err(Error::new(
            ErrorCode::State,
            "live rename must retain the scheduler",
        ))
    })?;
    println!(
        "installed ix-build {}; shared legacy store retained",
        env!("CARGO_PKG_VERSION")
    );
    Ok(())
}

/// Admission is held independently of state writes, so workers can finish and
/// callers can enqueue while installation waits. Dropping either file releases
/// its OS lock, including on error or process exit. Never unlink lock files.
/// Provenance: SWM-429. Trace: FR-011-AC-7, FR-005-AC-4
struct InstallHold {
    admission: Option<std::fs::File>,
    state: Option<std::fs::File>,
    election: Option<std::fs::File>,
    durable: Option<(PathBuf, String)>,
    deadline: Option<u64>,
    signals: Option<DrainSignals>,
}

struct DrainSignals {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    registrations: Vec<signal_hook::SigId>,
}

#[cfg(test)]
impl DrainSignals {
    fn new() -> Result<Self> {
        let mut signals = Self {
            cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            registrations: Vec::new(),
        };
        for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            signals.registrations.push(signal_hook::flag::register(
                signal,
                signals.cancelled.clone(),
            )?);
        }
        Ok(signals)
    }
}

impl Drop for DrainSignals {
    fn drop(&mut self) {
        for id in self.registrations.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

fn drain_aborted() -> Error {
    Error::new(
        ErrorCode::Configuration,
        "drain aborted, retry in a quiet window (drain timed out or interrupted)",
    )
}

impl InstallHold {
    fn check(&self) -> Result<()> {
        let expired = match self.deadline {
            Some(deadline) => crate::runtime::now_ms()? >= deadline,
            None => false,
        };
        if expired
            || self
                .signals
                .as_ref()
                .is_some_and(|signals| signals.cancelled.load(std::sync::atomic::Ordering::Relaxed))
        {
            return Err(drain_aborted());
        }
        Ok(())
    }
    fn open(&mut self) -> Result<()> {
        if let Some((path, id)) = self.durable.as_ref() {
            crate::queue::resume_locked(
                &crate::store::Store {
                    path: path.clone(),
                    config_path: path.join("policy.json"),
                },
                Some(id),
            )?;
        }
        self.durable = None;
        Ok(())
    }
}

impl Drop for InstallHold {
    /// Implements: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-575.
    fn drop(&mut self) {
        // Closing alone can retain a flock in a copy inherited by a concurrent
        // fork until exec. Release these locks on the shared description now.
        if let Some(state) = self.state.take() {
            let _ = state.unlock();
        }
        if let Some((path, id)) = self.durable.take() {
            let store = crate::store::Store {
                config_path: path.join("policy.json"),
                path,
            };
            if let Err(error) = crate::queue::resume_locked(&store, Some(&id)) {
                eprintln!(
                    "install drain resume failed: {error}; use queue resume after repairing state"
                );
            }
        }
        if let Some(admission) = self.admission.take() {
            let _ = admission.unlock();
        }
    }
}

#[cfg(test)]
fn begin_hold(shared: &Path, drain_timeout: Option<Duration>) -> Result<InstallHold> {
    let store = crate::store::Store {
        path: shared.to_path_buf(),
        config_path: shared.join("policy.json"),
    };
    let started = Instant::now();
    let policy_limit = if store.config_path.exists() {
        Config::read(&store.config_path)?.install_drain_timeout_ms
    } else {
        Config::default().install_drain_timeout_ms
    };
    let timeout = drain_timeout
        .unwrap_or(Duration::from_secs(5))
        .min(Duration::from_millis(policy_limit));
    let deadline = crate::runtime::now_ms()?
        .saturating_add(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX));
    let signals = DrainSignals::new()?;
    let hold = {
        loop {
            if signals.cancelled.load(std::sync::atomic::Ordering::Relaxed)
                || started.elapsed() >= timeout
            {
                return Err(drain_aborted());
            }
            if let Some(hold) = store.try_lock_member("admission.lock")? {
                break Some(hold);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    // Construct cleanup ownership immediately after persistence. Any later
    // returned error resumes the exact hold created by this installation.
    let durable = {
        let durable = crate::queue::pause_until_locked(&store, "install_drain", deadline)?;
        Some((shared.to_path_buf(), durable.id))
    };
    let guard = InstallHold {
        admission: hold,
        state: None,
        election: None,
        durable,
        deadline: Some(deadline),
        signals: Some(signals),
    };
    Ok(guard)
}

#[cfg(test)]
fn install_admission_hold(shared: &Path, drain_timeout: Option<Duration>) -> Result<InstallHold> {
    wait_idle(begin_hold(shared, drain_timeout)?, shared, drain_timeout)
}

#[cfg(test)]
fn wait_idle(
    mut guard: InstallHold,
    shared: &Path,
    drain_timeout: Option<Duration>,
) -> Result<InstallHold> {
    let store = crate::store::Store {
        path: shared.to_path_buf(),
        config_path: shared.join("policy.json"),
    };
    guard.election = {
        loop {
            guard.check()?;
            if let Some(election) = store.try_lock_member("scheduler.lock")? {
                break Some(election);
            }
            let protocol = std::fs::read(shared.join("scheduler.lock"))?;
            if drain_timeout.is_some()
                && protocol.get(12..) != Some(crate::scheduler::DRAIN_PROTOCOL)
            {
                return Err(Error::new(
                    ErrorCode::Configuration,
                    "active scheduler does not support install drain; bootstrap with an empty-queue installation",
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    loop {
        guard.check()?;
        if let Some(state_lock) = store.try_lock_member("lock")? {
            let busy = match std::fs::read(shared.join("state.json")) {
                Ok(bytes) => {
                    crate::store::check_state_header(&bytes, 3)?;
                    let state: crate::model::State = crate::record::from_slice(&bytes)?;
                    let mut busy = false;
                    for request in &state.requests {
                        if request.phase.terminal() {
                            continue;
                        }
                        if drain_timeout.is_none() || request.phase != crate::model::Phase::Queued {
                            busy = true;
                            continue;
                        }
                        if store
                            .try_lock_member(&format!("{}.spawn.lock", request.id.0))?
                            .is_none()
                        {
                            let supported = store.claim(&request.id)?.is_some_and(|claim| {
                                claim.protocol == 2
                                    && claim.store_id == state.store_id
                                    && claim.request_id == request.id
                                    && claim.generation == request.worker_generation
                            });
                            if !supported {
                                return Err(Error::new(
                                    ErrorCode::Configuration,
                                    "queued supervisor does not support install drain; bootstrap with an empty-queue installation",
                                ));
                            }
                            busy |= store
                                .claim(&request.id)?
                                .is_some_and(|claim| claim.worker.is_some());
                        }
                    }
                    busy
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            };
            if !busy {
                guard.state = Some(state_lock);
                return Ok(guard);
            }
            if drain_timeout.is_none() {
                return Err(Error::new(
                    ErrorCode::Configuration,
                    "drain queued and running leases before install-tools, or use --drain; run installation outside an admitted lease",
                ));
            }
            // Running supervisors need the state lock to checkpoint completion.
            drop(state_lock);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Implements: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-604.
fn migrate_policy(old: &Path, new: &Path, preserve_readers: bool) -> Result<()> {
    if !old.try_exists()? {
        return Ok(());
    }
    // Validate before moving; never measure over hand-tuned host settings.
    Config::read(old)?;
    if new.try_exists()? {
        if std::fs::read(old)? != std::fs::read(new)? {
            return Err(Error::new(
                ErrorCode::Configuration,
                "both old and new policies exist and differ; preserving both",
            ));
        }
    } else {
        // Exclusive creation refuses to overwrite a concurrently installed policy.
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(new)?;
        file.write_all(&std::fs::read(old)?)?;
        file.sync_all()?;
    }
    if preserve_readers {
        // Readers do not take the publication lock. Replace the name atomically;
        // unlinking it first would expose a missing policy to running workers.
        if let Some(parent) = new.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        install_symlink(new, old)?;
        if let Some(parent) = old.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
    } else {
        std::fs::remove_file(old)?;
    }
    Ok(())
}

fn migrate_memory_fields(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let path = path.canonicalize()?;
    let before = std::fs::read(&path)?;
    let mut policy: serde_json::Value = serde_json::from_slice(&before)?;
    if !crate::config::normalize_memory_fields(&mut policy)? {
        return Ok(());
    }
    let validated: Config = serde_json::from_value(policy.clone())?;
    validated.validate()?;
    let backup = path.with_file_name("policy.before-memory-split.json");
    if !crate::writable::publish_file(&backup, &before, false)? && std::fs::read(&backup)? != before
    {
        return Err(Error::new(
            ErrorCode::Configuration,
            "memory-policy migration backup conflicts; preserving policy",
        ));
    }
    crate::writable::publish_file(&path, &serde_json::to_vec_pretty(&policy)?, true)?;
    Ok(())
}

fn install_npm_packages(manifest: &ToolManifest) -> Result<()> {
    let arguments = npm_install_arguments(&manifest.tools)?;
    if arguments.is_empty() {
        return Ok(());
    }
    let status = Command::new("npm").args(arguments).status()?;
    if !status.success() {
        return Err(Error::new(
            ErrorCode::Configuration,
            format!("npm install failed with status {status}"),
        ));
    }
    Ok(())
}

fn npm_install_arguments(tools: &[ToolPin]) -> Result<Vec<String>> {
    let mut packages = Vec::new();
    for tool in tools {
        let Some(package) = tool.npm_package.as_deref() else {
            continue;
        };
        let version = tool.version.as_deref().ok_or_else(|| {
            Error::new(
                ErrorCode::Configuration,
                format!("npm package for {} has no pinned version", tool.name),
            )
        })?;
        packages.push(format!("{package}@{version}"));
    }
    if packages.is_empty() {
        return Ok(Vec::new());
    }
    let mut arguments = vec![
        "install".to_owned(),
        "--global".to_owned(),
        format!("--registry={NPM_REGISTRY}"),
        NPM_SCOPE_REGISTRY.to_owned(),
    ];
    arguments.extend(packages);
    Ok(arguments)
}

/// Checks executable presence and minimum versions from the manifest.
pub(crate) fn check_install(manifest_path: Option<&Path>, state: Option<&Path>) -> Result<i32> {
    let manifest = match manifest_path {
        Some(path) => read_manifest(&std::fs::read_to_string(path)?)?,
        None => read_manifest(TOOL_MANIFEST)?,
    };
    let mut mismatches = 0_u32;
    let override_state = crate::transition_env::os("IX_BUILD_STATE").map(PathBuf::from);
    let state = crate::writable::state_path(state.or(override_state.as_deref()))?;
    match runtime_check::store_header(&state) {
        Ok(()) => println!(
            "ok ix-build live-store reader_version={}",
            crate::store::READER_VERSION
        ),
        Err(error) => {
            println!("mismatch ix-build live-store {error}");
            mismatches += 1;
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(home) = &home {
        let root = crate::writable::validated_host_root(Some(home))?;
        if root.join("state").exists() || root.join("policy.json").exists() {
            Config::read(&root.join("policy.json"))?;
        }
        match runtime_check::process_images(&home.join(".local/bin/ix-build")) {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                    mismatches += 1;
                }
            }
            Err(error) => {
                println!("mismatch ix-build process-images {error}");
                mismatches += 1;
            }
        }
        match crate::provenance::check(home) {
            Ok((matches, line)) => {
                println!("{line}");
                mismatches += u32::from(!matches);
            }
            Err(error) => {
                println!("mismatch ix-build provenance {}", error.message);
                mismatches += 1;
            }
        }
    } else {
        println!("mismatch ix-build provenance HOME is not set");
        mismatches += 1;
    }
    let search_path = std::env::var_os("PATH");
    for pin in &manifest.tools {
        let expected = pin.version.as_deref().unwrap_or("present");
        match check_tool(pin, search_path.as_deref(), home.as_deref()) {
            Ok(observed) => println!("ok {} {observed}", pin.name),
            Err(detail) => {
                println!("mismatch {} expected={expected} {detail}", pin.name);
                mismatches = mismatches.saturating_add(1);
            }
        }
    }
    Ok(i32::from(mismatches != 0))
}

fn read_manifest(contents: &str) -> Result<ToolManifest> {
    let manifest: ToolManifest = serde_json::from_str(contents)
        .map_err(|error| Error::new(ErrorCode::Configuration, error.to_string()))?;
    if manifest.schema_version != MANIFEST_VERSION
        || manifest.tools.is_empty()
        || manifest.tools.iter().any(|tool| {
            tool.name.is_empty()
                || tool.executable.is_empty()
                || tool
                    .version
                    .as_ref()
                    .is_some_and(|version| semver::Version::parse(version).is_err())
        })
    {
        return Err(Error::new(
            ErrorCode::Configuration,
            "tool manifest has an unsupported version or invalid pins",
        ));
    }
    Ok(manifest)
}

fn check_tool(
    pin: &ToolPin,
    search_path: Option<&OsStr>,
    home: Option<&Path>,
) -> std::result::Result<String, String> {
    let executable = resolve_tool_executable(
        &pin.executable,
        search_path,
        if pin.version.is_some() { home } else { None },
    )
    .ok_or_else(|| "unavailable=not-found".to_owned())?;
    let Some(version) = pin.version.as_deref() else {
        return Ok("present".to_owned());
    };
    let output = Command::new(executable)
        .arg("--version")
        .output()
        .map_err(|error| format!("unavailable={error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr)
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        return Err(format!("exit={} detail={detail}", output.status));
    }
    let observed = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if version_matches(&pin.name, version, &observed) {
        reported_version(&pin.name, &observed)
            .map(str::to_owned)
            .ok_or_else(|| format!("observed={observed}"))
    } else {
        Err(format!("observed={observed}"))
    }
}

fn version_matches(name: &str, expected: &str, observed: &str) -> bool {
    let Some(candidate) = reported_version(name, observed) else {
        return false;
    };
    match (
        semver::Version::parse(expected),
        semver::Version::parse(candidate),
    ) {
        (Ok(minimum), Ok(installed)) => !installed.cmp_precedence(&minimum).is_lt(),
        _ => false,
    }
}

fn reported_version<'a>(name: &str, observed: &'a str) -> Option<&'a str> {
    observed
        .strip_prefix(name)
        .map(str::trim_start)
        .unwrap_or(observed)
        .split_whitespace()
        .next()
}

fn discover_executable(
    search_path: Option<&OsStr>,
    name: &str,
    current_exe: &Path,
) -> Option<PathBuf> {
    let search_path = search_path?;
    std::env::split_paths(search_path)
        .map(|directory| directory.join(name))
        .find(|candidate| {
            candidate.is_file()
                && candidate
                    .canonicalize()
                    .ok()
                    .zip(current_exe.canonicalize().ok())
                    .is_some_and(|(candidate, current)| {
                        candidate != current
                            && candidate.file_name() != Some(OsStr::new("ix-build"))
                    })
        })
}

fn resolve_tool_executable(
    name: &str,
    search_path: Option<&OsStr>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let mut candidates = search_path
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|directory| directory.join(name))
        .collect::<Vec<_>>();
    if let Some(home) = home {
        candidates.push(home.join(".local/bin").join(name));
        candidates.push(home.join(".cargo/bin").join(name));
    }
    candidates.into_iter().find_map(|candidate| {
        if !candidate.is_file()
            || nix::unistd::access(&candidate, nix::unistd::AccessFlags::X_OK).is_err()
        {
            return None;
        }
        let resolved = candidate.canonicalize().ok()?;
        if name == "cargo" && resolved.file_name() == Some(OsStr::new("ix-build")) {
            return None;
        }
        Some(candidate)
    })
}

fn copy_file_if_changed(source: &Path, destination: &Path) -> Result<()> {
    let source_contents = std::fs::read(source)?;
    if std::fs::read(destination).ok().as_deref() == Some(source_contents.as_slice()) {
        std::fs::set_permissions(destination, std::fs::Permissions::from_mode(0o755))?;
        return Ok(());
    }
    let temporary = destination.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o755);
    let mut output = options.open(&temporary)?;
    output.write_all(&source_contents)?;
    output.sync_all()?;
    std::fs::rename(temporary, destination)?;
    std::fs::set_permissions(destination, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn create_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn write_if_changed(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    if std::fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| Error::new(ErrorCode::Configuration, "installation path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(mode);
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(temporary, path)?;
    Ok(())
}

fn install_symlink(target: &Path, link: &Path) -> Result<()> {
    let target = target.canonicalize()?;
    if std::fs::read_link(link).ok().as_deref() == Some(target.as_path()) {
        return Ok(());
    }
    let temporary = link.with_extension("tmp");
    match std::fs::remove_file(&temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    symlink(target, &temporary)?;
    std::fs::rename(temporary, link)?;
    Ok(())
}

fn ensure_profile_line(path: &Path, line: &str) -> Result<()> {
    let current = std::fs::read_to_string(path).unwrap_or_default();
    let current = current.replace(".local/lib/locked-build/shims", ".local/lib/ix-build/shims");
    if current.lines().any(|existing| existing == line) {
        return write_if_changed(path, current.as_bytes(), 0o600);
    }
    let mut updated = current;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(line);
    updated.push('\n');
    write_if_changed(path, updated.as_bytes(), 0o600)
}

fn shell_quote_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('"', "\\\"")
        .replace('$', "\\$")
}

#[cfg(test)]
#[path = "install/drain_tests.rs"]
mod drain_tests;

#[cfg(test)]
mod tests {
    use super::*;

    // Policy/migration tests compare artifact bytes and never execute them.
    // Keep hashing/copying independent of the debug test executable's size.
    fn fixture_artifact(root: &Path) -> Result<PathBuf> {
        let artifact = root.join("candidate");
        std::fs::write(&artifact, b"candidate artifact\n")?;
        Ok(artifact)
    }

    /// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-431.
    #[test]
    fn host_install_migrates_legacy_policy_profile_and_compatibility_command() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let old = crate::writable::private_directory(&root.path().join("old-host"))?;
        std::fs::create_dir_all(home.join(".ix"))?;
        // Use a real directory, as on hosts installed before the rename.
        std::fs::rename(&old, home.join(".ix/locked-build"))?;
        let old = home.join(".ix/locked-build");
        std::fs::write(old.join("policy.json"), br#"{"host":"test-host","capacity_units":4,"maximum_units":4,"cargo_build_jobs":4,"rust_test_threads":4}"#)?;
        std::fs::write(
            home.join(".zshrc"),
            format!(
                "export PATH=\"{}:$HOME/.local/bin:$PATH\"\n",
                home.join(".local/lib/locked-build/shims").display()
            ),
        )?;
        let shared = root.path().join("shared");
        let source = fixture_artifact(root.path())?;
        install_tools_with_measurement(&home, &source, None, &shared, || {
            Err(Error::new(
                ErrorCode::State,
                "existing policy must be preserved",
            ))
        })?;
        assert_eq!(
            home.join(".ix/ix-build").canonicalize()?,
            old.canonicalize()?
        );
        assert_eq!(
            std::fs::read_link(home.join(".local/bin/locked-build"))?,
            home.join(".local/bin/ix-build").canonicalize()?
        );
        assert_eq!(
            Config::read(&shared.join("policy.json"))?.cargo_build_jobs,
            Some(4)
        );
        let profile = std::fs::read_to_string(home.join(".zshrc"))?;
        assert!(!profile.contains(".local/lib/locked-build/shims"));
        assert_eq!(profile.lines().count(), 1);
        assert!(profile.contains(".local/lib/ix-build/shims"));
        Ok(())
    }

    /// Provenance: SWM-412. Trace: FR-011-AC-7
    #[test]
    fn install_preserves_the_measured_fast_disk_default() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let shared = root.path().join("shared");
        let target = root.path().join("nvme/targets");
        install_tools_with_measurement(
            &home,
            &fixture_artifact(root.path())?,
            None,
            &shared,
            || {
                Ok(Config {
                    target_root: Some(target.clone()),
                    disk_path: root.path().join("nvme"),
                    ..Config::default()
                })
            },
        )?;
        assert_eq!(
            Config::read(&shared.join("policy.json"))?.target_root,
            Some(target)
        );
        Ok(())
    }

    /// Provenance: SWM-444. Trace: FR-005-AC-4, FR-011-AC-7
    #[test]
    fn generated_policy_and_example_reserve_real_four_job_class_needs() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let shared = root.path().join("shared");
        install_tools_with_measurement(
            &home,
            &fixture_artifact(root.path())?,
            None,
            &shared,
            || Ok(Config::default()),
        )?;
        let path = home.join(".ix/ix-build/policy.json");
        assert!(!std::fs::symlink_metadata(&path)?.is_symlink());
        assert_eq!(
            std::fs::read_link(shared.join("policy.json"))?,
            path.canonicalize()?
        );
        let installed = Config::read(&path)?;
        let example: Config = serde_json::from_str(include_str!("../policy.example.json"))?;
        for config in [&installed, &example] {
            for (class, expected) in [
                ("block", 5_000_000_000),
                ("must-fix", 5_000_000_000),
                ("point", 3_000_000_000),
            ] {
                assert_eq!(config.memory_reserve_per_job_by_class[class] * 4, expected);
            }
            assert_eq!(config.memory_limit_per_job_bytes, 8_000_000_000);
            assert!(config.memory_per_job_by_class.is_empty());
            assert_eq!(
                config.on_missing_cgroup,
                crate::config::OnMissingCgroup::RssWatchdog
            );
        }
        // Preserve the exact bytes of an operator edit, even with an old ledger.
        let edited = br#"{ "host": "edited", "memory_budget_bytes": 52000000000, "memory_reserve_per_job_by_class": {"point": 600000000} }"#;
        std::fs::write(&path, edited)?;
        install_tools_with_measurement(
            &home,
            &fixture_artifact(root.path())?,
            None,
            &shared,
            || {
                Err(Error::new(
                    ErrorCode::State,
                    "must not regenerate edited policy",
                ))
            },
        )?;
        assert_eq!(std::fs::read(&path)?, edited);
        assert!(!std::fs::symlink_metadata(&path)?.is_symlink());
        // Simulate the temporary state disappearing at reboot.
        std::fs::remove_file(shared.join("policy.json"))?;
        assert_eq!(
            Config::read(&path)?.memory_budget_bytes,
            Some(52_000_000_000)
        );
        Ok(())
    }

    /// Provenance: SWM-444. Trace: FR-011-AC-7
    #[test]
    fn install_replaces_the_old_temporary_policy_alias_with_a_durable_file() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let shared = crate::writable::private_directory(&root.path().join("shared"))?;
        let host = home.join(".ix/locked-build");
        std::fs::create_dir_all(&host)?;
        std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o700))?;
        std::fs::write(shared.join("policy.json"), br#"{"host":"edited","memory_budget_bytes":52000000000,"target_root":"targets","memory_reserve_per_job_by_class":{"point":600000000}}"#)?;
        symlink(shared.join("policy.json"), host.join("policy.json"))?;
        install_tools_with_measurement(
            &home,
            &fixture_artifact(root.path())?,
            None,
            &shared,
            || {
                Err(Error::new(
                    ErrorCode::State,
                    "must preserve temporary policy",
                ))
            },
        )?;
        let path = home.join(".ix/ix-build/policy.json");
        assert!(!std::fs::symlink_metadata(&path)?.is_symlink());
        let config = Config::read(&path)?;
        assert_eq!(config.host, "edited");
        assert_eq!(config.memory_budget_bytes, Some(52_000_000_000));
        assert_eq!(config.memory_reserve_per_job_by_class["point"], 600_000_000);
        assert_eq!(config.target_root, Some(shared.join("targets")));
        assert_eq!(
            std::fs::read_link(shared.join("policy.json"))?,
            path.canonicalize()?
        );
        Ok(())
    }

    /// Provenance: SWM-403. Trace: FR-011-AC-7
    #[test]
    fn install_records_the_exact_artifact_and_preserves_host_policy() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let artifact = root.path().join("artifact");
        std::fs::write(&artifact, b"abc")?;
        install_tools_with_measurement(&home, &artifact, None, &root.path().join("state"), || {
            Ok(Config::default())
        })?;
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(home.join(".ix/ix-build/install.json"))?)?;
        assert_eq!(
            record["artifact_sha256"],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(
            record["installed_at_ms"]
                .as_u64()
                .is_some_and(|time| time > 0)
        );
        assert_eq!(
            record["source_commit"],
            "1111111111111111111111111111111111111111"
        );
        assert_eq!(record["owner"], "fixture-rollout");
        Ok(())
    }

    /// Trace: FR-011-AC-7, FR-005-AC-4
    #[test]
    fn install_preserves_a_live_queue_while_publishing_binary_and_policy() -> Result<()> {
        let root = tempfile::tempdir()?;
        let shared = root.path().join("shared");
        let policy = root.path().join("policy.json");
        std::fs::write(&policy, serde_json::to_vec(&Config::default())?)?;
        let store = crate::store::Store::open(&shared, &policy)?;
        crate::runtime::enqueue(&store, "fixture", "SWM-379", 1, 0, None, &["true".into()])?;
        let before = std::fs::read(shared.join("state.json"))?;
        let home = root.path().join("home");
        std::fs::create_dir_all(home.join(".local/bin"))?;
        let binary = home.join(".local/bin/ix-build");
        std::fs::write(&binary, b"old installed bytes")?;
        let candidate = std::env::current_exe()?;
        install_tools_with_measurement(&home, &candidate, None, &shared, || Ok(Config::default()))?;
        assert_eq!(std::fs::read(binary)?, std::fs::read(candidate)?);
        assert_eq!(std::fs::read(shared.join("state.json"))?, before);
        assert!(shared.join("policy.json").exists());
        assert!(store.queue_hold()?.is_none());
        Ok(())
    }

    /// Trace: FR-011-AC-7
    #[test]
    fn memory_policy_split_migrates_once_and_preserves_host_tuning() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("policy.json");
        let before = br#"{"host":"host_c","cargo_build_jobs":4,"rust_test_threads":4,"disk_reserve_bytes":100000000000,"hold_ms":5400000,"memory_per_job_bytes":6000000000,"memory_per_job_by_class":{"point":2500000000}}"#;
        std::fs::write(&path, before)?;
        let interpreted = Config::read(&path)?;
        assert_eq!(interpreted.memory_limit_per_job_bytes, 8_000_000_000);
        assert_eq!(
            std::fs::read(&path)?,
            before,
            "reading legacy policy must preserve bytes for old callers"
        );
        migrate_memory_fields(&path)?;
        let policy = Config::read(&path)?;
        assert_eq!(
            (
                policy.memory_reserve_per_job_bytes,
                policy.memory_limit_per_job_bytes
            ),
            (3_000_000_000, 8_000_000_000)
        );
        assert_eq!(
            policy.memory_reserve_per_job_by_class.get("point"),
            Some(&2_500_000_000)
        );
        assert_eq!(
            (
                policy.cargo_build_jobs,
                policy.rust_test_threads,
                policy.disk_reserve_bytes,
                policy.hold_ms
            ),
            (Some(4), Some(4), 100_000_000_000, 5_400_000)
        );
        assert_eq!(
            std::fs::read(root.path().join("policy.before-memory-split.json"))?,
            before
        );
        let installed = std::fs::read(&path)?;
        migrate_memory_fields(&path)?;
        assert_eq!(std::fs::read(&path)?, installed);
        let explicit = root.path().join("explicit");
        std::fs::create_dir(&explicit)?;
        let explicit = explicit.join("policy.json");
        std::fs::write(&explicit, br#"{"memory_per_job_bytes":6000000000,"memory_reserve_per_job_bytes":1000000000,"memory_limit_per_job_bytes":16000000000}"#)?;
        migrate_memory_fields(&explicit)?;
        let policy = Config::read(&explicit)?;
        assert_eq!(
            (
                policy.memory_reserve_per_job_bytes,
                policy.memory_limit_per_job_bytes
            ),
            (1_000_000_000, 16_000_000_000)
        );
        Ok(())
    }

    /// Provenance: SWM-374. Trace: FR-011-AC-7
    #[test]
    fn migration_moves_hand_tuned_policy_without_regeneration() -> Result<()> {
        let root = tempfile::tempdir()?;
        let old = root.path().join("old-policy.json");
        let new = root.path().join("policy.json");
        let bytes = br#"{"host":"host_c","capacity_units":4,"maximum_units":4,"cargo_build_jobs":4,"rust_test_threads":4,"disk_reserve_bytes":100000000000,"hold_ms":5400000}"#;
        std::fs::write(&old, bytes)?;
        migrate_policy(&old, &new, false)?;
        assert!(!old.exists());
        assert_eq!(std::fs::read(&new)?, bytes);
        let policy = Config::read(&new)?;
        assert_eq!(policy.cargo_build_jobs, Some(4));
        assert_eq!(policy.rust_test_threads, Some(4));
        assert_eq!(policy.disk_reserve_bytes, 100_000_000_000);
        assert_eq!(policy.hold_ms, 5_400_000);
        std::fs::write(&old, b"{\"host\":\"host_b\"}")?;
        assert!(migrate_policy(&old, &new, false).is_err());
        assert_eq!(std::fs::read(&new)?, bytes);
        assert!(old.exists());
        Ok(())
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-596.
    #[test]
    fn checked_in_pins_have_hand_written_version_requirements_and_executable_names() -> Result<()> {
        let manifest = read_manifest(TOOL_MANIFEST)?;
        let expected = [
            ("ix-build", "ix-build", Some("0.2.0"), None),
            (
                "quire",
                "quire",
                Some("0.53.5"),
                Some("@agent-ix/quire-cli"),
            ),
            ("quoin", "quoin", Some("0.38.4"), Some("@agent-ix/quoin")),
            ("ix-board", "ix-board", Some("0.12.14"), None),
            (
                "ix-flow",
                "ix-flow",
                Some("0.3.5"),
                Some("@agent-ix/ix-flow"),
            ),
            ("ix-trace-run", "ix-trace-run", None, None),
        ];
        let actual: Vec<_> = manifest
            .tools
            .iter()
            .map(|tool| {
                (
                    tool.name.as_str(),
                    tool.executable.as_str(),
                    tool.version.as_deref(),
                    tool.npm_package.as_deref(),
                )
            })
            .collect();
        assert_eq!(actual, expected);
        Ok(())
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-596.
    #[test]
    fn npm_install_argv_uses_explicit_public_registry_and_pinned_packages() -> Result<()> {
        let manifest = read_manifest(TOOL_MANIFEST)?;

        assert_eq!(
            npm_install_arguments(&manifest.tools)?,
            vec![
                "install",
                "--global",
                "--registry=https://registry.npmjs.org/",
                "--@agent-ix:registry=https://registry.npmjs.org/",
                "@agent-ix/quire-cli@0.53.5",
                "@agent-ix/quoin@0.38.4",
                "@agent-ix/ix-flow@0.3.5",
            ]
        );
        Ok(())
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-596.
    #[test]
    fn checked_in_pins_reject_stale_releases_and_accept_current_versions() -> Result<()> {
        let manifest = read_manifest(TOOL_MANIFEST)?;
        for (name, stale, current) in [
            ("quire", "0.53.4", "0.53.5"),
            ("quoin", "0.37.0", "0.38.4"),
            ("ix-board", "0.12.3", "0.12.14"),
        ] {
            let minimum = manifest
                .tools
                .iter()
                .find(|tool| tool.name == name)
                .and_then(|tool| tool.version.as_deref())
                .ok_or_else(|| Error::new(ErrorCode::State, format!("missing pin for {name}")))?;
            assert!(!version_matches(name, minimum, stale), "{name}: {stale}");
            assert!(version_matches(name, minimum, current), "{name}: {current}");
        }
        Ok(())
    }

    #[test]
    fn presence_only_manifest_pin_passes_even_when_help_fails() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        let executable = root.path().join("presence-tool");
        symlink("/usr/bin/false", &executable)?;
        assert_eq!(
            Command::new(&executable).arg("--help").status()?.code(),
            Some(1)
        );
        let manifest = read_manifest(
            r#"{"schema_version":1,"tools":[{"name":"presence-tool","executable":"presence-tool"}]}"#,
        )?;
        let search_path = std::env::join_paths([root.path()])
            .map_err(|error| Error::new(ErrorCode::Configuration, error.to_string()))?;
        let pin = manifest.tools.first().ok_or_else(|| {
            Error::new(
                ErrorCode::Configuration,
                "presence-only fixture pin missing",
            )
        })?;

        assert_eq!(pin.version, None);
        assert_eq!(
            check_tool(pin, Some(&search_path), None),
            Ok("present".to_owned())
        );
        Ok(())
    }

    #[test]
    fn presence_only_manifest_pin_mismatches_missing_executable() -> Result<()> {
        let root = tempfile::tempdir()?;
        let search_path = std::env::join_paths([root.path()])
            .map_err(|error| Error::new(ErrorCode::Configuration, error.to_string()))?;
        let missing = ToolPin {
            name: "presence-tool".to_owned(),
            executable: "missing-tool".to_owned(),
            version: None,
            npm_package: None,
        };
        assert_eq!(
            check_tool(&missing, Some(&search_path), None),
            Err("unavailable=not-found".to_owned())
        );
        Ok(())
    }

    /// Trace: FR-011-AC-7
    #[test]
    fn presence_only_requires_path_and_actual_execute_permission() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home_bin = root.path().join("home/.local/bin");
        let path_bin = root.path().join("path");
        std::fs::create_dir_all(&home_bin)?;
        std::fs::create_dir(&path_bin)?;
        let executable = home_bin.join("presence-tool");
        std::fs::write(&executable, b"not invoked")?;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))?;
        let pin = ToolPin {
            name: "presence-tool".into(),
            executable: "presence-tool".into(),
            version: None,
            npm_package: None,
        };
        let path = std::env::join_paths([&path_bin])
            .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
        assert_eq!(
            check_tool(&pin, Some(&path), Some(&root.path().join("home"))),
            Err("unavailable=not-found".into())
        );
        let in_path = path_bin.join("presence-tool");
        std::fs::rename(&executable, &in_path)?;
        assert_eq!(check_tool(&pin, Some(&path), None), Ok("present".into()));
        std::fs::set_permissions(&in_path, std::fs::Permissions::from_mode(0o001))?;
        if !nix::unistd::geteuid().is_root() {
            assert_eq!(
                check_tool(&pin, Some(&path), None),
                Err("unavailable=not-found".into())
            );
        }
        Ok(())
    }

    #[test]
    fn version_check_recognizes_cli_version_formats() {
        assert!(version_matches(
            "quire",
            "0.53.4",
            "quire 0.53.4 (engine 0.63.2)"
        ));
        assert!(version_matches("quoin", "0.37.0", "0.37.0"));
        assert!(!version_matches("quoin", "0.37.0", "quoin 0.37.0-rc.1"));
        assert!(version_matches("quoin", "0.37.0", "quoin 0.37.0+local"));
        assert!(version_matches(
            "quoin",
            "0.37.0+local",
            "quoin 0.37.0+local"
        ));
        assert!(!version_matches("quoin", "0.37.0", "0.36.9"));
        assert!(version_matches("ix-board", "0.12.3", "ix-board 0.12.3"));
        assert!(!version_matches("ix-board", "0.12.3", "ix-board 0.12.1"));
        assert!(version_matches("ix-board", "0.12.3", "ix-board 0.13.0"));
        assert!(version_matches("ix-board", "0.12.3", "ix-board 1.0.0"));
        assert!(version_matches("ix-board", "0.12.3", "ix-board 0.12.10"));
        assert!(!version_matches("ix-board", "0.12.3", "ix-board unknown"));
        assert!(!version_matches(
            "ix-board",
            "0.12.3",
            "ix-board 0.12.3-rc.1"
        ));
    }

    #[test]
    fn version_check_skips_the_shim_and_finds_real_cargo_after_it() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        let shim_dir = root.path().join("shim");
        let cargo_dir = root.path().join("cargo");
        std::fs::create_dir_all(&shim_dir)?;
        std::fs::create_dir_all(&cargo_dir)?;
        let shim_target = root.path().join("ix-build");
        let rustup = cargo_dir.join("rustup");
        let real_cargo = cargo_dir.join("cargo");
        std::fs::write(&shim_target, b"shim")?;
        std::fs::write(&rustup, b"rustup")?;
        std::fs::set_permissions(&shim_target, std::fs::Permissions::from_mode(0o755))?;
        std::fs::set_permissions(&rustup, std::fs::Permissions::from_mode(0o755))?;
        symlink(&shim_target, shim_dir.join("cargo"))?;
        symlink(&rustup, &real_cargo)?;
        let search_path = std::env::join_paths([&shim_dir, &cargo_dir])
            .map_err(|error| Error::new(ErrorCode::Configuration, error.to_string()))?;

        let resolved = resolve_tool_executable("cargo", Some(&search_path), None);

        assert_eq!(resolved, Some(real_cargo));
        Ok(())
    }

    #[test]
    fn install_is_idempotent_for_managed_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("nested/record.json");
        write_if_changed(&file, b"{\"version\":1}\n", 0o600)?;
        let first = std::fs::metadata(&file)?.modified()?;
        write_if_changed(&file, b"{\"version\":1}\n", 0o600)?;
        assert_eq!(std::fs::metadata(&file)?.modified()?, first);
        Ok(())
    }

    #[test]
    fn installed_binary_copy_is_a_no_op_when_contents_match() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        let destination = root.path().join("bin/ix-build");
        std::fs::write(&source, b"binary bytes")?;
        std::fs::create_dir_all(destination.parent().ok_or_else(|| {
            Error::new(ErrorCode::Configuration, "binary destination has no parent")
        })?)?;
        copy_file_if_changed(&source, &destination)?;
        let first = std::fs::metadata(&destination)?.modified()?;
        copy_file_if_changed(&source, &destination)?;
        assert_eq!(std::fs::metadata(&destination)?.modified()?, first);
        assert_eq!(std::fs::read(destination)?, b"binary bytes");
        Ok(())
    }

    #[test]
    fn installed_binary_copy_repairs_executable_mode_without_rewriting_contents() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        let destination = root.path().join("bin/ix-build");
        std::fs::write(&source, b"binary bytes")?;
        std::fs::create_dir_all(destination.parent().ok_or_else(|| {
            Error::new(ErrorCode::Configuration, "binary destination has no parent")
        })?)?;
        std::fs::write(&destination, b"binary bytes")?;
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o644))?;
        let first_modified = std::fs::metadata(&destination)?.modified()?;

        copy_file_if_changed(&source, &destination)?;

        let metadata = std::fs::metadata(&destination)?;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o755);
        assert_eq!(metadata.modified()?, first_modified);
        Ok(())
    }

    #[test]
    fn host_install_creates_the_policy_shim_and_record_idempotently() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        std::fs::create_dir_all(&home)?;
        let legacy = home.join(".config/ix-build/policy.json");
        std::fs::create_dir_all(
            legacy
                .parent()
                .ok_or_else(|| Error::new(ErrorCode::State, "fixture parent"))?,
        )?;
        std::fs::write(&legacy, br#"{"host":"test-host","capacity_units":4,"maximum_units":4,"cargo_build_jobs":4,"rust_test_threads":4,"disk_reserve_bytes":100000000000,"hold_ms":5400000}"#)?;
        let current_exe = fixture_artifact(root.path())?;

        let shared = root.path().join("shared");
        let prior = crate::store::Store::open(&shared, &legacy)?;
        prior.transaction(|_, _| Ok(()))?;
        let competing = br#"{"host":"test-host","capacity_units":1,"maximum_units":1,"cargo_build_jobs":8,"rust_test_threads":8}"#;
        std::fs::write(shared.join("policy.json"), competing)?;
        // A new binary may already have opened status before installation,
        // rewriting the old config_path. Divergence must require an explicit choice.
        crate::store::Store::open(&shared, &shared.join("policy.json"))?
            .transaction(|_, _| Ok(()))?;
        let refused = install_tools_with_measurement(&home, &current_exe, None, &shared, || {
            Ok(Config::default())
        });
        assert!(refused.is_err_and(|error| error.message.contains("policy divergence")));
        assert_eq!(std::fs::read(shared.join("policy.json"))?, competing);
        // The fixture operator chooses the durable values and explicitly relinks.
        let durable = home.join(".ix/ix-build/policy.json");
        create_private_dir(&home.join(".ix/ix-build"))?;
        std::fs::write(&durable, std::fs::read(&legacy)?)?;
        std::fs::remove_file(shared.join("policy.json"))?;
        symlink(&durable, shared.join("policy.json"))?;
        install_tools_with_measurement(&home, &current_exe, None, &shared, || {
            let mut config: Config =
                serde_json::from_str(include_str!("../policy.example.json"))
                    .map_err(|error| Error::new(ErrorCode::Configuration, error.to_string()))?;
            config.host = "test-host".to_owned();
            config.capacity_units = 4;
            config.maximum_units = 4;
            config.validate()?;
            Ok(config)
        })?;

        let binary = home.join(".local/bin/ix-build");
        let policy_path = home.join(".ix/ix-build/policy.json");
        let shim = home.join(".local/lib/ix-build/shims/cargo");
        let record = home.join(".local/share/dev-tools/installed.json");
        assert_eq!(std::fs::read(&binary)?, std::fs::read(&current_exe)?);
        assert_eq!(
            std::fs::metadata(&binary)?.permissions().mode() & 0o111,
            0o111
        );
        assert_eq!(std::fs::read_link(&shim)?, binary.canonicalize()?);
        let policy = Config::read(&policy_path)?;
        assert!(!shared.join("policy.before-host-migration.json").exists());
        assert_eq!(legacy.canonicalize()?, policy_path.canonicalize()?);
        // A scheduler retaining the old Store path can still read and commit.
        prior.transaction(|_, _| Ok(()))?;
        assert_eq!(policy.cargo_build_jobs, Some(4));
        assert_eq!(policy.rust_test_threads, Some(4));
        assert_eq!(policy.disk_reserve_bytes, 100_000_000_000);
        assert_eq!(policy.hold_ms, 5_400_000);
        assert_eq!(policy.priority_classes.get("arch-test"), Some(&2));
        assert_eq!(policy.priority_classes.get("kani"), Some(&0));
        let profile = std::fs::read_to_string(home.join(".zshrc"))?;
        assert!(profile.contains(".local/lib/ix-build/shims"));
        let saved_record: InstalledRecord = serde_json::from_slice(&std::fs::read(&record)?)?;
        assert_eq!(saved_record.ix_build_version, env!("CARGO_PKG_VERSION"));

        let first_modified = [
            std::fs::metadata(&binary)?.modified()?,
            std::fs::metadata(&policy_path)?.modified()?,
            std::fs::metadata(&record)?.modified()?,
            std::fs::metadata(home.join(".zshrc"))?.modified()?,
        ];
        install_tools_with_measurement(&home, &current_exe, None, &shared, || {
            Err(Error::new(
                ErrorCode::State,
                "existing policy should prevent another measurement",
            ))
        })?;
        let second_modified = [
            std::fs::metadata(&binary)?.modified()?,
            std::fs::metadata(&policy_path)?.modified()?,
            std::fs::metadata(&record)?.modified()?,
            std::fs::metadata(home.join(".zshrc"))?.modified()?,
        ];
        assert_eq!(first_modified, second_modified);
        Ok(())
    }
}

fn textfile_from_arguments(arguments: &[String]) -> Option<PathBuf> {
    if !arguments
        .first()
        .and_then(|s| Path::new(s).file_name())
        .is_some_and(|s| s == "node_exporter")
    {
        return None;
    }
    arguments.iter().enumerate().find_map(|(i, arg)| {
        let value = arg
            .strip_prefix("--collector.textfile.directory=")
            .map(str::to_owned)
            .or_else(|| {
                (arg == "--collector.textfile.directory")
                    .then(|| arguments.get(i + 1).cloned())
                    .flatten()
            })?;
        let path = PathBuf::from(value);
        path.is_absolute().then_some(path)
    })
}
fn detect_textfile_directory() -> Result<PathBuf> {
    use sysinfo::{ProcessRefreshKind, RefreshKind, System};
    let system = System::new_with_specifics(
        RefreshKind::nothing().with_processes(ProcessRefreshKind::everything().without_tasks()),
    );
    let directories: std::collections::BTreeSet<_> = system
        .processes()
        .values()
        .filter_map(|p| {
            textfile_from_arguments(
                &p.cmd()
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    if directories.len() != 1 {
        return Err(Error::new(
            ErrorCode::Configuration,
            "expected exactly one node_exporter --collector.textfile.directory; start node_exporter with an absolute textfile directory",
        ));
    }
    directories.into_iter().next().ok_or_else(|| {
        Error::new(
            ErrorCode::Configuration,
            "node_exporter textfile directory unavailable",
        )
    })
}
fn install_monitoring(
    home: &Path,
    binary: &Path,
    state: &Path,
    config: &Path,
    textfile: &Path,
) -> Result<()> {
    let units = [
        (
            "ix-build-metrics.service",
            include_str!("../monitoring/ix-build-metrics.service"),
        ),
        (
            "ix-build-metrics.timer",
            include_str!("../monitoring/ix-build-metrics.timer"),
        ),
        (
            "ix-build-prune.service",
            include_str!("../monitoring/ix-build-prune.service"),
        ),
        (
            "ix-build-prune.timer",
            include_str!("../monitoring/ix-build-prune.timer"),
        ),
    ];
    let plists = [
        (
            "com.agent-ix.ix-build-metrics.plist",
            include_str!("../monitoring/com.agent-ix.ix-build-metrics.plist"),
        ),
        (
            "com.agent-ix.ix-build-prune.plist",
            include_str!("../monitoring/com.agent-ix.ix-build-prune.plist"),
        ),
    ];
    let (directory, files) = if cfg!(target_os = "macos") {
        (home.join("Library/LaunchAgents"), plists.as_slice())
    } else {
        (home.join(".config/systemd/user"), units.as_slice())
    };
    std::fs::create_dir_all(&directory)?;
    std::fs::create_dir_all(textfile)?;
    for (name, template) in files {
        let mut body = template.to_string();
        for (key, path) in [
            ("@BINARY@", binary),
            ("@STATE@", state),
            ("@CONFIG@", config),
            ("@OUTPUT@", &textfile.join("ix-build.prom")),
        ] {
            let value = path
                .to_str()
                .ok_or_else(|| Error::new(ErrorCode::Configuration, "non-UTF8 monitoring path"))?;
            // Quote systemd arguments; XML paths are escaped independently.
            let escaped = if cfg!(target_os = "macos") {
                value
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            } else {
                format!(
                    "\"{}\"",
                    value
                        .replace('\\', "\\\\")
                        .replace('\"', "\\\"")
                        .replace('%', "%%")
                )
            };
            body = body.replace(key, &escaped);
        }
        write_if_changed(&directory.join(name), body.as_bytes(), 0o644)?;
    }
    Ok(())
}

// Retire only the previous producer's units; queue supervisors are untouched.
fn retire_legacy_monitoring(home: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        let domain = format!("gui/{}", nix::unistd::getuid());
        for label in [
            "com.agent-ix.locked-build-metrics",
            "com.agent-ix.locked-build-prune",
            "com.agentix.locked-build-metrics",
        ] {
            let target = format!("{domain}/{label}");
            if Command::new("launchctl")
                .args(["print", &target])
                .output()?
                .status
                .success()
                && !Command::new("launchctl")
                    .args(["bootout", &target])
                    .status()?
                    .success()
            {
                return Err(Error::new(
                    ErrorCode::Configuration,
                    "legacy monitoring bootout failed",
                ));
            }
            remove_legacy_file(
                &home
                    .join("Library/LaunchAgents")
                    .join(format!("{label}.plist")),
            )?;
        }
    } else {
        for kind in ["metrics", "prune"] {
            let timer = format!("locked-build-{kind}.timer");
            let service = format!("locked-build-{kind}.service");
            let directory = home.join(".config/systemd/user");
            if (directory.join(&timer).exists() || directory.join(&service).exists())
                && !Command::new("systemctl")
                    .args(["--user", "disable", "--now", &timer, &service])
                    .status()?
                    .success()
            {
                return Err(Error::new(
                    ErrorCode::Configuration,
                    "legacy monitoring disable failed",
                ));
            }
            remove_legacy_file(&directory.join(timer))?;
            remove_legacy_file(&directory.join(service))?;
        }
    }
    Ok(())
}

fn remove_legacy_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn migrate_metric_file(directory: &Path) -> Result<()> {
    let old = directory.join("locked-build.prom");
    let new = directory.join("ix-build.prom");
    if old.try_exists()? {
        if new.try_exists()? {
            remove_legacy_file(&old)?;
        } else {
            std::fs::rename(old, new)?;
        }
    }
    Ok(())
}

fn activate_monitoring(home: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        let domain = format!("gui/{}", nix::unistd::getuid());
        for label in [
            "com.agent-ix.ix-build-metrics",
            "com.agent-ix.ix-build-prune",
        ] {
            let target = format!("{domain}/{label}");
            if Command::new("launchctl")
                .args(["print", &target])
                .output()?
                .status
                .success()
                && !Command::new("launchctl")
                    .args(["bootout", &target])
                    .status()?
                    .success()
            {
                return Err(Error::new(
                    ErrorCode::Configuration,
                    "launchctl monitoring bootout failed",
                ));
            }
            let status = Command::new("launchctl")
                .args(["bootstrap", &domain])
                .arg(
                    home.join("Library/LaunchAgents")
                        .join(format!("{label}.plist")),
                )
                .status()?;
            if !status.success() {
                return Err(Error::new(
                    ErrorCode::Configuration,
                    "launchctl monitoring bootstrap failed",
                ));
            }
        }
    } else {
        for args in [
            vec!["--user", "daemon-reload"],
            vec![
                "--user",
                "enable",
                "--now",
                "ix-build-metrics.timer",
                "ix-build-prune.timer",
            ],
        ] {
            if !Command::new("systemctl").args(args).status()?.success() {
                return Err(Error::new(
                    ErrorCode::Configuration,
                    "systemd monitoring installation failed",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod monitoring_tests {
    use super::*;
    /// Trace: FR-015-AC-5, FR-015-AC-10. Provenance: SWM-431.
    #[test]
    fn metric_file_migration_keeps_a_single_collector_file() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(
            root.path().join("locked-build.prom"),
            b"ix_build_busy_units 1\n",
        )?;
        migrate_metric_file(root.path())?;
        assert_eq!(
            std::fs::read(root.path().join("ix-build.prom"))?,
            b"ix_build_busy_units 1\n"
        );
        std::fs::write(root.path().join("locked-build.prom"), b"stale")?;
        migrate_metric_file(root.path())?;
        migrate_metric_file(root.path())?;
        assert_eq!(
            std::fs::read(root.path().join("ix-build.prom"))?,
            b"ix_build_busy_units 1\n"
        );
        assert!(!root.path().join("locked-build.prom").exists());
        Ok(())
    }
    /// Trace: FR-015-AC-5, FR-015-AC-10
    #[test]
    fn telemetry_install_uses_detected_exporter_path_and_safe_schedules() -> Result<()> {
        assert_eq!(
            textfile_from_arguments(&[
                "/usr/bin/node_exporter".into(),
                "--collector.textfile.directory=/home/builder/textfile".into()
            ]),
            Some(PathBuf::from("/home/builder/textfile"))
        );
        assert_eq!(
            textfile_from_arguments(&[
                "node_exporter".into(),
                "--collector.textfile.directory".into(),
                "/tmp/textfile".into()
            ]),
            Some(PathBuf::from("/tmp/textfile"))
        );
        assert!(textfile_from_arguments(&["node_exporter".into()]).is_none());
        assert!(
            textfile_from_arguments(&[
                "other".into(),
                "--collector.textfile.directory=/tmp".into()
            ])
            .is_none()
        );
        let root = tempfile::tempdir()?;
        let home = root.path().join("home & space");
        let textfile = root.path().join("canonical textfile");
        install_monitoring(
            &home,
            &home.join("bin/ix-build"),
            &home.join("state"),
            &home.join("policy.json"),
            &textfile,
        )?;
        if cfg!(target_os = "macos") {
            for file in [
                "com.agent-ix.ix-build-metrics.plist",
                "com.agent-ix.ix-build-prune.plist",
            ] {
                let path = home.join("Library/LaunchAgents").join(file);
                let text = std::fs::read_to_string(&path)?;
                assert!(!text.contains('@'));
                assert!(text.contains("<key>Nice</key><integer>19</integer>"));
                assert!(text.contains("LowPriorityIO"));
                assert!(text.contains("Background"));
                let checked = Command::new("plutil").arg("-lint").arg(path).output()?;
                assert!(
                    checked.status.success(),
                    "{}",
                    String::from_utf8_lossy(&checked.stdout)
                );
            }
            let metric = std::fs::read_to_string(
                home.join("Library/LaunchAgents/com.agent-ix.ix-build-metrics.plist"),
            )?;
            assert!(metric.contains(&format!("{}/ix-build.prom", textfile.display())));
            assert!(metric.contains("<integer>15</integer>"));
        } else {
            let metric = std::fs::read_to_string(
                home.join(".config/systemd/user/ix-build-metrics.service"),
            )?;
            assert!(metric.contains("Nice=19"));
            assert!(metric.contains("IOSchedulingClass=idle"));
            assert!(metric.contains("CPUWeight=10"));
            assert!(metric.contains("TimeoutStartSec=70"));
            assert!(metric.contains(&format!("\"{}/ix-build.prom\"", textfile.display())));
        }
        Ok(())
    }
}
