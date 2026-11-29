// SPDX-License-Identifier: MIT
//! Check the Cargo cache before a misleading dependency-resolution failure.

use crate::error::{Error, ErrorCode, Result};
use std::path::{Path, PathBuf};

/// Provenance: SWM-506. Trace: FR-005-AC-4
pub(crate) fn check_command(command: &[String]) -> Result<()> {
    if !command
        .first()
        .and_then(|p| Path::new(p).file_name())
        .is_some_and(|p| p == "cargo")
    {
        return Ok(());
    }
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cargo")))
        .ok_or_else(|| {
            Error::new(
                ErrorCode::CargoHomeUnavailable,
                "CARGO_HOME and HOME are unset",
            )
        })?;
    check(&home)
}

/// Probe all three cache roots without changing existing permissions.
/// Provenance: SWM-506. Trace: FR-005-AC-4
fn check(home: &Path) -> Result<()> {
    for path in [home.to_owned(), home.join("git"), home.join("registry")] {
        let result = crate::writable::probe_directory(&path);
        if let Err(error) = result {
            return Err(Error::new(
                ErrorCode::CargoHomeUnavailable,
                format!(
                    "CARGO_HOME not writable: {}; set a task CARGO_HOME (e.g. under the worktree temp dir); resource={} cause={error}",
                    home.display(),
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Provenance: SWM-506. Trace: FR-005-AC-4
    #[test]
    fn cargo_home_reports_the_unwritable_cache_resource() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("cargo");
        check(&home)?;
        for path in [&home, &home.join("git"), &home.join("registry")] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o500))?;
            let result = check(&home);
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
            let error = result
                .err()
                .ok_or_else(|| Error::new(ErrorCode::State, "read-only fixture accepted"))?;
            assert_eq!(error.code, ErrorCode::CargoHomeUnavailable);
            assert!(error.message.contains("CARGO_HOME not writable:"));
            assert!(
                error
                    .message
                    .contains(&format!("resource={}", path.display()))
            );
        }
        check(&home)?;
        assert!(std::fs::read_dir(&home)?.all(|e| e.is_ok_and(|e| !e.file_name().to_string_lossy().starts_with(".ix-build"))));
        Ok(())
    }
}
