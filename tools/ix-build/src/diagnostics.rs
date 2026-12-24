// SPDX-License-Identifier: MIT
//! One diagnostic object feeds stderr, the durable ledger and status.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use ix_build::wire::{Code, Diagnostic, Value};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::error::{Error, ErrorCode, Result};
use crate::model::{MemoryEnforcement, Phase, Request, StopReason};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Failure {
    pub request_id: String,
    pub class: String,
    #[serde(flatten)]
    pub diagnostic: Diagnostic,
}

impl Failure {
    pub(crate) fn refused(
        code: Code,
        class: &str,
        key: &str,
        limit: Value,
        measured: Value,
        what: &str,
    ) -> Self {
        Self {
            request_id: "pending".to_owned(),
            class: class.to_owned(),
            diagnostic: Diagnostic::failure(
                code,
                "pending",
                key,
                limit,
                measured,
                what,
                "not-started/command",
            ),
        }
    }

    pub(crate) fn emit(&self, state: &Path) -> Result<()> {
        if let Some(message) = &self.diagnostic.message {
            eprintln!("{message}");
        }
        // The same typed payload is durable even when admission was refused
        // before a request could occupy the queue.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .mode(0o600)
            .open(state.join("failures.jsonl"))?;
        file.lock()?;
        serde_json::to_writer(&mut file, self)?;
        file.write_all(b"\n")?;
        file.sync_data()?;
        Ok(())
    }
}

fn command_name(request: &Request) -> String {
    request
        .command
        .first()
        .and_then(|command| Path::new(command).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "command".to_owned())
}

pub(crate) fn process(request: &Request, refused: bool) -> String {
    let name = command_name(request);
    if refused {
        return format!("not-started/{name}");
    }
    request.watchdog.as_ref().map_or_else(
        || format!("unknown/{name}"),
        |watchdog| format!("pgid:{}/{name}", watchdog.pid),
    )
}

/// Implements: FR-005-AC-5.
pub(crate) fn for_request(request: &Request, config: &Config, clock: u64) -> Diagnostic {
    let id = &request.id.0;
    if request.reason.as_deref() == Some("operator_release") {
        return Diagnostic::failure(
            Code::SupervisionLost,
            id,
            "policy.operator_release_allowed",
            true.into(),
            true.into(),
            request
                .supervision_detail
                .as_deref()
                .unwrap_or("explicit operator release"),
            "not-signalled/operator-release",
        );
    }
    if request.reason.as_deref() == Some("target_unavailable") {
        return Diagnostic::failure(
            Code::TargetUnavailable,
            id,
            "command.target_writable",
            true.into(),
            false.into(),
            request
                .supervision_detail
                .as_deref()
                .unwrap_or("target preparation failed"),
            &process(request, true),
        );
    }
    let memory_key = request.memory_limit_key.clone().unwrap_or_else(|| {
        if config.memory_per_job_by_class.contains_key(&request.class) {
            format!(
                "policy.memory_per_job_by_class.{}*parallelism",
                request.class
            )
        } else {
            "policy.memory_limit_per_job_bytes*parallelism".to_owned()
        }
    });
    let killed = process(
        request,
        request.lease_record.is_none()
            || request
                .lease_record
                .as_ref()
                .is_some_and(|record| record.memory_enforcement == MemoryEnforcement::Refused),
    );
    let finish = |code, key: &str, limit: Value, value: Value, what: &str| {
        let killed = if code == Code::OomKilled {
            request
                .lease_record
                .as_ref()
                .and_then(|record| record.oom_scope.as_ref().or(record.memory_scope.as_ref()))
                .map(|scope| format!("scope:{scope}/{}", command_name(request)))
                .unwrap_or_else(|| killed.clone())
        } else {
            killed.clone()
        };
        let advice = if matches!(code, Code::RssCap | Code::OomKilled) {
            let advice = if key == "cgroup.memory.max" {
                "cap source=nested scope MemoryMax; remove the nested cap and use ix-build run --memory within policy ceilings"
            } else if key == "request.memory_bytes" {
                "cap source=--memory; increase run --memory within policy.max_request_memory and the class cap"
            } else if key.starts_with("history.") {
                "cap source=measured history; rerun the command, which raises the cap after a kill by its own cap, or use run --memory within policy ceilings"
            } else if key.contains("[caps=") {
                "cap source=policy maximum, below the class default; raise the named maximum or reduce jobs"
            } else {
                "cap source=per-job policy; increase the named per-job limit or request run --memory within the request and class ceilings"
            };
            Some(format!(
                "{advice}; class_cap=policy.memory_cap_by_class.{}={}; request_ceiling=policy.max_request_memory={}",
                request.class,
                config
                    .memory_cap_by_class
                    .get(&request.class)
                    .map_or_else(|| "unlimited".into(), |cap| cap.to_string()),
                config
                    .request_memory_cap()
                    .map_or_else(|| "unavailable".into(), |cap| cap.to_string())
            ))
        } else {
            None
        };
        let detail = if code == Code::SupervisionLost {
            request
                .supervision_detail
                .as_ref()
                .map(|detail| format!("{what}; detail={detail}"))
        } else {
            None
        };
        let mut diagnostic = Diagnostic::failure(
            code,
            id,
            key,
            limit,
            value,
            detail.as_deref().unwrap_or(what),
            &killed,
        );
        if let Some(advice) = advice
            && let Some(message) = &mut diagnostic.message
        {
            message.push_str("; ");
            message.push_str(&advice);
        }
        diagnostic
    };
    if let Some(record) = request
        .lease_record
        .as_ref()
        .filter(|record| record.oom_kill_count > 0 || record.scope_oom_killed)
    {
        let nested = record
            .oom_scope
            .as_ref()
            .is_some_and(|scope| Some(scope) != record.memory_scope.as_ref());
        return finish(
            Code::OomKilled,
            if nested {
                "cgroup.memory.max"
            } else {
                &memory_key
            },
            if nested {
                record
                    .oom_scope_limit_bytes
                    .map_or_else(|| Value::from("unavailable"), Value::from)
            } else {
                request.memory_cap_bytes.unwrap_or(0).into()
            },
            request
                .measured_memory_bytes
                .map_or_else(|| Value::from("unavailable"), Value::from),
            &format!(
                "rss_bytes; cgroup_oom_kill={}; cgroup_memory_peak_bytes={}",
                if record.oom_kill_count > 0 {
                    record.oom_kill_count.to_string()
                } else {
                    "unavailable; source=systemd.Result=oom-kill".to_owned()
                },
                record
                    .memory_sample
                    .as_ref()
                    .filter(|sample| matches!(
                        sample.metric,
                        crate::model::MemoryMetric::CgroupMemoryPeak
                    ))
                    .map_or_else(
                        || "unavailable".to_owned(),
                        |sample| sample.bytes.to_string()
                    )
            ),
        );
    }
    match request.stop {
        Some(StopReason::MemoryCap) => {
            let sample = request
                .lease_record
                .as_ref()
                .and_then(|record| record.memory_sample.as_ref());
            return finish(
                Code::RssCap,
                &memory_key,
                request.memory_cap_bytes.unwrap_or(0).into(),
                sample
                    .map(|sample| sample.bytes)
                    .or(request.measured_memory_bytes)
                    .map_or_else(|| Value::from("unavailable"), Value::from),
                sample.map_or("rss_bytes", |sample| sample.metric.as_str()),
            );
        }
        Some(StopReason::TimedOut) => {
            let interval_started = request
                .hold_deadline_clock_ms
                .map(|deadline| deadline.saturating_sub(config.hold_ms))
                .or(request.command_started_clock_ms)
                .or(request.started_clock_ms)
                .unwrap_or(clock);
            return finish(
                Code::HoldTimeout,
                "policy.hold_ms",
                config.hold_ms.into(),
                clock.saturating_sub(interval_started).into(),
                "output_or_cpu_inactivity_ms",
            );
        }
        Some(StopReason::Cancelled) => {
            return finish(
                Code::Cancelled,
                "policy.run_permitted",
                true.into(),
                false.into(),
                "cancelled by caller",
            );
        }
        None => {}
    }
    match request.reason.as_deref() {
        Some("rss_cap") => {
            let scoped = request
                .lease_record
                .as_ref()
                .is_some_and(|record| record.memory_enforcement == MemoryEnforcement::SystemdScope);
            return finish(
                if scoped {
                    Code::OomKilled
                } else {
                    Code::RssCap
                },
                &memory_key,
                request.memory_cap_bytes.unwrap_or(0).into(),
                if scoped {
                    Value::from(">=1")
                } else {
                    request
                        .measured_memory_bytes
                        .map_or_else(|| Value::from("unavailable"), Value::from)
                },
                if scoped {
                    "cgroup oom_kill counter"
                } else {
                    "rss_bytes"
                },
            );
        }
        Some("memory_cap_unavailable") => {
            return finish(
                Code::RefusedCapUnavailable,
                "policy.on_missing_cgroup",
                match config.on_missing_cgroup {
                    crate::config::OnMissingCgroup::Refuse => "refuse",
                    crate::config::OnMissingCgroup::RssWatchdog => "rss_watchdog",
                }
                .into(),
                "unavailable".into(),
                request
                    .lease_record
                    .as_ref()
                    .and_then(|r| r.memory_fallback_reason.as_deref())
                    .unwrap_or("required memory cap backend"),
            );
        }
        Some("supervision_degraded") => {
            // The observed command result is authoritative. A warning is
            // reported separately and must not claim a failure or a kill.
            return Diagnostic::default();
        }
        Some("supervisor_lost" | "supervision_lost" | "host_rebooted") => {
            let what = format!(
                "worker={} watchdog={}; command exit status not observed",
                request
                    .worker
                    .as_ref()
                    .map_or_else(|| "unavailable".to_owned(), |worker| worker.pid.to_string()),
                request.watchdog.as_ref().map_or_else(
                    || "unavailable".to_owned(),
                    |watchdog| watchdog.pid.to_string()
                )
            );
            return finish(
                Code::SupervisionLost,
                "policy.supervision_required",
                true.into(),
                false.into(),
                &what,
            );
        }
        _ => {}
    }
    if let Some(signal) = request.signal {
        return finish(
            Code::ExternalSignal,
            "policy.external_signals",
            "none".into(),
            Value::Integer(u64::try_from(signal).unwrap_or(0)),
            &format!("terminated by signal {signal} from outside ix-build"),
        );
    }
    if let Some(code) = request.exit_code.filter(|code| *code != 0) {
        return finish(
            Code::CommandExit,
            "policy.success_exit_code",
            0_u64.into(),
            Value::Integer(u64::try_from(code).unwrap_or(0)),
            "command exit status",
        );
    }
    if request.phase == Phase::Succeeded {
        return Diagnostic::default();
    }
    finish(
        Code::SupervisionLost,
        "policy.supervision_required",
        true.into(),
        "unavailable".into(),
        "command outcome unavailable",
    )
}

pub(crate) fn unscoped(error: &Error, request: String) -> Failure {
    if let Some(failure) = &error.failure {
        return failure.as_ref().clone();
    }
    let (code, key, limit) =
        if matches!(error.code, ErrorCode::Transition | ErrorCode::StoreVersion) {
            (
                if error.code == ErrorCode::StoreVersion {
                    Code::StoreVersion
                } else {
                    Code::InvalidTransition
                },
                "control.transition_valid",
                Value::Boolean(true),
            )
        } else if error.code == ErrorCode::CargoHomeUnavailable {
            (
                Code::CargoHomeUnavailable,
                "command.cargo_home_writable",
                Value::Boolean(true),
            )
        } else if error.code == ErrorCode::TargetUnavailable {
            (
                Code::TargetUnavailable,
                "command.target_writable",
                Value::Boolean(true),
            )
        } else if error.code == ErrorCode::Request {
            (
                Code::InvalidRequest,
                "policy.valid_request",
                Value::Boolean(true),
            )
        } else {
            (
                Code::StateUnavailable,
                "policy.state_access",
                Value::from("read_write"),
            )
        };
    Failure {
        request_id: request.clone(),
        class: "periodic".to_owned(),
        diagnostic: Diagnostic::failure(
            code,
            &request,
            key,
            limit,
            "unavailable".into(),
            &error.to_string(),
            "not-started/command",
        ),
    }
}

#[cfg(test)]
mod tests {
    /// Trace: FR-005-AC-4. Provenance: SWM-472.
    #[test]
    fn rss_cap_names_explicit_and_per_job_sources_with_class_ceiling_and_remedy()
    -> super::Result<()> {
        let mut request =
            crate::metrics::tests::request(1, "fixture".into(), crate::model::Phase::Failed);
        request.class = "point".into();
        request.stop = Some(crate::model::StopReason::MemoryCap);
        request.memory_cap_bytes = Some(12_000_000_000);
        request.measured_memory_bytes = Some(13_000_000_000);
        let mut config = crate::config::Config::default();
        config
            .memory_cap_by_class
            .insert("point".into(), 24_000_000_000);
        for (key, source) in [
            ("request.memory_bytes", "cap source=--memory"),
            (
                "policy.memory_limit_per_job_bytes*parallelism",
                "cap source=per-job policy",
            ),
            (
                "policy.memory_per_job_by_class.point*parallelism",
                "cap source=per-job policy",
            ),
        ] {
            request.memory_limit_key = Some(key.into());
            let diagnostic = super::for_request(&request, &config, 10);
            assert_eq!(diagnostic.code, Some(ix_build::wire::Code::RssCap));
            let message = diagnostic
                .message
                .ok_or_else(|| super::Error::new(super::ErrorCode::State, "missing cap message"))?;
            for text in [
                key,
                source,
                "increase",
                "policy.memory_cap_by_class.point=24000000000",
                "policy.max_request_memory=",
            ] {
                assert!(message.contains(text), "{message} lacks {text}");
            }
        }
        Ok(())
    }

    use super::*;

    /// Provenance: SWM-421. Trace: FR-005-AC-4
    #[test]
    fn state_failure_keeps_the_error_kind_and_message() {
        let error = Error::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        let failure = unscoped(&error, "fixture:r1".into());
        assert_eq!(failure.diagnostic.code, Some(Code::StateUnavailable));
        assert_eq!(
            failure.diagnostic.measured_what.as_deref(),
            Some("Io: PermissionDenied: permission denied")
        );
        assert_eq!(
            failure.diagnostic.message.as_deref(),
            Some(
                "ix-build: IB_STATE_UNAVAILABLE request=fixture:r1 limit=policy.state_access=read_write measured=unavailable (Io: PermissionDenied: permission denied) killed=not-started/command"
            )
        );
    }

    /// Provenance: SWM-421. Trace: FR-005-AC-4
    #[test]
    fn state_failure_keeps_the_supervision_cause() {
        let error = Error::new(
            ErrorCode::State,
            "command-tree memory supervision unavailable",
        );
        let failure = unscoped(&error, "fixture:r2".into());
        assert_eq!(failure.diagnostic.code, Some(Code::StateUnavailable));
        assert_eq!(
            failure.diagnostic.measured_what.as_deref(),
            Some("State: command-tree memory supervision unavailable")
        );
    }
}
