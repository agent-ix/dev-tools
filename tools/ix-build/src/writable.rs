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

/// The install journal; its presence means a binary swap may need rolling back.
pub(crate) const INSTALL_JOURNAL: &str = "install-transaction.json";

/// Members of the store directory that are host-level, not queue state: the lock
/// files, the host namespace marker, the policy audit trail and the install backup.
/// `ix-build reset` leaves them in place.
pub(crate) fn is_host_member(name: &str) -> bool {
    matches!(
        name,
        "lock"
            | "admission.lock"
            | "host-namespace.json"
            | "host-namespace.lock"
            | "policy-ledger.json"
            | "install-backup"
    ) || name.starts_with("policy-backup-")
}

/// The one host directory: `~/.ix/ix-build`. Nothing else is read or written
/// for host policy, install records or the default queue store.
pub(crate) fn host_root(home: Option<&Path>) -> Result<PathBuf> {
    let home = home.ok_or_else(|| Error::new(ErrorCode::Configuration, "HOME is not set"))?;
    Ok(std::path::absolute(home.join(".ix/ix-build"))?)
}

/// The single policy file every `Store` reads: `~/.ix/ix-build/policy.json`.
pub(crate) fn policy_path(home: Option<&Path>) -> Result<PathBuf> {
    Ok(host_root(home)?.join("policy.json"))
}

/// Default queue store: `~/.ix/ix-build/state`.
pub(crate) fn default_state(home: Option<&Path>) -> Result<PathBuf> {
    Ok(host_root(home)?.join("state"))
}

/// Default store of the invoking user. Never created by a read.
pub(crate) fn shared_path() -> Result<PathBuf> {
    default_state(home().as_deref())
}

/// Home directory of the invoking user. Unit tests get a private one per thread,
/// so no test reads or writes the real host state.
pub(crate) fn home() -> Option<PathBuf> {
    #[cfg(test)]
    return Some(TEST_HOME.with(|slot| {
        slot.borrow_mut()
            .get_or_insert_with(|| {
                tempfile::tempdir()
                    .map(|dir| dir.keep())
                    .unwrap_or_else(|_| std::env::temp_dir())
            })
            .clone()
    }));
    #[cfg(not(test))]
    std::env::var_os("HOME").map(PathBuf::from)
}

#[cfg(test)]
thread_local! {
    /// Home used on this test thread, so tests never touch the real one.
    static TEST_HOME: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Point `home()` at `home` for the rest of this test thread.
#[cfg(test)]
pub(crate) fn use_test_home(home: &Path) {
    TEST_HOME.with(|slot| *slot.borrow_mut() = Some(home.to_owned()));
}

/// Create the default store directory (private, mode 0700) and return it.
pub(crate) fn shared_root() -> Result<PathBuf> {
    private_directory(&shared_path()?)
}

/// The one store path: an explicit `--state` / `IX_BUILD_STATE`, else the default
/// under `home`. A store under the system temporary directory is refused here,
/// for all three sources, so the client fails before it spawns a worker: temporary
/// cleaners delete files that are read often but written rarely, which loses queue
/// state.
pub(crate) fn state_path(explicit: Option<&Path>, home: Option<&Path>) -> Result<PathBuf> {
    let path = match explicit {
        Some(path) => path.to_owned(),
        None => default_state(home)?,
    };
    refuse_temporary(&path)?;
    Ok(path)
}

/// Resolve the longest existing prefix, so a not-yet-created store is judged
/// by where it would actually live (for example `/tmp` is `/private/tmp`).
pub(crate) fn resolved(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let mut rest = Vec::new();
    let mut prefix = absolute.as_path();
    loop {
        if let Ok(canonical) = prefix.canonicalize() {
            return rest
                .iter()
                .rev()
                .fold(canonical, |joined, part| joined.join(part));
        }
        match (prefix.parent(), prefix.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                prefix = parent;
            }
            _ => return absolute,
        }
    }
}

fn refuse_temporary(path: &Path) -> Result<()> {
    let candidate = resolved(path);
    for temporary in [
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
    ] {
        if candidate.starts_with(resolved(&temporary)) {
            return Err(Error::new(
                ErrorCode::State,
                format!(
                    "state directory {} is under the system temporary directory, which is cleaned automatically and loses queue state; use a directory under your home, for example ~/.ix/ix-build/state",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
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

pub(crate) fn private_directory(path: &Path) -> Result<PathBuf> {
    match fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
    {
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
            format!(
                "directory {} must be an owned mode 0700 directory, not a symlink",
                path.display()
            ),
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

    /// Trace: FR-011-AC-7
    #[test]
    fn default_store_and_policy_live_under_the_home_ix_directory_never_under_temp() -> Result<()> {
        let home = std::path::Path::new("/home/fixture");
        assert_eq!(
            default_state(Some(home))?,
            Path::new("/home/fixture/.ix/ix-build/state")
        );
        assert_eq!(
            policy_path(Some(home))?,
            Path::new("/home/fixture/.ix/ix-build/policy.json")
        );
        assert!(refuse_temporary(&default_state(Some(home))?).is_ok());
        assert!(host_root(None).is_err());
        Ok(())
    }

    /// Trace: FR-011-AC-7
    #[test]
    fn explicit_state_under_the_system_temp_directory_is_refused_with_a_reason() -> Result<()> {
        for path in [
            std::env::temp_dir().join("queue"),
            "/tmp/ix-build-state".into(),
            "/private/tmp/ix-build-state".into(),
        ] {
            let error = state_path(Some(&path), None)
                .err()
                .ok_or_else(|| Error::new(ErrorCode::State, "temporary state path was accepted"))?;
            assert!(error.message.contains("system temporary directory"));
            assert!(error.message.contains(&path.display().to_string()));
        }
        let elsewhere = Path::new("/var/lib/ix-build-fixture");
        assert_eq!(state_path(Some(elsewhere), None)?, elsewhere);
        // The default is judged by the same rule: a HOME under the temporary directory is refused.
        let home = std::env::temp_dir().join("fixture-home");
        let error = state_path(None, Some(&home))
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "temporary default store was accepted"))?;
        assert!(error.message.contains("system temporary directory"));
        assert_eq!(
            state_path(None, Some(Path::new("/home/fixture")))?,
            Path::new("/home/fixture/.ix/ix-build/state")
        );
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
    fn private_directory_rejects_symlinks_and_public_directories() -> Result<()> {
        let root = tempfile::tempdir()?;
        let link = root.path().join("link");
        std::os::unix::fs::symlink(root.path(), &link)?;
        assert!(private_directory(&link).is_err());
        let public = root.path().join("public");
        fs::create_dir(&public)?;
        fs::set_permissions(&public, fs::Permissions::from_mode(0o755))?;
        assert!(private_directory(&public).is_err());
        let private = private_directory(&root.path().join("nested/private"))?;
        assert_eq!(fs::metadata(private)?.permissions().mode() & 0o777, 0o700);
        Ok(())
    }
}
