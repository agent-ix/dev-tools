// SPDX-License-Identifier: MIT
//! Idempotent host setup and pinned tool-version checks.

mod runtime_check;

use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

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
) -> Result<()> {
    if crate::build_info::DIRTY != "false" {
        return Err(Error::new(
            ErrorCode::Configuration,
            "install-tools refuses a dirty or unverifiable source tree; commit the build inputs and rebuild from clean source",
        ));
    }
    let textfile_directory = std::cell::RefCell::new(None);
    let metrics_environment = std::cell::RefCell::new(String::new());
    let shared = crate::writable::default_state(Some(home))?;
    install_tools_owned(
        home,
        current_exe,
        search_path,
        &shared,
        owner,
        transfer_from,
        crate::build_info::COMMIT,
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
            install_monitoring(
                home,
                &home.join(".local/bin/ix-build"),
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
            activate_monitoring(home)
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
        measure_policy,
        || Ok(()),
        || Ok(()),
    )
}

/// Every step after the binary swap is idempotent; only the swap is journaled.
/// Trace: FR-011-AC-7. Provenance: SWM-444.
/// Implements: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-604.
#[allow(clippy::too_many_arguments)]
fn install_tools_owned(
    home: &Path,
    current_exe: &Path,
    search_path: Option<&OsStr>,
    shared: &Path,
    owner: &str,
    transfer_from: Option<&str>,
    source: &str,
    measure_policy: impl FnOnce() -> Result<Config>,
    prepare: impl FnOnce() -> Result<()>,
    finish: impl FnOnce() -> Result<()>,
) -> Result<()> {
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
    let config_dir = crate::writable::host_root(Some(home))?;
    let policy_path = config_dir.join("policy.json");
    let shared = crate::writable::private_directory(shared)?;
    let store = crate::store::Store {
        path: shared.clone(),
        config_path: policy_path.clone(),
    };
    let checked = transaction::Checked::new(store.clone())?;
    // Package installation and discovery cannot hold the publication locks.
    prepare()?;
    let measured_policy = if policy_path.exists() {
        None
    } else {
        Some(measure_policy()?)
    };
    let locked = checked.lock()?;
    let swapped = locked.swap(current_exe, &installed_path)?;
    store.publish_service_binary(&installed_path)?;
    crate::writable::install_host_namespace(&shared)?;
    let data_dir = home.join(".local/share/dev-tools");
    let shim_dir = home.join(".local/lib/ix-build/shims");
    create_private_dir(&config_dir)?;
    create_private_dir(&data_dir)?;
    create_private_dir(&shim_dir)?;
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
        crate::policy::baseline(&store, "install")?;
        provenance.publish()
    })?;
    verified.commit()?;

    println!("installed ix-build {}", env!("CARGO_PKG_VERSION"));
    println!("policy: {}", policy_path.display());
    println!("cargo shim: {}", shim_path.display());
    println!("binary: {}", installed_path.display());
    println!("version record: {}", record_path.display());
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
    let override_state = std::env::var_os("IX_BUILD_STATE").map(PathBuf::from);
    let state = crate::writable::state_path(
        state.or(override_state.as_deref()),
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
    )?;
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
        let root = crate::writable::host_root(Some(home))?;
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
mod tests {
    use super::*;

    // Install tests compare artifact bytes and never execute them.
    // Keep hashing/copying independent of the debug test executable's size.
    fn fixture_artifact(root: &Path) -> Result<PathBuf> {
        let artifact = root.join("candidate");
        std::fs::write(&artifact, b"candidate artifact\n")?;
        Ok(artifact)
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
            Config::read(&home.join(".ix/ix-build/policy.json"))?.target_root,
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
        // Preserve the exact bytes of an operator edit.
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
        assert_eq!(
            Config::read(&path)?.memory_budget_bytes,
            Some(52_000_000_000)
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
        assert!(store.queue_hold()?.is_none());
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
    /// Provenance: SWM-374. Trace: FR-011-AC-7
    #[test]
    fn host_install_creates_the_policy_shim_and_record_idempotently() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        std::fs::create_dir_all(&home)?;
        let current_exe = fixture_artifact(root.path())?;
        let shared = root.path().join("shared");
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
        assert_eq!(policy.host, "test-host");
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
fn install_monitoring(home: &Path, binary: &Path, textfile: &Path) -> Result<()> {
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
    /// Trace: FR-015-AC-5, FR-015-AC-10
    #[test]
    /// Trace: FR-018-AC-8.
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
        install_monitoring(&home, &home.join("bin/ix-build"), &textfile)?;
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
            for unit in ["ix-build-metrics.service", "ix-build-prune.service"] {
                let text = std::fs::read_to_string(home.join(".config/systemd/user").join(unit))?;
                assert!(
                    !text.contains("--state") && !text.contains("--config"),
                    "{unit} must use the host's own state and policy"
                );
            }
            assert!(metric.contains("Nice=19"));
            assert!(metric.contains("IOSchedulingClass=idle"));
            assert!(metric.contains("CPUWeight=10"));
            assert!(metric.contains("TimeoutStartSec=70"));
            assert!(metric.contains(&format!("\"{}/ix-build.prom\"", textfile.display())));
        }
        Ok(())
    }
}
