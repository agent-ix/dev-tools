// SPDX-License-Identifier: MIT
//! Explicit reconciliation of runtime and durable policy files.
use super::*;
use std::path::PathBuf;

#[derive(Serialize)]
pub(crate) struct FileReport {
    path: PathBuf,
    link_target: Option<PathBuf>,
    sha256: String,
    modified_ms: u128,
}

pub(crate) fn file_report(path: &Path) -> Result<FileReport> {
    Ok(FileReport {
        path: path.to_owned(),
        link_target: std::fs::read_link(path).ok(),
        sha256: crate::provenance::artifact_hash(path)?,
        modified_ms: std::fs::metadata(path)?
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| Error::new(ErrorCode::Configuration, e.to_string()))?
            .as_millis(),
    })
}

fn differences(runtime: &Path, durable: &Path) -> Result<Option<String>> {
    if !runtime.try_exists()?
        || !durable.try_exists()?
        || runtime.canonicalize()? == durable.canonicalize()?
    {
        return Ok(None);
    }
    let a = std::fs::read(runtime)?;
    let b = std::fs::read(durable)?;
    if a == b {
        return Ok(None);
    }
    let a: serde_json::Value = serde_json::from_slice(&a)?;
    let b: serde_json::Value = serde_json::from_slice(&b)?;
    let mut keys = std::collections::BTreeSet::new();
    for value in [&a, &b] {
        let object = value
            .as_object()
            .ok_or_else(|| Error::new(ErrorCode::Configuration, "policy must be an object"))?;
        keys.extend(object.keys().cloned());
    }
    let keys: Vec<_> = keys
        .into_iter()
        .filter(|key| a.get(key) != b.get(key))
        .collect();
    let runtime = file_report(runtime)?;
    let durable = file_report(durable)?;
    let newer = if runtime.modified_ms > durable.modified_ms {
        "runtime"
    } else if runtime.modified_ms < durable.modified_ms {
        "durable"
    } else {
        "equal mtimes"
    };
    Ok(Some(format!(
        "runtime policy {}\ndurable policy {}\ndiffering keys: {}\nnewer: {newer}",
        serde_json::to_string(&runtime)?,
        serde_json::to_string(&durable)?,
        keys.join(", ")
    )))
}

/// Trace: FR-011-AC-7. Provenance: SWM-484.
pub(crate) fn refuse_divergence(runtime: &Path, durable: &Path) -> Result<()> {
    if let Some(detail) = differences(runtime, durable)? {
        return Err(Error::new(
            ErrorCode::Configuration,
            format!(
                "{detail}\npolicy divergence: use policy adopt-runtime (dry-run), then --apply after choosing runtime values"
            ),
        ));
    }
    Ok(())
}

/// Trace: FR-011-AC-7. Provenance: SWM-484.
pub(crate) fn adopt_runtime(runtime: &Path, durable: &Path, apply: bool) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let runtime_entry = std::fs::symlink_metadata(runtime)?;
    if let Ok(durable_entry) = std::fs::symlink_metadata(durable)
        && runtime_entry.dev() == durable_entry.dev()
        && runtime_entry.ino() == durable_entry.ino()
    {
        return Err(Error::new(
            ErrorCode::Configuration,
            "adoption requires distinct runtime and durable paths; select the durable policy with --config",
        ));
    }
    let store = Store {
        path: runtime
            .parent()
            .ok_or_else(|| Error::new(ErrorCode::Configuration, "runtime policy has no parent"))?
            .to_owned(),
        config_path: durable.to_owned(),
    };
    // Serialize with installations and policy set; dry-run creates no lock files.
    let _locks = if apply {
        let admission = store.try_lock_member("admission.lock")?.ok_or_else(|| {
            Error::new(
                ErrorCode::Transition,
                "policy adoption busy: retry after admission publication",
            )
        })?;
        let state = store.try_lock_member("lock")?.ok_or_else(|| {
            Error::new(
                ErrorCode::Transition,
                "policy adoption busy: retry after state publication",
            )
        })?;
        Some((admission, state))
    } else {
        None
    };
    if durable.try_exists()?
        && runtime.canonicalize()? == durable.canonicalize()?
        && !std::fs::symlink_metadata(durable)?.is_symlink()
    {
        println!("runtime already uses durable policy");
        return Ok(());
    }
    if let Some(detail) = differences(runtime, durable)? {
        println!("{detail}");
    }
    let bytes = std::fs::read(runtime)?;
    Config::from_slice(runtime, &bytes)?;
    // Preserve the meaning of relative paths when moving their base directory.
    let bytes = crate::writable::relocated_policy(runtime)?;
    if !apply {
        println!(
            "dry-run: back up both files, adopt runtime values into {}, symlink {} to it; use --apply",
            durable.display(),
            runtime.display()
        );
        return Ok(());
    }
    let id = crate::store::random_id()?;
    for path in [durable, runtime] {
        if !path.try_exists()? {
            continue;
        }
        let name = path
            .file_name()
            .ok_or_else(|| Error::new(ErrorCode::Configuration, "policy has no filename"))?
            .to_string_lossy();
        let role = if path == runtime {
            "runtime"
        } else {
            "durable"
        };
        let backup = path.with_file_name(format!("{name}.before-adopt-{role}-{id}"));
        if !crate::writable::publish_file(&backup, &std::fs::read(path)?, false)? {
            return Err(Error::new(
                ErrorCode::Configuration,
                "adoption backup already exists; preserving both policies",
            ));
        }
        println!("backup: {}", backup.display());
    }
    crate::writable::publish_file(durable, &bytes, true)?;
    let next = runtime.with_file_name(format!(".policy-adopt-{id}.next"));
    std::os::unix::fs::symlink(std::path::absolute(durable)?, &next)?;
    std::fs::rename(&next, runtime)?;
    if let Some(parent) = runtime.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    println!("adopted runtime policy: {}", durable.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Trace: FR-011-AC-7. Provenance: SWM-484.
    #[test]
    fn divergent_files_refuse_and_adoption_defaults_to_preview_with_backups() -> Result<()> {
        let root = tempfile::tempdir()?;
        let runtime = root.path().join("runtime/policy.json");
        let durable = root.path().join("durable/policy.json");
        std::fs::create_dir_all(
            runtime
                .parent()
                .ok_or_else(|| Error::new(ErrorCode::State, "parent"))?,
        )?;
        std::fs::create_dir_all(
            durable
                .parent()
                .ok_or_else(|| Error::new(ErrorCode::State, "parent"))?,
        )?;
        std::fs::write(&runtime, b"{\"maximum_units\":4,\"hold_ms\":500}")?;
        std::fs::write(&durable, b"{\"maximum_units\":4,\"hold_ms\":900}")?;
        let original = std::fs::read(&durable)?;
        let error = refuse_divergence(&runtime, &durable)
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "expected refusal"))?;
        for text in [
            "hold_ms",
            "sha256",
            "modified_ms",
            "newer:",
            "runtime/policy.json",
            "durable/policy.json",
        ] {
            assert!(error.message.contains(text), "{}", error.message);
        }
        adopt_runtime(&runtime, &durable, false)?;
        assert_eq!(std::fs::read(&durable)?, original);
        assert!(!std::fs::symlink_metadata(&runtime)?.is_symlink());
        adopt_runtime(&runtime, &durable, true)?;
        assert_eq!(Config::read(&durable)?.hold_ms, 500);
        assert_eq!(runtime.canonicalize()?, durable.canonicalize()?);
        refuse_divergence(&runtime, &durable)?;
        assert!(
            std::fs::read_dir(
                durable
                    .parent()
                    .ok_or_else(|| Error::new(ErrorCode::State, "parent"))?
            )?
            .filter_map(|e| e.ok())
            .any(|e| e
                .file_name()
                .to_string_lossy()
                .starts_with("policy.json.before-adopt-durable-"))
        );
        Ok(())
    }
}

#[cfg(test)]
mod adoption_tests {
    use super::*;
    /// Trace: FR-011-AC-7. Provenance: SWM-484.
    #[test]
    fn adoption_keeps_distinct_backups_in_one_directory_and_respects_writer_lock() -> Result<()> {
        let root = tempfile::tempdir()?;
        let runtime = root.path().join("policy.json");
        let durable = root.path().join("durable.json");
        let runtime_bytes = b"{\"hold_ms\":500}";
        let durable_bytes = b"{\"hold_ms\":900}";
        std::fs::write(&runtime, runtime_bytes)?;
        std::fs::write(&durable, durable_bytes)?;
        let store = Store {
            path: root.path().to_owned(),
            config_path: durable.clone(),
        };
        let lock = store.try_lock_member("lock")?;
        assert!(adopt_runtime(&runtime, &durable, true).is_err());
        assert_eq!(std::fs::read(&durable)?, durable_bytes);
        drop(lock);
        adopt_runtime(&runtime, &durable, true)?;
        let mut backups = Vec::new();
        for entry in std::fs::read_dir(root.path())? {
            let entry = entry?;
            if entry
                .file_name()
                .to_string_lossy()
                .contains("before-adopt-")
            {
                backups.push(std::fs::read(entry.path())?);
            }
        }
        assert_eq!(backups.len(), 2);
        assert!(backups.contains(&runtime_bytes.to_vec()));
        assert!(backups.contains(&durable_bytes.to_vec()));
        assert!(adopt_runtime(&runtime, &runtime, true).is_err());
        assert_eq!(runtime.canonicalize()?, durable.canonicalize()?);
        Ok(())
    }
}
