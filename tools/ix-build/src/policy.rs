// SPDX-License-Identifier: MIT
//! Validated policy writes with a backup and a hash-linked audit ledger.
use crate::config::Config;
use crate::error::{Error, ErrorCode, Result};
use crate::store::Store;
use ix_trace_rs::implements;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[path = "policy/writer.rs"]
mod writer;
use writer::WriterWait;

#[derive(Serialize)]
pub(crate) struct FileReport {
    path: PathBuf,
    sha256: String,
    modified_ms: u128,
}

pub(crate) fn file_report(path: &Path) -> Result<FileReport> {
    Ok(FileReport {
        path: path.to_owned(),
        sha256: crate::provenance::artifact_hash(path)?,
        modified_ms: std::fs::metadata(path)?
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| Error::new(ErrorCode::Configuration, e.to_string()))?
            .as_millis(),
    })
}

/// Initialize policy and its ledger while holding the shared policy writer lock.
/// Trace: FR-011-AC-7. Provenance: SWM-507.
pub(crate) fn init(store: &Store, initialize: impl FnOnce() -> Result<()>) -> Result<()> {
    let wait = WriterWait::new(store)?;
    let _lock = wait.lock(store, "lock")?;
    initialize()?;
    baseline(store, "init")
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    Default,
    Configured,
}

#[derive(Serialize)]
struct Provenance {
    source: Source,
    key: String,
}

#[derive(Serialize)]
pub(crate) struct PolicyReport {
    #[serde(flatten)]
    effective: Config,
    provenance: BTreeMap<String, Provenance>,
}

/// Report effective settings and the policy keys supplying their values.
/// Trace: FR-011-AC-7. Provenance: SWM-444.
pub(crate) fn show(path: &Path) -> Result<PolicyReport> {
    let bytes = std::fs::read(path)?;
    let raw: serde_json::Value = serde_json::from_slice(&bytes)?;
    let mut effective = Config::from_slice(path, &bytes)?;
    let mut provenance = BTreeMap::new();
    collect_provenance(
        "",
        &serde_json::to_value(&effective)?,
        Some(&raw),
        &mut provenance,
    );
    if raw
        .get("max_request_memory")
        .is_none_or(serde_json::Value::is_null)
    {
        provenance.insert(
            "max_request_memory".into(),
            Provenance {
                source: Source::Default,
                key: "min(memory_budget_bytes,total_memory_bytes-memory_reserve_bytes)/2".into(),
            },
        );
    }
    effective.max_request_memory = effective.request_memory_cap();
    for class in effective.priority_classes.keys() {
        for (key, fallback, fallback_value, values) in [
            (
                "memory_reserve_per_job_by_class",
                "memory_reserve_per_job_bytes",
                effective.memory_reserve_per_job_bytes,
                &mut effective.memory_reserve_per_job_by_class,
            ),
            (
                "memory_per_job_by_class",
                "memory_limit_per_job_bytes",
                effective.memory_limit_per_job_bytes,
                &mut effective.memory_per_job_by_class,
            ),
        ] {
            if !values.contains_key(class) {
                values.insert(class.clone(), fallback_value);
                let mut origin = provenance_for(fallback, raw.get(fallback));
                origin.key = fallback.into();
                provenance.insert(format!("{key}.{class}"), origin);
            }
        }
    }
    Ok(PolicyReport {
        effective,
        provenance,
    })
}

fn provenance_for(key: &str, configured: Option<&serde_json::Value>) -> Provenance {
    Provenance {
        source: if configured.is_some() {
            Source::Configured
        } else {
            Source::Default
        },
        key: key.into(),
    }
}

fn collect_provenance(
    key: &str,
    effective: &serde_json::Value,
    configured: Option<&serde_json::Value>,
    provenance: &mut BTreeMap<String, Provenance>,
) {
    if !key.is_empty() {
        provenance.insert(key.into(), provenance_for(key, configured));
    }
    if let Some(fields) = effective.as_object() {
        for (name, value) in fields {
            let child = if key.is_empty() {
                name.clone()
            } else {
                format!("{key}.{name}")
            };
            collect_provenance(
                &child,
                value,
                configured.and_then(|value| value.get(name)),
                provenance,
            );
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Audit {
    at_ms: u64,
    key: String,
    before: String,
    after: String,
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn baseline(store: &Store, reason: &str) -> Result<()> {
    let mut entries = read(&store.path)?;
    let after = hash(&std::fs::read(&store.config_path)?);
    if entries.last().is_some_and(|entry| entry.after == after) {
        return Ok(());
    }
    let before = entries
        .last()
        .map_or(String::new(), |entry| entry.after.clone());
    entries.push(Audit {
        at_ms: crate::runtime::now_ms()?,
        key: reason.into(),
        before,
        after,
    });
    ledger(store, &entries)
}

/// Trace: FR-011-AC-7. Provenance: SWM-444.
#[implements("FR-017-AC-14")]
pub(crate) fn set(store: &Store, key: &str, value: &str) -> Result<()> {
    let wait = WriterWait::new(store)?;
    let lock = wait.lock(store, "lock")?;
    let before = std::fs::read(&store.config_path)?;
    let mut entries = read(&store.path)?;
    // Plain edits are normal. Record their hash as the predecessor of this
    // optional convenience write rather than refusing an operator's edit.
    let before_hash = hash(&before);
    if entries
        .last()
        .is_some_and(|entry| entry.after != before_hash)
    {
        entries.push(Audit {
            at_ms: crate::runtime::now_ms()?,
            key: "file-edit".into(),
            before: entries
                .last()
                .map_or(String::new(), |entry| entry.after.clone()),
            after: before_hash.clone(),
        });
    }
    let current = Config::from_slice(&store.config_path, &before)?;
    // Older ix-build processes refuse unknown keys, so the file gains only `key`.
    let mut written: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&before)?;
    let encoded = serde_json::to_value(current)?;
    let fields = encoded
        .as_object()
        .ok_or_else(|| Error::new(ErrorCode::Configuration, "policy must be an object"))?;
    if !fields.contains_key(key) || key == "host" {
        return Err(Error::new(
            ErrorCode::Configuration,
            "unknown or immutable policy key",
        ));
    }
    let old_value = fields
        .get(key)
        .cloned()
        .ok_or_else(|| Error::new(ErrorCode::Configuration, "unknown policy key"))?;
    let value: serde_json::Value = serde_json::from_str(value).unwrap_or_else(|_| value.into());
    written.insert(key.into(), value.clone());
    let next: Config = serde_json::from_value(serde_json::Value::Object(written.clone()))?;
    next.validate()?;
    let after = serde_json::to_vec_pretty(&written)?;
    let backup = store.path.join(format!("policy-backup-{before_hash}.json"));
    crate::writable::publish_file(&backup, &before, false)?;
    std::fs::File::open(&backup)?.sync_all()?;
    entries.push(Audit {
        at_ms: crate::runtime::now_ms()?,
        key: key.into(),
        before: before_hash,
        after: hash(&after),
    });
    crate::writable::publish_file(&store.config_path, &after, true)?;
    if let Err(error) = ledger(store, &entries) {
        crate::writable::publish_file(&store.config_path, &before, true)?;
        return Err(error);
    }
    drop(lock);
    println!("{key}: {old_value} -> {value}");
    Ok(())
}

fn read(shared: &Path) -> Result<Vec<Audit>> {
    let path = shared.join("policy-ledger.json");
    match std::fs::read(&path) {
        Ok(bytes) => crate::record::from_slice(&bytes, &path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}
fn ledger(store: &Store, entries: &[Audit]) -> Result<()> {
    store.write_atomic("policy-ledger.json", &serde_json::to_vec(entries)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trace: FR-005-AC-4, FR-011-AC-7. Provenance: SWM-502.
    #[test]
    fn swap_policy_defaults_overrides_and_live_provenance_preserve_existing_values() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("policy.json");
        let mut raw = serde_json::json!({"host":"fixture", "swap_used_fraction_max":0.25});
        std::fs::write(&path, serde_json::to_vec(&raw)?)?;
        let before = std::fs::read(&path)?;
        let report = serde_json::to_value(show(&path)?)?;
        for (key, value) in [
            ("swap_io_rate_max", 1024.0),
            ("swap_io_window_ms", 10_000.0),
            ("memory_pressure_full_avg60_max", 20.0),
            ("memory_pressure_some_avg10_max", 20.0),
        ] {
            assert_eq!(report[key].as_f64(), Some(value));
            assert_eq!(report["provenance"][key]["source"], "default");
            assert_eq!(report["provenance"][key]["key"], key);
        }
        assert_eq!(report["swap_used_fraction_max"], 0.25);
        assert_eq!(
            report["provenance"]["swap_used_fraction_max"]["source"],
            "configured"
        );
        assert_eq!(std::fs::read(&path)?, before);
        raw["swap_io_rate_max"] = serde_json::json!(500);
        raw["swap_io_window_ms"] = serde_json::json!(2000);
        raw["memory_available_floor_bytes"] = serde_json::json!(123);
        std::fs::write(&path, serde_json::to_vec(&raw)?)?;
        let report = serde_json::to_value(show(&path)?)?;
        for (key, value) in [
            ("swap_io_rate_max", 500),
            ("swap_io_window_ms", 2000),
            ("memory_available_floor_bytes", 123),
        ] {
            assert_eq!(report[key].as_f64(), Some(f64::from(value)));
            assert_eq!(report["provenance"][key]["source"], "configured");
        }
        assert_eq!(report["swap_used_fraction_max"], 0.25);
        let store = Store::open(&root.path().join("state"), &path)?;
        for (key, value) in [("swap_io_rate_max", "0"), ("swap_io_window_ms", "1000")] {
            set(&store, key, value)?;
        }
        assert_eq!(Config::read(&path)?.swap_io_rate_max, 0.0);
        assert_eq!(Config::read(&path)?.swap_io_window_ms, 1000);
        Ok(())
    }

    #[test]
    /// Trace: FR-011-AC-7. Provenance: SWM-444.
    fn policy_set_validates_backs_up_audits_and_accepts_file_edits() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("policy.json");
        let config = Config {
            disk_reserve_bytes: 123,
            ..Config::default()
        };
        std::fs::write(&path, serde_json::to_vec(&config)?)?;
        let store = Store::open(&root.path().join("state"), &path)?;
        baseline(&store, "init")?;
        let before = std::fs::read(&path)?;
        for (key, value) in [
            ("unknown", "1"),
            ("max_bytes", "1"),
            ("disk_reserve_bytes", "-1"),
            ("maximum_units", "0"),
            ("capacity_units", "\"bad\""),
        ] {
            assert!(
                set(&store, key, value).is_err(),
                "{key} accepted invalid value"
            );
            assert_eq!(std::fs::read(&path)?, before);
        }
        set(&store, "disk_reserve_bytes", "42")?;
        assert_eq!(Config::read(&path)?.disk_reserve_bytes, 42);
        assert_eq!(
            std::fs::read(
                store
                    .path
                    .join(format!("policy-backup-{}.json", hash(&before)))
            )?,
            before
        );
        let entries = read(&store.path)?;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].key, "disk_reserve_bytes");
        let mut edited = Config::read(&path)?;
        edited.maximum_units = 3;
        std::fs::write(&path, serde_json::to_vec(&edited)?)?;
        set(&store, "maximum_units", "2")?;
        assert_eq!(Config::read(&path)?.maximum_units, 2);
        let entries = read(&store.path)?;
        assert_eq!(entries[2].key, "file-edit");
        assert_eq!(entries[2].after, entries[3].before);
        assert_eq!(entries[3].after, hash(&std::fs::read(&path)?));
        set(&store, "disk_reserve_bytes", "0")?;
        assert_eq!(Config::read(&path)?.disk_reserve_bytes, 0);
        Ok(())
    }

    /// Trace: FR-005-AC-4, FR-011-AC-7. Provenance: SWM-444.
    #[test]
    fn memory_policy_set_validates_each_key_without_partial_writes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("policy.json");
        let config = Config {
            memory_budget_bytes: Some(52_000_000_000),
            ..Config::default()
        };
        std::fs::write(&path, serde_json::to_vec(&config)?)?;
        let store = Store::open(&root.path().join("state"), &path)?;
        for (key, value) in [
            ("memory_budget_bytes", "0"),
            ("memory_budget_bytes", "-1"),
            ("memory_budget_bytes", "null"),
            ("memory_budget_bytes", "\"bad\""),
            ("memory_reserve_per_job_by_class", r#"{"point":0}"#),
            ("memory_reserve_per_job_by_class", r#"{"typo":1}"#),
            ("memory_reserve_per_job_by_class", r#"{"point":9000000000}"#),
            ("memory_per_job_by_class", r#"{"point":0}"#),
            ("memory_per_job_by_class", r#"{"typo":1}"#),
            ("memory_per_job_by_class", r#"{"point":1}"#),
            ("memory_per_job_by_class", r#"{"point":"bad"}"#),
        ] {
            let before = std::fs::read(&path)?;
            assert!(set(&store, key, value).is_err(), "accepted {key}={value}");
            assert_eq!(std::fs::read(&path)?, before);
            assert!(read(&store.path)?.is_empty());
        }
        for (key, value) in [
            ("memory_budget_bytes", "53000000000"),
            ("memory_reserve_per_job_by_class", r#"{"point":800000000}"#),
            ("memory_per_job_by_class", r#"{"point":7000000000}"#),
        ] {
            let before = std::fs::read(&path)?;
            set(&store, key, value)?;
            assert_eq!(
                std::fs::read(
                    store
                        .path
                        .join(format!("policy-backup-{}.json", hash(&before)))
                )?,
                before
            );
        }
        let config = Config::read(&path)?;
        assert_eq!(config.memory_budget_bytes, Some(53_000_000_000));
        assert_eq!(config.memory_reserve_per_job_by_class["point"], 800_000_000);
        assert_eq!(config.memory_per_job_by_class["point"], 7_000_000_000);
        Ok(())
    }
}
