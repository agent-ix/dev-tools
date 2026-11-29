// SPDX-License-Identifier: MIT
//! Durable operator admission holds, independent of request lifetime and order.
use crate::error::{Error, ErrorCode, Result};
use crate::store::Store;
use serde::{Deserialize, Serialize};

/// Persisted host admission state machine. Missing legacy state means Open.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Mode {
    /// New leases may be admitted subject to policy.
    #[default]
    Open,
    /// New admissions are held without changing any request's order.
    Held {
        /// Durable pause details.
        hold: Hold,
    },
}

// Streaming decoding keeps unknown fields visible to the record warning adapter;
// serde's internally tagged derive buffers them and bypasses that adapter.
impl<'de> Deserialize<'de> for Mode {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Mode;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an admission mode record")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Mode, M::Error> {
                use serde::de::Error;
                let mut state = None;
                let mut hold = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "state" => {
                            if state.is_some() {
                                return Err(M::Error::duplicate_field("state"));
                            }
                            state = Some(map.next_value::<String>()?);
                        }
                        "hold" => {
                            if hold.is_some() {
                                return Err(M::Error::duplicate_field("hold"));
                            }
                            hold = Some(map.next_value::<Hold>()?);
                        }
                        _ => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                match state
                    .as_deref()
                    .ok_or_else(|| M::Error::missing_field("state"))?
                {
                    "open" => Ok(Mode::Open),
                    "held" => Ok(Mode::Held {
                        hold: hold.ok_or_else(|| M::Error::missing_field("hold"))?,
                    }),
                    other => Err(M::Error::unknown_variant(other, &["open", "held"])),
                }
            }
        }
        decoder.deserialize_map(Visitor)
    }
}

/// Current host-wide admission hold. No request is removed or cancelled.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Hold {
    /// Installer process or operator identity creating the hold.
    #[serde(default, skip_serializing_if = "ix_build::wire::persistence::hide")]
    pub holder: String,
    /// Unique hold identity, used to avoid releasing another operator's hold.
    pub id: String,
    /// UTC creation time, retained across process and host restarts.
    pub since_ms: u64,
    /// Duration after which the monitoring rule should alert.
    pub alert_after_ms: u64,
    /// Operator pause or installation drain.
    pub reason: String,
    /// Absolute UTC deadline for the overdue-hold alert.
    pub deadline_ms: u64,
}

/// Optional diagnostics, identity-bound so stale metadata cannot describe a new hold.
#[derive(Deserialize, Serialize)]
pub(crate) struct HoldMetadata {
    pub id: String,
    pub holder: String,
}

pub(crate) fn pause(store: &Store, alert_after_ms: u64) -> Result<Hold> {
    let _guard = store.try_lock_member("admission.lock")?.ok_or_else(|| {
        Error::new(
            ErrorCode::Configuration,
            "admission transition is busy; retry queue pause",
        )
    })?;
    pause_locked(store, "operator", alert_after_ms)
}

pub(crate) fn pause_locked(store: &Store, kind: &str, alert_after_ms: u64) -> Result<Hold> {
    let since_ms = crate::runtime::now_ms()?;
    write_hold(
        store,
        kind,
        since_ms,
        since_ms.saturating_add(alert_after_ms),
    )
}

#[cfg(test)]
pub(crate) fn pause_until_locked(store: &Store, kind: &str, deadline_ms: u64) -> Result<Hold> {
    let since_ms = crate::runtime::now_ms()?;
    if since_ms >= deadline_ms {
        return Err(Error::new(
            ErrorCode::Configuration,
            "drain aborted, retry in a quiet window",
        ));
    }
    write_hold(store, kind, since_ms, deadline_ms)
}

/// Provenance: SWM-515.
fn write_hold(store: &Store, kind: &str, since_ms: u64, deadline_ms: u64) -> Result<Hold> {
    if store.queue_hold()?.is_some() {
        return Err(Error::new(
            ErrorCode::Transition,
            "queue is already paused; use queue resume before install drain",
        ));
    }
    let hold = Hold {
        holder: format!("uid={} pid={}", nix::unistd::geteuid(), std::process::id()),
        id: crate::store::random_id()?,
        since_ms,
        alert_after_ms: deadline_ms.saturating_sub(since_ms),
        reason: kind.to_owned(),
        deadline_ms,
    };
    store.write_atomic(
        "queue-hold.meta.json",
        &serde_json::to_vec(&HoldMetadata {
            id: hold.id.clone(),
            holder: hold.holder.clone(),
        })?,
    )?;
    store.write_atomic(
        "queue-hold.json",
        &ix_build::wire::persistence::to_vec(&Mode::Held { hold: hold.clone() })?,
    )?;
    Ok(hold)
}

pub(crate) fn resume(store: &Store) -> Result<()> {
    let _guard = store.try_lock_member("admission.lock")?.ok_or_else(|| {
        Error::new(
            ErrorCode::Transition,
            "installation drain is active; queue resume cannot release its admission guard",
        )
    })?;
    crate::install::recover_transaction(store)?;
    resume_locked(store, None)
}

pub(crate) fn resume_locked(store: &Store, expected: Option<&str>) -> Result<()> {
    if let Mode::Held { hold } = store
        .read_member::<Mode>("queue-hold.json", 4096)?
        .unwrap_or_default()
    {
        if expected.is_some_and(|id| id != hold.id) {
            return Err(Error::new(
                ErrorCode::Transition,
                "admission hold identity changed; refusing to release it",
            ));
        }
        store.write_atomic("queue-hold.json", &serde_json::to_vec(&Mode::Open)?)?;
    } else {
        return Err(Error::new(
            ErrorCode::Transition,
            "queue resume requires Held admission mode",
        ));
    }
    Ok(())
}

pub(crate) fn append_metrics(text: &mut String, host: &str, hold: Option<&Hold>, now: u64) {
    let host = crate::metrics::escape_label(host);
    for (name, help, value) in [
        (
            "ix_build_queue_paused",
            "Whether admission is durably paused.",
            f64::from(hold.is_some()),
        ),
        (
            "ix_build_queue_hold_age_seconds",
            "Age of the durable admission hold in seconds.",
            hold.map_or(0.0, |h| now.saturating_sub(h.since_ms) as f64 / 1000.0),
        ),
        (
            "ix_build_queue_hold_alert_after_seconds",
            "Configured hold age alert threshold in seconds.",
            hold.map_or(0.0, |h| h.alert_after_ms as f64 / 1000.0),
        ),
    ] {
        text.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} gauge\n{name}{{host=\"{host}\"}} {value}\n"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_pause_persists_across_reopen_and_resumes_without_touching_requests() -> Result<()> {
        let root = tempfile::tempdir()?;
        let policy = root.path().join("policy.json");
        std::fs::write(
            &policy,
            serde_json::to_vec(&crate::config::Config::default())?,
        )?;
        let store = Store::open(&root.path().join("state"), &policy)?;
        crate::runtime::enqueue(
            &store,
            "operator-fixture",
            "SWM-428",
            1,
            0,
            None,
            &["true".into()],
        )?;
        let before = std::fs::read(store.path.join("state.json"))?;
        let hold = pause(&store, 1000)?;
        assert_eq!(hold.reason, "operator");
        assert!(hold.deadline_ms >= hold.since_ms + 1000);
        drop(store);
        let store = Store::open_existing(&root.path().join("state"), &policy)?;
        assert_eq!(store.queue_hold()?.map(|hold| hold.id), Some(hold.id));
        assert!(store.try_admission_lock()?.is_none());
        assert!(crate::runtime::status(&store)?.queue_hold.is_some());
        resume(&store)?;
        assert!(store.try_admission_lock()?.is_some());
        assert_eq!(std::fs::read(store.path.join("state.json"))?, before);
        assert_eq!(
            std::fs::read_to_string(store.path.join("queue-hold.json"))?,
            "{\"state\":\"open\"}"
        );
        Ok(())
    }

    #[test]
    fn queue_mode_illegal_transitions_have_stable_errors_and_never_release_other_holds()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = Store {
            path: root.path().to_owned(),
            config_path: root.path().join("policy.json"),
        };
        assert_eq!(
            resume(&store).err().map(|e| e.code),
            Some(ErrorCode::Transition)
        );
        let hold = pause(&store, 1000)?;
        assert_eq!(
            pause(&store, 2000).err().map(|e| e.code),
            Some(ErrorCode::Transition)
        );
        assert_eq!(
            resume_locked(&store, Some("wrong-owner"))
                .err()
                .map(|e| e.code),
            Some(ErrorCode::Transition)
        );
        assert_eq!(store.queue_hold()?.map(|h| h.id), Some(hold.id));
        resume(&store)?;
        assert_eq!(
            resume(&store).err().map(|e| e.code),
            Some(ErrorCode::Transition)
        );
        Ok(())
    }

    #[test]
    fn queue_hold_metrics_use_only_host_and_hand_written_values() {
        let mut text = String::new();
        append_metrics(
            &mut text,
            "fixture",
            Some(&Hold {
                id: "private".into(),
                holder: "fixture".into(),
                since_ms: 1000,
                alert_after_ms: 2000,
                deadline_ms: 3000,
                reason: "operator".into(),
            }),
            4500,
        );
        assert!(text.contains("ix_build_queue_paused{host=\"fixture\"} 1\n"));
        assert!(text.contains("ix_build_queue_hold_age_seconds{host=\"fixture\"} 3.5\n"));
        assert!(text.contains("ix_build_queue_hold_alert_after_seconds{host=\"fixture\"} 2\n"));
        assert!(!text.contains("private"));
    }
}

#[cfg(test)]
mod expiry_tests {
    use super::*;
    /// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-504.
    #[test]
    fn expired_drain_lifts_but_interrupted_swap_stays_fenced_until_recovery() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = Store {
            path: root.path().to_owned(),
            config_path: root.path().join("policy.json"),
        };
        let hold = Hold {
            holder: "fixture".into(),
            id: "expired".into(),
            since_ms: 1,
            deadline_ms: 2,
            alert_after_ms: 1,
            reason: "install_drain".into(),
        };
        store.write_atomic(
            "queue-hold.json",
            &serde_json::to_vec(&Mode::Held { hold })?,
        )?;
        assert!(store.queue_hold()?.is_none());
        assert!(store.try_admission_lock()?.is_some());
        std::fs::write(
            store.path.join("install-transaction.json"),
            b"{\"stage\":\"swapped\",\"entries\":[]}",
        )?;
        assert!(store.queue_hold()?.is_some());
        assert!(store.try_admission_lock()?.is_none());
        std::fs::remove_file(store.path.join("install-transaction.json"))?;
        resume_locked(&store, Some("expired"))?;
        assert_eq!(
            std::fs::read_to_string(store.path.join("queue-hold.json"))?,
            "{\"state\":\"open\"}"
        );
        Ok(())
    }
}
