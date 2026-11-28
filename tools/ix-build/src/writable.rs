// SPDX-License-Identifier: MIT
//! Private host-wide fallback paths, independent of lane HOME and TMPDIR.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::error::{Error, ErrorCode, Result};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostNamespace {
    pub boot_id: String,
    pub pid_namespace: String,
}

pub(crate) fn install_host_namespace(shared: &Path) -> Result<()> {
    let (Some(boot_id), Some(pid_namespace)) =
        (crate::process::boot_id(), crate::process::pid_namespace()?)
    else {
        return Ok(());
    };
    let path = shared.join("host-namespace.json");
    let marker = HostNamespace {
        boot_id,
        pid_namespace,
    };
    publish_host_namespace(&path, &marker)
}

fn publish_host_namespace(path: &Path, marker: &HostNamespace) -> Result<()> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    match fs::read(path) {
        Ok(bytes) => {
            let existing: HostNamespace = serde_json::from_slice(&bytes)?;
            if existing.boot_id == marker.boot_id {
                return Ok(());
            }
            publish_file(path, &serde_json::to_vec(marker)?, true)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            publish_file(path, &serde_json::to_vec(marker)?, false)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(crate) fn is_installed_host_namespace(
    shared: &Path,
    boot_id: Option<&str>,
    namespace: Option<&str>,
) -> bool {
    fs::read(shared.join("host-namespace.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<HostNamespace>(&bytes).ok())
        .is_some_and(|marker| {
            Some(marker.boot_id.as_str()) == boot_id
                && Some(marker.pid_namespace.as_str()) == namespace
        })
}

pub(crate) fn host_root(home: Option<&Path>) -> PathBuf {
    let root = home.map_or_else(|| PathBuf::from(".ix"), |home| home.join(".ix"));
    existing_root(root.join("ix-build"), root.join("locked-build"))
}

pub(crate) fn validated_host_root(home: Option<&Path>) -> Result<PathBuf> {
    let root = home.map_or_else(|| PathBuf::from(".ix"), |home| home.join(".ix"));
    if !root.try_exists()? {
        return Ok(std::path::absolute(root.join("ix-build"))?);
    }
    namespace_path_at(
        &root.join("ix-build"),
        &root.join("locked-build"),
        // Host configuration may be readable by others or mounted read-only;
        // it must remain owned and cannot be writable by group/other users.
        &[0o500, 0o550, 0o555, 0o700, 0o750, 0o755],
    )
}

/// Keep policy on durable storage, recovering the former temporary-file alias.
/// Trace: FR-011-AC-7. Provenance: SWM-444.
pub(crate) fn durable_policy(path: &Path, state: &Path) -> Result<PathBuf> {
    let temporary = state.join("policy.json");
    let is_link = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink());
    let mut migrated = false;
    if path.try_exists()? {
        if is_link {
            // Resolve relative paths before moving the file's directory.
            publish_file(path, &relocated_policy(&path.canonicalize()?)?, true)?;
            migrated = true;
        } else {
            crate::config::Config::read(path)?;
        }
    } else if temporary.try_exists()? {
        publish_file(
            path,
            &relocated_policy(&temporary.canonicalize()?)?,
            is_link,
        )?;
        migrated = true;
    } else if is_link {
        // The old /tmp target can disappear at reboot. Allow first-use policy
        // creation to publish a durable regular file in its place.
        fs::remove_file(path)?;
    }
    if migrated && let Some(parent) = path.parent() {
        // Persist the file entry and the HOME/.ix/config directory entries
        // before publishing an alias that already-running callers will follow.
        for directory in parent.ancestors().take(3) {
            std::fs::File::open(directory)?.sync_all()?;
        }
    }
    let same_directory = path
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .zip(state.canonicalize().ok())
        .is_some_and(|(parent, shared)| parent == shared);
    let same_file = temporary
        .canonicalize()
        .ok()
        .zip(path.canonicalize().ok())
        .is_some_and(|(old, durable)| old == durable);
    if state.is_dir() && !same_directory && !same_file {
        // Already-running schedulers may retain the old temporary config path.
        // Keep their next admission read on the same durable policy.
        if !migrated && temporary.try_exists()? && fs::read(&temporary)? != fs::read(path)? {
            publish_file(
                &state.join("policy.before-host-migration.json"),
                &fs::read(&temporary)?,
                false,
            )?;
        }
        let next = state.join(format!(".policy-alias-{}.next", crate::store::random_id()?));
        std::os::unix::fs::symlink(std::path::absolute(path)?, &next)?;
        let result = fs::rename(&next, &temporary);
        let _ = fs::remove_file(next);
        result?;
        std::fs::File::open(state)?.sync_all()?;
    }
    Ok(path.to_owned())
}

/// Preserve configured fields for legacy readers; only relative paths need rewriting.
/// Trace: FR-011-AC-7. Provenance: SWM-436, SWM-444.
fn relocated_policy(source: &Path) -> Result<Vec<u8>> {
    let bytes = fs::read(source)?;
    let config = crate::config::Config::from_slice(source, &bytes)?;
    let resolved = serde_json::to_value(config)?;
    let mut raw: serde_json::Value = serde_json::from_slice(&bytes)?;
    let mut changed = false;
    // The omitted default is '.', whose meaning also moves with the policy.
    if raw.get("disk_path").is_none() {
        raw["disk_path"] = resolved["disk_path"].clone();
        changed = true;
    }
    for key in ["disk_path", "sample_file", "target_root", "real_cargo"] {
        if raw
            .get(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| Path::new(value).is_relative())
        {
            raw[key] = resolved[key].clone();
            changed = true;
        }
    }
    if let Some(cache) = raw.get_mut("cache") {
        for key in ["executable", "remote_report_file", "remote_status_file"] {
            if cache
                .get(key)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|value| Path::new(value).is_relative())
            {
                cache[key] = resolved["cache"][key].clone();
                changed = true;
            }
        }
    }
    if changed {
        Ok(serde_json::to_vec_pretty(&raw)?)
    } else {
        Ok(bytes)
    }
}

// Until install-tools publishes the new alias, use the existing namespace.
// Never open a second queue or lose the recorded rollout owner during upgrade.
fn existing_root(new: PathBuf, old: PathBuf) -> PathBuf {
    if !new.exists() && old.exists() {
        old
    } else {
        new
    }
}

pub(crate) fn publish_file(path: &Path, bytes: &[u8], force: bool) -> Result<bool> {
    use std::io::Write;
    publish_file_with(path, force, |file| file.write_all(bytes))
}

fn publish_file_with(
    path: &Path,
    force: bool,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<bool> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::new(ErrorCode::Configuration, "policy path has no parent"))?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let next = parent.join(format!(".policy-{}.next", crate::store::random_id()?));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&next)?;
        write(&mut file)?;
        file.sync_all()?;
        if force {
            fs::rename(&next, path)?;
            return Ok(true);
        }
        match fs::hard_link(&next, path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error.into()),
        }
    })();
    let _ = fs::remove_file(next);
    if matches!(result, Ok(true)) {
        std::fs::File::open(parent)?.sync_all()?;
    }
    result
}

pub(crate) fn shared_root() -> Result<PathBuf> {
    private_directory(&shared_path()?)
}

/// Resolve only the two owned migration namespaces; never create state for a read.
pub(crate) fn shared_path() -> Result<PathBuf> {
    state_path(None)
}

/// Canonicalize recognized namespace overrides through the same validation as defaults.
/// Other explicit paths retain the store's strict symlink checks.
pub(crate) fn state_path(explicit: Option<&Path>) -> Result<PathBuf> {
    state_path_at(
        explicit,
        &Path::new("/tmp").join(format!("ix-build-{}", nix::unistd::geteuid())),
        &legacy_shared_path(),
    )
}

fn state_path_at(explicit: Option<&Path>, new: &Path, legacy: &Path) -> Result<PathBuf> {
    if let Some(path) = explicit {
        let named_namespace =
            path.file_name() == new.file_name() || path.file_name() == legacy.file_name();
        let same_parent = path
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .zip(new.parent().and_then(|parent| parent.canonicalize().ok()))
            .is_some_and(|(actual, expected)| actual == expected);
        if !named_namespace || !same_parent {
            return Ok(path.to_owned());
        }
    }
    shared_path_at(new, legacy)
}

pub(crate) fn shared_path_at(new: &Path, legacy: &Path) -> Result<PathBuf> {
    namespace_path_at(new, legacy, &[0o700])
}

fn namespace_path_at(new: &Path, legacy: &Path, allowed_modes: &[u32]) -> Result<PathBuf> {
    let invalid = || {
        Error::new(
            ErrorCode::State,
            "unexpected or non-private shared namespace alias",
        )
    };
    let mut directory = None;
    let mut aliases = Vec::new();
    for path in [new, legacy] {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if metadata.uid() != nix::unistd::geteuid().as_raw() {
            return Err(invalid());
        }
        if metadata.is_symlink() {
            aliases.push(path);
        } else if metadata.is_dir()
            && allowed_modes.contains(&(metadata.permissions().mode() & 0o777))
        {
            let canonical = path.canonicalize()?;
            if directory.as_ref().is_some_and(|prior| prior != &canonical) {
                return Err(Error::new(
                    ErrorCode::State,
                    "both namespace paths exist; preserving both",
                ));
            }
            directory = Some(canonical);
        } else {
            return Err(invalid());
        }
    }
    if let Some(directory) = directory {
        for alias in aliases {
            let target = fs::read_link(alias)?;
            let target = if target.is_absolute() {
                target
            } else {
                alias.parent().ok_or_else(invalid)?.join(target)
            };
            // The final target itself must be the expected real directory, not
            // another alias that could redirect both namespace names elsewhere.
            if !fs::symlink_metadata(&target)?.is_dir() || target.canonicalize()? != directory {
                return Err(invalid());
            }
        }
        return Ok(directory);
    }
    if !aliases.is_empty() {
        return Err(invalid());
    }
    // Fresh hosts retain a canonical spelling without creating a queue during
    // metrics/recover reads. Writable callers create the private directory.
    let parent = new.parent().ok_or_else(invalid)?.canonicalize()?;
    Ok(parent.join(new.file_name().ok_or_else(invalid)?))
}

pub(crate) fn legacy_shared_path() -> PathBuf {
    Path::new("/tmp").join(format!("locked-build-{}", nix::unistd::geteuid()))
}

/// Publish a new name without moving any queue, ledger, lock inode or lease path.
/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-431.
pub(crate) fn migrate_namespace(new: &Path, old: &Path) -> Result<()> {
    if !old.try_exists()? {
        return Ok(());
    }
    let old = private_directory(old)?;
    if fs::symlink_metadata(new).is_ok() {
        if new.canonicalize()? == old {
            return Ok(());
        }
        return Err(Error::new(
            ErrorCode::State,
            "both namespace paths exist; preserving both",
        ));
    }
    install_alias(new, &old)?;
    Ok(())
}

pub(crate) fn shared_state(default: &Path, shared: &Path) -> Result<PathBuf> {
    match install_alias(default, shared) {
        Ok(()) => {}
        Err(error) if access_denied(&error) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(shared.to_owned())
}

pub(crate) fn install_alias(default: &Path, shared: &Path) -> std::io::Result<()> {
    let parent = default
        .parent()
        .ok_or_else(|| std::io::Error::other("alias has no parent"))?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    match std::os::unix::fs::symlink(shared, default) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(default)?;
            if metadata.uid() == nix::unistd::geteuid().as_raw()
                && metadata.is_symlink()
                // Policy aliases may precede first policy creation. Keep an
                // exact dangling target idempotent; canonicalize migrated ones.
                && (fs::read_link(default)? == shared
                    || default.canonicalize()? == shared.canonicalize()?)
            {
                Ok(())
            } else {
                Err(std::io::Error::other(
                    "automatic state/policy alias conflicts with existing path; preserving it",
                ))
            }
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn private_directory(path: &Path) -> Result<PathBuf> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.permissions().mode() & 0o777 != 0o700
    {
        return Err(Error::new(
            ErrorCode::State,
            "shared fallback must be an owned mode 0700 directory, not a symlink",
        ));
    }
    path.canonicalize().map_err(Into::into)
}

/// Probe actual sandbox access, rather than Unix mode bits alone.
pub(crate) fn probe_directory(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    static NEXT_PROBE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = NEXT_PROBE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = path.join(format!(".write-probe-{}-{sequence}", std::process::id()));
    let probe = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    drop(probe);
    fs::remove_file(path)
}

pub(crate) fn access_denied(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
        || error.kind() == std::io::ErrorKind::ReadOnlyFilesystem
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-436.
    #[test]
    fn default_state_alias_resolves_both_migration_directions_without_replacing_the_store()
    -> Result<()> {
        for reverse in [false, true] {
            let root = tempfile::Builder::new().tempdir_in("/tmp")?;
            let new = root.path().join("ix-build");
            let legacy = root.path().join("locked-build");
            let (real, alias) = if reverse {
                (&new, &legacy)
            } else {
                (&legacy, &new)
            };
            let expected = private_directory(real)?;
            fs::write(real.join("state.json"), b"preserved queue")?;
            fs::write(real.join("policy-ledger.json"), b"preserved ledger")?;
            fs::write(
                real.join("policy.json"),
                b"{\"host\":\"fixture\",\"capacity_units\":1}",
            )?;
            std::os::unix::fs::symlink(real, alias)?;
            let inode = fs::metadata(real)?.ino();
            let resolved = shared_path_at(&new, &legacy)?;
            assert_eq!(resolved, expected);
            assert!(!fs::symlink_metadata(&resolved)?.is_symlink());
            assert_eq!(fs::metadata(&resolved)?.ino(), inode);
            let store =
                crate::store::Store::open_existing(&resolved, &resolved.join("policy.json"))?;
            assert_eq!(store.path, expected);
            assert!(
                crate::store::Store::open_existing(alias, &resolved.join("policy.json")).is_err()
            );
            assert_eq!(fs::read(resolved.join("state.json"))?, b"preserved queue");
            assert_eq!(
                fs::read(resolved.join("policy-ledger.json"))?,
                b"preserved ledger"
            );
            let home_alias = root.path().join("home-state");
            std::os::unix::fs::symlink(&legacy, &home_alias)?;
            assert_eq!(shared_state(&home_alias, &resolved)?, resolved);
            #[cfg(target_os = "macos")]
            assert!(resolved.starts_with("/private/tmp"));
        }
        Ok(())
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-436.
    #[test]
    fn default_state_fresh_resolution_is_read_only_and_writable_creation_is_private() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let new = root.path().join("ix-build");
        let legacy = root.path().join("locked-build");
        let path = shared_path_at(&new, &legacy)?;
        assert_eq!(path, root.path().canonicalize()?.join("ix-build"));
        assert!(!new.exists());
        assert!(!legacy.exists());
        assert_eq!(private_directory(&path)?, path);
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o700);
        assert_eq!(shared_path_at(&new, &legacy)?, path);
        Ok(())
    }

    /// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-436.
    #[test]
    fn default_state_alias_refuses_escapes_chains_and_conflicting_directories() -> Result<()> {
        let root = tempfile::tempdir()?;
        let new = root.path().join("ix-build");
        let legacy = root.path().join("locked-build");
        let outside = private_directory(&root.path().join("outside"))?;
        fs::write(outside.join("state.json"), b"outside queue")?;
        std::os::unix::fs::symlink(&outside, &new)?;
        assert!(shared_path_at(&new, &legacy).is_err());
        std::os::unix::fs::symlink(&outside, &legacy)?;
        assert!(shared_path_at(&new, &legacy).is_err());
        fs::remove_file(&legacy)?;
        private_directory(&legacy)?;
        assert!(shared_path_at(&new, &legacy).is_err());
        fs::remove_file(&new)?;
        private_directory(&new)?;
        assert!(shared_path_at(&new, &legacy).is_err());
        assert_eq!(fs::read(outside.join("state.json"))?, b"outside queue");
        Ok(())
    }

    /// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-436.
    #[test]
    fn explicit_namespace_names_resolve_both_directions_and_reject_escapes() -> Result<()> {
        for reverse in [false, true] {
            let root = tempfile::tempdir()?;
            let new = root.path().join("ix-build");
            let legacy = root.path().join("locked-build");
            let (real, alias) = if reverse {
                (&new, &legacy)
            } else {
                (&legacy, &new)
            };
            let expected = private_directory(real)?;
            std::os::unix::fs::symlink(real, alias)?;
            for explicit in [&new, &legacy] {
                assert_eq!(state_path_at(Some(explicit), &new, &legacy)?, expected);
            }
            let parent_alias = root.path().join("parent-alias");
            std::os::unix::fs::symlink(root.path(), &parent_alias)?;
            assert_eq!(
                state_path_at(Some(&parent_alias.join("locked-build")), &new, &legacy)?,
                expected
            );
            let foreign = root.path().join("custom-alias");
            std::os::unix::fs::symlink(real, &foreign)?;
            assert_eq!(state_path_at(Some(&foreign), &new, &legacy)?, foreign);
            assert!(
                crate::store::Store::open_existing(&foreign, &real.join("policy.json")).is_err()
            );
            fs::remove_file(alias)?;
            let outside = private_directory(&root.path().join("outside"))?;
            std::os::unix::fs::symlink(outside, alias)?;
            assert!(state_path_at(Some(alias), &new, &legacy).is_err());
            assert!(state_path_at(Some(real), &new, &legacy).is_err());
        }
        Ok(())
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-444.
    #[test]
    fn policy_publication_keeps_complete_old_or_new_bytes_after_write_failure() -> Result<()> {
        use std::io::{Read, Write};
        use std::os::unix::fs::MetadataExt;
        for existing in [false, true] {
            let root = tempfile::tempdir()?;
            let path = root.path().join("policy.json");
            let mut previous = if existing {
                fs::write(&path, b"complete old policy")?;
                Some(std::fs::File::open(&path)?)
            } else {
                None
            };
            let result = publish_file_with(&path, true, |file| {
                file.write_all(b"partial new")?;
                Err(std::io::Error::other("injected write failure"))
            });
            assert!(result.is_err());
            if existing {
                assert_eq!(fs::read(&path)?, b"complete old policy");
            } else {
                assert!(!path.exists());
            }
            assert_eq!(fs::read_dir(root.path())?.count(), usize::from(existing));
            publish_file(&path, b"complete new policy", true)?;
            assert_eq!(fs::read(&path)?, b"complete new policy");
            if let Some(file) = &mut previous {
                assert_ne!(file.metadata()?.ino(), fs::metadata(&path)?.ino());
                let mut old_bytes = Vec::new();
                file.read_to_end(&mut old_bytes)?;
                assert_eq!(old_bytes, b"complete old policy");
            }
            assert_eq!(fs::read_dir(root.path())?.count(), 1);
        }
        Ok(())
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-444.
    #[test]
    fn policy_publication_rename_failure_preserves_destination_and_removes_staging() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("policy.json");
        fs::create_dir(&path)?;
        fs::write(path.join("sentinel"), b"preserved")?;
        assert!(publish_file(&path, b"complete policy", true).is_err());
        assert_eq!(fs::read(path.join("sentinel"))?, b"preserved");
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        assert_eq!(fs::read_dir(&path)?.count(), 1);
        Ok(())
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-444.
    #[test]
    fn policy_migration_with_state_in_the_config_directory_keeps_a_regular_file() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("old.json");
        fs::write(&source, br#"{"host":"operator"}"#)?;
        let directory = root.path().join(".ix/ix-build");
        fs::create_dir_all(&directory)?;
        let path = directory.join("policy.json");
        std::os::unix::fs::symlink(&source, &path)?;
        durable_policy(&path, &directory)?;
        assert!(!fs::symlink_metadata(&path)?.is_symlink());
        assert_eq!(crate::config::Config::read(&path)?.host, "operator");
        Ok(())
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-436, SWM-444.
    #[test]
    fn durable_sparse_policy_preserves_legacy_keys_paths_and_live_edits() -> Result<()> {
        for bytes in [
            br#"{"host":"operator"}"#.as_slice(),
            br#"{"host":"operator","disk_path":".","target_root":"targets","sample_file":"sample.json","real_cargo":"bin/cargo","cache":{"enabled":false,"executable":"bin/kache","remote_report_file":"report.json","remote_status_file":"status.json"}}"#,
            br#"{"host":"operator","disk_path":"/tmp","memory_budget_bytes":16000000000}"#,
        ] {
            let root = tempfile::tempdir()?;
            let state = private_directory(&root.path().join("shared"))?;
            let temporary = state.join("policy.json");
            fs::write(&temporary, bytes)?;
            let before = crate::config::Config::read(&temporary)?;
            let path = root.path().join("home/.ix/ix-build/policy.json");
            durable_policy(&path, &state)?;
            assert!(!fs::symlink_metadata(&path)?.is_symlink());
            assert_eq!(temporary.canonicalize()?, path.canonicalize()?);
            for reader in [&path, &temporary] {
                assert_eq!(serde_json::to_value(crate::config::Config::read(reader)?)?, serde_json::to_value(&before)?);
            }
            let mut migrated: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
            let mut expected: serde_json::Value = serde_json::from_slice(bytes)?;
            if expected.get("disk_path").is_none() { expected["disk_path"] = serde_json::to_value(&before.disk_path)?; }
            assert_eq!(migrated.as_object().map(|v| v.keys().collect::<Vec<_>>()), expected.as_object().map(|v| v.keys().collect::<Vec<_>>()));
            migrated["memory_budget_bytes"] = 15_000_000_000_u64.into();
            publish_file(&path, &serde_json::to_vec_pretty(&migrated)?, true)?;
            assert_eq!(crate::config::Config::read(&temporary)?.memory_budget_bytes, Some(15_000_000_000));
            fs::remove_file(&temporary)?;
            fs::remove_dir(&state)?;
            assert_eq!(crate::config::Config::read(&path)?.memory_budget_bytes, Some(15_000_000_000));
        }
        Ok(())
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-431.
    #[test]
    fn private_directory_returns_canonical_tmp_path() -> Result<()> {
        let root = tempfile::Builder::new()
            .prefix("ix-build-canonical-")
            .tempdir_in("/tmp")?;
        let path = root.path().join("state");
        let resolved = private_directory(&path)?;
        assert_eq!(resolved, std::fs::canonicalize(&path)?);
        #[cfg(target_os = "macos")]
        assert!(resolved.starts_with("/private/tmp"));
        Ok(())
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-436.
    #[test]
    fn host_build_root_resolves_the_validated_migration_alias() -> Result<()> {
        let home = tempfile::tempdir()?;
        private_directory(&home.path().join(".ix"))?;
        let legacy = private_directory(&home.path().join(".ix/locked-build"))?;
        let new = home.path().join(".ix/ix-build");
        std::os::unix::fs::symlink(&legacy, &new)?;
        let resolved = validated_host_root(Some(home.path()))?;
        assert_eq!(resolved, legacy);
        assert_eq!(private_directory(&resolved)?, legacy);
        for mode in [0o500, 0o550, 0o555, 0o700, 0o750, 0o755] {
            fs::set_permissions(&legacy, fs::Permissions::from_mode(mode))?;
            assert_eq!(validated_host_root(Some(home.path()))?, legacy);
            assert_eq!(shared_path_at(&new, &legacy).is_ok(), mode == 0o700);
        }
        for mode in [0o777, 0o770, 0o707] {
            fs::set_permissions(&legacy, fs::Permissions::from_mode(mode))?;
            assert!(validated_host_root(Some(home.path())).is_err());
        }
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o700))?;
        fs::remove_file(&new)?;
        let outside = private_directory(&home.path().join("outside"))?;
        std::os::unix::fs::symlink(outside, new)?;
        assert!(validated_host_root(Some(home.path())).is_err());
        Ok(())
    }

    /// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-431.
    #[test]
    fn namespace_migration_preserves_live_lock_state_and_ledger() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir()?;
        let old = private_directory(&root.path().join("locked-build"))?;
        let new = root.path().join("ix-build");
        fs::write(old.join("state.json"), b"running lease")?;
        fs::write(old.join("policy-ledger.json"), b"audited policy")?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(old.join("lock"))?;
        lock.lock()?;
        let inode = fs::metadata(old.join("state.json"))?.ino();
        migrate_namespace(&new, &old)?;
        migrate_namespace(&new, &old)?;
        assert_eq!(shared_path_at(&new, &old)?, old);
        assert_eq!(fs::read(new.join("state.json"))?, b"running lease");
        assert_eq!(fs::read(new.join("policy-ledger.json"))?, b"audited policy");
        assert_eq!(fs::metadata(new.join("state.json"))?.ino(), inode);
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(new.join("lock"))?;
        assert!(contender.try_lock().is_err());
        fs::write(old.join("state.json"), b"completed lease")?;
        assert_eq!(fs::read(new.join("state.json"))?, b"completed lease");
        let conflict = private_directory(&root.path().join("conflict"))?;
        fs::write(conflict.join("state.json"), b"other queue")?;
        assert!(migrate_namespace(&conflict, &old).is_err());
        assert!(shared_path_at(&conflict, &old).is_err());
        assert_eq!(fs::read(conflict.join("state.json"))?, b"other queue");
        Ok(())
    }

    /// Trace: FR-005-AC-4, FR-011-AC-7
    #[test]
    fn host_namespace_marker_is_stable_within_a_boot() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("host-namespace.json");
        publish_host_namespace(
            &path,
            &HostNamespace {
                boot_id: "boot-a".into(),
                pid_namespace: "pid:[host]".into(),
            },
        )?;
        publish_host_namespace(
            &path,
            &HostNamespace {
                boot_id: "boot-a".into(),
                pid_namespace: "pid:[sandbox]".into(),
            },
        )?;
        assert!(is_installed_host_namespace(
            root.path(),
            Some("boot-a"),
            Some("pid:[host]")
        ));
        assert!(!is_installed_host_namespace(
            root.path(),
            Some("boot-a"),
            Some("pid:[sandbox]")
        ));
        publish_host_namespace(
            &path,
            &HostNamespace {
                boot_id: "boot-b".into(),
                pid_namespace: "pid:[new-host]".into(),
            },
        )?;
        assert!(is_installed_host_namespace(
            root.path(),
            Some("boot-b"),
            Some("pid:[new-host]")
        ));
        Ok(())
    }

    /// Provenance: SWM-380. Trace: FR-011-AC-7
    #[test]
    fn concurrent_policy_creation_publishes_one_complete_file() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("policy.json");
        let first_path = path.clone();
        let first =
            std::thread::spawn(move || publish_file(&first_path, b"first-complete-policy", false));
        let second = publish_file(&path, b"second-complete-policy", false)?;
        let first = first
            .join()
            .map_err(|_| Error::new(ErrorCode::State, "publisher panicked"))??;
        assert_ne!(first, second);
        let bytes = fs::read(path)?;
        assert!(bytes == b"first-complete-policy" || bytes == b"second-complete-policy");
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        Ok(())
    }

    /// Provenance: SWM-374. Trace: FR-011-AC-7
    #[test]
    fn host_paths_ignore_lane_ix_home() {
        assert_eq!(
            host_root(Some(Path::new("/home/u"))),
            Path::new("/home/u/.ix/ix-build")
        );
        assert_eq!(host_root(None), Path::new(".ix/ix-build"));
    }

    /// Provenance: SWM-374. Trace: FR-011-AC-7
    #[test]
    fn fallback_rejects_symlinks_and_public_directories() -> Result<()> {
        let root = tempfile::tempdir()?;
        let link = root.path().join("link");
        std::os::unix::fs::symlink(root.path(), &link)?;
        assert!(private_directory(&link).is_err());
        let public = root.path().join("public");
        fs::create_dir(&public)?;
        fs::set_permissions(&public, fs::Permissions::from_mode(0o755))?;
        assert!(private_directory(&public).is_err());
        let private = private_directory(&root.path().join("private"))?;
        assert_eq!(fs::metadata(private)?.permissions().mode() & 0o777, 0o700);
        Ok(())
    }
}
