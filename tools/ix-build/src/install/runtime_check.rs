// SPDX-License-Identifier: MIT
//! Read-only installed-reader and executable-image checks.

use crate::error::{Error, ErrorCode, Result};
use std::path::Path;

/// Check the authoritative header, without opening a writable store.
/// Provenance: SWM-499. Trace: FR-011-AC-7
pub(super) fn store_header(state: &Path) -> Result<()> {
    use std::io::Read;
    match std::fs::File::open(state.join("state.json")) {
        Ok(file) => {
            if file.metadata()?.len() > 32 * 1024 * 1024 {
                return Err(Error::new(
                    ErrorCode::State,
                    "live store exceeds size limit",
                ));
            }
            let mut bytes = Vec::new();
            file.take(32 * 1024 * 1024).read_to_end(&mut bytes)?;
            crate::store::check_state_header(&bytes, crate::store::READER_VERSION)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Report stale or unverifiable images; never signal running processes.
/// Provenance: SWM-499. Trace: FR-011-AC-7
pub(super) fn process_images(installed: &Path) -> Result<Vec<String>> {
    use sysinfo::{ProcessRefreshKind, RefreshKind, System};
    let system = System::new_with_specifics(
        RefreshKind::nothing().with_processes(
            ProcessRefreshKind::nothing()
                .with_exe(sysinfo::UpdateKind::Always)
                .with_cmd(sysinfo::UpdateKind::Always),
        ),
    );
    let installed_hash = crate::provenance::artifact_hash(installed)?;
    let installed_mtime = std::fs::metadata(installed)?
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?
        .as_secs();
    let installed_at = installed
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .map(|home| crate::writable::validated_host_root(Some(home)))
        .transpose()?
        .map(|p| crate::provenance::read_record(&p.join("install.json")))
        .transpose()?
        .flatten()
        .map_or(installed_mtime, |r| r.installed_at_ms / 1000);
    let mut lines = Vec::new();
    for (pid, process) in system.processes() {
        let name = process.name().to_string_lossy();
        if !matches!(name.as_ref(), "ix-build" | "locked-build")
            || pid.as_u32() == std::process::id()
        {
            continue;
        }
        let image = if cfg!(target_os = "linux") {
            Some(std::path::PathBuf::from(format!("/proc/{pid}/exe")))
        } else {
            process.exe().map(Path::to_owned)
        };
        let Some(image) = image else {
            lines.push(format!(
                "mismatch ix-build process pid={pid} version=unavailable image=unavailable"
            ));
            continue;
        };
        let hash = crate::provenance::artifact_hash(&image);
        // macOS exposes the pathname, not an open handle to the pre-swap image.
        // An older process at that pathname must be reported as unverifiable.
        let predates_swap = !cfg!(target_os = "linux") && process.start_time() <= installed_at;
        if !image_mismatch(
            &installed_hash,
            hash.as_ref().ok().map(String::as_str),
            predates_swap,
        ) {
            continue;
        }
        let version = if cfg!(target_os = "linux") {
            // Only execute a verified ix-build image, with a bounded probe.
            image_version(&image).unwrap_or_else(|| "unavailable".into())
        } else {
            "unavailable(pre-swap image)".into()
        };
        lines.push(image_report(
            pid.as_u32(),
            &image,
            hash.as_ref().ok().map(String::as_str),
            &version,
        ));
    }
    lines.sort();
    Ok(lines)
}

fn image_report(pid: u32, image: &Path, hash: Option<&str>, version: &str) -> String {
    format!(
        "mismatch ix-build process pid={pid} version={version} image={} sha256={}",
        image.display(),
        hash.unwrap_or("unavailable")
    )
}

fn image_mismatch(installed: &str, observed: Option<&str>, predates_swap: bool) -> bool {
    observed != Some(installed) || predates_swap
}

fn image_version(image: &Path) -> Option<String> {
    let mut child = std::process::Command::new(image)
        .arg("--version")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if child.try_wait().ok()?.is_some() {
            let output = child.wait_with_output().ok()?;
            return output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned());
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Provenance: SWM-499. Trace: FR-011-AC-7
    #[test]
    fn stale_image_fixture_reports_pid_version_and_executable() {
        assert!(!image_mismatch("new-hash", Some("new-hash"), false));
        assert!(image_mismatch("new-hash", Some("old-hash"), false));
        assert!(image_mismatch("new-hash", None, false));
        assert!(image_mismatch("new-hash", Some("new-hash"), true));
        assert_eq!(
            image_report(
                42,
                Path::new("/proc/42/exe"),
                Some("old-hash"),
                "ix-build 0.2.0 (commit old)"
            ),
            "mismatch ix-build process pid=42 version=ix-build 0.2.0 (commit old) image=/proc/42/exe sha256=old-hash"
        );
        assert_eq!(
            image_report(
                43,
                Path::new("/fixture/ix-build"),
                None,
                "unavailable(pre-swap image)"
            ),
            "mismatch ix-build process pid=43 version=unavailable(pre-swap image) image=/fixture/ix-build sha256=unavailable"
        );
    }

    /// Provenance: SWM-499. Trace: FR-011-AC-7
    #[test]
    fn live_header_uses_this_readers_version_without_writing() -> Result<()> {
        let root = tempfile::tempdir()?;
        store_header(root.path())?;
        let path = root.path().join("state.json");
        std::fs::write(&path, br#"{"schema_version":2,"min_reader_version":99}"#)?;
        assert_eq!(
            store_header(root.path()).err().map(|e| e.code),
            Some(ErrorCode::StoreVersion)
        );
        assert_eq!(std::fs::read_dir(root.path())?.count(), 1);
        std::fs::write(&path, br#"{"schema_version":2,"min_reader_version":3}"#)?;
        store_header(root.path())?;
        Ok(())
    }
}
