// SPDX-License-Identifier: MIT
//! Keep already-written release identity metadata opaque to seconds-only writers.

use std::collections::BTreeMap;

use serde_json::Value;

use super::coexistence::same_request;
use crate::error::Result;
use crate::model::Request;

fn has_tokens(row: &Value) -> bool {
    ["client", "worker", "watchdog"]
        .iter()
        .any(|role| row[role]["started_ticks"].as_u64().is_some())
        || row["lease_record"]["command"]["started_ticks"]
            .as_u64()
            .is_some()
}

/// Preserve existing release tokens, never introduce one for a new identity.
/// Exact recorded seconds deliberately fence copying; the live observation
/// tolerance must not let repeated rewrites move a token to another identity.
/// Implements: FR-005-AC-4. Provenance: SWM-622.
fn identity(previous: &Value, current: &mut Value) {
    if previous["pid"] == current["pid"]
        && previous["pid"].as_u64().is_some()
        && previous["started_seconds"] == current["started_seconds"]
        && previous["started_seconds"].as_u64().is_some()
        && previous["started_ticks"].as_u64().is_some()
        && let Some(fields) = current.as_object_mut()
        && !fields.contains_key("started_ticks")
    {
        fields.insert("started_ticks".into(), previous["started_ticks"].clone());
    }
}

/// Implements: FR-005-AC-4. Provenance: SWM-622.
fn request(previous: &Value, current: &mut Value) -> Result<()> {
    if !has_tokens(previous) {
        return Ok(());
    }
    let old: Request = serde_json::from_value(previous.clone())?;
    let new: Request = serde_json::from_value(current.clone())?;
    if !same_request(&old, &new) {
        return Ok(());
    }
    if old.client_pid_namespace == new.client_pid_namespace {
        if let Some(client) = current.get_mut("client") {
            identity(&previous["client"], client);
        }
    }
    if old.worker_generation == new.worker_generation && old.pid_namespace == new.pid_namespace {
        if let Some(worker) = current.get_mut("worker") {
            identity(&previous["worker"], worker);
        }
        if old.worker == new.worker
            && let Some(watchdog) = current.get_mut("watchdog")
        {
            identity(&previous["watchdog"], watchdog);
        }
        if old.worker == new.worker
            && let Some(lease) = current
                .get_mut("lease_record")
                .and_then(Value::as_object_mut)
            && let Some(command) = lease.get_mut("command")
        {
            identity(&previous["lease_record"]["command"], command);
        }
    }
    Ok(())
}

/// Copy only existing tokens across the unchanged full-state or extension shape.
/// Implements: FR-005-AC-4. Provenance: SWM-622.
pub(super) fn preserve(previous: &Value, current: &mut Value) -> Result<()> {
    if previous["store_id"] != current["store_id"] || previous["store_id"].as_str().is_none() {
        return Ok(());
    }
    match (previous.get("requests"), current.get_mut("requests")) {
        (Some(Value::Array(old)), Some(Value::Array(new))) => {
            let by_id: BTreeMap<_, _> = old
                .iter()
                .filter(|row| has_tokens(row))
                .filter_map(|row| row["id"].as_str().map(|id| (id, row)))
                .collect();
            for current in new {
                if let Some(previous) = current["id"].as_str().and_then(|id| by_id.get(id)) {
                    request(previous, current)?;
                }
            }
        }
        (Some(Value::Object(old)), Some(Value::Object(new))) => {
            for (id, versions) in new {
                if let (Some(old), Some(new)) = (
                    old.get(id).and_then(Value::as_array),
                    versions.as_array_mut(),
                ) {
                    for current in new {
                        // Versions are ordered oldest first. Each role's exact
                        // identity fence decides whether the existing token fits.
                        for previous in old.iter().rev() {
                            request(previous, current)?;
                        }
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Phase, ProcessIdentity};

    /// Trace: FR-005-AC-4. Provenance: SWM-622.
    #[test]
    fn existing_tokens_require_exact_identity_and_ownership_fences() -> Result<()> {
        let mut row = crate::metrics::tests::request(1, "owner".into(), Phase::Running);
        row.worker_generation = 1;
        row.worker = Some(ProcessIdentity {
            pid: 42,
            started_seconds: 100,
        });
        row.watchdog = Some(ProcessIdentity {
            pid: 43,
            started_seconds: 100,
        });
        row.client = Some(ProcessIdentity {
            pid: 44,
            started_seconds: 100,
        });
        row.client_pid_namespace = Some("client-ns".into());
        row.pid_namespace = Some("worker-ns".into());
        let current = serde_json::json!({"store_id":"store", "requests":[row]});
        let mut previous = current.clone();
        for role in ["worker", "watchdog", "client"] {
            previous["requests"][0][role]["started_ticks"] = 123.into();
        }
        let mut preserved = current.clone();
        preserve(&previous, &mut preserved)?;
        for role in ["worker", "watchdog", "client"] {
            assert_eq!(preserved["requests"][0][role]["started_ticks"], 123);
        }
        for field in [
            "store",
            "request",
            "generation",
            "namespace",
            "pid",
            "birth",
        ] {
            let mut changed = current.clone();
            match field {
                "store" => changed["store_id"] = "other".into(),
                "request" => changed["requests"][0]["id"] = "other:r1".into(),
                "generation" => changed["requests"][0]["worker_generation"] = 2.into(),
                "namespace" => changed["requests"][0]["pid_namespace"] = "other-ns".into(),
                "pid" => changed["requests"][0]["worker"]["pid"] = 99.into(),
                "birth" => changed["requests"][0]["worker"]["started_seconds"] = 101.into(),
                _ => unreachable!(),
            }
            preserve(&previous, &mut changed)?;
            assert!(
                changed["requests"][0]["worker"]
                    .get("started_ticks")
                    .is_none(),
                "{field}"
            );
        }
        let mut unchanged = current.clone();
        preserve(&current, &mut unchanged)?;
        assert_eq!(unchanged, current);
        Ok(())
    }
}
