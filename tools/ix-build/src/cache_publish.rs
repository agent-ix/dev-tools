// SPDX-License-Identifier: MIT
//! Opt-in main publication, using kache's own filesystem transport and formats.

use std::ffi::OsString;
use std::io::{Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{CachePolicy, CachePublish};
use crate::error::{Error, ErrorCode, Result};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const OUTPUT_LIMIT: u64 = 1_048_576;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Intent {
    pub recorded: bool,
    pub captured: bool,
    pub local_only: bool,
    pub read_only: bool,
    pub incremental: bool,
    pub source: Option<Source>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Source {
    root: PathBuf,
    #[serde(default)]
    manifest: Option<PathBuf>,
    #[serde(default)]
    workspace_manifest: Option<PathBuf>,
    commit: String,
    main_ref: String,
    tree_stamp: String,
}

/// State of an optional cache publication.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PublicationStatus {
    /// The build is collecting artifacts for a possible push.
    Pending,
    /// Policy or build/source evidence prevented publication.
    Skipped,
    /// Kache completed synchronization successfully.
    Published,
    /// Optional publication failed without changing the build result.
    Failed,
}

/// Why publication was attempted or skipped.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PublicationReason {
    /// Main source checks passed.
    CleanMain,
    /// Original request, source or host restrictions did not permit writes.
    NotEligible,
    /// The managed filesystem profile could not be used.
    ConfigUnavailable,
    /// The optional wrapper could not be selected or prepared.
    WrapperUnavailable,
    /// The underlying build did not succeed.
    BuildFailed,
    /// Source identity changed after submission or during the build.
    SourceChanged,
    /// Kache's push failed or exceeded its time/output bound.
    PushUnavailable,
    /// The lease has insufficient remaining time for optional publication.
    LeaseBudget,
    /// Supervision ended before the publication helper completed.
    Interrupted,
}

/// Observable optional-publication outcome, independent of the build exit code.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    /// `skipped`, `published`, `failed`, or `pending`.
    pub status: PublicationStatus,
    /// Bounded decision reason; never command output or credentials.
    pub reason: PublicationReason,
    /// Verified source revision, when one was captured.
    pub source_commit: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    command: Vec<String>,
    cwd: PathBuf,
    binary: PathBuf,
    config: PathBuf,
    intent: Intent,
    main_ref: String,
    host_allowed: bool,
    timeout_secs: u64,
    work: PathBuf,
    report: PathBuf,
    lease_deadline_ms: u64,
    socket: PathBuf,
}

fn endpoint_directory(identity: &Path) -> Result<PathBuf> {
    let root = Path::new("/tmp").canonicalize()?.join(format!(
        "ix-build-cache-{}",
        nix::unistd::geteuid().as_raw()
    ));
    let digest = format!(
        "{:x}",
        Sha256::digest(identity.as_os_str().as_encoded_bytes())
    );
    Ok(root.join(&digest[..32]))
}

/// Explicit runtime directories need a short private AF_UNIX endpoint.
pub(crate) fn endpoint(identity: &Path) -> Result<PathBuf> {
    let directory = endpoint_directory(identity)?;
    crate::writable::private_directory(directory.parent().ok_or_else(unavailable)?)?;
    let directory = crate::writable::private_directory(&directory)?;
    Ok(directory.join("d.sock"))
}

fn remove_empty_endpoint(identity: &Path) {
    if let Ok(directory) = endpoint_directory(identity) {
        // A live socket or any other entry prevents removal.
        let _ = std::fs::remove_dir(directory);
    }
}

/// Full Git ref-name syntax, shared by policy validation and source probes.
pub(crate) fn valid_main_ref(name: &str) -> bool {
    name.starts_with("refs/")
        && name.len() <= 256
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && !name
            .bytes()
            .any(|b| b <= 32 || b == 127 || b"~^:?*[\\".contains(&b))
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

fn truth(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Capture before queuing. Old requests and later policy changes cannot grant writes.
/// Provenance: SWM-473.
pub(crate) fn capture(policy: Option<&CachePolicy>, cwd: &Path, args: &[String]) -> Intent {
    let local_only = truth("KACHE_LOCAL_ONLY");
    let read_only = truth("KACHE_REMOTE_READONLY");
    let policy = policy.filter(|p| p.shared_enabled() && p.publish == CachePublish::AutoMain);
    Intent {
        recorded: true,
        captured: policy.is_some(),
        local_only,
        read_only,
        incremental: truth("CARGO_INCREMENTAL"),
        source: policy
            .filter(|_| !local_only && !read_only)
            .and_then(|p| source(cwd, args, &p.main_ref).ok()),
    }
}

fn git(cwd: &Path, args: &[&str], deadline: Instant) -> Result<String> {
    let mut command = Command::new("git");
    command
        .env_clear()
        .current_dir(cwd)
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
        ])
        .args(args);
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let output = capture_output(&mut command, deadline)?;
    String::from_utf8(output).map_err(|_| unavailable())
}

fn source(cwd: &Path, args: &[String], main_ref: &str) -> Result<Source> {
    let os: Vec<OsString> = args.iter().map(Into::into).collect();
    if !matches!(
        crate::sample::cargo_subcommand(&os, "cargo"),
        Some("build" | "test" | "check")
    ) {
        return Err(unavailable());
    }
    if ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"]
        .iter()
        .any(|k| std::env::var_os(k).is_some())
    {
        return Err(unavailable());
    }
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let root = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"], deadline)?.trim());
    let root = root.canonicalize()?;
    let mut manifest_argument = None;
    let mut before_separator = args.iter().take_while(|s| s.as_str() != "--").skip(1);
    while let Some(arg) = before_separator.next() {
        if arg == "--config"
            || arg.starts_with("--config=")
            || arg.starts_with("-C")
            || arg == "--directory"
            || arg.starts_with("--directory=")
            || arg.starts_with("-Z")
        {
            return Err(unavailable());
        }
        let manifest = if arg == "--manifest-path" {
            Some(before_separator.next().ok_or_else(unavailable)?.as_str())
        } else {
            arg.strip_prefix("--manifest-path=")
        };
        if let Some(manifest) = manifest {
            if manifest_argument.replace(manifest).is_some() {
                return Err(unavailable());
            }
        }
    }
    if !valid_main_ref(main_ref) {
        return Err(unavailable());
    }
    git(&root, &["check-ref-format", main_ref], deadline)?;
    let main_object = git(
        &root,
        &["show-ref", "--verify", "--hash", main_ref],
        deadline,
    )?;
    let main = git(
        &root,
        &[
            "rev-parse",
            "--verify",
            &format!("{}^{{commit}}", main_object.trim()),
        ],
        deadline,
    )?;
    let commit = git(&root, &["rev-parse", "--verify", "HEAD^{commit}"], deadline)?
        .trim()
        .to_owned();
    let manifest = locate_manifest(cwd, args, manifest_argument, false, deadline)?;
    let workspace_manifest = locate_manifest(cwd, args, manifest_argument, true, deadline)?;
    for path in [&manifest, &workspace_manifest] {
        let parent = path.parent().ok_or_else(unavailable)?;
        let manifest_root =
            PathBuf::from(git(parent, &["rev-parse", "--show-toplevel"], deadline)?.trim());
        if !path.starts_with(&root) || manifest_root.canonicalize()? != root {
            return Err(unavailable());
        }
    }
    if commit != main.trim()
        || !git(
            &root,
            &[
                "status",
                "--porcelain=v1",
                "--untracked-files=normal",
                "--ignore-submodules=none",
            ],
            deadline,
        )?
        .is_empty()
    {
        return Err(unavailable());
    }
    let files = git(&root, &["ls-files", "--cached", "-z"], deadline)?;
    let mut stamp = Sha256::new();
    for name in files.split('\0').filter(|s| !s.is_empty()) {
        if Instant::now() >= deadline {
            return Err(unavailable());
        }
        let metadata = std::fs::symlink_metadata(root.join(name))?;
        stamp.update(name.as_bytes());
        stamp.update([0]);
        for n in [
            metadata.dev(),
            metadata.ino(),
            metadata.size(),
            metadata.mode() as u64,
            metadata.mtime() as u64,
            metadata.mtime_nsec() as u64,
            metadata.ctime() as u64,
            metadata.ctime_nsec() as u64,
        ] {
            stamp.update(n.to_le_bytes());
        }
    }
    Ok(Source {
        root,
        manifest: Some(manifest),
        workspace_manifest: Some(workspace_manifest),
        commit,
        main_ref: main_ref.to_owned(),
        tree_stamp: format!("{:x}", stamp.finalize()),
    })
}

fn locate_manifest(
    cwd: &Path,
    args: &[String],
    manifest: Option<&str>,
    workspace: bool,
    deadline: Instant,
) -> Result<PathBuf> {
    let mut command = Command::new(args.first().ok_or_else(unavailable)?);
    command
        .current_dir(cwd)
        // The Cargo shim must only exec real Cargo for this read-only probe.
        .env("IX_BUILD_LEASE", "1")
        .env("RUSTUP_AUTO_INSTALL", "0");
    if let Some(toolchain) = args.get(1).filter(|arg| arg.starts_with('+')) {
        command.arg(toolchain);
    }
    command.args(["locate-project", "--message-format", "plain"]);
    if workspace {
        command.arg("--workspace");
    }
    if let Some(manifest) = manifest {
        command.args(["--manifest-path", manifest]);
    }
    let bytes = capture_output(&mut command, deadline)?;
    let text = String::from_utf8(bytes).map_err(|_| unavailable())?;
    Path::new(text.trim()).canonicalize().map_err(Into::into)
}

fn unavailable() -> Error {
    Error::new(ErrorCode::State, "cache publication unavailable")
}

/// Run bounded probes/transfers inside the existing supervised process group.
fn capture_output(command: &mut Command, deadline: Instant) -> Result<Vec<u8>> {
    if Instant::now() >= deadline {
        return Err(unavailable());
    }
    let mut output = tempfile::tempfile()?;
    let errors = tempfile::tempfile()?;
    command
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(errors.try_clone()?);
    let mut child = command.spawn()?;
    let mut reaped = false;
    let result = (|| {
        loop {
            if output.metadata()?.len() > OUTPUT_LIMIT
                || errors.metadata()?.len() > OUTPUT_LIMIT
                || Instant::now() >= deadline
            {
                return Err(unavailable());
            }
            if let Some(status) = child.try_wait()? {
                reaped = true;
                return if status.success() {
                    Ok(())
                } else {
                    Err(unavailable())
                };
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })();
    if !reaped {
        let _ = child.kill();
        let _ = child.wait();
    }
    result?;
    output.rewind()?;
    let mut bytes = Vec::new();
    output.take(OUTPUT_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > OUTPUT_LIMIT {
        return Err(unavailable());
    }
    Ok(bytes)
}

/// Prepare a supervised helper only for explicit auto-main policy.
pub(crate) fn launch(
    store: &crate::store::Store,
    request: &crate::model::Request,
    config: &crate::config::Config,
    binary: &Path,
    command: Vec<String>,
) -> Result<Option<(String, Vec<String>)>> {
    let policy = &config.cache;
    if !policy.shared_enabled() || policy.publish != CachePublish::AutoMain {
        return Ok(None);
    }
    let Some(profile) = policy.publish_config.clone() else {
        return Ok(None);
    };
    let directory = &store.path;
    let id = &request.id.0;
    let plan_path = directory.join(format!("{id}.cache-plan.json"));
    let plan = Plan {
        command,
        cwd: request.cwd.clone(),
        binary: binary.to_owned(),
        config: profile,
        intent: request.cache_intent.clone(),
        main_ref: policy.main_ref.clone(),
        host_allowed: policy.publisher_hosts.is_empty()
            || policy.publisher_hosts.iter().any(|h| h == &config.host),
        timeout_secs: policy.push_timeout_secs,
        work: directory.join("cache-publish").join(id),
        report: directory.join(format!("{id}.cache-publication.json")),
        lease_deadline_ms: request
            .started_clock_ms
            .unwrap_or(0)
            .saturating_add(config.hold_ms),
        socket: endpoint(&directory.join("cache-publish").join(id))?,
    };
    if let Err(error) = (|| {
        crate::writable::publish_file(&plan_path, &serde_json::to_vec(&plan)?, true)?;
        Ok::<_, Error>(())
    })() {
        remove_empty_endpoint(&plan.work);
        return Err(error);
    }
    let exe = std::env::current_exe()?;
    Ok(Some((
        exe.to_string_lossy().into_owned(),
        vec!["cache-run".into(), plan_path.to_string_lossy().into_owned()],
    )))
}

pub(crate) fn observation(directory: &Path, id: &str) -> Option<Publication> {
    let file = std::fs::File::open(directory.join(format!("{id}.cache-publication.json"))).ok()?;
    serde_json::from_reader(file.take(8192)).ok()
}

/// Terminal cleanup also covers helpers interrupted before their own cleanup.
pub(crate) fn cleanup_request(directory: &Path, id: &str) {
    let path = directory.join(format!("{id}.cache-plan.json"));
    let plan = std::fs::File::open(path)
        .ok()
        .and_then(|f| serde_json::from_reader::<_, Plan>(f.take(OUTPUT_LIMIT)).ok());
    if let Some(plan) = plan.filter(|p| {
        endpoint_directory(&p.work).is_ok_and(|directory| p.socket == directory.join("d.sock"))
            && p.work == directory.join("cache-publish").join(id)
            && p.report == directory.join(format!("{id}.cache-publication.json"))
    }) {
        let config = plan.work.join("kache.toml");
        if config.is_file() {
            if observation(directory, id).is_none_or(|p| p.status == PublicationStatus::Pending) {
                plan.record(PublicationStatus::Skipped, PublicationReason::Interrupted);
            }
            plan.cleanup(&config);
        } else {
            let _ = std::fs::remove_dir(&plan.work);
            remove_empty_endpoint(&plan.work);
        }
    }
}

impl Plan {
    fn profile(&self) -> Result<toml_edit::DocumentMut> {
        let file = std::fs::File::open(&self.config)?;
        let mut text = String::new();
        file.take(OUTPUT_LIMIT + 1).read_to_string(&mut text)?;
        if text.len() as u64 > OUTPUT_LIMIT {
            return Err(unavailable());
        }
        let document: toml_edit::DocumentMut = text.parse().map_err(|_| unavailable())?;
        let cache = document
            .get("cache")
            .and_then(toml_edit::Item::as_table)
            .ok_or_else(unavailable)?;
        for name in ["local_only", "remote_readonly"] {
            if cache.get(name).is_some_and(|v| v.as_bool().is_none()) {
                return Err(unavailable());
            }
        }
        let remote = cache
            .get("remote")
            .and_then(toml_edit::Item::as_table)
            .ok_or_else(unavailable)?;
        if remote
            .get("type")
            .is_some_and(|v| v.as_str() != Some("filesystem"))
            || !remote
                .get("path")
                .and_then(toml_edit::Item::as_str)
                .is_some_and(|v| Path::new(v).is_absolute())
        {
            return Err(unavailable());
        }
        Ok(document)
    }

    fn reader_config(&self) -> Result<(PathBuf, PathBuf)> {
        let mut doc = self.profile()?;
        doc["cache"]["remote_readonly"] = toml_edit::value(true);
        if self.intent.local_only || !self.intent.recorded {
            doc["cache"]["local_only"] = toml_edit::value(true);
        }
        let key = format!("{:x}", Sha256::digest(doc.to_string().as_bytes()));
        let parent = self
            .work
            .parent()
            .and_then(Path::parent)
            .ok_or_else(unavailable)?;
        let directory = parent.join("cache-readers").join(key);
        std::fs::create_dir_all(&directory)?;
        doc["cache"]["runtime_dir"] =
            toml_edit::value(directory.join("runtime").to_string_lossy().as_ref());
        let path = directory.join("kache.toml");
        crate::writable::publish_file(&path, doc.to_string().as_bytes(), true)?;
        let socket = endpoint(&directory)?;
        crate::writable::publish_file(
            &path.with_extension("socket"),
            socket.as_os_str().as_encoded_bytes(),
            true,
        )?;
        Ok((path, socket))
    }
    fn record(&self, status: PublicationStatus, reason: PublicationReason) {
        let record = Publication {
            status,
            reason,
            source_commit: self.intent.source.as_ref().map(|s| s.commit.clone()),
        };
        if let Ok(bytes) = serde_json::to_vec(&record) {
            let _ = crate::writable::publish_file(&self.report, &bytes, true);
        }
        eprintln!("cache_publication status={status:?} reason={reason:?}");
    }

    fn eligible(&self) -> bool {
        self.intent.recorded
            && self.intent.captured
            && !self.intent.incremental
            && !truth("CARGO_INCREMENTAL")
            && !self.intent.local_only
            && !self.intent.read_only
            && self.host_allowed
            && self.intent.source.as_ref().is_some_and(|expected| {
                expected.manifest.is_some()
                    && expected.workspace_manifest.is_some()
                    && expected.main_ref == self.main_ref
                    && source(&self.cwd, &self.command, &self.main_ref)
                        .as_ref()
                        .ok()
                        == Some(expected)
            })
    }

    fn isolated_config(&self) -> Result<PathBuf> {
        let mut document = self.profile()?;
        let cache = document
            .get("cache")
            .and_then(toml_edit::Item::as_table)
            .ok_or_else(unavailable)?;
        if cache.get("local_only").and_then(toml_edit::Item::as_bool) == Some(true)
            || cache
                .get("remote_readonly")
                .and_then(toml_edit::Item::as_bool)
                == Some(true)
        {
            return Err(unavailable());
        }
        std::fs::create_dir_all(&self.work)?;
        for (name, value) in [
            ("local_store", self.work.join("store")),
            ("runtime_dir", self.work.join("runtime")),
        ] {
            document["cache"][name] = toml_edit::value(value.to_string_lossy().as_ref());
        }
        document["cache"]["local_only"] = toml_edit::value(false);
        document["cache"]["remote_readonly"] = toml_edit::value(true);
        document["cache"]["seed_new_targets"] = toml_edit::value(false);
        document["cache"]["adaptive_incremental"] = toml_edit::value(false);
        if let Some(cache) = document["cache"].as_table_mut() {
            cache.insert("volumes", toml_edit::Item::Table(toml_edit::Table::new()));
            cache.insert("readonly_store", toml_edit::value(""));
        }
        let path = self.work.join("kache.toml");
        crate::writable::publish_file(&path, document.to_string().as_bytes(), true)?;
        crate::writable::publish_file(
            &path.with_extension("socket"),
            self.socket.as_os_str().as_encoded_bytes(),
            true,
        )?;
        Ok(path)
    }

    fn kache(&self, config: &Path) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .env("KACHE_CONFIG", config)
            .env("KACHE_CACHE_DIR", self.work.join("store"))
            .env("KACHE_RUNTIME_DIR", self.work.join("runtime"))
            .env("KACHE_LOCAL_ONLY", "false")
            .env("KACHE_READONLY_STORE", "")
            .env("KACHE_SOCKET_PATH", &self.socket);
        command
    }

    fn push(&self, config: &Path) -> Result<()> {
        let cwd = self.socket.parent().ok_or_else(unavailable)?;
        require_manifest_free(cwd)?;
        let file = std::fs::read_to_string(config)?;
        let mut doc: toml_edit::DocumentMut = file.parse().map_err(|_| unavailable())?;
        doc["cache"]["remote_readonly"] = toml_edit::value(false);
        let push_config = self.work.join("push.toml");
        crate::writable::publish_file(&push_config, doc.to_string().as_bytes(), true)?;
        let mut command = self.kache(&push_config);
        // Verified outside Cargo ancestry: sync includes captured dependencies too.
        command
            .current_dir(cwd)
            .env("KACHE_REMOTE_READONLY", "0")
            .args(["sync", "--push"]);
        let remaining = self
            .lease_deadline_ms
            .saturating_sub(crate::runtime::clock_ms()?)
            .saturating_sub(10_000);
        let budget = Duration::from_secs(self.timeout_secs).min(Duration::from_millis(remaining));
        capture_output(&mut command, Instant::now() + budget)?;
        Ok(())
    }

    fn cleanup(&self, config: &Path) {
        let mut stop = self.kache(config);
        stop.env("KACHE_REMOTE_READONLY", "1")
            .args(["daemon", "stop"]);
        if capture_output(&mut stop, Instant::now() + Duration::from_secs(5)).is_ok() {
            let _ = std::fs::remove_dir_all(&self.work);
            remove_empty_endpoint(&self.work);
        } else {
            eprintln!("cache_publication cleanup=pending");
        }
    }
}

fn require_manifest_free(cwd: &Path) -> Result<()> {
    for directory in cwd.canonicalize()?.ancestors() {
        if directory.join("Cargo.toml").try_exists()? {
            return Err(unavailable());
        }
    }
    Ok(())
}

fn publication_budget(deadline: u64, clock: Result<u64>) -> bool {
    clock.is_ok_and(|now| deadline.saturating_sub(now) > 12_000)
}

pub(crate) fn record_unavailable(
    directory: &Path,
    id: &str,
    intent: &Intent,
    reason: PublicationReason,
) {
    let publication = Publication {
        status: PublicationStatus::Skipped,
        reason,
        source_commit: intent.source.as_ref().map(|source| source.commit.clone()),
    };
    if let Ok(bytes) = serde_json::to_vec(&publication) {
        let _ = crate::writable::publish_file(
            &directory.join(format!("{id}.cache-publication.json")),
            &bytes,
            true,
        );
    }
    eprintln!("cache_publication status=Skipped reason={reason:?}");
}

/// Execute and publish inside the original command's memory/time/cancellation lease.
pub(crate) fn run(path: &Path) -> Result<i32> {
    let file = std::fs::File::open(path)?;
    let plan: Plan = serde_json::from_reader(file.take(OUTPUT_LIMIT))?;
    let Some(program) = plan.command.first() else {
        return Err(unavailable());
    };
    let candidate = plan.eligible();
    let config = candidate.then(|| plan.isolated_config()).transpose();
    let config = match config {
        Ok(v) => v,
        Err(_) => {
            plan.record(
                PublicationStatus::Skipped,
                PublicationReason::ConfigUnavailable,
            );
            None
        }
    };
    let mut command = Command::new(program);
    command
        .args(&plan.command[1..])
        .current_dir(&plan.cwd)
        .env("KACHE_REMOTE_READONLY", "1");
    if plan.intent.local_only || !plan.intent.recorded {
        command.env("KACHE_LOCAL_ONLY", "true");
    }
    if let Some(config) = &config {
        for (key, value) in plan.kache(config).get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        command
            .env("CARGO_INCREMENTAL", "0")
            .env("KACHE_REMOTE_READONLY", "1");
        plan.record(PublicationStatus::Pending, PublicationReason::CleanMain);
    } else {
        if let Ok((reader, socket)) = plan.reader_config() {
            command
                .env("KACHE_CONFIG", reader)
                .env_remove("KACHE_RUNTIME_DIR")
                .env("KACHE_SOCKET_PATH", socket);
        } else {
            command
                .env("KACHE_LOCAL_ONLY", "true")
                .env("RUSTC_WRAPPER", "");
        }
        if !candidate {
            plan.record(PublicationStatus::Skipped, PublicationReason::NotEligible);
        }
    }
    let status = command.status()?;
    if let Some(config) = &config {
        if !status.success() {
            plan.record(PublicationStatus::Skipped, PublicationReason::BuildFailed);
        } else if !publication_budget(plan.lease_deadline_ms, crate::runtime::clock_ms()) {
            plan.record(PublicationStatus::Skipped, PublicationReason::LeaseBudget);
        } else if !plan.eligible() {
            plan.record(PublicationStatus::Skipped, PublicationReason::SourceChanged);
        } else if plan.push(config).is_ok() {
            plan.record(PublicationStatus::Published, PublicationReason::CleanMain);
        } else {
            plan.record(
                PublicationStatus::Failed,
                PublicationReason::PushUnavailable,
            );
        }
        if plan
            .lease_deadline_ms
            .saturating_sub(crate::runtime::clock_ms().unwrap_or(u64::MAX))
            > 6000
        {
            plan.cleanup(config);
        }
    } else {
        let _ = std::fs::remove_dir(&plan.work);
        remove_empty_endpoint(&plan.work);
    }
    if let Some(signal) = status.signal() {
        // Preserve signal identity for the outer supervisor, including cancellation.
        if let Ok(signal) = nix::sys::signal::Signal::try_from(signal) {
            let _ = nix::sys::signal::raise(signal);
        }
        return Ok(128 + signal);
    }
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests;
