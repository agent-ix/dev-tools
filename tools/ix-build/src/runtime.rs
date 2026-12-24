// SPDX-License-Identifier: MIT
//! Per-request durable supervisors; no daemon or inherited shell is required.

use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ix_trace_rs::implements;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::{Config, HostSample};
use crate::error::{Error, ErrorCode, Result};
use crate::model::{
    CommandOutcome, Completion, Event, HoldDecision, LeaseRecord, MemoryEnforcement, Phase,
    Request, RequestId, StopReason,
};
use crate::process::{IdentityState, Processes, group_absent};
use crate::scope_properties::ScopeProperties;
use crate::sizing::{Kind, Source};
use crate::store::Store;

pub(crate) fn now_ms() -> Result<u64> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::new(ErrorCode::State, "system clock before Unix epoch"))?
        .as_millis();
    u64::try_from(millis).map_err(|_| Error::new(ErrorCode::State, "system clock out of range"))
}

pub(crate) fn clock_ms() -> Result<u64> {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    let seconds = u64::try_from(time.tv_sec)
        .map_err(|_| Error::new(ErrorCode::State, "monotonic clock out of range"))?;
    let nanos = u64::try_from(time.tv_nsec)
        .map_err(|_| Error::new(ErrorCode::State, "monotonic clock out of range"))?;
    seconds
        .checked_mul(1000)
        .and_then(|value| value.checked_add(nanos / 1_000_000))
        .ok_or_else(|| Error::new(ErrorCode::State, "monotonic clock overflow"))
}

/// Reuse only a live inherited lease whose command tree contains this caller.
/// Provenance: SWM-571. Implements: FR-005-AC-4.
pub(crate) fn nested_command(store: &Store, command: &[String]) -> Result<Option<Command>> {
    if std::env::var_os("IX_BUILD_LEASE_STATE")
        .map(std::path::PathBuf::from)
        .as_deref()
        != Some(store.path.as_path())
    {
        return Ok(None);
    }
    let Some(id) = std::env::var_os("IX_BUILD_REQUEST_ID") else {
        return Ok(None);
    };
    let id = RequestId(id.to_string_lossy().into_owned());
    // Launch publishes the command birth identity under this same lock after
    // spawn. An immediately executing child must wait for that publication.
    let (request, mut config) =
        store.transaction(|state, config| Ok((state.find(&id)?.clone(), config.clone())))?;
    let record = request.lease_record.as_ref();
    let verified = request.phase == Phase::Running
        && request.stop.is_none()
        && request.pid_namespace == crate::process::pid_namespace()?
        && record
            .and_then(|record| record.command.as_ref())
            .is_some_and(|root| Processes::read().command_descendant(root, std::process::id()));
    if !verified {
        return Err(Error::new(
            ErrorCode::Request,
            "inherited lease is no longer running or caller is outside its command tree; nested command not started",
        ));
    }
    let record =
        record.ok_or_else(|| Error::new(ErrorCode::State, "inherited lease record missing"))?;
    config.cargo_build_jobs = record.cargo_build_jobs;
    config.rust_test_threads = record.rust_test_threads;
    validate_parallelism_input(command, None, None)?;
    let mut arguments = command.get(1..).unwrap_or_default().to_vec();
    let mut no_arguments = Vec::new();
    let invocation = cargo_invocation(command, None, None);
    let environment_arguments = match &invocation {
        Some(invocation) => &mut arguments[invocation.index..],
        None => &mut no_arguments,
    };
    let prepared = prepare_build_environment(
        &config,
        environment_arguments,
        invocation.as_ref().and_then(|invocation| invocation.jobs),
        invocation
            .as_ref()
            .and_then(|invocation| invocation.threads),
        1,
    );
    if let Some(invocation) = invocation
        && invocation.index > 0
    {
        let grants = std::iter::once("IX_BUILD_LEASE=1".to_owned())
            .chain(
                prepared
                    .cargo_build_jobs_env
                    .as_ref()
                    .map(|value| format!("CARGO_BUILD_JOBS={value}")),
            )
            .chain(
                prepared
                    .rust_test_threads_env
                    .as_ref()
                    .map(|value| format!("RUST_TEST_THREADS={value}")),
            );
        arguments.splice(invocation.index - 1..invocation.index - 1, grants);
    }
    let mut nested = Command::new(
        command
            .first()
            .ok_or_else(|| Error::new(ErrorCode::Request, "empty nested command"))?,
    );
    nested.args(arguments);
    if let Some(value) = prepared.cargo_build_jobs_env {
        nested.env("CARGO_BUILD_JOBS", value);
    }
    if let Some(value) = prepared.rust_test_threads_env {
        nested.env("RUST_TEST_THREADS", value);
    }
    Ok(Some(nested))
}

#[cfg(test)]
pub(crate) fn enqueue(
    store: &Store,
    owner: &str,
    ticket: &str,
    units: u32,
    priority: u32,
    class: Option<&str>,
    command: &[String],
) -> Result<RequestId> {
    enqueue_with_memory(store, owner, ticket, units, priority, class, command, None)
}

#[allow(clippy::too_many_arguments)]
/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
pub(crate) fn enqueue_with_memory(
    store: &Store,
    owner: &str,
    ticket: &str,
    units: u32,
    priority: u32,
    class: Option<&str>,
    command: &[String],
    memory: Option<u64>,
) -> Result<RequestId> {
    enqueue_with_memory_and_notification(
        store, owner, ticket, units, priority, class, command, memory, None, false,
    )
}

#[allow(clippy::too_many_arguments)]
#[implements("FR-005-AC-4")]
pub(crate) fn enqueue_with_memory_and_notification(
    store: &Store,
    owner: &str,
    ticket: &str,
    units: u32,
    priority: u32,
    class: Option<&str>,
    command: &[String],
    memory: Option<u64>,
    completion_notification_command: Option<&str>,
    detached: bool,
) -> Result<RequestId> {
    if owner.is_empty()
        || owner.len() > 256
        || ticket.is_empty()
        || ticket.len() > 128
        || command.is_empty()
        || command.len() > 256
        || command.iter().any(|arg| arg.len() > 32_768)
    {
        return Err(Error::new(
            ErrorCode::Request,
            "invalid owner, ticket or command bounds",
        ));
    }
    let cwd = std::env::current_dir()?;
    let cache_policy = Config::read(&store.config_path).ok();
    let cache_intent =
        crate::cache_publish::capture(cache_policy.as_ref().map(|p| &p.cache), &cwd, command);
    let telemetry = crate::telemetry::EventTelemetry::identity(&cwd, command);
    let caller_cargo_build_jobs = std::env::var("CARGO_BUILD_JOBS").ok();
    let caller_rust_test_threads = std::env::var("RUST_TEST_THREADS").ok();
    let caller_cargo_incremental = std::env::var("CARGO_INCREMENTAL").ok();
    let caller_cargo_target_dir = std::env::var("CARGO_TARGET_DIR").ok();
    validate_parallelism_input(
        command,
        caller_cargo_build_jobs.as_deref(),
        caller_rust_test_threads.as_deref(),
    )?;
    if let Some(warning) = nested_scope_warning(command) {
        eprintln!("ix-build: warning: {warning}");
    }
    let now = now_ms()?;
    let clock = clock_ms()?;
    store.transaction(|state, config| {
        let sequence = state.next_sequence;
        state.next_sequence = sequence
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorCode::State, "request sequence exhausted"))?;
        let id = RequestId(format!("{}:r{sequence}", state.store_id));
        let class_name = class.unwrap_or("periodic");
        let mut attempt_trace = requested_trace(
            config,
            class_name,
            command,
            caller_cargo_build_jobs.as_deref(),
            caller_rust_test_threads.as_deref(),
            units,
            state.used().saturating_add(units),
        );
        if let Some(bytes) = memory {
            attempt_trace.requested_memory_bytes = Some(bytes);
            attempt_trace.requested_memory_reservation_bytes = Some(bytes);
        }
        let result = (|| {
            if let Some(bytes) = memory {
                if bytes == 0 {
                    return Err(Error::new(
                        ErrorCode::Request,
                        "explicit --memory must be positive",
                    ));
                }
                let cap = config.request_memory_cap().unwrap_or(0);
                if bytes > cap {
                    return Err(Error::new(
                        ErrorCode::Request,
                        "explicit memory exceeds policy.max_request_memory",
                    )
                    .with_failure(crate::diagnostics::Failure::refused(
                        ix_build::wire::Code::RefusedClassCap,
                        class_name,
                        "policy.max_request_memory",
                        cap.into(),
                        bytes.into(),
                        "requested memory bytes",
                    )));
                }
                if let Some(cap) = config
                    .memory_cap_by_class
                    .get(class_name)
                    .filter(|cap| bytes > **cap)
                {
                    return Err(Error::new(
                        ErrorCode::Request,
                        "explicit memory exceeds class cap",
                    )
                    .with_failure(crate::diagnostics::Failure::refused(
                        ix_build::wire::Code::RefusedClassCap,
                        class_name,
                        &format!("policy.memory_cap_by_class.{class_name}"),
                        (*cap).into(),
                        bytes.into(),
                        "requested memory bytes",
                    )));
                }
                if config.memory_admission == crate::config::MemoryAdmissionMode::LeaseAccounted
                    && let Some(budget) =
                        config.memory_budget_bytes.filter(|budget| bytes > *budget)
                {
                    return Err(Error::new(
                        ErrorCode::Request,
                        "explicit memory exceeds admission budget",
                    )
                    .with_failure(crate::diagnostics::Failure::refused(
                        ix_build::wire::Code::RefusedMemoryBudget,
                        class_name,
                        "policy.memory_budget_bytes",
                        budget.into(),
                        bytes.into(),
                        "requested memory reservation bytes",
                    )));
                }
            }
            let owner_queued = state
                .requests
                .iter()
                .filter(|request| request.owner == owner && request.phase == Phase::Queued)
                .count() as u64;
            if owner_queued >= u64::from(config.owner_queue_cap()) {
                return Err(Error::new(
                    ErrorCode::Request,
                    "owner queue full; change policy.max_queued_per_owner to raise the limit",
                )
                .with_failure(crate::diagnostics::Failure::refused(
                    ix_build::wire::Code::RefusedQueue,
                    class_name,
                    "policy.max_queued_per_owner",
                    config.owner_queue_cap().into(),
                    owner_queued.saturating_add(1).into(),
                    "queued requests for owner; change policy.max_queued_per_owner to raise limit",
                )));
            }
            if units > config.maximum_units {
                return Err(
                    Error::new(ErrorCode::Request, "units exceed configured maximum").with_failure(
                        crate::diagnostics::Failure::refused(
                            ix_build::wire::Code::RefusedQueue,
                            class_name,
                            "policy.maximum_units",
                            config.maximum_units.into(),
                            units.into(),
                            "requested units",
                        ),
                    ),
                );
            }
            if priority > config.max_priority() {
                return Err(
                    Error::new(ErrorCode::Request, "priority exceeds configured maximum")
                        .with_failure(crate::diagnostics::Failure::refused(
                            ix_build::wire::Code::InvalidRequest,
                            class_name,
                            "policy.priority_classes.maximum",
                            config.max_priority().into(),
                            priority.into(),
                            "requested priority",
                        )),
                );
            }
            if units == 0 {
                return Err(Error::new(
                    ErrorCode::Request,
                    "units or priority outside configured bounds",
                ));
            }
            if state.requests.len() >= crate::config::MAX_REQUESTS {
                return Err(Error::new(
                    ErrorCode::State,
                    "retained request limit reached; prune terminal requests",
                )
                .with_failure(crate::diagnostics::Failure::refused(
                    ix_build::wire::Code::RefusedQueue,
                    class_name,
                    "policy.MAX_REQUESTS",
                    (crate::config::MAX_REQUESTS as u64).into(),
                    (state.requests.len() as u64).into(),
                    "retained requests",
                )));
            }
            let measured = (memory.is_none()
                && config.memory_admission == crate::config::MemoryAdmissionMode::LeaseAccounted)
                .then(|| {
                    measured_allocation(
                        &state.memory_history,
                        config,
                        class_name,
                        &telemetry.repo,
                        &WorkerInputs {
                            command,
                            jobs: caller_cargo_build_jobs.as_deref(),
                            threads: caller_rust_test_threads.as_deref(),
                            units,
                        },
                        state.used().saturating_add(units),
                    )
                })
                .flatten();
            let (memory_cargo_jobs, memory_rust_test_threads, memory_parallelism) =
                resolve_memory_parallelism(
                    config,
                    class_name,
                    memory.is_some(),
                    command,
                    caller_cargo_build_jobs.as_deref(),
                    caller_rust_test_threads.as_deref(),
                    units,
                    state.used().saturating_add(units),
                );
            let memory_cap_bytes = if memory.is_some() {
                memory
            } else if let Some(measured) = &measured {
                Some(measured.cap)
            } else {
                if config.memory_admission == crate::config::MemoryAdmissionMode::LeaseAccounted {
                    Some(estimate_memory_lease(
                        config,
                        class_name,
                        memory_parallelism,
                    )?)
                } else {
                    None
                }
            };
            let memory_reservation_bytes = if memory.is_some() {
                memory
            } else if let Some(measured) = &measured {
                measured.reservation
            } else {
                memory_cap_bytes
                    .map(|cap| {
                        estimate_memory_reservation(config, class_name, memory_parallelism)
                            .map(|bytes| bounded_reservation(config, bytes, cap))
                    })
                    .transpose()?
            };
            if memory.is_none()
                && let Some(reservation) = memory_reservation_bytes
            {
                validate_memory_reservation(config, class_name, memory_parallelism, reservation)?;
            }
            state.requests.push(Request {
                parent_request: std::env::var_os("IX_BUILD_LEASE_STATE")
                    .filter(|path| Path::new(path) == store.path)
                    .and_then(|_| std::env::var("IX_BUILD_REQUEST_ID").ok())
                    .map(RequestId),
                cache_intent,
                telemetry: telemetry.clone(),
                client: Some(Processes::self_identity()?),
                client_pid_namespace: crate::process::pid_namespace()?,
                detached,
                supervision_detail: None,
                memory_sample_failures: 0,
                pid_namespace: crate::process::pid_namespace()?,
                trace: ix_build::wire::RequestTrace {
                    lifecycle_state: "queued".to_owned(),
                    queue_depth_at_enqueue: u32::try_from(
                        state
                            .requests
                            .iter()
                            .filter(|request| request.phase == Phase::Queued)
                            .count()
                            .saturating_add(1),
                    )
                    .unwrap_or(u32::MAX),
                    queued_at_ms: Some(now),
                    ..attempt_trace.clone()
                },
                command_started_clock_ms: None,
                blocked_at_clock_ms: None,
                active_blocked_reasons: Vec::new(),
                peak_rss_bytes: None,
                measured_memory_bytes: None,
                id: id.clone(),
                sequence,
                owner: owner.to_owned(),
                ticket: ticket.to_owned(),
                units,
                priority,
                class: class_name.to_owned(),
                memory_cap_bytes,
                memory_reservation_bytes,
                memory_limit_key: memory_cap_bytes.map(|_| {
                    if memory.is_some() {
                        Source::Named.to_string()
                    } else if let Some(measured) = &measured {
                        measured.source.to_string()
                    } else {
                        default_source(config, class_name, memory_parallelism).to_string()
                    }
                }),
                memory_cargo_jobs,
                memory_rust_test_threads,
                memory_parallelism,
                caller_cargo_build_jobs,
                caller_rust_test_threads,
                caller_cargo_incremental,
                caller_cargo_target_dir,
                lease_record: None,
                enqueued_at_ms: now,
                enqueued_clock_ms: clock,
                started_at_ms: None,
                started_clock_ms: None,
                hold_deadline_clock_ms: None,
                hold_output_bytes: 0,
                hold_extensions: 0,
                hold_cpu_time_ms: 0,
                ended_at_ms: None,
                ended_clock_ms: None,
                heartbeat_at_ms: None,
                worker: None,
                worker_generation: 0,
                watchdog: None,
                command_finished: None,
                phase: Phase::Queued,
                stop: None,
                exit_code: None,
                signal: None,
                reason: None,
                command: command.to_vec(),
                completion_notification_command: completion_notification_command.map(str::to_owned),
                completion_notification_claimed: false,
                cwd,
            });
            state.event(&id, config, now, clock)?;
            Ok(id.clone())
        })();
        if let Err(error) = result {
            let mut failure = crate::diagnostics::unscoped(&error, id.0.clone());
            failure.request_id = id.0.clone();
            failure.class = class_name.to_owned();
            if let Some(message) = &mut failure.diagnostic.message {
                *message = message.replace("request=pending ", &format!("request={} ", id.0));
            }
            state.events.push(Event {
                telemetry: telemetry.clone(),
                correction: false,
                trace: ix_build::wire::RequestTrace {
                    diagnostic: failure.diagnostic.clone(),
                    lifecycle_state: "refused".to_owned(),
                    finished_at_ms: Some(now),
                    ..attempt_trace
                },
                kind: "refused".to_owned(),
                schema_version: 1,
                event_id: format!("{}:e{}", state.store_id, state.next_event),
                request_id: id,
                host: state.host.clone(),
                owner: owner.to_owned(),
                ticket: ticket.to_owned(),
                observed_at_ms: now,
                state: Phase::Failed,
                units,
                priority,
                class: class_name.to_owned(),
                capacity_units: config.capacity_units,
                free_units: config.capacity_units.saturating_sub(state.used()),
                wait_ms: 0,
                hold_ms: None,
                reason: Some("refused".to_owned()),
            });
            state.next_event = state
                .next_event
                .checked_add(1)
                .ok_or_else(|| Error::new(ErrorCode::State, "event sequence exhausted"))?;
            return Ok(Err(error.with_failure(failure)));
        }
        Ok(result)
    })?
}

#[allow(clippy::too_many_arguments)]
fn requested_trace(
    config: &Config,
    class: &str,
    command: &[String],
    jobs_env: Option<&str>,
    threads_env: Option<&str>,
    units: u32,
    active_units: u32,
) -> ix_build::wire::RequestTrace {
    let (jobs, threads, _) =
        resolve_build_parallelism(config, command, jobs_env, threads_env, units, active_units);
    let invocation = cargo_invocation(command, jobs_env, threads_env);
    let jobs_env = invocation.as_ref().map_or(jobs_env, |i| i.jobs);
    let threads_env = invocation.as_ref().map_or(threads_env, |i| i.threads);
    let start = invocation.as_ref().map_or(1, |i| i.index + 1);
    let mut args = command.get(start..).unwrap_or_default().to_vec();
    let requested_jobs = clamp_argument(&mut args, &["--jobs", "-j"], false, None)
        .and_then(|argument| argument.value)
        .and_then(|value| u32::try_from(value).ok())
        .or_else(|| jobs_env.and_then(|value| value.parse().ok()))
        .or(jobs);
    let requested_threads = clamp_test_threads(&mut args, None)
        .and_then(|argument| argument.value)
        .and_then(|value| u32::try_from(value).ok())
        .or_else(|| threads_env.and_then(|value| value.parse().ok()));
    let parallelism = u64::from(
        requested_jobs
            .unwrap_or(jobs.unwrap_or(units))
            .max(requested_threads.unwrap_or(threads.unwrap_or(0))),
    );
    let accounted = config.memory_admission == crate::config::MemoryAdmissionMode::LeaseAccounted;
    ix_build::wire::RequestTrace {
        requested_jobs,
        requested_memory_bytes: accounted
            .then(|| {
                parallelism.checked_mul(
                    config
                        .memory_per_job_by_class
                        .get(class)
                        .copied()
                        .unwrap_or(config.memory_limit_per_job_bytes),
                )
            })
            .flatten(),
        requested_memory_reservation_bytes: accounted
            .then(|| {
                parallelism.checked_mul(
                    config
                        .memory_reserve_per_job_by_class
                        .get(class)
                        .copied()
                        .unwrap_or(config.memory_reserve_per_job_bytes),
                )
            })
            .flatten(),
        ..Default::default()
    }
}

/// Largest hard cap policy grants one request of a class, and the key that sets it.
fn maximum_request(config: &Config, class: &str) -> (u64, String) {
    let request = config.request_memory_cap().unwrap_or(0);
    match config.memory_cap_by_class.get(class) {
        Some(cap) if *cap < request => (*cap, format!("policy.memory_cap_by_class.{class}")),
        _ => (request, "policy.max_request_memory".to_owned()),
    }
}

/// Class default for `parallelism` jobs, before any maximum applies.
fn default_memory(config: &Config, class: &str, parallelism: u32) -> u64 {
    let per_job = config
        .memory_per_job_by_class
        .get(class)
        .copied()
        .unwrap_or(config.memory_limit_per_job_bytes);
    per_job.saturating_mul(u64::from(parallelism))
}

/// Hard cap of a request that names no size: the class default, capped at the maximum.
/// Refused only when policy or the host leaves no memory for any request.
#[implements("FR-017-AC-15")]
fn estimate_memory_lease(config: &Config, class: &str, parallelism: u32) -> Result<u64> {
    let bytes = default_memory(config, class, parallelism);
    let (maximum, key) = maximum_request(config, class);
    if maximum == 0 {
        return Err(Error::new(
            ErrorCode::Request,
            format!("no request memory is available for class `{class}`"),
        )
        .with_failure(crate::diagnostics::Failure::refused(
            ix_build::wire::Code::RefusedClassCap,
            class,
            &key,
            maximum.into(),
            bytes.into(),
            "default hard cap bytes; policy or the host leaves no memory for a request",
        )));
    }
    Ok(bytes.min(maximum))
}

/// Refuse a named size above the per-request ceiling.
/// Implements: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-559.
fn validate_request_memory_cap(config: &Config, class: &str, bytes: u64) -> Result<()> {
    let cap = config.request_memory_cap().unwrap_or(0);
    if bytes > cap {
        return Err(Error::new(
            ErrorCode::Request,
            format!("requested hard cap {bytes} exceeds effective request ceiling {cap}; reduce memory or jobs to fit"),
        )
        .with_failure(crate::diagnostics::Failure::refused(
            ix_build::wire::Code::RefusedClassCap,
            class,
            "policy.max_request_memory",
            cap.into(),
            bytes.into(),
            "requested hard cap bytes; ceiling includes max_request_memory and idle-host live memory bounds; reduce memory or jobs to fit",
        )));
    }
    Ok(())
}

/// Hard cap that would be frozen by the next grant.
/// Implements: FR-005-AC-4. Provenance: SWM-559.
/// Implements: FR-015-AC-8. Provenance: SWM-572.
pub(crate) fn admission_memory_cap(
    request: &Request,
    config: &Config,
    active_units: u32,
) -> Result<u64> {
    validate_idle_reserve(request, config)?;
    if request.memory_limit_key.as_deref() == Some("request.memory_bytes") {
        let cap = request.memory_cap_bytes.unwrap_or(0);
        validate_request_memory_cap(config, &request.class, cap)?;
        return Ok(cap);
    }
    let (_, _, jobs) = resolve_memory_parallelism(
        config,
        &request.class,
        request.memory_limit_key.as_deref() == Some("request.memory_bytes"),
        &request.command,
        request.caller_cargo_build_jobs.as_deref(),
        request.caller_rust_test_threads.as_deref(),
        request.units,
        active_units,
    );
    estimate_memory_lease(config, &request.class, jobs)
}

/// Refuse units whose live reserve could not fit even an idle host.
/// Implements: FR-015-AC-8. Provenance: SWM-572.
fn validate_idle_reserve(request: &Request, config: &Config) -> Result<()> {
    if config.memory_admission == crate::config::MemoryAdmissionMode::LiveAvailable {
        let needed = u64::from(request.units)
            .saturating_mul(config.memory_per_unit_bytes)
            .saturating_add(config.memory_reserve_bytes);
        if needed > config.total_memory_bytes {
            return Err(Error::new(ErrorCode::Request,
                format!("idle-host memory reserve needs {needed} bytes, host has {}; reduce request units to fit", config.total_memory_bytes))
                .with_failure(crate::diagnostics::Failure::refused(
                    ix_build::wire::Code::RefusedMemoryBudget,
                    &request.class, "host.total_memory_bytes", config.total_memory_bytes.into(),
                    needed.into(), "idle-host memory reserve bytes; reduce request units to fit",
                )));
        }
    }
    Ok(())
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
fn estimate_memory_reservation(config: &Config, class: &str, parallelism: u32) -> Result<u64> {
    let per_job = config
        .memory_reserve_per_job_by_class
        .get(class)
        .copied()
        .unwrap_or(config.memory_reserve_per_job_bytes);
    let lease_bytes = u64::from(parallelism)
        .checked_mul(per_job)
        .ok_or_else(|| Error::new(ErrorCode::Request, "requested memory reservation overflows"))?;
    Ok(lease_bytes)
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
fn validate_memory_reservation(
    config: &Config,
    class: &str,
    parallelism: u32,
    lease_bytes: u64,
) -> Result<()> {
    let per_job = lease_bytes.div_ceil(u64::from(parallelism.max(1)));
    let budget = config.memory_budget_bytes.unwrap_or(0);
    if lease_bytes > budget {
        return Err(Error::new(
            ErrorCode::Request,
            format!("memory reservation {lease_bytes} exceeds memory budget {budget}; per-job reservation {per_job}; effective jobs {parallelism}"),
        )
        .with_failure(crate::diagnostics::Failure::refused(
            ix_build::wire::Code::RefusedMemoryBudget,
            class,
            "policy.memory_budget_bytes",
            budget.into(),
            lease_bytes.into(),
            &format!("memory reservation bytes; per_job_bytes={per_job}; effective_jobs={parallelism}"),
        )));
    }
    Ok(())
}

/// Number of leading `env` arguments before the command it runs.
pub(crate) fn env_prefix_length(command: &[String]) -> Option<usize> {
    command_invocation(command, None, None).map(|invocation| invocation.index)
}

/// Memory and workers one request would be granted now, with the source of its size.
pub(crate) struct Allocation {
    pub jobs: Option<u32>,
    pub threads: Option<u32>,
    pub parallelism: u32,
    pub cap: u64,
    pub reservation: Option<u64>,
    pub source: Source,
}

/// The policy key behind a default hard cap, and the maximum that capped it, if any.
#[implements("FR-017-AC-15")]
fn default_source(config: &Config, class: &str, parallelism: u32) -> Source {
    let default = if config.memory_per_job_by_class.contains_key(class) {
        format!("policy.memory_per_job_by_class.{class}*parallelism")
    } else {
        "policy.memory_limit_per_job_bytes*parallelism".to_owned()
    };
    let (maximum, limit) = maximum_request(config, class);
    if default_memory(config, class, parallelism) > maximum {
        Source::Capped { limit, default }
    } else {
        Source::Policy(default)
    }
}

/// The caller inputs that decide how many workers a command runs.
struct WorkerInputs<'a> {
    command: &'a [String],
    jobs: Option<&'a str>,
    threads: Option<&'a str>,
    units: u32,
}

/// Size a request that names no memory from its kind's history, keeping the workers
/// it asked for unless their measured size cannot fit. `None` means the policy default applies.
#[implements("FR-017-AC-1", "FR-017-AC-3", "FR-017-AC-10")]
fn measured_allocation(
    history: &crate::memory_history::MemoryHistory,
    config: &Config,
    class: &str,
    repo: &str,
    inputs: &WorkerInputs<'_>,
    active_units: u32,
) -> Option<Allocation> {
    let (jobs, threads, parallelism) = resolve_build_parallelism(
        config,
        inputs.command,
        inputs.jobs,
        inputs.threads,
        inputs.units,
        active_units,
    );
    let measured = crate::sizing::measure(
        history,
        config,
        &crate::sizing::Demand {
            class,
            kind: Kind::new(class, repo, inputs.command),
            jobs: parallelism,
            adjustable: jobs.is_some(),
            default_cap: estimate_memory_lease(config, class, parallelism).ok(),
        },
    )?;
    let fewer = measured.jobs < parallelism;
    Some(Allocation {
        jobs: jobs.map(|jobs| if fewer { measured.jobs } else { jobs }),
        threads: threads.map(|n| if fewer { n.min(measured.jobs) } else { n }),
        parallelism: measured.jobs,
        cap: measured.cap,
        reservation: Some(measured.reservation),
        source: measured.source(),
    })
}

/// Decide the memory and workers of a request under the current policy and history.
/// Implements: FR-005-AC-4, FR-015-AC-8.
#[implements("FR-017-AC-1", "FR-017-AC-3", "FR-017-AC-4")]
pub(crate) fn allocation(
    state: &crate::model::State,
    request: &Request,
    config: &Config,
    active_units: u32,
) -> Result<Allocation> {
    let named = request.memory_limit_key.as_deref() == Some("request.memory_bytes");
    let inputs = WorkerInputs {
        command: &request.command,
        jobs: request.caller_cargo_build_jobs.as_deref(),
        threads: request.caller_rust_test_threads.as_deref(),
        units: request.units,
    };
    if !named {
        validate_idle_reserve(request, config)?;
        if let Some(allocation) = measured_allocation(
            &state.memory_history,
            config,
            &request.class,
            &request.telemetry.repo,
            &inputs,
            active_units,
        ) {
            return Ok(allocation);
        }
    }
    let cap = admission_memory_cap(request, config, active_units)?;
    let (jobs, threads, parallelism) = resolve_memory_parallelism(
        config,
        &request.class,
        named,
        inputs.command,
        inputs.jobs,
        inputs.threads,
        inputs.units,
        active_units,
    );
    let accounted = config.memory_admission == crate::config::MemoryAdmissionMode::LeaseAccounted;
    Ok(Allocation {
        jobs,
        threads,
        parallelism,
        cap,
        reservation: if !named && accounted {
            Some(measured_reservation(
                state,
                config,
                &request.class,
                parallelism,
            )?)
        } else {
            request.memory_reservation_bytes
        },
        source: if named {
            Source::Named
        } else {
            default_source(config, &request.class, parallelism)
        },
    })
}

/// Child command behind an optional env prefix, retaining effective worker inputs.
struct CommandInvocation<'a> {
    index: usize,
    jobs: Option<&'a str>,
    threads: Option<&'a str>,
}

/// Inspect one argument vector consistently for estimation and child rewriting.
/// Implements: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-564.
fn command_invocation<'a>(
    command: &'a [String],
    mut jobs: Option<&'a str>,
    mut threads: Option<&'a str>,
) -> Option<CommandInvocation<'a>> {
    let basename = |value: &str| {
        Path::new(value)
            .file_name()
            .map(|v| v.to_string_lossy().into_owned())
    };
    let mut index = 0;
    if basename(command.first()?).as_deref() == Some("env") {
        index = 1;
        let mut options = true;
        while let Some(argument) = command.get(index) {
            let unset = if options && (argument == "-u" || argument == "--unset") {
                index += 1;
                Some(command.get(index)?.as_str())
            } else if options {
                argument
                    .strip_prefix("--unset=")
                    .or_else(|| argument.strip_prefix("-u").filter(|v| !v.is_empty()))
            } else {
                None
            };
            if let Some(key) = unset {
                match key {
                    "CARGO_BUILD_JOBS" => jobs = None,
                    "RUST_TEST_THREADS" => threads = None,
                    _ => {}
                }
            } else if options
                && (argument == "-i" || argument == "--ignore-environment" || argument == "-")
            {
                jobs = None;
                threads = None;
            } else if options && argument == "--" {
                options = false;
            } else if let Some((key, value)) = argument.split_once('=') {
                match key {
                    "CARGO_BUILD_JOBS" => jobs = Some(value),
                    "RUST_TEST_THREADS" => threads = Some(value),
                    _ => {}
                }
            } else {
                break;
            }
            index += 1;
        }
    }
    command.get(index)?;
    Some(CommandInvocation {
        index,
        jobs,
        threads,
    })
}

fn cargo_invocation<'a>(
    command: &'a [String],
    jobs: Option<&'a str>,
    threads: Option<&'a str>,
) -> Option<CommandInvocation<'a>> {
    let invocation = command_invocation(command, jobs, threads)?;
    Path::new(command.get(invocation.index)?)
        .file_name()
        .is_some_and(|name| name == "cargo")
        .then_some(invocation)
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
fn resolve_build_parallelism(
    config: &crate::config::Config,
    command: &[String],
    caller_cargo_build_jobs: Option<&str>,
    caller_rust_test_threads: Option<&str>,
    units: u32,
    active_units: u32,
) -> (Option<u32>, Option<u32>, u32) {
    let invocation = cargo_invocation(command, caller_cargo_build_jobs, caller_rust_test_threads);
    let is_cargo = invocation.is_some();
    let mut bounded_config = config.clone();
    let mut arguments = if let Some(invocation) = &invocation {
        command
            .get(invocation.index + 1..)
            .unwrap_or_default()
            .to_vec()
    } else {
        bounded_config.cargo_build_jobs = Some(units);
        bounded_config.rust_test_threads = Some(units);
        Vec::new()
    };
    let prepared = prepare_build_environment(
        &bounded_config,
        &mut arguments,
        invocation.as_ref().and_then(|i| i.jobs).or(if is_cargo {
            None
        } else {
            caller_cargo_build_jobs
        }),
        invocation.as_ref().and_then(|i| i.threads).or(if is_cargo {
            None
        } else {
            caller_rust_test_threads
        }),
        if is_cargo { active_units } else { 1 },
    );
    if is_cargo {
        let jobs = prepared.record.cargo_build_jobs.unwrap_or(units);
        let test_threads = prepared.record.rust_test_threads;
        (Some(jobs), test_threads, jobs.max(1))
    } else {
        (None, prepared.record.rust_test_threads, units)
    }
}

/// Fit automatic workers before allocation, preserving explicit total-memory sizing.
/// Implements: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-564.
#[allow(clippy::too_many_arguments)]
fn resolve_memory_parallelism(
    config: &Config,
    class: &str,
    explicit_memory: bool,
    command: &[String],
    jobs_env: Option<&str>,
    threads_env: Option<&str>,
    units: u32,
    active_units: u32,
) -> (Option<u32>, Option<u32>, u32) {
    let (jobs, threads, parallelism) =
        resolve_build_parallelism(config, command, jobs_env, threads_env, units, active_units);
    if explicit_memory || jobs.is_none() {
        return (jobs, threads, parallelism);
    }
    let per_job = config
        .memory_per_job_by_class
        .get(class)
        .copied()
        .unwrap_or(config.memory_limit_per_job_bytes);
    let (ceiling, _) = maximum_request(config, class);
    // Keep one worker; its default is then capped at the ceiling.
    let maximum = u32::try_from(ceiling / per_job.max(1))
        .unwrap_or(u32::MAX)
        .max(1);
    let jobs = jobs.map(|jobs| jobs.min(maximum));
    let threads = threads.map(|threads| threads.min(maximum));
    (jobs, threads, jobs.unwrap_or(1))
}

/// Reservation evaluated with the jobs that would be granted now, not at enqueue.
/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
pub(crate) fn admission_reservation(
    state: &crate::model::State,
    request: &Request,
    config: &Config,
    active_units: u32,
) -> Result<u64> {
    if request.memory_limit_key.as_deref() == Some("request.memory_bytes") {
        return Ok(request.reservation_bytes());
    }
    let inputs = WorkerInputs {
        command: &request.command,
        jobs: request.caller_cargo_build_jobs.as_deref(),
        threads: request.caller_rust_test_threads.as_deref(),
        units: request.units,
    };
    if let Some(reservation) = measured_allocation(
        &state.memory_history,
        config,
        &request.class,
        &request.telemetry.repo,
        &inputs,
        active_units,
    )
    .and_then(|allocation| allocation.reservation)
    {
        return Ok(reservation);
    }
    if config.memory_admission != crate::config::MemoryAdmissionMode::LeaseAccounted {
        return Ok(request.reservation_bytes());
    }
    let (_, _, jobs) = resolve_memory_parallelism(
        config,
        &request.class,
        false,
        inputs.command,
        inputs.jobs,
        inputs.threads,
        inputs.units,
        active_units,
    );
    measured_reservation(state, config, &request.class, jobs)
}

/// Trace: FR-005-AC-4
fn measured_reservation(
    state: &crate::model::State,
    config: &Config,
    class: &str,
    jobs: u32,
) -> Result<u64> {
    let bytes = state
        .memory_history
        .per_job(class, config)
        .saturating_mul(u64::from(jobs));
    let cap = estimate_memory_lease(config, class, jobs)?;
    Ok(bounded_reservation(config, bytes, cap))
}

/// A default reservation never exceeds its hard cap or the whole budget.
#[implements("FR-017-AC-15")]
fn bounded_reservation(config: &Config, bytes: u64, cap: u64) -> u64 {
    bytes
        .min(cap)
        .min(config.memory_budget_bytes.unwrap_or(u64::MAX))
}

fn validate_parallelism_input(
    command: &[String],
    cargo_jobs_environment: Option<&str>,
    test_threads_environment: Option<&str>,
) -> Result<()> {
    let invocation = cargo_invocation(command, cargo_jobs_environment, test_threads_environment);
    if command
        .first()
        .and_then(|p| Path::new(p).file_name())
        .is_some_and(|p| p == "env")
    {
        let parsed = command_invocation(command, cargo_jobs_environment, test_threads_environment);
        let cargo_intent = command.iter().skip(1).any(|arg| {
            arg.split_whitespace().next().is_some_and(|word| {
                Path::new(word)
                    .file_name()
                    .is_some_and(|name| name == "cargo")
            })
        });
        if cargo_intent
            && parsed
                .as_ref()
                .is_none_or(|i| command.get(i.index).is_some_and(|arg| arg.starts_with('-')))
        {
            return Err(Error::new(
                ErrorCode::Request,
                "unsupported env prefix; use assignments, -u/--unset, -i/--ignore-environment or -- before the command",
            ));
        }
    }
    let is_cargo = invocation.is_some();
    let cargo_jobs_environment = invocation
        .as_ref()
        .map_or(cargo_jobs_environment, |i| i.jobs);
    let test_threads_environment = invocation
        .as_ref()
        .map_or(test_threads_environment, |i| i.threads);
    let invalid_jobs = || {
        Error::new(
            ErrorCode::Request,
            "Cargo job limits must be positive integers",
        )
    };
    let invalid_threads = || {
        Error::new(
            ErrorCode::Request,
            "Rust test thread limits must be positive integers",
        )
    };
    if let Some(value) = cargo_jobs_environment
        && is_cargo
        && !value.parse::<u32>().is_ok_and(|jobs| jobs > 0)
    {
        return Err(invalid_jobs());
    }
    if let Some(value) = test_threads_environment
        && !value.parse::<u32>().is_ok_and(|threads| threads > 0)
    {
        return Err(invalid_threads());
    }
    if !is_cargo {
        return Ok(());
    }
    let arguments = command
        .get(invocation.as_ref().map_or(1, |i| i.index + 1)..)
        .unwrap_or_default();
    let end = arguments
        .iter()
        .position(|argument| argument == "--")
        .unwrap_or(arguments.len());
    let mut index = 0;
    while index < end {
        let argument = &arguments[index];
        if argument == "-j" || argument == "--jobs" {
            let value = arguments.get(index + 1).filter(|_| index + 1 < end);
            if !value.is_some_and(|value| value.parse::<u32>().is_ok_and(|jobs| jobs > 0)) {
                return Err(invalid_jobs());
            }
            index += 2;
            continue;
        }
        let long_value = argument
            .strip_prefix("--jobs=")
            .or_else(|| argument.strip_prefix("-j="))
            .or_else(|| {
                argument
                    .strip_prefix("-j")
                    .filter(|value| !value.is_empty())
            });
        if let Some(value) = long_value
            && !value.parse::<u32>().is_ok_and(|jobs| jobs > 0)
        {
            return Err(invalid_jobs());
        }
        index += 1;
    }
    {
        // nextest consumes this option before --; libtest consumes it after.
        let after = arguments;
        let mut index = 0;
        while index < after.len() {
            if after[index] == "--test-threads" {
                if !after
                    .get(index + 1)
                    .is_some_and(|value| value.parse::<u32>().is_ok_and(|threads| threads > 0))
                {
                    return Err(invalid_threads());
                }
                index += 2;
                continue;
            }
            if let Some(value) = after[index].strip_prefix("--test-threads=")
                && !value.parse::<u32>().is_ok_and(|threads| threads > 0)
            {
                return Err(invalid_threads());
            }
            index += 1;
        }
    }
    Ok(())
}

fn prepare_request_environment(
    config: &crate::config::Config,
    request: &Request,
    arguments: &mut Vec<String>,
) -> PreparedBuildEnvironment {
    let invocation = cargo_invocation(
        &request.command,
        request.caller_cargo_build_jobs.as_deref(),
        request.caller_rust_test_threads.as_deref(),
    );
    let mut reserved_config = config.clone();
    let mut no_arguments = Vec::new();
    let parallelism = request.memory_parallelism;
    reserved_config.cargo_build_jobs = Some(request.memory_cargo_jobs.unwrap_or(parallelism));
    reserved_config.rust_test_threads = if invocation.is_some() {
        request.memory_rust_test_threads
    } else {
        Some(parallelism)
    };
    let (settings, pressure) = (&reserved_config, 1);
    let environment_arguments = if let Some(invocation) = &invocation {
        &mut arguments[invocation.index..]
    } else {
        no_arguments.as_mut_slice()
    };
    let prepared = prepare_build_environment(
        settings,
        environment_arguments,
        invocation
            .as_ref()
            .map_or(request.caller_cargo_build_jobs.as_deref(), |i| i.jobs),
        invocation
            .as_ref()
            .map_or(request.caller_rust_test_threads.as_deref(), |i| i.threads),
        pressure,
    );
    if let Some(invocation) = invocation
        && invocation.index > 0
    {
        // env applies its assignments after Command::env, so put the frozen
        // grant last in its prefix, after any caller assignments or unsets.
        let mut grants = vec!["IX_BUILD_LEASE=1".to_owned()];
        if let Some(real_cargo) = &config.real_cargo {
            grants.push(format!("IX_BUILD_REAL_CARGO={}", real_cargo.display()));
        }
        if let Some(value) = &prepared.cargo_build_jobs_env {
            grants.push(format!("CARGO_BUILD_JOBS={value}"));
        }
        if let Some(value) = &prepared.rust_test_threads_env {
            grants.push(format!("RUST_TEST_THREADS={value}"));
        }
        arguments.splice(invocation.index - 1..invocation.index - 1, grants);
    }
    prepared
}

pub(crate) fn priority_for_class(store: &Store, class: &str) -> Result<u32> {
    store.transaction(|_, config| {
        config
            .priority_classes
            .get(class)
            .copied()
            .or_else(|| (class == "periodic").then_some(0))
            .ok_or_else(|| Error::new(ErrorCode::Request, "priority class is not configured"))
    })
}

pub(crate) fn spawn_worker(store: &Store, id: &RequestId) -> Result<Option<Child>> {
    spawn_worker_with(store, id, |claim, lease| launch_worker(store, claim, lease))
}

/// Trace: FR-005-AC-7. Provenance: SWM-621.
pub(crate) fn check_submit_namespace(store: &Store) -> Result<()> {
    if cfg!(target_os = "linux")
        && !crate::writable::is_installed_host_namespace(
            &store.path,
            crate::process::boot_id().as_deref(),
            crate::process::pid_namespace().ok().flatten().as_deref(),
        )
    {
        return Err(Error::new(
            ErrorCode::Request,
            "submit requires the verified host PID namespace; use ix-build run in a sandbox or when the host namespace cannot be verified",
        ));
    }
    Ok(())
}

const SUBMIT_REGISTRATION_MS: u64 = 10_000;

/// Trace: FR-005-AC-7. Provenance: SWM-621.
pub(crate) fn start_submitted_worker(store: &Store, id: &RequestId) -> Result<()> {
    let result = (|| {
        let mut child = spawn_worker(store, id)?.ok_or_else(|| {
            Error::new(
                ErrorCode::State,
                "submit worker could not start; use ix-build run",
            )
        })?;
        let started = std::time::Instant::now();
        loop {
            let (state, _) = store.snapshot()?;
            let request = state.find(id)?;
            if request.phase != Phase::Queued
                || registered_worker(request, &state.store_id, store.claim(id)?.as_ref())
            {
                crate::scheduler::detach(child);
                return Ok(());
            }
            if child.try_wait()?.is_some()
                || started.elapsed() >= Duration::from_millis(SUBMIT_REGISTRATION_MS)
            {
                crate::scheduler::detach(child);
                return Err(Error::new(
                    ErrorCode::State,
                    "submit worker did not register; use ix-build run",
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    })();
    if let Err(error) = &result {
        store.transaction(|state, config| {
            if state.find(id)?.phase == Phase::Queued {
                state.find_mut(id)?.supervision_detail = Some(error.to_string());
                state.finish(
                    id,
                    Completion {
                        reason: Some("supervision_lost"),
                        ..Completion::default()
                    },
                    config,
                    now_ms()?,
                    clock_ms()?,
                )?;
            }
            Ok(())
        })?;
    }
    result.map_err(|mut error| {
        error.message = format!("submit worker failed: {}; use ix-build run", error.message).into();
        error
    })
}

/// Implements: FR-005-AC-4. Provenance: SWM-622.
fn spawn_worker_with<T>(
    store: &Store,
    id: &RequestId,
    spawn: impl FnOnce(&crate::model::WorkerClaim, std::fs::File) -> Result<T>,
) -> Result<Option<T>> {
    let Some(_admission) = store.try_admission_lock()? else {
        return Ok(None);
    };
    let Some(lease) = store.try_lock_member(&format!("{}.spawn.lock", id.0))? else {
        return Ok(None);
    };
    let launcher = Processes::self_identity()?;
    let pid_namespace = crate::process::pid_namespace()?;
    let claim = store.transaction(|state, _| {
        let store_id = state.store_id.clone();
        let request = state.find_mut(id)?;
        if request.phase != Phase::Queued {
            return Ok(None);
        }
        let previous = store.claim(id)?;
        let claim_namespace = previous
            .as_ref()
            .filter(|claim| {
                claim.store_id == store_id && claim.generation == request.worker_generation
            })
            .map(|claim| &claim.pid_namespace)
            .unwrap_or(&request.pid_namespace);
        let origin_namespace = if request.pid_namespace.is_some() {
            &request.pid_namespace
        } else {
            claim_namespace
        };
        if origin_namespace != &pid_namespace {
            return Ok(None);
        }
        let pending = previous.as_ref().is_some_and(|claim| {
            claim.protocol == 2
                && claim.store_id == store_id
                && claim.request_id == *id
                && claim.generation == request.worker_generation
                && (claim.worker.is_none()
                    || !crate::process::same_process(
                        claim.worker.as_ref(),
                        request.worker.as_ref(),
                    ))
        });
        if !pending
            && request
                .worker
                .as_ref()
                .is_some_and(|worker| !group_absent(worker.pid))
        {
            return Ok(None);
        }
        request.worker_generation = request
            .worker_generation
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorCode::State, "supervisor generation exhausted"))?;
        // Until the child registers, the launcher owns the durable claim.
        // Unknown namespace + a nonempty owner also prevents older Linux
        // recovery loops from spawning into this pre-fork interval.
        request.worker = Some(launcher.clone());
        request.pid_namespace = None;
        let claim = crate::model::WorkerClaim {
            protocol: 2,
            store_id,
            request_id: id.clone(),
            generation: request.worker_generation,
            launcher: launcher.clone(),
            pid_namespace: pid_namespace.clone(),
            worker: None,
        };
        store.write_claim(&claim)?;
        Ok(Some(claim))
    })?;
    let Some(claim) = claim else {
        return Ok(None);
    };
    spawn(&claim, lease).map(Some)
}

fn launch_worker(
    store: &Store,
    claim: &crate::model::WorkerClaim,
    lease: std::fs::File,
) -> Result<Child> {
    let id = &claim.request_id;
    let stdout = open_request_output(store, id, "worker.stdout")?;
    let stderr = open_request_output(store, id, "worker.stderr")?;
    let child = Command::new(store.service_binary()?)
        .arg("--state")
        .arg(&store.path)
        .arg("--config")
        .arg(&store.config_path)
        .arg("worker")
        .arg(&id.0)
        .arg(claim.generation.to_string())
        .stdin(Stdio::from(lease))
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0)
        .spawn()?;
    Ok(child)
}

fn open_request_output(store: &Store, id: &RequestId, suffix: &str) -> Result<std::fs::File> {
    Ok(OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(store.path.join(format!("{}.{suffix}", id.0)))?)
}

/// Total captured command output used as durable evidence of forward progress.
#[implements("FR-005-AC-4")]
pub(crate) fn output_bytes(store: &Store, id: &RequestId) -> u64 {
    ["stdout", "stderr"]
        .into_iter()
        .map(|suffix| {
            std::fs::metadata(store.path.join(format!("{}.{suffix}", id.0)))
                .map(|metadata| metadata.len())
                .unwrap_or(0)
        })
        .fold(0_u64, u64::saturating_add)
}

/// Redacted snapshot suitable for deterministic monitoring consumers.
#[derive(Serialize)]
pub struct Report {
    /// Effective memory admission mode.
    pub memory_admission: crate::config::MemoryAdmissionMode,
    /// Whether the reservation sum is bounded by memory_budget_bytes.
    pub memory_budget_enforced: bool,
    /// Mode-specific description of the budget and protections.
    pub memory_budget_status: &'static str,
    /// Configured budget retained independently of enforcement mode.
    pub memory_configured_budget_bytes: Option<u64>,
    /// Allowed aggregate hard-cap exposure as a percentage of the build budget.
    pub memory_cap_overcommit_percent: u32,
    /// Expected peak percentage charged for future growth in live mode.
    pub memory_expected_peak_percent: u32,
    /// Effective aggregate hard-cap ceiling for live admission.
    pub memory_cap_sum_limit_bytes: u64,
    /// Running hard-cap exposure and latest measured usage.
    #[serde(flatten)]
    pub active_memory: crate::model::ActiveMemory,
    /// Shared user slice for build scopes.
    pub memory_slice: String,
    /// Configured aggregate slice ceiling.
    pub memory_slice_limit_bytes: Option<u64>,
    /// Confinement status; per-lease records retain fallback details.
    pub memory_slice_status: &'static str,
    /// Whether kernel PSI gates have observations or are skipped.
    pub memory_pressure_status: String,
    /// Available host RAM, or null when the reading failed.
    pub memory_available_bytes: Option<u64>,
    /// Nonblocking swap occupancy observations, separate from request blockers.
    pub memory_pressure_warnings: Vec<ix_build::wire::BlockObservation>,
    /// Effective measured admission reservation per job by class.
    pub memory_reserve_per_job_effective: std::collections::BTreeMap<String, u64>,
    /// Sum of reservations held by active leases.
    pub memory_reserved_bytes: u64,
    /// Enforced reservation budget; null in live_available mode.
    pub memory_budget_bytes: Option<u64>,
    /// Durable admission hold; queued identity and ordering remain unchanged.
    pub queue_hold: Option<crate::queue::Hold>,
    /// Current hold age in milliseconds, if admission is paused.
    pub queue_hold_age_ms: Option<u64>,
    /// Running request ids that continue while admission is held.
    pub queue_hold_waiting_for: Vec<String>,
    /// Effective policy path, symlink target, digest and modification time.
    pub policy_file: crate::policy::FileReport,
    /// Effective policy bound for explicitly sized memory requests.
    pub max_request_memory: Option<u64>,
    /// Effective queued request limit for each owner.
    pub max_queued_per_owner: u32,
    /// Queued request counts grouped by owner; running and terminal work excluded.
    pub queued_by_owner: std::collections::BTreeMap<String, u32>,
    /// Running request counts by owner, including admitted commands.
    pub running_by_owner: std::collections::BTreeMap<String, u32>,
    /// Oldest queued age in seconds by owner.
    pub oldest_queued_seconds_by_owner: std::collections::BTreeMap<String, f64>,
    /// Durable counters and current queue timing metrics.
    pub metrics: ix_build::wire::MetricsSnapshot,
    /// Effective shared admission state directory.
    pub state_path: std::path::PathBuf,
    /// Store health: availability, files present and the problem when unavailable.
    pub store: crate::store::StoreHealth,
    /// Report schema version.
    pub schema_version: u32,
    /// Stable store identity for event deduplication.
    pub store_id: String,
    /// Host identity.
    pub host: String,
    /// Observation UTC timestamp.
    pub observed_at_ms: u64,
    /// Configured currently enabled units.
    pub capacity_units: u32,
    /// Occupied units, including suspect leases.
    pub used_units: u32,
    /// Free admission units.
    pub free_units: u32,
    /// Running occupancy above reduced capacity.
    pub overcommit_units: u32,
    /// Host sample, absent when collection failed.
    pub sample: Option<HostSample>,
    /// Source collection reason, independent from queue state.
    pub source_error: Option<String>,
    /// Requests without command arguments or environment.
    pub requests: Vec<RequestReport>,
    /// Retained transition evidence; pruning is explicit.
    pub events: Vec<Event>,
    /// Number of transitions removed by explicit pruning.
    pub pruned_events: u64,
    /// Next stable event sequence; permits detection of missed history.
    pub next_event_sequence: u64,
}

/// Status rows name blockers `current_blocked_reasons` and `historical_blocked_reasons`;
/// the trace's own cumulative `blocked_reasons` is not a third name.
fn without_blocked_reasons<S: serde::Serializer>(
    trace: &ix_build::wire::RequestTrace,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    let mut value = serde_json::to_value(trace).map_err(serde::ser::Error::custom)?;
    if let Some(fields) = value.as_object_mut() {
        fields.remove("blocked_reasons");
    }
    serde::Serialize::serialize(&value, serializer)
}

/// One redacted request, including exact wait/hold ages and uncertainty.
#[derive(Serialize)]
pub struct RequestReport {
    /// Admission hold affecting this queued request, including holder and deadline.
    pub queue_hold: Option<crate::queue::Hold>,
    /// Seconds until the hard cross-class reservation stops backfill; zero once due, null outside the queue.
    /// Owner sharing and resource gates still apply, and older eligible waiters go first.
    pub starvation_reservation_in_seconds: Option<f64>,
    /// Blockers recomputed from the current policy and host sample; no history.
    pub current_blocked_reasons: Vec<ix_build::wire::BlockObservation>,
    /// Accumulated observations retained for wait-time analysis.
    pub historical_blocked_reasons: Vec<ix_build::wire::BlockObservation>,
    /// Supervision warning independent of the observed command outcome.
    pub supervision_warning: Option<String>,
    /// Automatic cache-publication outcome, independent of the build result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_publication: Option<crate::cache_publish::Publication>,
    /// Shared diagnostic and queue analysis fields.
    #[serde(flatten, serialize_with = "without_blocked_reasons")]
    pub trace: ix_build::wire::RequestTrace,
    /// Memory size asked, granted and reserved, with the reason for it.
    pub size: Option<ix_build::wire::SizeDecision>,
    /// Memory needed by this queued request.
    pub memory_needed_bytes: Option<u64>,
    /// Currently unreserved host memory budget.
    pub memory_free_budget_bytes: Option<u64>,
    /// Namespace in which stored process IDs must be interpreted.
    pub pid_namespace: Option<String>,
    /// Stable request identity.
    pub request_id: RequestId,
    /// Admitted cap in bytes, preserved even if policy changes after admission.
    pub memory_cap_bytes: Option<u64>,
    /// Owner/lane, never inferred from a pane.
    pub owner: String,
    /// Owning ticket.
    pub ticket: String,
    /// State-machine phase.
    pub state: String,
    /// Lease units.
    pub units: u32,
    /// Base priority.
    pub priority: u32,
    /// Named priority class selected for the request.
    pub class: String,
    /// Enqueue time.
    pub enqueued_at_ms: u64,
    /// Start time when admitted.
    pub started_at_ms: Option<u64>,
    /// Terminal time when complete.
    pub ended_at_ms: Option<u64>,
    /// Current or final queue duration.
    pub wait_ms: u64,
    /// Current or final hold duration.
    pub hold_ms: Option<u64>,
    /// Remaining output inactivity interval for a running command.
    pub hold_remaining_ms: Option<u64>,
    /// Number of output or CPU progress extensions granted to this command.
    pub hold_extensions: u32,
    /// Captured command output bytes at the most recent extension.
    pub hold_output_bytes: u64,
    /// Command process-group CPU milliseconds at the most recent extension.
    pub hold_cpu_time_ms: u64,
    /// True when ownership/heartbeat evidence is incomplete.
    pub suspect: bool,
    /// Reason for admission wait or final outcome.
    pub reason: Option<String>,
    /// Exact direct-child exit status when observed.
    pub exit_code: Option<i32>,
    /// Signal terminating the direct child when observed.
    pub signal: Option<i32>,
    /// Effective settings and memory enforcement selected for this lease.
    pub lease_record: Option<LeaseRecord>,
}

pub(crate) fn recover(store: &Store) -> Result<Vec<RequestId>> {
    recover_with_processes(store, Processes::read)
}

fn recover_with_processes(
    store: &Store,
    read_processes: impl FnOnce() -> Processes,
) -> Result<Vec<RequestId>> {
    recover_with_boot(
        store,
        read_processes,
        crate::process::boot_id(),
        sysinfo::System::boot_time(),
    )
}

/// Implements: FR-005-AC-4. Provenance: SWM-622.
fn recover_with_boot(
    store: &Store,
    read_processes: impl FnOnce() -> Processes,
    boot_id: Option<String>,
    boot_time: u64,
) -> Result<Vec<RequestId>> {
    store.transaction(|state, config| {
        let now = now_ms()?;
        let clock = clock_ms()?;
        let processes = read_processes();
        let pid_namespace = crate::process::pid_namespace()?;
        let installed_host = crate::writable::is_installed_host_namespace(&store.path, boot_id.as_deref(), pid_namespace.as_deref());
        let namespaces = installed_host.then(|| crate::process::namespaces_at(std::path::Path::new("/proc")).ok()).flatten();
        // sysinfo's macOS backend reads kern.boottime. Other timestamp-only
        // backends get the same 120-second tolerance; Linux uses the UUID.
        let rebooted = state.rebooted(boot_id.as_deref(), boot_time);
        if rebooted {
            state.system_event("boot_changed", config, now)?;
            let new_boot_ms = boot_time.saturating_mul(1_000);
            for request in state
                .requests
                .iter()
                .filter(|request| request.phase == Phase::Queued)
            {
                state.metrics.record_pre_reboot_wait(
                    &request.id.0,
                    new_boot_ms.saturating_sub(request.enqueued_at_ms),
                );
            }
        }
        let mut respawn = Vec::new();
        let mut finish = Vec::new();
        let mut abandoned = Vec::new();
        for request in &mut state.requests {
            if request.phase.terminal() {
                continue;
            }
            if request.detached && request.phase == Phase::Queued
                && clock.saturating_sub(request.enqueued_clock_ms) >= SUBMIT_REGISTRATION_MS
            {
                let claim = store.claim(&request.id)?;
                let pending = claim.as_ref().is_some_and(|claim| {
                    claim.protocol == 2 && claim.store_id == state.store_id
                        && claim.generation == request.worker_generation
                        && !registered_worker(request, &state.store_id, Some(claim))
                });
                let namespace = claim.as_ref().filter(|claim| {
                    claim.store_id == state.store_id && claim.generation == request.worker_generation
                }).map_or(&request.pid_namespace, |claim| &claim.pid_namespace);
                // Protocol-2 workers own this lock for their entire lifetime,
                // including install handoff. Unlike PIDs, it crosses namespaces.
                let claimed_worker_gone = claim.as_ref().is_some_and(|claim| {
                    claim.protocol == 2 && claim.store_id == state.store_id
                        && claim.request_id == request.id
                        && claim.generation == request.worker_generation
                }) && store.try_lock_member(&format!("{}.spawn.lock", request.id.0))?.is_some();
                let pending_launcher = pending && namespace == &pid_namespace
                    && request.worker.as_ref().is_some_and(|worker| {
                        matches!(processes.identity(worker, &request.id), IdentityState::Absent | IdentityState::Different)
                    });
                let dead = request.worker.as_ref().is_none_or(|worker| {
                    namespace == &pid_namespace
                        && matches!(processes.identity(worker, &request.id), IdentityState::Absent | IdentityState::Different)
                        && group_absent(worker.pid)
                }) || namespace.as_ref().is_some_and(|namespace| {
                    namespaces.as_ref().and_then(|snapshot| snapshot.alive(namespace)) == Some(false)
                });
                if claimed_worker_gone || pending_launcher || dead || rebooted {
                    request.supervision_detail = Some("submitted worker never registered or is gone; use ix-build run to retry".into());
                    abandoned.push(request.id.clone());
                    continue;
                }
            }
            let mut origin_namespace = request.pid_namespace.clone();
            if request.phase == Phase::Queued && let Some(claim) = store.claim(&request.id)?
                && claim.protocol == 2 && claim.store_id == state.store_id && claim.generation == request.worker_generation
                && (claim.worker.is_none() || !crate::process::same_process(claim.worker.as_ref(), request.worker.as_ref())) {
                if claim.pid_namespace == pid_namespace {
                    respawn.push(request.id.clone());
                    continue;
                }
                origin_namespace = claim.pid_namespace;
            }
            if !rebooted && origin_namespace != pid_namespace {
                if origin_namespace.is_none() && request.phase == Phase::Queued
                    && request.worker.is_none() && request.watchdog.is_none() {
                    request.pid_namespace = pid_namespace.clone();
                } else if origin_namespace.as_ref().is_some_and(|namespace|
                    namespaces.as_ref().and_then(|snapshot| snapshot.alive(namespace)) == Some(false)) {
                    // An extinct PID namespace cannot retain live children.
                    request.worker = None; request.watchdog = None;
                    if request.phase == Phase::Running {
                        request.supervision_detail = Some("owning PID namespace is extinct; host procfs verified no namespace init remains".to_owned());
                        finish.push(request.id.clone());
                    } else { request.pid_namespace = pid_namespace.clone(); respawn.push(request.id.clone()); }
                    continue;
                } else {
                // Namespace-local PIDs can refer to unrelated host processes.
                // Only the owning namespace may infer liveness or respawn.
                request.reason = Some("foreign_pid_namespace_live_or_unverifiable".to_owned());
                continue;
                }
            }
            if rebooted {
                request.worker = None;
                request.watchdog = None;
                if request.phase == Phase::Running {
                    finish.push(request.id.clone());
                } else {
                    request.enqueued_clock_ms = clock;
                }
            }
            let identity = request
                .worker
                .as_ref()
                .map(|identity| processes.identity(identity, &request.id));
            match request.phase {
                Phase::Queued => {
                    if matches!(
                        identity,
                        None | Some(IdentityState::Absent | IdentityState::Different)
                    ) && request.worker.as_ref().is_none_or(|worker| group_absent(worker.pid)) {
                        request.worker = None;
                        respawn.push(request.id.clone());
                    }
                }
                Phase::Running => {
                    if rebooted
                        || request.worker.as_ref().is_some_and(|worker| {
                            matches!(
                                identity,
                                Some(IdentityState::Absent | IdentityState::Different)
                            ) && group_absent(worker.pid)
                                && request
                                    .watchdog
                                    .as_ref()
                                    .is_none_or(|watchdog| group_absent(watchdog.pid))
                        })
                    {
                        finish.push(request.id.clone());
                    } else if identity != Some(IdentityState::Matching) {
                        request.reason = Some("supervisor_lost_group_exit_unverified".into());
                    }
                }
                Phase::Succeeded | Phase::Failed | Phase::TimedOut | Phase::Cancelled => {}
            }
        }
        for id in abandoned {
            state.finish(&id, Completion {
                reason: Some("supervision_lost"), ..Completion::default()
            }, config, now, clock)?;
        }
        finish.sort_by(|left, right| left.0.cmp(&right.0));
        finish.dedup();
        for id in finish {
            let outcome = state.find(&id)?.command_finished.as_ref();
            let code = outcome.and_then(|outcome| outcome.code);
            let signal = outcome.and_then(|outcome| outcome.signal);
            state.finish(
                &id,
                Completion {
                    code,
                    signal,
                    reason: Some(if rebooted {
                        "host_rebooted"
                    } else {
                        "supervisor_lost"
                    }),
                },
                config,
                now,
                clock,
            )?;
            state.system_event("recovered", config, now)?;
        }
        state.boot_time = boot_time;
        state.boot_id = boot_id;
        Ok(respawn)
    })
}

fn owner_counts(
    state: &crate::model::State,
    phase: Phase,
) -> std::collections::BTreeMap<String, u32> {
    state.requests.iter().filter(|r| r.phase == phase).fold(
        std::collections::BTreeMap::new(),
        |mut counts, r| {
            *counts.entry(r.owner.clone()).or_default() += 1;
            counts
        },
    )
}

pub(crate) fn status(store: &Store) -> Result<Report> {
    status_with_clock(store, || Ok((now_ms()?, clock_ms()?)))
}

#[cfg(test)]
fn status_at(store: &Store, now: u64, clock: u64) -> Result<Report> {
    status_with_clock(store, || Ok((now, clock)))
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
/// Implements: FR-005-AC-1, FR-005-AC-4. Provenance: SWM-529, SWM-601.
fn status_with_clock(
    store: &Store,
    mut read_clock: impl FnMut() -> Result<(u64, u64)>,
) -> Result<Report> {
    let (state, config) = store.snapshot()?;
    let (now, clock) = read_clock()?;
    let processes = state
        .requests
        .iter()
        .any(|request| request.phase == Phase::Running && request.worker.is_some())
        .then(|| {
            Processes::read_workers(
                &state
                    .requests
                    .iter()
                    .filter(|request| request.phase == Phase::Running)
                    .filter_map(|request| request.worker.as_ref().map(|worker| worker.pid))
                    .collect::<Vec<_>>(),
            )
        });
    let sample = crate::swap_io::sample(store, &config, now, clock, false);
    let (sample, source_error) = match sample {
        Ok(sample) => (Some(sample), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let positions = state.queue_positions(&config, clock);
    let queue_hold = store.queue_hold()?;
    let used = state.used();
    let free_budget = (config.memory_admission
        == crate::config::MemoryAdmissionMode::LeaseAccounted)
        .then_some(
            config
                .memory_budget_bytes
                .map(|budget| budget.saturating_sub(state.memory_used(&config))),
        )
        .flatten();
    let requests = state
        .requests
        .iter()
        .map(|request| {
            let ended_clock = request.ended_clock_ms.unwrap_or(clock);
            let worker_unregistered = request.phase == Phase::Queued
                && request.worker.is_some()
                && !registered_worker(request, &state.store_id, store.claim(&request.id)?.as_ref());
            let identity = request.worker.as_ref().and_then(|worker| {
                processes
                    .as_ref()
                    .map(|processes| processes.identity(worker, &request.id))
            });
            let current_blocked_reasons = if request.phase == Phase::Queued {
                let mut blocks =
                    state.block_observations(&request.id, &config, sample.as_ref(), now, clock)?;
                if let Some(hold) = &queue_hold {
                    blocks.push(ix_build::wire::BlockObservation {
                        reason: "queue_hold".into(),
                        value: 1.0,
                        limit: 0.0,
                        seconds: now.saturating_sub(hold.since_ms) as f64 / 1000.0,
                    });
                }
                if worker_unregistered {
                    blocks.push(ix_build::wire::BlockObservation {
                        reason: queued_worker_reason(request).into(),
                        value: 1.0,
                        limit: 0.0,
                        seconds: 0.0,
                    });
                }
                blocks
            } else {
                Vec::new()
            };
            Ok(RequestReport {
                queue_hold: (request.phase == Phase::Queued)
                    .then(|| queue_hold.clone())
                    .flatten(),
                starvation_reservation_in_seconds: (request.phase == Phase::Queued).then(|| {
                    config
                        .max_wait_ms
                        .saturating_sub(clock.saturating_sub(request.enqueued_clock_ms))
                        as f64
                        / 1000.0
                }),
                historical_blocked_reasons: request.trace_snapshot(clock).blocked_reasons,
                supervision_warning: (request.reason.as_deref() == Some("supervision_degraded")
                    || (request.reason.as_deref() == Some("command_exit")
                        && request.supervision_detail.is_some()))
                .then(|| {
                    request
                        .supervision_detail
                        .clone()
                        .unwrap_or_else(|| "supervision degraded; command outcome observed".into())
                }),
                cache_publication: crate::cache_publish::observation(&store.path, &request.id.0),
                trace: {
                    let mut trace = request.trace_snapshot(clock);
                    if request.phase == Phase::Queued {
                        trace.position = positions.get(&request.id.0).copied();
                    }
                    trace
                },
                current_blocked_reasons,
                // An impossible size has no decision; its refusal names the limit.
                size: crate::sizing::decision(&state, request, &config).unwrap_or(None),
                memory_needed_bytes: if request.phase == Phase::Queued
                    && config.memory_admission == crate::config::MemoryAdmissionMode::LeaseAccounted
                {
                    admission_reservation(
                        &state,
                        request,
                        &config,
                        used.saturating_add(request.units),
                    )
                    .ok()
                    .or(request.memory_reservation_bytes)
                    .or(request.memory_cap_bytes)
                } else {
                    request
                        .memory_reservation_bytes
                        .or(request.memory_cap_bytes)
                },
                memory_free_budget_bytes: free_budget,
                pid_namespace: request.pid_namespace.clone(),
                request_id: request.id.clone(),
                memory_cap_bytes: request.memory_cap_bytes,
                owner: request.owner.clone(),
                ticket: request.ticket.clone(),
                state: phase_name(request.phase).to_owned(),
                units: request.units,
                priority: request.priority,
                class: request.class.clone(),
                enqueued_at_ms: request.enqueued_at_ms,
                started_at_ms: request.started_at_ms,
                ended_at_ms: request.ended_at_ms,
                wait_ms: request
                    .started_clock_ms
                    .unwrap_or(ended_clock)
                    .saturating_sub(request.enqueued_clock_ms),
                hold_ms: request
                    .started_clock_ms
                    .map(|start| ended_clock.saturating_sub(start)),
                hold_remaining_ms: (request.phase == Phase::Running)
                    .then(|| {
                        request
                            .hold_deadline_clock_ms
                            .or_else(|| {
                                request
                                    .command_started_clock_ms
                                    .map(|start| start.saturating_add(config.hold_ms))
                            })
                            .map(|deadline| deadline.saturating_sub(clock))
                    })
                    .flatten(),
                hold_extensions: request.hold_extensions,
                hold_output_bytes: request.hold_output_bytes,
                hold_cpu_time_ms: request.hold_cpu_time_ms,
                suspect: request.phase == Phase::Running
                    && (identity != Some(IdentityState::Matching)
                        || request.heartbeat_at_ms.is_none_or(|heartbeat| {
                            now.saturating_sub(heartbeat) > crate::config::HEARTBEAT_MAX_AGE_MS
                        })),
                reason: if request.phase == Phase::Queued {
                    if queue_hold.is_some() {
                        Some("queue_hold".into())
                    } else if worker_unregistered {
                        Some(queued_worker_reason(request).into())
                    } else {
                        state
                            .admission_reason(&request.id, &config, sample.as_ref(), now, clock)?
                            .map(str::to_owned)
                    }
                } else if request.phase == Phase::Running
                    && request.reason.as_ref().is_some_and(|reason| {
                        request
                            .trace
                            .blocked_reasons
                            .iter()
                            .any(|block| &block.reason == reason)
                    })
                {
                    None
                } else {
                    request.reason.clone()
                },
                exit_code: request.exit_code,
                signal: request.signal,
                lease_record: request.lease_record.clone(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Report {
        memory_admission: config.memory_admission,
        memory_budget_enforced: config.memory_admission
            == crate::config::MemoryAdmissionMode::LeaseAccounted,
        memory_budget_status: match config.memory_admission {
            crate::config::MemoryAdmissionMode::LeaseAccounted => {
                "enforced: active admission reservations plus candidate must fit the budget"
            }
            crate::config::MemoryAdmissionMode::LiveAvailable => {
                "reservation budget not enforced: available RAM, unused expected growth, cap-sum ceiling, reserve, floor and PSI/swap gates protect admission; see memory_slice_status for aggregate enforcement"
            }
        },
        memory_configured_budget_bytes: config.memory_budget_bytes,
        memory_cap_overcommit_percent: config.memory_cap_overcommit_percent,
        memory_expected_peak_percent: config.memory_expected_peak_percent,
        memory_cap_sum_limit_bytes: config.memory_cap_sum_limit(),
        active_memory: state.active_memory(),
        memory_slice: crate::build_slice::name(&state.store_id),
        memory_slice_limit_bytes: config.build_memory_limit(),
        memory_slice_status: if state.requests.iter().any(|r| {
            r.phase == Phase::Running
                && r.lease_record.as_ref().is_none_or(|l| {
                    l.memory_enforcement != MemoryEnforcement::SystemdScope
                        || l.memory_slice.is_none()
                })
        }) {
            "aggregate slice not enforced for every running lease; see lease records"
        } else if state.requests.iter().any(|r| {
            r.phase == Phase::Running
                && r.lease_record
                    .as_ref()
                    .is_some_and(|l| l.memory_slice.is_some())
        }) {
            "enforced for scoped leases"
        } else if cfg!(target_os = "linux") {
            "not enforced: no scoped lease running"
        } else {
            "unavailable on this platform: RSS watchdog fallback"
        },
        memory_pressure_status: match sample
            .as_ref()
            .and_then(|s| s.memory_available_error.as_ref())
        {
            Some(cause) => {
                format!("unreadable: available memory: {cause}; admission uses other gates")
            }
            None => crate::memory_pressure::MemoryPressure::status(
                sample.as_ref().map(|s| &s.memory_pressure),
            )
            .to_owned(),
        },
        memory_available_bytes: sample.as_ref().and_then(|s| s.memory_available_bytes),
        memory_pressure_warnings: sample.as_ref().map_or_else(Vec::new, |s| {
            s.memory_pressure
                .warnings(&config, s.memory_available_bytes)
        }),
        memory_reserve_per_job_effective: config
            .priority_classes
            .keys()
            .map(|class| (class.clone(), state.memory_history.per_job(class, &config)))
            .collect(),
        memory_reserved_bytes: state.memory_used(&config),
        memory_budget_bytes: (config.memory_admission
            == crate::config::MemoryAdmissionMode::LeaseAccounted)
            .then_some(config.memory_budget_bytes)
            .flatten(),
        queue_hold_age_ms: queue_hold.as_ref().map(|h| now.saturating_sub(h.since_ms)),
        queue_hold_waiting_for: if queue_hold.is_some() {
            state
                .requests
                .iter()
                .filter(|r| !r.phase.terminal() && r.phase != Phase::Queued)
                .map(|r| r.id.0.clone())
                .collect()
        } else {
            Vec::new()
        },
        queue_hold,
        policy_file: crate::policy::file_report(&store.config_path)?,
        max_request_memory: config.request_memory_cap(),
        max_queued_per_owner: config.owner_queue_cap(),
        queued_by_owner: state
            .requests
            .iter()
            .filter(|request| request.phase == Phase::Queued)
            .fold(std::collections::BTreeMap::new(), |mut counts, request| {
                *counts.entry(request.owner.clone()).or_insert(0) += 1;
                counts
            }),
        running_by_owner: owner_counts(&state, Phase::Running),
        oldest_queued_seconds_by_owner: state
            .requests
            .iter()
            .filter(|r| r.phase == Phase::Queued)
            .fold(
                std::collections::BTreeMap::<String, f64>::new(),
                |mut ages, r| {
                    let age = clock.saturating_sub(r.enqueued_clock_ms) as f64 / 1000.0;
                    let current = ages.entry(r.owner.clone()).or_default();
                    *current = current.max(age);
                    ages
                },
            ),
        metrics: state
            .metrics
            .snapshot_with_policy(&state, &config, now, clock)?,
        state_path: store.path.clone(),
        store: store.health(),
        schema_version: 1,
        store_id: state.store_id.clone(),
        host: state.host.clone(),
        observed_at_ms: now,
        capacity_units: config.capacity_units,
        used_units: used,
        free_units: config.capacity_units.saturating_sub(used),
        overcommit_units: used.saturating_sub(config.capacity_units),
        sample,
        source_error,
        requests,
        events: state.events.clone(),
        pruned_events: state.pruned_events,
        next_event_sequence: state.next_event,
    })
}

/// Collect using the deadline established before opening the metrics store.
pub(crate) fn metrics_before(
    store: &Store,
    sampling_deadline: std::time::Instant,
) -> Result<String> {
    metrics_with_clock(store, || Ok((now_ms()?, clock_ms()?)), sampling_deadline)
}

#[cfg(test)]
pub(crate) fn metrics(store: &Store) -> Result<String> {
    metrics_before(
        store,
        std::time::Instant::now() + std::time::Duration::from_secs(5),
    )
}

#[cfg(test)]
fn metrics_at(store: &Store, now: u64, clock: u64) -> Result<String> {
    metrics_with_clock(
        store,
        || Ok((now, clock)),
        std::time::Instant::now() + std::time::Duration::from_secs(5),
    )
}

fn metrics_with_clock(
    store: &Store,
    mut read_clock: impl FnMut() -> Result<(u64, u64)>,
    sampling_deadline: std::time::Instant,
) -> Result<String> {
    let (state, config) = store.snapshot()?;
    let (now, clock) = read_clock()?;
    let mut projection = state.metrics.clone();
    let queued_workers: Vec<_> = state
        .requests
        .iter()
        .filter(|r| r.phase == Phase::Queued)
        .filter_map(|r| r.worker.as_ref().map(|w| w.pid))
        .collect();
    let mut processes = None;
    projection.expire_stale_block(
        &state.requests,
        now,
        clock,
        crate::config::POLL_INTERVAL_MS,
        |request| {
            request.worker.as_ref().is_some_and(|worker| {
                matches!(
                    processes
                        .get_or_insert_with(|| Processes::read_workers(&queued_workers))
                        .identity(worker, &request.id),
                    IdentityState::Matching | IdentityState::Unavailable
                )
            })
        },
    )?;
    let mut text = projection.exposition(&state, &config, now, clock)?;
    let host = crate::metrics::escape_label(&state.host);
    let owners: std::collections::BTreeSet<_> = state
        .requests
        .iter()
        .filter(|r| !r.phase.terminal())
        .map(|r| &r.owner)
        .collect();
    for (name, phase) in [
        ("ix_build_owner_running", Phase::Running),
        ("ix_build_owner_queued", Phase::Queued),
    ] {
        text.push_str(&format!("# TYPE {name} gauge\n"));
        let counts = owner_counts(&state, phase);
        for owner in &owners {
            let count = counts.get(*owner).copied().unwrap_or(0);
            text.push_str(&format!(
                "{name}{{host=\"{host}\",owner=\"{}\"}} {count}\n",
                crate::metrics::escape_label(owner)
            ));
        }
    }
    if let Some((missing, unleased)) = crate::sample::lease_health(&state) {
        crate::telemetry::append_gauge(
            &mut text,
            "ix_build_leases_missing_process",
            &host,
            missing as f64,
        );
        crate::telemetry::append_gauge(
            &mut text,
            "ix_build_unleased_build_processes",
            &host,
            unleased as f64,
        );
    }
    let disk = nix::sys::statvfs::statvfs(&store.path)
        .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
    crate::telemetry::append_gauge(
        &mut text,
        "ix_build_state_dir_free_bytes",
        &host,
        disk.blocks_available() as f64 * disk.fragment_size() as f64,
    );
    let size = std::fs::metadata(store.path.join("snapshot.json")).map_or(0, |m| m.len());
    crate::telemetry::append_gauge(
        &mut text,
        "ix_build_snapshot_size_bytes",
        &host,
        size as f64,
    );
    crate::sample::kache::append(
        &mut text,
        &state.host,
        &store.path.join("kache-metrics.json"),
        sampling_deadline,
        &config.cache,
    );
    crate::queue::append_metrics(&mut text, &state.host, store.queue_hold()?.as_ref(), now);
    let checkpoint = crate::model::ExportCheckpoint {
        store_id: state.store_id.clone(),
        sequence: state.metrics.exported_sequence(),
    };
    text.push_str(&format!(
        "# ix-build-checkpoint {}\n",
        serde_json::to_string(&checkpoint)?
    ));
    Ok(text)
}

#[cfg(test)]
pub(crate) fn metrics_to_file(store: &Store, path: &Path) -> Result<()> {
    let text = metrics(store)?;
    crate::metrics::write_atomic(path, &text)
}

pub(crate) fn current_block_reason(
    state: &crate::model::State,
    config: &crate::config::Config,
    sample: Option<&HostSample>,
    now: u64,
    clock: u64,
) -> Result<Option<&'static str>> {
    let Some(next) = state.next(config, clock) else {
        return Ok(None);
    };
    let reason = state.admission_reason(&next.id, config, sample, now, clock)?;
    Ok(reason)
}

pub(crate) fn cancel(store: &Store, id: &RequestId) -> Result<()> {
    cancel_with_clock(store, id, || Ok((now_ms()?, clock_ms()?)))
}

#[cfg(test)]
fn cancel_at(store: &Store, id: &RequestId, now: u64, clock: u64) -> Result<()> {
    cancel_with_clock(store, id, || Ok((now, clock)))
}

fn cancel_with_clock(
    store: &Store,
    id: &RequestId,
    read_clock: impl FnMut() -> Result<(u64, u64)>,
) -> Result<()> {
    store.transaction_with_clock(read_clock, |state, config, now, clock| {
        let request = state.find_mut(id)?;
        if request.phase.terminal() {
            return Ok(());
        }
        request.stop = Some(StopReason::Cancelled);
        if request.phase == Phase::Queued {
            state.finish(id, Completion::default(), config, now, clock)?;
        }
        Ok(())
    })
}

pub(crate) fn wait(
    store: &Store,
    id: &RequestId,
    workers: Vec<Child>,
) -> Result<(i32, Option<String>)> {
    wait_inner(store, id, workers, false)
}

/// Stream retained worker output to the attached caller while waiting.
pub(crate) fn wait_with_output(
    store: &Store,
    id: &RequestId,
    workers: Vec<Child>,
) -> Result<(i32, Option<String>)> {
    wait_inner(store, id, workers, true)
}

pub(crate) fn dispatch_completion_notification(store: &Store, id: &RequestId) -> Result<()> {
    let notification = store.transaction(|state, _| {
        let request = state.find_mut(id)?;
        if !request.phase.terminal() || request.completion_notification_claimed {
            return Ok(None);
        }
        let Some(command) = request.completion_notification_command.clone() else {
            return Ok(None);
        };
        request.completion_notification_claimed = true;
        let phase = match request.phase {
            Phase::Succeeded => "succeeded",
            Phase::Failed => "failed",
            Phase::TimedOut => "timed_out",
            Phase::Cancelled => "cancelled",
            Phase::Queued | Phase::Running => return Ok(None),
        };
        let code = match request.phase {
            Phase::Succeeded => 0,
            Phase::TimedOut => 124,
            Phase::Cancelled => 130,
            Phase::Failed => request
                .exit_code
                .filter(|code| *code != 0)
                .or_else(|| request.signal.map(|signal| 128_i32.saturating_add(signal)))
                .unwrap_or(1),
            Phase::Queued | Phase::Running => return Ok(None),
        };
        Ok(Some((command, phase, code)))
    })?;
    let Some((command, phase, code)) = notification else {
        return Ok(());
    };
    let result = std::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .arg("ix-build-notify")
        .arg(&id.0)
        .arg(phase)
        .arg(code.to_string())
        .status();
    match result {
        Ok(status) if status.success() => {}
        Ok(status) => eprintln!(
            "ix-build: completion notification failed request={} status={status}",
            id.0
        ),
        Err(error) => eprintln!(
            "ix-build: completion notification failed request={}: {error}",
            id.0
        ),
    }
    Ok(())
}

fn forward_output(
    store: &Store,
    id: &RequestId,
    suffix: &str,
    offset: &mut u64,
    output: &mut impl std::io::Write,
) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match std::fs::File::open(store.path.join(format!("{}.{suffix}", id.0))) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    file.seek(SeekFrom::Start(*offset))?;
    let mut buffer = [0_u8; 8192];
    // Bound each poll so a continuously writing child cannot starve supervision.
    for _ in 0..128 {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        *offset = offset.saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
        if let Err(error) = output.write_all(&buffer[..count])
            && error.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(error.into());
        }
    }
    Ok(())
}

fn wait_inner(
    store: &Store,
    id: &RequestId,
    mut workers: Vec<Child>,
    output: bool,
) -> Result<(i32, Option<String>)> {
    let mut last_snapshot = None;
    let mut observed = None;
    let mut reported_jobs = false;
    let mut stdout_offset = 0;
    let mut stderr_offset = 0;
    let mut worker_stdout_offset = 0;
    let mut worker_stderr_offset = 0;
    loop {
        if output {
            forward_output(
                store,
                id,
                "stdout",
                &mut stdout_offset,
                &mut std::io::stdout(),
            )?;
            forward_output(
                store,
                id,
                "worker.stdout",
                &mut worker_stdout_offset,
                &mut std::io::stdout(),
            )?;
            forward_output(
                store,
                id,
                "stderr",
                &mut stderr_offset,
                &mut std::io::stderr(),
            )?;
            forward_output(
                store,
                id,
                "worker.stderr",
                &mut worker_stderr_offset,
                &mut std::io::stderr(),
            )?;
        }
        let mut active = Vec::new();
        for mut worker in workers {
            if worker.try_wait()?.is_none() {
                active.push(worker);
            }
        }
        workers = active;
        let notice = store.notice(id).ok().flatten();
        let refresh = last_snapshot
            .is_none_or(|last: std::time::Instant| last.elapsed() >= Duration::from_secs(2))
            || notice.as_ref().is_none_or(|notice| notice.phase.terminal())
            || observed.as_ref().is_none_or(|request: &Request| {
                notice.as_ref().is_some_and(|notice| {
                    notice.phase != request.phase || notice.generation != request.worker_generation
                })
            });
        if refresh {
            let (state, config) = store.snapshot()?;
            let request = state.find(id)?;
            let previous_extensions = observed
                .as_ref()
                .map_or(0, |previous: &Request| previous.hold_extensions);
            if request.hold_extensions > previous_extensions {
                let clock = clock_ms()?;
                eprintln!(
                    "ix-build: warning request={} captured command output or process CPU progressed at hold deadline; inactivity interval extended by policy hold_ms={} ms (extension={}, remaining_ms={})",
                    id.0,
                    config.hold_ms,
                    request.hold_extensions,
                    request
                        .hold_deadline_clock_ms
                        .unwrap_or(clock)
                        .saturating_sub(clock)
                );
            }
            if !reported_jobs
                && let Some(granted) = request
                    .lease_record
                    .as_ref()
                    .and_then(|r| r.cargo_build_jobs)
            {
                if let Some(requested) = request.trace.requested_jobs
                    && requested > granted
                {
                    eprintln!(
                        "ix-build: request={} jobs requested={requested} granted={granted} memory_cap_bytes={} per_job_limit_bytes={} request_memory_ceiling={} class_cap={}; inspect cargo_build_jobs and memory limits before increasing parallelism",
                        id.0,
                        request.memory_cap_bytes.unwrap_or(0),
                        config
                            .memory_per_job_by_class
                            .get(&request.class)
                            .copied()
                            .unwrap_or(config.memory_limit_per_job_bytes),
                        config.request_memory_cap().unwrap_or(0),
                        config
                            .memory_cap_by_class
                            .get(&request.class)
                            .copied()
                            .unwrap_or(u64::MAX)
                    );
                }
                reported_jobs = true;
            }
            let code = match request.phase {
                Phase::Queued | Phase::Running => None,
                Phase::TimedOut => Some(124),
                Phase::Cancelled => Some(130),
                Phase::Succeeded => Some(0),
                Phase::Failed => Some(
                    request
                        .exit_code
                        .filter(|code| *code != 0)
                        .or_else(|| request.signal.map(|signal| 128_i32.saturating_add(signal)))
                        .unwrap_or(1),
                ),
            };
            if let Some(code) = code {
                if output {
                    // The command's last write precedes its terminal record.
                    // Drain regular files completely, including output larger than a poll.
                    loop {
                        let before = (
                            stdout_offset,
                            stderr_offset,
                            worker_stdout_offset,
                            worker_stderr_offset,
                        );
                        forward_output(
                            store,
                            id,
                            "stdout",
                            &mut stdout_offset,
                            &mut std::io::stdout(),
                        )?;
                        forward_output(
                            store,
                            id,
                            "worker.stdout",
                            &mut worker_stdout_offset,
                            &mut std::io::stdout(),
                        )?;
                        forward_output(
                            store,
                            id,
                            "stderr",
                            &mut stderr_offset,
                            &mut std::io::stderr(),
                        )?;
                        forward_output(
                            store,
                            id,
                            "worker.stderr",
                            &mut worker_stderr_offset,
                            &mut std::io::stderr(),
                        )?;
                        if before
                            == (
                                stdout_offset,
                                stderr_offset,
                                worker_stdout_offset,
                                worker_stderr_offset,
                            )
                        {
                            break;
                        }
                    }
                }
                return Ok((code, request.reason.clone()));
            }
            observed = Some(request.clone());
            last_snapshot = Some(std::time::Instant::now());
        }
        if observed
            .as_ref()
            .is_some_and(|request| request.phase == Phase::Queued)
        {
            if let Some(child) = spawn_worker(store, id)? {
                workers.push(child);
            }
            crate::scheduler::ensure(store)?;
        } else if let Some(request) = observed.as_ref() {
            let missing = if store.claim(id)?.is_some() {
                store
                    .try_lock_member(&format!("{}.spawn.lock", id.0))?
                    .is_some()
            } else {
                request.pid_namespace == crate::process::pid_namespace()?
                    && request
                        .worker
                        .as_ref()
                        .is_some_and(|worker| group_absent(worker.pid))
            };
            if missing {
                crate::scheduler::ensure(store)?;
            }
        }
        std::thread::sleep(Duration::from_millis(wait_interval()));
    }
}

fn wait_interval() -> u64 {
    let half = crate::config::POLL_INTERVAL_MS / 2;
    half + u64::from(std::process::id()) % half.max(1)
}

#[derive(Clone)]
struct WorkerFence {
    identity: crate::model::ProcessIdentity,
    generation: u64,
}

impl WorkerFence {
    /// Implements: FR-005-AC-4. Provenance: SWM-622.
    fn owns(&self, request: &Request) -> bool {
        crate::process::same_process(request.worker.as_ref(), Some(&self.identity))
            && request.worker_generation == self.generation
    }

    fn require_running(&self, request: &Request) -> Result<()> {
        if !self.owns(request) || request.phase != Phase::Running {
            return Err(Error::new(
                ErrorCode::State,
                "supervisor lease ownership changed",
            ));
        }
        Ok(())
    }
}

fn queued_worker_reason(request: &Request) -> &'static str {
    if request.detached {
        "submitted_worker_not_registered"
    } else {
        "worker_not_registered"
    }
}

/// Implements: FR-005-AC-4. Provenance: SWM-580.
fn registered_worker(
    request: &Request,
    store_id: &str,
    claim: Option<&crate::model::WorkerClaim>,
) -> bool {
    claim.is_some_and(|claim| {
        claim.protocol == 2
            && claim.store_id == store_id
            && claim.request_id == request.id
            && claim.generation == request.worker_generation
            && claim.worker.is_some()
            && crate::process::same_process(claim.worker.as_ref(), request.worker.as_ref())
    })
}

fn claim_worker(
    store: &Store,
    id: &RequestId,
    identity: &crate::model::ProcessIdentity,
) -> Result<Option<WorkerFence>> {
    store.transaction(|state, config| {
        let request = state.find_mut(id)?;
        if request.phase != Phase::Queued || request.worker.is_some() {
            return Ok(None);
        }
        request.worker_generation = request
            .worker_generation
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorCode::State, "supervisor generation exhausted"))?;
        request.worker = Some(identity.clone());
        let fence = WorkerFence {
            identity: identity.clone(),
            generation: request.worker_generation,
        };
        if fence.generation > 1 {
            state.system_event("supervisor_restart", config, now_ms()?)?;
            state.system_event("recovered", config, now_ms()?)?;
        }
        Ok(Some(fence))
    })
}

fn claim_spawned_worker(
    store: &Store,
    id: &RequestId,
    identity: &crate::model::ProcessIdentity,
    generation: u64,
) -> Result<Option<WorkerFence>> {
    let namespace = crate::process::pid_namespace()?;
    store.transaction(|state, config| {
        let Some(mut claim) = store.claim(id)? else {
            return Ok(None);
        };
        if claim.store_id != state.store_id {
            return Ok(None);
        }
        let request = state.find_mut(id)?;
        if !claim.protocol == 2
            || claim.pid_namespace != namespace
            || claim.request_id != *id
            || claim.generation != generation
            || request.phase != Phase::Queued
            || request.worker_generation != generation
            || claim.worker.is_some()
        {
            return Ok(None);
        }
        request.worker = Some(identity.clone());
        request.pid_namespace = namespace;
        request.heartbeat_at_ms = Some(now_ms()?);
        claim.worker = Some(identity.clone());
        store.write_claim(&claim)?;
        if generation > 1 {
            state.system_event("supervisor_restart", config, now_ms()?)?;
            state.system_event("recovered", config, now_ms()?)?;
        }
        Ok(Some(WorkerFence {
            identity: identity.clone(),
            generation,
        }))
    })
}

#[cfg(test)]
pub(crate) fn schedule_queue(store: &Store) -> Result<()> {
    schedule_queue_sampled(store).map(|_| ())
}

/// Grant what fits. False when this process could not take a host sample, so
/// that no request can be admitted by it (for example a mount namespace in
/// which the policy's disk path is absent).
pub(crate) fn schedule_queue_sampled(store: &Store) -> Result<bool> {
    let mut sampled = true;
    // Keep the shared guard through the grant transaction: a drain hold cannot
    // start between checking admission and publishing a running lease.
    // Provenance: SWM-429. Trace: FR-005-AC-4, FR-011-AC-7
    let admission = store.try_admission_lock()?;
    let (snapshot, _) = store.snapshot()?;
    let claims: std::collections::BTreeMap<_, _> = snapshot
        .requests
        .iter()
        .filter(|request| request.phase == Phase::Queued)
        .filter_map(|request| {
            store
                .claim(&request.id)
                .ok()
                .flatten()
                .filter(|_| {
                    matches!(
                        store.try_lock_member(&format!("{}.spawn.lock", request.id.0)),
                        Ok(None)
                    )
                })
                .map(|claim| (request.id.0.clone(), claim))
        })
        .collect();
    store.transaction_with_clock(
        || Ok((now_ms()?, clock_ms()?)),
        |state, config, now, clock| {
            let sample = match crate::swap_io::sample(store, config, now, clock, true) {
                Ok(sample) => Some(sample),
                Err(error) => {
                    sampled = false;
                    eprintln!("ix-build: scheduler: host sample failed: {error}");
                    None
                }
            };
            while admission.is_some() {
                if refuse_impossible_head(state, config, now, clock)? {
                    continue;
                }
                let positions = state.queue_positions(config, clock);
                let mut ordered: Vec<_> = positions.iter().collect();
                ordered.sort_by_key(|(_, position)| **position);
                let mut candidate = None;
                for (id, _) in ordered {
                    let id = RequestId(id.clone());
                    let request = state.find(&id)?;
                    let ready = registered_worker(request, &state.store_id, claims.get(&id.0));
                    if ready
                        && request.stop.is_none()
                        && state
                            .admission_reason(&id, config, sample.as_ref(), now, clock)?
                            .is_none()
                    {
                        candidate = Some(id);
                        break;
                    }
                }
                let Some(id) = candidate else {
                    break;
                };
                if refuse_impossible_request(state, config, &id, now, clock)? {
                    continue;
                }
                grant_request(state, config, &id, now, clock)?;
            }
            let positions = state.queue_positions(config, clock);
            let queued: Vec<_> = state
                .requests
                .iter()
                .filter(|request| request.phase == Phase::Queued)
                .map(|request| request.id.clone())
                .collect();
            for id in queued {
                let registered =
                    registered_worker(state.find(&id)?, &state.store_id, claims.get(&id.0));
                let reason = if admission.is_none() {
                    Some("queue_hold")
                } else {
                    state.admission_reason(&id, config, sample.as_ref(), now, clock)?
                };
                let blocks = state.block_observations(&id, config, sample.as_ref(), now, clock)?;
                let request = state.find_mut(&id)?;
                // The worker-only lifetime lock is its queued liveness signal.
                // Keep telemetry fresh without asking every worker to write.
                if registered
                    && request
                        .heartbeat_at_ms
                        .is_none_or(|last| now.saturating_sub(last) >= 1_000)
                {
                    request.heartbeat_at_ms = Some(now);
                }
                let changed = request.observe_blocks(blocks, clock);
                request.trace.position = positions.get(&id.0).copied();
                request.reason = reason.map(str::to_owned);
                if request.worker.is_some() && !registered {
                    request.reason = Some(queued_worker_reason(request).to_owned());
                }
                if changed {
                    state.event(&id, config, now, clock)?;
                    if let Some(event) = state.events.last_mut() {
                        event.kind = "blocked".to_owned();
                    }
                }
            }
            let blocked = current_block_reason(state, config, sample.as_ref(), now, clock)?;
            state.metrics.observe_block(blocked, now, clock)?;
            Ok(())
        },
    )?;
    Ok(sampled)
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
fn refuse_impossible_head(
    state: &mut crate::model::State,
    config: &Config,
    now: u64,
    clock: u64,
) -> Result<bool> {
    let Some(id) = state.next(config, clock).map(|request| request.id.clone()) else {
        return Ok(false);
    };
    refuse_impossible_request(state, config, &id, now, clock)
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
fn refuse_impossible_request(
    state: &mut crate::model::State,
    config: &Config,
    id: &RequestId,
    now: u64,
    clock: u64,
) -> Result<bool> {
    let request = state.find(id)?;
    let (_, _, jobs) = resolve_memory_parallelism(
        config,
        &request.class,
        request.memory_limit_key.as_deref() == Some("request.memory_bytes"),
        &request.command,
        request.caller_cargo_build_jobs.as_deref(),
        request.caller_rust_test_threads.as_deref(),
        request.units,
        state.used().saturating_add(request.units),
    );
    let reservation =
        if config.memory_admission == crate::config::MemoryAdmissionMode::LeaseAccounted {
            admission_reservation(
                state,
                request,
                config,
                state.used().saturating_add(request.units),
            )
            .and_then(|bytes| validate_memory_reservation(config, &request.class, jobs, bytes))
        } else {
            Ok(())
        };
    let allocation = reservation.and_then(|()| {
        allocation(
            state,
            request,
            config,
            state.used().saturating_add(request.units),
        )
    });
    let Err(error) = allocation else {
        return Ok(false);
    };
    let id = request.id.clone();
    let mut failure = crate::diagnostics::unscoped(&error, id.0.clone());
    if let Some(message) = &mut failure.diagnostic.message {
        *message = message.replace("request=pending ", &format!("request={} ", id.0));
    }
    state.finish(
        &id,
        Completion {
            reason: Some("refused"),
            ..Completion::default()
        },
        config,
        now,
        clock,
    )?;
    let request = state.find_mut(&id)?;
    request.trace.lifecycle_state = "refused".into();
    request.trace.diagnostic = failure.diagnostic;
    let trace = request.trace_snapshot(clock);
    if let Some(event) = state.events.last_mut() {
        event.kind = "refused".into();
        event.trace = trace;
    }
    Ok(true)
}

/// Freeze per-job allocations when a request is granted.
/// Trace: FR-005-AC-4, FR-015-AC-8
fn allocate_request_memory(
    state: &mut crate::model::State,
    config: &Config,
    id: &RequestId,
    active_units: u32,
) -> Result<()> {
    let granted = allocation(state, state.find(id)?, config, active_units)?;
    let request = state.find_mut(id)?;
    if granted.source != Source::Named {
        request.memory_cap_bytes = Some(granted.cap);
        request.memory_reservation_bytes = granted.reservation;
        request.memory_limit_key = Some(granted.source.to_string());
    }
    request.memory_cargo_jobs = granted.jobs;
    request.memory_rust_test_threads = granted.threads;
    request.memory_parallelism = granted.parallelism;
    let mut arguments = request.command.get(1..).unwrap_or_default().to_vec();
    request.lease_record =
        Some(prepare_request_environment(config, request, &mut arguments).record);
    Ok(())
}

/// Provenance: SWM-437. Trace: FR-005-AC-4, FR-015-AC-8
fn grant_request(
    state: &mut crate::model::State,
    config: &Config,
    id: &RequestId,
    now: u64,
    clock: u64,
) -> Result<()> {
    let active_units = state.used().saturating_add(state.find(id)?.units);
    allocate_request_memory(state, config, id, active_units)?;
    let request = state.find_mut(id)?;
    request.observe_blocks(Vec::new(), clock);
    request.phase = Phase::Running;
    request.started_at_ms = Some(now);
    request.started_clock_ms = Some(clock);
    request.hold_deadline_clock_ms = None;
    request.hold_output_bytes = 0;
    request.hold_extensions = 0;
    request.heartbeat_at_ms = Some(now);
    request.reason = None;
    state.event(id, config, now, clock)
}

#[cfg(test)]
enum Admission {
    Stopped,
    Waiting,
    Granted,
}

#[cfg(test)]
fn admit_worker(
    store: &Store,
    id: &RequestId,
    fence: &WorkerFence,
    interrupted: &AtomicBool,
) -> Result<Admission> {
    admit_worker_with_clock(
        store,
        id,
        fence,
        interrupted,
        || Ok((now_ms()?, clock_ms()?)),
        |config, now| config.sample(now).ok(),
    )
}

#[cfg(test)]
fn admit_worker_at(
    store: &Store,
    id: &RequestId,
    fence: &WorkerFence,
    interrupted: &AtomicBool,
    now: u64,
    clock: u64,
    sample_for: impl FnOnce(&Config, u64) -> Option<HostSample>,
) -> Result<Admission> {
    admit_worker_with_clock(
        store,
        id,
        fence,
        interrupted,
        || Ok((now, clock)),
        sample_for,
    )
}

#[cfg(test)]
fn admit_worker_with_clock(
    store: &Store,
    id: &RequestId,
    fence: &WorkerFence,
    interrupted: &AtomicBool,
    read_clock: impl FnMut() -> Result<(u64, u64)>,
    sample_for: impl FnOnce(&Config, u64) -> Option<HostSample>,
) -> Result<Admission> {
    store.transaction_with_clock(read_clock, |state, config, now, clock| {
        let request = state.find(id)?;
        if request.phase != Phase::Queued || !fence.owns(request) {
            return Ok(Admission::Stopped);
        }
        if interrupted.load(Ordering::Relaxed) {
            state.find_mut(id)?.stop = Some(StopReason::Cancelled);
            state.finish(id, Completion::default(), config, now, clock)?;
            return Ok(Admission::Stopped);
        }
        while refuse_impossible_head(state, config, now, clock)? {}
        if state.find(id)?.phase.terminal() {
            return Ok(Admission::Stopped);
        }
        let sample = sample_for(config, now);
        let reason = state.admission_reason(id, config, sample.as_ref(), now, clock)?;
        let blockers = state.block_observations(id, config, sample.as_ref(), now, clock)?;
        let position = state.queue_position(id, config, clock);
        let changed = state.find_mut(id)?.observe_blocks(blockers, clock);
        state.find_mut(id)?.trace.position = position;
        {
            let request = state.find_mut(id)?;
            request.heartbeat_at_ms = Some(now);
            request.reason = reason.map(str::to_owned);
        }
        let blocked = current_block_reason(state, config, sample.as_ref(), now, clock)?;
        state.metrics.observe_block(blocked, now, clock)?;
        if reason.is_some() {
            if changed {
                state.event(id, config, now, clock)?;
                if let Some(event) = state.events.last_mut() {
                    event.kind = "blocked".to_owned();
                }
            }
            return Ok(Admission::Waiting);
        }
        if refuse_impossible_request(state, config, id, now, clock)? {
            return Ok(Admission::Stopped);
        }
        grant_request(state, config, id, now, clock)?;
        Ok(Admission::Granted)
    })
}

fn finish_owned(
    state: &mut crate::model::State,
    config: &crate::config::Config,
    id: &RequestId,
    fence: &WorkerFence,
    group: u32,
    completion: Completion<'_>,
) -> Result<()> {
    fence.require_running(state.find(id)?)?;
    if !group_absent(group) {
        return Err(Error::new(
            ErrorCode::State,
            "command group exit unverified",
        ));
    }
    state.finish(id, completion, config, now_ms()?, clock_ms()?)
}

pub(crate) fn worker(store: &Store, id: &RequestId, generation: Option<u64>) -> Result<()> {
    let Some(_request_lease) = store.inherited_or_try_lock(&format!("{}.spawn.lock", id.0))? else {
        return Ok(());
    };
    let interrupted = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, interrupted.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, interrupted.clone())?;
    let identity = Processes::self_identity()?;
    if u32::try_from(nix::unistd::getpgrp().as_raw()).ok() != Some(identity.pid) {
        return Err(Error::new(
            ErrorCode::State,
            "supervisor must own an isolated process group",
        ));
    }
    let fence = match generation {
        Some(generation) => claim_spawned_worker(store, id, &identity, generation)?,
        None => claim_worker(store, id, &identity)?,
    };
    let Some(fence) = fence else {
        return Ok(());
    };
    if generation.is_none() {
        store.transaction(|state, _| {
            state.find_mut(id)?.pid_namespace = crate::process::pid_namespace()?;
            store.write_claim(&crate::model::WorkerClaim {
                protocol: 2,
                store_id: state.store_id.clone(),
                request_id: id.clone(),
                generation: fence.generation,
                launcher: identity.clone(),
                pid_namespace: crate::process::pid_namespace()?,
                worker: Some(identity.clone()),
            })
        })?;
    }
    let mut last_snapshot = None;
    let request = loop {
        if store.try_admission_lock()?.is_none() {
            let (state, _) = store.snapshot()?;
            let request = state.find(id)?;
            if !fence.owns(request) || request.phase.terminal() {
                return Ok(());
            }
            if request.phase == Phase::Queued {
                store.transaction(|state, _| {
                    if state.find(id)?.phase == Phase::Queued && fence.owns(state.find(id)?) {
                        let mut claim = store.claim(id)?.ok_or_else(|| {
                            Error::new(ErrorCode::State, "queued handoff claim missing")
                        })?;
                        claim.worker = None;
                        store.write_claim(&claim)?;
                    }
                    Ok(())
                })?;
                // Keep the spawn lock, PID namespace, caller environment and
                // descriptors. The successor re-registers this same generation.
                while store.try_admission_lock()?.is_none() {
                    std::thread::sleep(Duration::from_millis(wait_interval()));
                }
                let error = Command::new(store.service_binary()?)
                    .arg("--state")
                    .arg(&store.path)
                    .arg("--config")
                    .arg(&store.config_path)
                    .arg("worker")
                    .arg(&id.0)
                    .arg(fence.generation.to_string())
                    .stdin(Stdio::from(_request_lease))
                    .exec();
                return Err(error.into());
            }
        }
        if interrupted.load(Ordering::Relaxed) {
            store.transaction(|state, config| {
                if fence.owns(state.find(id)?) && state.find(id)?.phase == Phase::Queued {
                    state.find_mut(id)?.stop = Some(StopReason::Cancelled);
                    state.finish(id, Completion::default(), config, now_ms()?, clock_ms()?)?;
                }
                Ok(())
            })?;
        }
        let notice = store.notice(id).ok().flatten();
        if last_snapshot
            .is_none_or(|last: std::time::Instant| last.elapsed() >= Duration::from_secs(2))
            || notice.as_ref().is_none_or(|notice| {
                notice.phase != Phase::Queued || notice.generation != fence.generation
            })
        {
            let (state, _) = store.snapshot()?;
            let request = state.find(id)?;
            if !fence.owns(request) || request.phase.terminal() {
                return Ok(());
            }
            if request.phase == Phase::Running {
                break request.clone();
            }
            last_snapshot = Some(std::time::Instant::now());
        }
        crate::scheduler::ensure(store)?;
        std::thread::sleep(Duration::from_millis(wait_interval()));
    };
    let (watchdog, mut watchdog_child) =
        match crate::watchdog::launch(store, id, &identity, fence.generation) {
            Ok(watchdog) => watchdog,
            Err(error) => {
                store.transaction(|state, config| {
                    if fence.owns(state.find(id)?) {
                        state.finish(
                            id,
                            Completion {
                                reason: Some("supervision_lost"),
                                ..Completion::default()
                            },
                            config,
                            now_ms()?,
                            clock_ms()?,
                        )?;
                    }
                    Ok(())
                })?;
                return Err(error);
            }
        };
    supervise(
        store,
        &request,
        &fence,
        &watchdog,
        &mut watchdog_child,
        &interrupted,
    )?;
    cleanup_target(store, id)
}

fn supervise(
    store: &Store,
    request: &Request,
    fence: &WorkerFence,
    watchdog: &crate::model::ProcessIdentity,
    watchdog_child: &mut Child,
    interrupted: &AtomicBool,
) -> Result<()> {
    let child = match start_command(store, request, fence, watchdog) {
        Ok(CommandStart::Started(child)) => child,
        Ok(CommandStart::Refused) => {
            store.transaction(|state, config| {
                finish_refused_command(state, config, &request.id, fence)
            })?;
            return Ok(());
        }
        Err(error) => {
            let grace_ms = Config::read(&store.config_path)
                .map(|policy| policy.termination_grace_ms)
                .unwrap_or(10_000);
            terminate_supervision_group(watchdog_child, None, watchdog.pid, grace_ms)?;
            let reason = if error.code == ErrorCode::TargetUnavailable {
                "target_unavailable"
            } else {
                "supervision_lost"
            };
            let recorded = store.transaction(|state, config| {
                if fence.owns(state.find(&request.id)?) {
                    state.find_mut(&request.id)?.supervision_detail =
                        Some(error.message.to_string());
                    state.finish(
                        &request.id,
                        Completion {
                            reason: Some(reason),
                            ..Completion::default()
                        },
                        config,
                        now_ms()?,
                        clock_ms()?,
                    )?;
                    return Ok(true);
                }
                Ok(false)
            })?;
            // The attached caller emits the persisted terminal diagnostic once.
            // Returning the same failure from this worker would create a second,
            // unrelated IB_STATE_UNAVAILABLE record for a not-started command.
            return if recorded { Ok(()) } else { Err(error) };
        }
    };
    supervise_started_command(
        store,
        request,
        fence,
        watchdog,
        watchdog_child,
        interrupted,
        child,
        |evidence, processes, group| evidence.observe_group(processes, group),
    )
}

fn finish_refused_command(
    state: &mut crate::model::State,
    config: &Config,
    id: &RequestId,
    fence: &WorkerFence,
) -> Result<()> {
    fence.require_running(state.find(id)?)?;
    state.finish(
        id,
        Completion {
            reason: Some("memory_cap_unavailable"),
            ..Completion::default()
        },
        config,
        now_ms()?,
        clock_ms()?,
    )?;
    state.find_mut(id)?.trace.lifecycle_state = "refused".to_owned();
    if let Some(event) = state.events.last_mut() {
        event.kind = "refused".to_owned();
        event.trace.lifecycle_state = "refused".to_owned();
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn supervise_started_command(
    store: &Store,
    request: &Request,
    fence: &WorkerFence,
    watchdog: &crate::model::ProcessIdentity,
    watchdog_child: &mut Child,
    interrupted: &AtomicBool,
    mut child: Child,
    observe_oom: impl FnMut(&mut CgroupOomEvidence, &Processes, u32),
) -> Result<()> {
    let grace_ms = Config::read(&store.config_path)
        .map(|policy| policy.termination_grace_ms)
        .unwrap_or(10_000);
    let result = supervise_command_loop(
        store,
        request,
        fence,
        watchdog,
        watchdog_child,
        interrupted,
        &mut child,
        observe_oom,
    )
    .and_then(|()| {
        if let Some(outcome) = child.try_wait()? {
            store.transaction(|state, config| {
                reconcile_orphan_outcome(
                    state,
                    config,
                    &request.id,
                    fence,
                    CommandOutcome {
                        code: outcome.code(),
                        signal: outcome.signal(),
                    },
                )
            })?;
            Ok(())
        } else {
            Err(Error::new(
                ErrorCode::State,
                "lease ended while command remained alive",
            ))
        }
    });
    if let Err(error) = result {
        terminate_supervision_group(watchdog_child, Some(&mut child), watchdog.pid, grace_ms)?;
        let outcome = child.wait()?;
        eprintln!(
            "request={} reason=supervision_lost detail={error}",
            request.id.0
        );
        store.transaction(|state, config| {
            if fence.owns(state.find(&request.id)?) && !state.find(&request.id)?.phase.terminal() {
                state.find_mut(&request.id)?.supervision_detail = Some(error.message.to_string());
                state.finish(
                    &request.id,
                    Completion {
                        code: outcome.code(),
                        signal: outcome.signal(),
                        reason: Some("supervision_lost"),
                    },
                    config,
                    now_ms()?,
                    clock_ms()?,
                )?;
            } else if state.find(&request.id)?.phase.terminal()
                && (fence.owns(state.find(&request.id)?)
                    || state.find(&request.id)?.worker.is_none())
                && state.find(&request.id)?.reason.as_deref() != Some("rss_cap")
            {
                // An erroneously expired lease can still own live children.
                // Correct its earlier success/reboot record after cleanup.
                let current = state.find_mut(&request.id)?;
                current.supervision_detail = Some(error.message.to_string());
                current.phase = Phase::Running;
                state.finish(
                    &request.id,
                    Completion {
                        code: outcome.code(),
                        signal: outcome.signal(),
                        reason: Some("supervision_lost"),
                    },
                    config,
                    now_ms()?,
                    clock_ms()?,
                )?;
                if let Some(event) = state.events.last_mut() {
                    event.correction = true;
                }
            }
            Ok(())
        })?;
        return Err(error);
    }
    Ok(())
}

#[derive(Default)]
struct CleanupSignalDiagnostics {
    reported: bool,
    reported_after_grace: bool,
}

impl CleanupSignalDiagnostics {
    /// Provenance: SWM-472. Implements: FR-005-AC-4.
    fn observe(
        &mut self,
        error: nix::errno::Errno,
        after_grace: bool,
        absent: bool,
    ) -> Option<String> {
        if absent {
            return None;
        }
        if after_grace {
            if self.reported_after_grace {
                return None;
            }
            self.reported_after_grace = true;
            return Some(format!(
                "cleanup: group remains after termination grace; signal failed: {error}; retaining lease until group gone"
            ));
        }
        if self.reported {
            return None;
        }
        self.reported = true;
        Some(format!(
            "cleanup: group still exiting; signal failed: {error}; verifying group disappearance"
        ))
    }
}

pub(crate) fn terminate_supervision_group(
    anchor: &mut Child,
    mut command: Option<&mut Child>,
    group: u32,
    grace_ms: u64,
) -> Result<()> {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    if anchor.id() != group {
        return Err(Error::new(
            ErrorCode::State,
            "cleanup group is not the owned watchdog child",
        ));
    }
    if !crate::process::child_is_owned(anchor)? {
        // Only reap after all live members exit; never signal a reused PGID.
        return Ok(());
    }
    let group =
        i32::try_from(group).map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let group = Pid::from_raw(group);
    let command_group = if let Some(child) = command.as_deref() {
        if crate::process::child_is_owned(child)? && !crate::process::owned_child_exited(child)? {
            let child_pid = i32::try_from(child.id())
                .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
            nix::unistd::getpgid(Some(Pid::from_raw(child_pid)))
                .ok()
                .filter(|actual| actual.as_raw() == child_pid && *actual != group)
        } else {
            None
        }
    } else {
        None
    };
    let started = std::time::Instant::now();
    let mut killed = false;
    let mut signal_diagnostics = CleanupSignalDiagnostics::default();
    loop {
        let signal = if started.elapsed() >= Duration::from_millis(grace_ms) {
            Signal::SIGKILL
        } else {
            Signal::SIGTERM
        };
        if !killed {
            for target in std::iter::once(group).chain(command_group) {
                match killpg(target, signal) {
                    Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                    Err(error) => {
                        // Keep ownership and occupancy rather than abandon
                        // live children if signaling is denied.
                        if let Some(message) = signal_diagnostics.observe(
                            error,
                            signal == Signal::SIGKILL,
                            group_absent(u32::try_from(target.as_raw()).unwrap_or(0)),
                        ) {
                            eprintln!("{message}");
                        }
                    }
                }
            }
        }
        if signal == Signal::SIGKILL && !killed {
            // Reap the pinned group leader only after killing the whole group.
            let _ = anchor.kill();
            anchor.wait()?;
            if let Some(child) = command.as_deref_mut() {
                let _ = child.kill();
                child.wait()?;
            }
            killed = true;
        }
        if group_absent(
            u32::try_from(group.as_raw())
                .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?,
        ) && command_group
            .is_none_or(|target| u32::try_from(target.as_raw()).is_ok_and(group_absent))
        {
            let _ = anchor.kill();
            anchor.wait()?;
            if let Some(child) = command.as_deref_mut() {
                let _ = child.kill();
                child.wait()?;
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[allow(clippy::too_many_arguments)]
/// Implements: FR-005-AC-4.
fn supervise_command_loop(
    store: &Store,
    request: &Request,
    fence: &WorkerFence,
    watchdog: &crate::model::ProcessIdentity,
    watchdog_child: &mut Child,
    interrupted: &AtomicBool,
    child: &mut Child,
    mut observe_oom: impl FnMut(&mut CgroupOomEvidence, &Processes, u32),
) -> Result<()> {
    let enforcement = persisted_memory_enforcement(store, &request.id)?;
    let command_root = store
        .snapshot()?
        .0
        .find(&request.id)?
        .lease_record
        .as_ref()
        .and_then(|record| record.command.clone());
    let scope = store
        .snapshot()?
        .0
        .find(&request.id)?
        .lease_record
        .as_ref()
        .and_then(|record| record.memory_scope.clone());
    let mut cgroup_oom_evidence = CgroupOomEvidence {
        scope: scope.clone(),
        ..Default::default()
    };
    let mut status = None;
    let mut degraded = false;
    let mut stop_degraded_group = false;
    let mut watchdog_reaped = false;
    let grace = Config::read(&store.config_path)?.termination_grace_ms;
    loop {
        let watchdog_exited =
            watchdog_reaped || crate::process::owned_child_exited(watchdog_child)?;
        let processes = Processes::read();
        let command_cpu_time_ms = command_root
            .as_ref()
            .and_then(|root| processes.command_group_cpu_time_ms(root, watchdog.pid));
        let mut scope_rss = None;
        if cfg!(target_os = "linux") {
            scope_rss = command_root
                .as_ref()
                .and_then(|root| processes.command_rss_bytes(root));
            if let Some(root) = &command_root {
                cgroup_oom_evidence
                    .event_files
                    .extend(processes.command_memory_events_files(root));
            }
            observe_oom(&mut cgroup_oom_evidence, &processes, watchdog.pid);
            cgroup_oom_evidence.read_nested_evidence(store, &request.id)?;
        }
        if status.is_none() {
            status = child.try_wait()?;
        }
        if status.is_some() && cfg!(target_os = "linux") {
            observe_oom(&mut cgroup_oom_evidence, &Processes::read(), watchdog.pid);
            cgroup_oom_evidence.read_known_files();
            let evidence_path = store.path.join(format!("{}.scope-oom.json", request.id.0));
            if let Ok(bytes) = std::fs::read(evidence_path) {
                let evidence: crate::scope_command::OomEvidence = serde_json::from_slice(&bytes)?;
                status = Some(evidence.command_status()?);
                cgroup_oom_evidence.oom_kill_count = cgroup_oom_evidence
                    .oom_kill_count
                    .max(evidence.oom_kill_count);
                cgroup_oom_evidence.detected |= evidence.oom_kill_count > 0;
                if let Some(peak) = evidence.memory_peak_bytes {
                    cgroup_oom_evidence.peak_bytes =
                        Some(cgroup_oom_evidence.peak_bytes.unwrap_or(0).max(peak));
                }
            }
            if let Some(scope) = &scope {
                cgroup_oom_evidence.observe_scope_result(scope);
            }
            cgroup_oom_evidence.read_nested_evidence(store, &request.id)?;
        }
        if status.is_none()
            && enforcement == Some(MemoryEnforcement::SystemdScope)
            && cgroup_oom_evidence.scope_vanished()
            && !cgroup_oom_evidence.detected()
        {
            return Err(Error::new(
                ErrorCode::State,
                "memory scope vanished while command is running",
            ));
        }
        if status.is_some() && watchdog_exited && !watchdog_reaped {
            // Clean up and reap outside the queue lock. A missed descendant
            // must never freeze cancellation/admission while we await ESRCH.
            terminate_supervision_group(watchdog_child, Some(child), watchdog.pid, grace)?;
            watchdog_reaped = true;
        }
        let command_output_bytes = output_bytes(store, &request.id);
        let policy = store.transaction(|state, config| {
            if state.find(&request.id)?.phase.terminal() {
                if let Some(outcome) = status {
                    reconcile_orphan_outcome(
                        state,
                        config,
                        &request.id,
                        fence,
                        CommandOutcome {
                            code: outcome.code(),
                            signal: outcome.signal(),
                        },
                    )?;
                }
                return Ok(None);
            }
            fence.require_running(state.find(&request.id)?)?;
            let current = state.find_mut(&request.id)?;
            if let Some(bytes) = scope_rss {
                current.peak_rss_bytes = Some(current.peak_rss_bytes.unwrap_or(0).max(bytes));
                current.measured_memory_bytes =
                    Some(current.measured_memory_bytes.unwrap_or(0).max(bytes));
            }
            // Persist OOM evidence before publishing command_finished. The
            // watchdog may win finalization as soon as that outcome is visible.
            record_scope_oom(
                current,
                enforcement,
                cgroup_oom_evidence.oom_kill_count,
                cgroup_oom_evidence.scope_oom_killed,
            );
            record_scope_peak(current, &cgroup_oom_evidence);
            if let Some(outcome) = status {
                current.command_finished = Some(CommandOutcome {
                    code: outcome.code(),
                    signal: outcome.signal(),
                });
            } else if watchdog_exited
                || Processes::read().role_identity(watchdog, &request.id, "watchdog", watchdog.pid)
                    != IdentityState::Matching
            {
                degraded = true;
                current.supervision_detail.get_or_insert_with(|| "watchdog exited or its birth identity could not be verified; worker continued supervision".into());
                if current.reason.as_deref() != Some("supervision_lost") {
                    current.reason = Some("supervision_degraded".to_owned());
                }
            }
            current.heartbeat_at_ms = Some(now_ms()?);
            if current.stop.is_none() {
                if interrupted.load(Ordering::Relaxed) {
                    current.stop = Some(StopReason::Cancelled);
                } else {
                    match current.observe_hold_deadline(
                        clock_ms()?,
                        config.hold_ms,
                        command_output_bytes,
                        command_cpu_time_ms,
                    ) {
                        HoldDecision::Waiting => {}
                        HoldDecision::Extended => {}
                        HoldDecision::Expired => current.stop = Some(StopReason::TimedOut),
                    }
                }
            }
            stop_degraded_group = degraded && current.stop.is_some();
            if degraded
                && current.stop.is_none()
                && let Some(cap) = current.memory_cap_bytes
                && let Some(sample) = current
                    .lease_record
                    .as_ref()
                    .and_then(|record| record.command.as_ref())
                    .and_then(|root| Processes::read().command_memory_sample(root))
            {
                crate::watchdog::observe_memory_sample(current, sample, cap);
                stop_degraded_group = current.stop.is_some();
            }
            if let Some(outcome) = status {
                if !group_absent(watchdog.pid) {
                    return Ok(Some(crate::config::POLL_INTERVAL_MS));
                }
                if cfg!(target_os = "linux") {
                    cgroup_oom_evidence.read_known_files();
                    record_scope_oom(
                        state.find_mut(&request.id)?,
                        enforcement,
                        cgroup_oom_evidence.oom_kill_count,
                        cgroup_oom_evidence.scope_oom_killed,
                    );
                    record_scope_peak(state.find_mut(&request.id)?, &cgroup_oom_evidence);
                }
                finish_supervised_command(
                    state,
                    config,
                    &request.id,
                    fence,
                    watchdog.pid,
                    Completion {
                        code: outcome.code(),
                        signal: outcome.signal(),
                        reason: cgroup_cap_kill_reason(enforcement, cgroup_oom_evidence.detected())
                            .or(if degraded && outcome.code() == Some(0) {
                                Some("supervision_degraded")
                            } else {
                                None
                            }),
                    },
                )?;
                return Ok(None);
            }
            Ok(Some(crate::config::POLL_INTERVAL_MS))
        })?;
        let Some(poll_ms) = policy else {
            return Ok(());
        };
        if stop_degraded_group {
            // The command may have moved into its own group. Both Child
            // handles pin ownership even after watchdog supervision was lost.
            terminate_supervision_group(watchdog_child, Some(child), watchdog.pid, grace)?;
            watchdog_reaped = true;
        }
        std::thread::sleep(Duration::from_millis(poll_ms));
    }
}

fn reconcile_orphan_outcome(
    state: &mut crate::model::State,
    config: &Config,
    id: &RequestId,
    fence: &WorkerFence,
    outcome: CommandOutcome,
) -> Result<()> {
    let current = state.find_mut(id)?;
    if !fence.owns(current)
        || current.stop.is_some()
        || current.reason.as_deref() != Some("supervisor_lost")
    {
        return Ok(());
    }
    // The direct parent's owned Child result outranks a watchdog's inference.
    // This race occurs only after the client is gone and the command has exited.
    current.phase = Phase::Running;
    current.reason = None;
    current.command_finished = Some(outcome.clone());
    state.finish(
        id,
        Completion {
            code: outcome.code,
            signal: outcome.signal,
            reason: (outcome.code == Some(0)).then_some("supervision_degraded"),
        },
        config,
        now_ms()?,
        clock_ms()?,
    )?;
    if let Some(event) = state.events.last_mut() {
        event.correction = true;
    }
    Ok(())
}

fn persisted_memory_enforcement(
    store: &Store,
    id: &RequestId,
) -> Result<Option<MemoryEnforcement>> {
    store.transaction(|state, _| {
        Ok(state
            .find(id)?
            .lease_record
            .as_ref()
            .map(|record| record.memory_enforcement))
    })
}

fn finish_supervised_command(
    state: &mut crate::model::State,
    config: &Config,
    id: &RequestId,
    fence: &WorkerFence,
    group: u32,
    completion: Completion,
) -> Result<()> {
    finish_owned(state, config, id, fence, group, completion)
}

/// Provenance: SWM-570. Implements: FR-005-AC-4.
fn verify_launch_watchdog(
    request: &Request,
    watchdog: &crate::model::ProcessIdentity,
) -> Result<()> {
    verify_launch_watchdog_with(
        request,
        watchdog,
        || Processes::read_workers(&[watchdog.pid]),
        || {
            std::thread::sleep(Duration::from_millis(25));
        },
    )
}

/// Implements: FR-005-AC-4. Provenance: SWM-622.
fn verify_launch_watchdog_with(
    request: &Request,
    watchdog: &crate::model::ProcessIdentity,
    mut read: impl FnMut() -> Processes,
    mut pause: impl FnMut(),
) -> Result<()> {
    if !crate::process::same_process(request.watchdog.as_ref(), Some(watchdog)) {
        return Err(Error::new(
            ErrorCode::State,
            format!(
                "watchdog_record_changed expected_pid={} expected_birth={} recorded={:?} namespace={:?}; command not started; retryable",
                watchdog.pid, watchdog.started_seconds, request.watchdog, request.pid_namespace
            ),
        ));
    }
    for attempt in 1..=3 {
        let processes = read();
        let identity = processes.role_identity(watchdog, &request.id, "watchdog", watchdog.pid);
        match identity {
            IdentityState::Matching => return Ok(()),
            IdentityState::Unavailable if attempt < 3 => pause(),
            IdentityState::Unavailable | IdentityState::Different | IdentityState::Absent => {
                let check = match identity {
                    IdentityState::Unavailable => "watchdog_identity_unreadable",
                    IdentityState::Different => "watchdog_identity_mismatch",
                    IdentityState::Absent => "watchdog_identity_absent",
                    IdentityState::Matching => unreachable!("matching identity returned above"),
                };
                return Err(Error::new(
                    ErrorCode::State,
                    format!(
                        "{check} attempts={attempt} recorded_namespace={:?} {}; command not started; retryable",
                        request.pid_namespace,
                        processes.identity_detail(watchdog)
                    ),
                ));
            }
        }
    }
    unreachable!("bounded identity loop returns on its final attempt")
}

fn start_command(
    store: &Store,
    request: &Request,
    fence: &WorkerFence,
    watchdog: &crate::model::ProcessIdentity,
) -> Result<CommandStart> {
    let launch = store.transaction(|state, config| {
        fence.require_running(state.find(&request.id)?)?;
        verify_launch_watchdog(state.find(&request.id)?, watchdog)?;
        Ok(Some((config.clone(), state.find(&request.id)?.clone())))
    })?;
    let Some((config_snapshot, request)) = launch else {
        return Ok(CommandStart::Refused);
    };
    let memory_cap = request.memory_cap_bytes;
    let prepared_cache = crate::kache_wrapper::Prepared::discover(&config_snapshot.cache);
    let (mut enforcement, probe_launch_spec) = select_lease_launch(
        LauncherPlatform::current(),
        request
            .command
            .first()
            .ok_or_else(|| Error::new(ErrorCode::State, "persisted empty command"))?,
        request.command.get(1..).unwrap_or_default(),
        memory_cap,
        config_snapshot.on_missing_cgroup,
        |cap| systemd_scope_properties(&store.path, cap, Duration::from_secs(2)),
    );
    if enforcement == MemoryEnforcement::RssWatchdog && !Processes::read().can_sample_memory() {
        enforcement = MemoryEnforcement::Refused;
    }

    store.transaction(|state, config| {
        fence.require_running(state.find(&request.id)?)?;
        verify_launch_watchdog(state.find(&request.id)?, watchdog)?;
        let program = request
            .command
            .first()
            .ok_or_else(|| Error::new(ErrorCode::State, "persisted empty command"))?;
        let direct_scope_launcher = if cfg!(target_os = "linux")
            && Path::new(program).is_absolute()
            && Path::new(program)
                .file_name()
                .is_some_and(|name| name == "systemd-run")
        {
            Some(
                crate::nested_scope::shim_directory(store, &request.id)
                    .join("systemd-run")
                    .to_string_lossy()
                    .into_owned(),
            )
        } else {
            None
        };
        let program = direct_scope_launcher.as_ref().unwrap_or(program);
        let group = i32::try_from(watchdog.pid)
            .map_err(|_| Error::new(ErrorCode::State, "command group out of range"))?;
        let mut arguments = request.command[1..].to_vec();
        let environment = prepare_request_environment(config, &request, &mut arguments);
        let memory_cap = request.memory_cap_bytes;
        let mut lease_record = environment.record;
        if enforcement == MemoryEnforcement::SystemdScope {
            let slice_ready = config.build_memory_limit().is_some_and(|budget| {
                crate::build_slice::ensure(
                    &crate::build_slice::name(&state.store_id),
                    budget,
                    |args| {
                        run_probe_with_timeout(Duration::from_secs(2), || {
                            Command::new("systemctl")
                                .args(args)
                                .stdin(Stdio::null())
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .spawn()
                        })
                    },
                )
            });
            if slice_ready {
                lease_record.memory_slice = Some(crate::build_slice::name(&state.store_id));
                lease_record.memory_slice_limit_bytes = config.build_memory_limit();
            } else {
                enforcement = match config.on_missing_cgroup {
                    crate::config::OnMissingCgroup::Refuse => MemoryEnforcement::Refused,
                    crate::config::OnMissingCgroup::RssWatchdog => MemoryEnforcement::RssWatchdog,
                };
            }
        }
        if matches!(
            enforcement,
            MemoryEnforcement::RssWatchdog | MemoryEnforcement::Refused
        ) {
            lease_record.memory_fallback_reason = Some(format!(
                "aggregate slice limit is not enforced; {}; {}",
                memory_backend_unavailable_detail(),
                {
                    let processes = Processes::read();
                    if processes.can_sample_memory() {
                        "command-tree RSS fallback available".to_owned()
                    } else {
                        processes.memory_unavailable_detail(None)
                    }
                }
            ));
        }
        lease_record.memory_enforcement = enforcement;
        if enforcement == MemoryEnforcement::Refused {
            state.find_mut(&request.id)?.lease_record = Some(lease_record);
            return Ok(CommandStart::Refused);
        }
        let cache_launch = if prepared_cache.enabled_for(&config.cache) {
            crate::cache_publish::launch(
                store,
                &request,
                config,
                prepared_cache
                    .binary()
                    .ok_or_else(|| Error::new(ErrorCode::State, "selected cache binary missing"))?,
                std::iter::once(program.clone())
                    .chain(arguments.iter().cloned())
                    .collect(),
            )
            .unwrap_or_else(|_| {
                eprintln!("cache_publication status=skipped reason=prepare_unavailable");
                None
            })
        } else {
            None
        };
        if config.cache.publish == crate::config::CachePublish::AutoMain
            && cache_launch.is_none()
            && crate::cache_publish::observation(&store.path, &request.id.0).is_none()
        {
            crate::cache_publish::record_unavailable(
                &store.path,
                &request.id.0,
                &request.cache_intent,
                if prepared_cache.enabled_for(&config.cache) {
                    crate::cache_publish::PublicationReason::ConfigUnavailable
                } else {
                    crate::cache_publish::PublicationReason::WrapperUnavailable
                },
            );
        }
        let (program, arguments) = if let Some((program, arguments)) = cache_launch.as_ref() {
            (program, arguments.as_slice())
        } else {
            (program, arguments.as_slice())
        };
        let scope_helper;
        let scope_arguments;
        let (launch_program, launch_arguments) = if enforcement == MemoryEnforcement::SystemdScope
            && probe_launch_spec.scope_properties == Some(ScopeProperties::MemoryOnly)
        {
            scope_helper = std::env::current_exe()?;
            scope_arguments = vec![
                "scope-command".into(),
                "--evidence".into(),
                store
                    .path
                    .join(format!("{}.scope-oom.json", request.id.0))
                    .to_string_lossy()
                    .into_owned(),
                "--".into(),
                program.clone(),
            ]
            .into_iter()
            .chain(arguments.iter().cloned())
            .collect::<Vec<_>>();
            (
                scope_helper.to_str().ok_or_else(|| {
                    Error::new(ErrorCode::State, "scope helper path is not UTF-8")
                })?,
                scope_arguments.as_slice(),
            )
        } else {
            (program.as_str(), arguments)
        };
        let launch_spec = lease_command_spec_for_enforcement(
            LauncherPlatform::current(),
            launch_program,
            launch_arguments,
            memory_cap,
            enforcement,
            probe_launch_spec.scope_properties,
        );
        let launch_program = if launch_spec.program == "systemd-run"
            && enforcement == MemoryEnforcement::SystemdScope
        {
            std::env::var_os("PATH")
                .and_then(|path| {
                    crate::nested_scope::find_real(&path, &std::env::current_exe().ok()?)
                })
                .map(std::ffi::OsString::from)
                .unwrap_or(launch_spec.program)
        } else {
            launch_spec.program
        };
        let mut command = Command::new(launch_program);
        command
            .stdout(open_request_output(store, &request.id, "stdout")?)
            .stderr(open_request_output(store, &request.id, "stderr")?);
        if enforcement == MemoryEnforcement::SystemdScope {
            let scope = format!("ix-build-{}.scope", crate::store::random_id()?);
            command.arg(format!("--unit={scope}"));
            command.arg(format!(
                "--slice={}",
                crate::build_slice::name(&state.store_id)
            ));
            lease_record.memory_scope = Some(scope);
        }
        command
            .stdin(std::process::Stdio::null())
            .args(launch_spec.arguments)
            .current_dir(&request.cwd)
            .process_group(group);
        command
            .env("IX_BUILD_REQUEST_ID", &request.id.0)
            .env("IX_BUILD_LEASE_STATE", &store.path)
            .env("IX_BUILD_STATE", &store.path)
            .env("IX_BUILD_CONFIG", &store.config_path);
        if let Some(real_cargo) = &config.real_cargo {
            command.env("IX_BUILD_REAL_CARGO", real_cargo);
        }
        if cfg!(target_os = "linux") {
            let explicit =
                request.command.first().map(Path::new).filter(|p| {
                    p.is_absolute() && p.file_name().is_some_and(|n| n == "systemd-run")
                });
            crate::nested_scope::prepare(store, &request.id, &mut command, explicit)?;
        }
        if let Some(value) = environment.cargo_build_jobs_env {
            command.env("CARGO_BUILD_JOBS", value);
        }
        if let Some(value) = environment.rust_test_threads_env {
            command.env("RUST_TEST_THREADS", value);
        }
        let (incremental, incremental_overwrote_caller) = apply_incremental_environment(
            &mut command,
            config,
            request.caller_cargo_incremental.as_deref(),
        );
        let (target_dir, target_overwrote_caller) =
            apply_target_environment(&mut command, config, &request)
                .map_err(|error| Error::new(ErrorCode::TargetUnavailable, error.message))?;
        lease_record.cargo_incremental = incremental;
        lease_record.cargo_incremental_overwrote_caller = incremental_overwrote_caller;
        lease_record.cargo_target_dir = target_dir;
        lease_record.cargo_target_dir_overwrote_caller = target_overwrote_caller;
        let (mut cache_wrapper, mut cache_wrapper_status) =
            prepared_cache.apply(&mut command, &config.cache);
        if config.cache.shared_enabled()
            && cache_launch.is_none()
            && cache_wrapper_status == crate::model::CacheWrapperStatus::Enabled
        {
            let key = format!(
                "{:x}",
                Sha256::digest(request.cwd.as_os_str().as_encoded_bytes())
            );
            let runtime = store.path.join("cache-readers").join(&key);
            if let Ok(socket) = crate::cache_publish::endpoint(&runtime) {
                command
                    .env("KACHE_RUNTIME_DIR", runtime)
                    .env("KACHE_SOCKET_PATH", socket);
            } else {
                command
                    .env("RUSTC_WRAPPER", "")
                    .env("KACHE_LOCAL_ONLY", "true");
                cache_wrapper = None;
                cache_wrapper_status = crate::model::CacheWrapperStatus::ContextUnavailable;
            }
        }
        if request.cache_intent.local_only || !request.cache_intent.recorded {
            command.env("KACHE_LOCAL_ONLY", "true");
        }
        lease_record.cache_wrapper = cache_wrapper;
        lease_record.cache_wrapper_status = cache_wrapper_status;
        let child = command.spawn()?;
        // This owned child was just born and may already have moved groups.
        // Read its known PID directly instead of relying on a host-wide census.
        lease_record.command = Processes::read_workers(&[child.id()]).member_identity(child.id());
        let command_identity = lease_record.command.clone();
        state.find_mut(&request.id)?.lease_record = Some(lease_record);
        let command_output_bytes = output_bytes(store, &request.id);
        let command_started_clock_ms = clock_ms()?;
        let running = state.find_mut(&request.id)?;
        running.command_started_clock_ms = Some(command_started_clock_ms);
        running.hold_deadline_clock_ms =
            Some(command_started_clock_ms.saturating_add(config.hold_ms));
        running.hold_output_bytes = command_output_bytes;
        running.hold_cpu_time_ms = command_identity
            .as_ref()
            .and_then(|identity| {
                Processes::read().command_group_cpu_time_ms(identity, watchdog.pid)
            })
            .unwrap_or(0);
        running.trace.running_at_ms = Some(now_ms()?);
        state.event(&request.id, config, now_ms()?, clock_ms()?)?;
        if let Some(event) = state.events.last_mut() {
            event.kind = "command_started".to_owned();
        }
        Ok(CommandStart::Started(child))
    })
}

enum CommandStart {
    Started(Child),
    Refused,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LauncherPlatform {
    Linux,
    #[cfg(any(not(target_os = "linux"), test))]
    Other,
}

impl LauncherPlatform {
    fn current() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::Other
        }
    }
}

struct LaunchSpec {
    program: std::ffi::OsString,
    arguments: Vec<std::ffi::OsString>,
    scope_properties: Option<ScopeProperties>,
}

fn lease_command_spec(
    platform: LauncherPlatform,
    program: &str,
    arguments: &[String],
    memory_cap_bytes: Option<u64>,
    scope_properties: Option<ScopeProperties>,
) -> LaunchSpec {
    if platform == LauncherPlatform::Linux
        && let Some(memory_cap_bytes) = memory_cap_bytes
    {
        let mut command_arguments = vec![
            "--user".into(),
            "--scope".into(),
            "--quiet".into(),
            "-p".into(),
            format!("MemoryMax={memory_cap_bytes}").into(),
            "-p".into(),
            "MemorySwapMax=0".into(),
        ];
        if scope_properties == Some(ScopeProperties::Full) {
            command_arguments.extend(["-p".into(), "OOMPolicy=stop".into()]);
        }
        command_arguments.extend(["--".into(), program.into()]);
        command_arguments.extend(arguments.iter().map(Into::into));
        LaunchSpec {
            program: "systemd-run".into(),
            arguments: command_arguments,
            scope_properties,
        }
    } else {
        LaunchSpec {
            program: program.into(),
            arguments: arguments.iter().map(Into::into).collect(),
            scope_properties: None,
        }
    }
}

fn lease_command_spec_for_enforcement(
    platform: LauncherPlatform,
    program: &str,
    arguments: &[String],
    memory_cap_bytes: Option<u64>,
    enforcement: MemoryEnforcement,
    scope_properties: Option<ScopeProperties>,
) -> LaunchSpec {
    let scope_cap = (enforcement == MemoryEnforcement::SystemdScope)
        .then_some(memory_cap_bytes)
        .flatten();
    lease_command_spec(platform, program, arguments, scope_cap, scope_properties)
}

fn systemd_scope_properties(
    root: &std::path::Path,
    memory_cap_bytes: u64,
    timeout: Duration,
) -> Option<ScopeProperties> {
    if !memory_controller_delegated() {
        return None;
    }
    crate::scope_properties::cached(root, |properties| {
        let spec = lease_command_spec(
            LauncherPlatform::Linux,
            "/usr/bin/true",
            &[],
            Some(memory_cap_bytes),
            Some(properties),
        );
        run_probe_with_timeout(timeout, || {
            Command::new(spec.program)
                .args(spec.arguments)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        })
    })
    .unwrap_or_else(|error| {
        eprintln!("scope capability cache unavailable: {error}");
        None
    })
}

/// Provenance: SWM-412. Trace: FR-005-AC-4
fn memory_backend_unavailable_detail() -> String {
    if !cfg!(target_os = "linux") {
        return "systemd cgroup scope is unavailable on this platform".into();
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new("/run/user").join(nix::unistd::geteuid().to_string()));
    memory_backend_resources(&runtime, Path::new("/sys/fs/cgroup"))
}

fn memory_backend_resources(runtime: &Path, cgroup: &Path) -> String {
    let bus = runtime.join("bus");
    if !bus.exists() {
        return format!(
            "systemd user bus unavailable: {} (XDG_RUNTIME_DIR={}, check sandbox access)",
            bus.display(),
            runtime.display()
        );
    }
    if let Err(error) = std::fs::read_to_string(cgroup.join("cgroup.controllers")) {
        return format!(
            "cgroup controllers unavailable: {}: {error}",
            cgroup.join("cgroup.controllers").display()
        );
    }
    "systemd user scope or delegated memory controller unavailable: systemd-run --user scope probe failed; inspect user bus and cgroup delegation/sandbox permissions".into()
}

fn memory_controller_delegated() -> bool {
    let Ok(membership) = std::fs::read_to_string("/proc/self/cgroup") else {
        return false;
    };
    let Some(relative) = membership.lines().find_map(|line| line.strip_prefix("0::")) else {
        return false;
    };
    memory_controller_delegated_at(std::path::Path::new("/sys/fs/cgroup"), relative)
}

fn memory_controller_delegated_at(cgroup_root: &std::path::Path, relative: &str) -> bool {
    let relative = std::path::Path::new(relative.trim_start_matches('/'));
    if relative
        .components()
        .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return false;
    }
    let group = cgroup_root.join(relative);
    if !group.join("memory.max").is_file() {
        return false;
    }
    let Some(parent) = group.parent() else {
        return false;
    };
    std::fs::read_to_string(parent.join("cgroup.subtree_control"))
        .is_ok_and(|controllers| controllers.split_whitespace().any(|item| item == "memory"))
}

fn run_probe_with_timeout(
    timeout: Duration,
    spawn: impl FnOnce() -> std::io::Result<Child>,
) -> bool {
    let Ok(mut child) = spawn() else {
        return false;
    };
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn select_memory_enforcement(
    platform: LauncherPlatform,
    memory_cap_bytes: Option<u64>,
    on_missing: crate::config::OnMissingCgroup,
    mut systemd_scope_probe: impl FnMut(u64) -> bool,
) -> MemoryEnforcement {
    let Some(memory_cap_bytes) = memory_cap_bytes else {
        return MemoryEnforcement::NotConfigured;
    };
    if platform == LauncherPlatform::Linux && systemd_scope_probe(memory_cap_bytes) {
        return MemoryEnforcement::SystemdScope;
    }
    match on_missing {
        crate::config::OnMissingCgroup::Refuse => MemoryEnforcement::Refused,
        crate::config::OnMissingCgroup::RssWatchdog => MemoryEnforcement::RssWatchdog,
    }
}

fn select_lease_launch(
    platform: LauncherPlatform,
    program: &str,
    arguments: &[String],
    memory_cap_bytes: Option<u64>,
    on_missing: crate::config::OnMissingCgroup,
    mut probe: impl FnMut(u64) -> Option<ScopeProperties>,
) -> (MemoryEnforcement, LaunchSpec) {
    let mut properties = None;
    let enforcement = select_memory_enforcement(platform, memory_cap_bytes, on_missing, |cap| {
        properties = probe(cap);
        properties.is_some()
    });
    let launch = lease_command_spec_for_enforcement(
        platform,
        program,
        arguments,
        memory_cap_bytes,
        enforcement,
        properties,
    );
    (enforcement, launch)
}

fn cgroup_cap_kill_reason(
    _enforcement: Option<MemoryEnforcement>,
    oom_kill_observed: bool,
) -> Option<&'static str> {
    oom_kill_observed.then_some("rss_cap")
}

fn record_scope_oom(
    request: &mut Request,
    enforcement: Option<MemoryEnforcement>,
    count: u64,
    scope_oom_killed: bool,
) {
    if let Some(record) = &mut request.lease_record {
        record.oom_kill_count = record.oom_kill_count.max(count);
        record.scope_oom_killed |= scope_oom_killed;
    }
    if request.stop.is_none()
        && cgroup_cap_kill_reason(enforcement, count > 0 || scope_oom_killed).is_some()
    {
        request.stop = Some(StopReason::MemoryCap);
    }
}

/// Implements: FR-005-AC-4, FR-005-AC-5.
fn record_scope_peak(request: &mut Request, evidence: &CgroupOomEvidence) {
    if let Some(record) = &mut request.lease_record {
        if evidence.oom_scope.is_some() {
            record.oom_scope.clone_from(&evidence.oom_scope);
            record.oom_scope_limit_bytes = evidence.oom_scope_limit_bytes;
        }
        if evidence
            .oom_scope
            .as_ref()
            .is_some_and(|scope| Some(scope) != evidence.scope.as_ref())
            && evidence.peak_bytes.is_none()
        {
            record.memory_sample = None;
        }
    }
    if let (Some(record), Some(bytes)) = (&mut request.lease_record, evidence.peak_bytes) {
        record.memory_sample = Some(crate::model::MemorySample {
            contributors: Vec::new(),
            bytes,
            metric: crate::model::MemoryMetric::CgroupMemoryPeak,
        });
    }
}

#[derive(Default)]
struct CgroupOomEvidence {
    scope_oom_killed: bool,
    scope: Option<String>,
    oom_kill_count: u64,
    event_files: std::collections::BTreeSet<std::path::PathBuf>,
    detected: bool,
    peak_bytes: Option<u64>,
    oom_scope: Option<String>,
    oom_scope_limit_bytes: Option<u64>,
    event_handles: std::collections::BTreeMap<std::path::PathBuf, (std::fs::File, Option<u64>)>,
}

pub(crate) fn scope_result_output(
    scope: &str,
    systemctl: Option<&Path>,
) -> Option<std::process::Output> {
    let mut child = Command::new(systemctl.unwrap_or(Path::new("systemctl")))
        .args([
            "--user",
            "show",
            scope,
            "-p",
            "Result",
            "-p",
            "MemoryPeak",
            "-p",
            "MemoryMax",
            "-p",
            "Description",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return child.wait_with_output().ok().filter(|_| status.success()),
            Ok(None) if started.elapsed() < Duration::from_secs(2) => {
                std::thread::sleep(Duration::from_millis(10))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

impl CgroupOomEvidence {
    // Paths enter this set only through a birth-verified command tree or the
    // owned watchdog group, with the inherited cgroup excluded. Do not discard
    // sibling scopes: systemd-run can move descendants outside the lease slice.
    /// Implements: FR-005-AC-4.
    fn read_nested_evidence(&mut self, store: &Store, id: &RequestId) -> Result<()> {
        let entries = match std::fs::read_dir(store.path.join(format!("{}.scope-evidence", id.0))) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        for entry in entries.take(256) {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let bytes = std::fs::read(path)?;
            let evidence: crate::nested_scope::Evidence = serde_json::from_slice(&bytes)?;
            self.detected = true;
            self.scope_oom_killed = true;
            self.oom_kill_count = self.oom_kill_count.max(evidence.oom_kill_count);
            self.oom_scope = Some(evidence.scope);
            self.oom_scope_limit_bytes = evidence.memory_max;
            self.peak_bytes = evidence.memory_peak;
        }
        Ok(())
    }
    fn observe_scope_result(&mut self, scope: &str) {
        // Failed scopes retain Result=oom-kill even if systemd already removed
        // their cgroup before the parent's first process snapshot completed.
        if let Some(output) = scope_result_output(scope, None) {
            let text = String::from_utf8_lossy(&output.stdout);
            self.observe_scope_text(&text);
        }
    }

    fn observe_scope_text(&mut self, text: &str) {
        if text.lines().any(|line| line == "Result=oom-kill") {
            self.scope_oom_killed = true;
            self.detected = true;
            if let Some(peak) = text
                .lines()
                .find_map(|line| line.strip_prefix("MemoryPeak="))
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| *value != u64::MAX)
            {
                self.peak_bytes = Some(self.peak_bytes.unwrap_or(0).max(peak));
            }
        }
    }
    fn scope_vanished(&self) -> bool {
        self.scope.as_ref().is_some_and(|scope| {
            let mut owned = self
                .event_files
                .iter()
                .filter(|path| {
                    path.parent()
                        .and_then(|parent| parent.file_name())
                        .is_some_and(|name| name == scope.as_str())
                })
                .peekable();
            owned.peek().is_some() && owned.all(|path| !path.is_file())
        })
    }
    fn observe_group(&mut self, processes: &Processes, group: u32) {
        self.event_files
            .extend(processes.group_memory_events_files(group));
        self.read_known_files();
    }

    #[cfg(test)]
    fn observe_file(&mut self, path: &std::path::Path) {
        self.event_files.insert(path.to_owned());
        self.read_known_files();
    }

    /// Implements: FR-005-AC-4.
    fn read_known_files(&mut self) {
        use std::os::unix::fs::{FileExt, MetadataExt};
        for path in &self.event_files {
            if !self.event_handles.contains_key(path)
                && let Ok(file) = std::fs::File::open(path)
            {
                let limit = path
                    .parent()
                    .and_then(|p| std::fs::read_to_string(p.join("memory.max")).ok())
                    .and_then(|s| s.trim().parse().ok());
                self.event_handles.insert(path.clone(), (file, limit));
            }
            let Some((file, limit)) = self.event_handles.get(path) else {
                continue;
            };
            let mut bytes = [0_u8; 4096];
            if let Ok(count) = file.read_at(&mut bytes, 0) {
                let text = String::from_utf8_lossy(&bytes[..count]);
                let count = text
                    .lines()
                    .find_map(|l| l.strip_prefix("oom_kill "))
                    .and_then(|n| n.parse::<u64>().ok())
                    .unwrap_or(0);
                self.oom_kill_count = self.oom_kill_count.max(count);
                if count > 0 {
                    let source = path
                        .parent()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .map(str::to_owned);
                    if self.oom_scope != source {
                        self.peak_bytes = None;
                    }
                    self.oom_scope = source;
                    self.oom_scope_limit_bytes = *limit;
                }
            }
            // Do not reopen a reused pathname or read its replacement's peak.
            if !file
                .metadata()
                .ok()
                .zip(std::fs::metadata(path).ok())
                .is_some_and(|(a, b)| a.dev() == b.dev() && a.ino() == b.ino())
            {
                continue;
            }
            if self.oom_scope.as_ref().is_some_and(|scope| {
                path.parent()
                    .and_then(|p| p.file_name())
                    .is_none_or(|name| name != scope.as_str())
            }) {
                continue;
            }
            if let Some(peak) = path
                .parent()
                .and_then(|parent| std::fs::read_to_string(parent.join("memory.peak")).ok())
                .and_then(|text| text.trim().parse::<u64>().ok())
            {
                self.peak_bytes = Some(self.peak_bytes.map_or(peak, |previous| previous.max(peak)));
            }
        }
        self.detected |= self.oom_kill_count > 0;
    }

    fn detected(&self) -> bool {
        self.detected
    }
}

/// Admission hint only: recognize both direct argv and a shell's command text.
fn nested_scope_warning(command: &[String]) -> Option<&'static str> {
    let mut systemd_run = false;
    for word in command.iter().flat_map(|arg| {
        arg.split(|c: char| {
            c.is_whitespace() || matches!(c, '\'' | '"' | ';' | '|' | '&' | '(' | ')')
        })
    }) {
        if Path::new(word)
            .file_name()
            .is_some_and(|name| name == "systemd-run")
        {
            systemd_run = true;
        } else if systemd_run && word == "--scope" {
            return Some(
                "systemd-run --scope can move children outside the lease cgroup and its memory cap; use ix-build run --memory <size> -- <command> instead",
            );
        }
    }
    None
}

struct PreparedBuildEnvironment {
    cargo_build_jobs_env: Option<String>,
    rust_test_threads_env: Option<String>,
    record: LeaseRecord,
}

fn prepare_build_environment(
    config: &crate::config::Config,
    arguments: &mut [String],
    caller_cargo_build_jobs: Option<&str>,
    caller_rust_test_threads: Option<&str>,
    active_units: u32,
) -> PreparedBuildEnvironment {
    let cargo_cli = clamp_argument(arguments, &["-j", "--jobs"], false, config.cargo_build_jobs);
    let rust_cli = clamp_test_threads(arguments, config.rust_test_threads);

    let (cargo_build_jobs_env, cargo_build_jobs, cargo_build_jobs_clamped) =
        if let Some(value) = cargo_cli {
            (
                value.value.map(|v| v.to_string()),
                value.value.and_then(to_u32),
                value.clamped,
            )
        } else if let Some(value) = caller_cargo_build_jobs {
            let (effective, numeric, clamped) = clamp_env_value(value, config.cargo_build_jobs);
            (Some(effective), numeric, clamped)
        } else if let Some(maximum_jobs) = config.cargo_build_jobs {
            let pressure_units = active_units.max(1);
            let scaled = (maximum_jobs / pressure_units).max(1);
            (Some(scaled.to_string()), Some(scaled), false)
        } else {
            let jobs = active_units.max(1);
            (Some(jobs.to_string()), Some(jobs), false)
        };

    let (rust_test_threads_env, rust_test_threads, rust_test_threads_clamped) =
        if let Some(value) = rust_cli {
            (
                value.value.map(|v| v.to_string()),
                value.value.and_then(to_u32),
                value.clamped,
            )
        } else if let Some(value) = caller_rust_test_threads {
            let (effective, numeric, clamped) = clamp_env_value(value, config.rust_test_threads);
            (Some(effective), numeric, clamped)
        } else if let Some(threads) = config.rust_test_threads {
            (Some(threads.to_string()), Some(threads), false)
        } else {
            (None, None, false)
        };

    PreparedBuildEnvironment {
        cargo_build_jobs_env,
        rust_test_threads_env,
        record: LeaseRecord {
            memory_sample: None,
            latest_memory_sample: None,
            cargo_build_jobs,
            cargo_build_jobs_clamped,
            rust_test_threads,
            rust_test_threads_clamped,
            memory_enforcement: MemoryEnforcement::NotConfigured,
            ..LeaseRecord::default()
        },
    }
}

struct ArgumentLimit {
    value: Option<u64>,
    clamped: bool,
}

fn clamp_argument(
    arguments: &mut [String],
    options: &[&str],
    after_separator: bool,
    maximum: Option<u32>,
) -> Option<ArgumentLimit> {
    let separator = arguments.iter().position(|argument| argument == "--");
    let (start, end) = if after_separator {
        (separator?.saturating_add(1), arguments.len())
    } else {
        (0, separator.unwrap_or(arguments.len()))
    };
    let mut found = None;
    let mut any_clamped = false;
    for index in start..end {
        for option in options {
            if arguments[index] == *option {
                let value = clamp_separate_argument(arguments, index, maximum);
                any_clamped |= value.clamped;
                found = Some(value);
                break;
            }
            if let Some(raw) = arguments[index].strip_prefix(&format!("{option}=")) {
                let parsed = raw.parse::<u64>().ok();
                let clamped =
                    parsed.is_some_and(|value| maximum.is_some_and(|max| value > u64::from(max)));
                if clamped {
                    arguments[index] = format!("{option}={}", maximum.unwrap_or_default());
                }
                any_clamped |= clamped;
                found = Some(ArgumentLimit {
                    value: parsed
                        .map(|value| maximum.map_or(value, |max| value.min(u64::from(max)))),
                    clamped: any_clamped,
                });
                break;
            }
            if *option == "-j"
                && let Some(raw) = arguments[index].strip_prefix("-j")
                && !raw.is_empty()
            {
                let raw = raw.strip_prefix('=').unwrap_or(raw);
                let parsed = raw.parse::<u64>().ok();
                let clamped =
                    parsed.is_some_and(|value| maximum.is_some_and(|max| value > u64::from(max)));
                if clamped {
                    arguments[index] = format!("-j{}", maximum.unwrap_or_default());
                }
                any_clamped |= clamped;
                found = Some(ArgumentLimit {
                    value: parsed
                        .map(|value| maximum.map_or(value, |max| value.min(u64::from(max)))),
                    clamped: any_clamped,
                });
                break;
            }
        }
    }
    found.map(|mut value| {
        value.clamped = any_clamped;
        value
    })
}

fn clamp_separate_argument(
    arguments: &mut [String],
    index: usize,
    maximum: Option<u32>,
) -> ArgumentLimit {
    let Some(next) = arguments.get(index + 1) else {
        return ArgumentLimit {
            value: None,
            clamped: false,
        };
    };
    let parsed = next.parse::<u64>().ok();
    let clamped = parsed.is_some_and(|value| maximum.is_some_and(|max| value > u64::from(max)));
    if clamped {
        arguments[index + 1] = maximum.unwrap_or_default().to_string();
    }
    ArgumentLimit {
        value: parsed.map(|value| maximum.map_or(value, |max| value.min(u64::from(max)))),
        clamped,
    }
}

fn clamp_env_value(value: &str, maximum: Option<u32>) -> (String, Option<u32>, bool) {
    let parsed = value.parse::<u64>().ok();
    let clamped = parsed.is_some_and(|value| maximum.is_some_and(|max| value > u64::from(max)));
    let effective = parsed.map(|value| maximum.map_or(value, |max| value.min(u64::from(max))));
    let output = effective.map_or_else(|| value.to_owned(), |value| value.to_string());
    (output, effective.and_then(to_u32), clamped)
}

fn to_u32(value: u64) -> Option<u32> {
    u32::try_from(value).ok()
}

/// Apply every occurrence on both sides of Cargo's test-binary separator.
/// Implements: FR-015-AC-8. Provenance: SWM-564.
fn clamp_test_threads(arguments: &mut [String], maximum: Option<u32>) -> Option<ArgumentLimit> {
    let before = clamp_argument(arguments, &["--test-threads"], false, maximum);
    let after = clamp_argument(arguments, &["--test-threads"], true, maximum);
    match (before, after) {
        (Some(before), Some(mut after)) => {
            after.clamped |= before.clamped;
            Some(after)
        }
        (before, after) => after.or(before),
    }
}

fn apply_incremental_environment(
    command: &mut Command,
    config: &crate::config::Config,
    caller_value: Option<&str>,
) -> (Option<String>, bool) {
    let policy_value = config
        .cargo_incremental
        .map(|incremental| if incremental { "1" } else { "0" });
    let effective = policy_value
        .map(str::to_owned)
        .or_else(|| caller_value.map(str::to_owned))
        .or_else(|| config.cache.shared_enabled().then(|| "0".to_owned()));
    if let Some(value) = &effective {
        command.env("CARGO_INCREMENTAL", value);
    } else {
        command.env_remove("CARGO_INCREMENTAL");
    }
    command.env("IX_BUILD_LEASE", "1");
    (effective, policy_value.is_some() && caller_value.is_some())
}

fn target_directory(
    config: &crate::config::Config,
    request: &Request,
    create: bool,
) -> Result<Option<std::path::PathBuf>> {
    if config.target_root.is_none() {
        return Ok(None);
    }
    let owner_key = owner_target_key(&request.owner);
    let recorded_key = request
        .lease_record
        .as_ref()
        .and_then(|lease| lease.cargo_target_dir.as_deref())
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .filter(|key| {
            *key == owner_key
                || key
                    .strip_prefix(&format!("{owner_key}-"))
                    .is_some_and(|suffix| {
                        suffix.len() == 16 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
        });
    // Cleanup follows the actual assignment even if the command removed its cwd
    // or changed Git metadata. New leases always derive the modern key.
    let key = if !create && let Some(key) = recorded_key {
        key.to_owned()
    } else {
        worktree_target_key(&request.owner, &request.cwd)?
    };
    target_directory_named(config, request, &key, create)
}

fn target_directory_named(
    config: &crate::config::Config,
    request: &Request,
    key: &str,
    create: bool,
) -> Result<Option<std::path::PathBuf>> {
    let Some(configured_root) = &config.target_root else {
        return Ok(None);
    };
    let fallback;
    let configured_root = if create {
        match crate::writable::probe_directory(configured_root) {
            Ok(()) => configured_root,
            Err(error) if crate::writable::access_denied(&error) => {
                fallback = crate::writable::shared_root()?.join("targets");
                &fallback
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        fallback = crate::writable::shared_root()?.join("targets");
        if request
            .lease_record
            .as_ref()
            .and_then(|lease| lease.cargo_target_dir.as_deref())
            .and_then(Path::parent)
            == Some(fallback.as_path())
        {
            &fallback
        } else {
            configured_root
        }
    };
    if create {
        std::fs::create_dir_all(configured_root)?;
    } else if !configured_root.exists() {
        return Ok(None);
    }
    let root = configured_root.canonicalize()?;
    let target = root.join(key);
    if create {
        match std::fs::create_dir(&target) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    let metadata = match std::fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create => {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::new(
            ErrorCode::Configuration,
            "target directory is not a regular directory",
        ));
    }
    let canonical_target = target.canonicalize()?;
    if !canonical_target.starts_with(&root) {
        return Err(Error::new(
            ErrorCode::Configuration,
            "target directory escapes target_root",
        ));
    }
    Ok(Some(canonical_target))
}

/// Trace: FR-005-AC-4, FR-011-AC-7. Provenance: SWM-575.
fn apply_target_environment(
    command: &mut Command,
    config: &crate::config::Config,
    request: &Request,
) -> Result<(Option<std::path::PathBuf>, bool)> {
    apply_request_tmp_environment(command, config, request)?;
    if let Some(caller_value) = &request.caller_cargo_target_dir {
        let target = std::path::PathBuf::from(caller_value);
        let resolved = if target.is_absolute() {
            target.clone()
        } else {
            request.cwd.join(&target)
        };
        crate::writable::probe_directory(&resolved)?;
        command.env("CARGO_TARGET_DIR", caller_value);

        return Ok((Some(target), false));
    }
    if let Some(target) = target_directory(config, request, true)? {
        command.env("CARGO_TARGET_DIR", &target);

        return Ok((Some(target), false));
    }
    command.env_remove("CARGO_TARGET_DIR");
    Ok((None, false))
}

/// Provenance: SWM-469, SWM-606. Implements: FR-011-AC-7.
fn request_tmp_directory(config: &Config, request: &Request) -> Result<std::path::PathBuf> {
    if let Some(path) = &config.tmpdir {
        return Ok(if path.is_absolute() {
            path.clone()
        } else {
            request.cwd.join(path)
        });
    }
    let root = config
        .disk_path
        .canonicalize()?
        .join(format!("ib-tmp-{}", nix::unistd::geteuid()));
    let hash = Sha256::digest(request.owner.as_bytes());
    let path = root.join(&format!("{hash:x}")[..12]);
    let fallback = Path::new("/tmp")
        .join(format!("ib-tmp-{}", nix::unistd::geteuid()))
        .join(&format!("{hash:x}")[..12]);
    default_tmp_directory(path, fallback)
}

/// Provenance: SWM-606. Implements: FR-011-AC-7.
fn worktree_git_marker(path: &Path) -> Option<std::path::PathBuf> {
    use std::io::Read;

    path.ancestors().find_map(|ancestor| {
        let marker = ancestor.join(".git");
        let repository = if marker.is_dir() {
            marker.join("HEAD").is_file()
        } else if marker.is_file() {
            OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_NONBLOCK)
                .open(&marker)
                .and_then(|file| {
                    if !file.metadata()?.is_file() {
                        return Ok(false);
                    }
                    // A marker only needs an ASCII prefix and a path; bound input
                    // and preserve non-UTF-8 Unix path bytes.
                    let mut contents = Vec::new();
                    file.take(8192).read_to_end(&mut contents)?;
                    Ok(contents
                        .strip_prefix(b"gitdir:")
                        .is_some_and(|gitdir| !gitdir.trim_ascii().is_empty()))
                })
                .unwrap_or(false)
        } else {
            false
        };
        repository.then_some(marker)
    })
}

/// Provenance: SWM-606. Implements: FR-011-AC-7.
fn default_tmp_directory(
    path: std::path::PathBuf,
    fallback: std::path::PathBuf,
) -> Result<std::path::PathBuf> {
    let initial_marker = worktree_git_marker(&path);
    // Leave socket filenames room under the native sun_path limit.
    let path = if path.as_os_str().len() < 70 && initial_marker.is_none() {
        path
    } else {
        fallback
    };
    if let Some(marker) = worktree_git_marker(&path) {
        let initial = initial_marker
            .map(|marker| format!("; initial candidate Git marker: {}", marker.display()))
            .unwrap_or_default();
        return Err(Error::new(
            ErrorCode::TargetUnavailable,
            format!(
                "default TMPDIR {} is inside a Git worktree at {}{initial}; caller TMPDIR does not override per-request isolation; configure policy.tmpdir outside Git",
                path.display(),
                marker.display()
            ),
        ));
    }
    Ok(path)
}

/// Provenance: SWM-469, SWM-606. Implements: FR-011-AC-7.
fn apply_request_tmp_environment(
    command: &mut Command,
    config: &Config,
    request: &Request,
) -> Result<()> {
    let tmp = request_tmp_directory(config, request)?;
    let parent = tmp
        .parent()
        .ok_or_else(|| Error::new(ErrorCode::TargetUnavailable, "TMPDIR has no parent"))?;
    if config.tmpdir.is_none() {
        crate::writable::private_directory(parent)?;
    } else {
        std::fs::create_dir_all(parent)?;
    }
    crate::writable::private_directory(&tmp)?;
    let actual = tmp.canonicalize()?;
    if config.tmpdir.is_none()
        && let Some(marker) = worktree_git_marker(&actual)
    {
        return Err(Error::new(
            ErrorCode::TargetUnavailable,
            format!(
                "default TMPDIR {} resolves inside a Git worktree at {}; caller TMPDIR does not override per-request isolation; configure policy.tmpdir outside Git",
                actual.display(),
                marker.display()
            ),
        ));
    }
    command.env("TMPDIR", actual);
    Ok(())
}

fn owner_target_key(owner: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in owner.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let prefix: String = owner
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || "-_.".contains(*character))
        .take(48)
        .collect();
    format!(
        "{}-{hash:016x}",
        if prefix.is_empty() { "owner" } else { &prefix }
    )
}

// Hash raw canonical path bytes so non-UTF-8 paths cannot alias via lossy decoding.
fn worktree_target_key(owner: &str, cwd: &Path) -> Result<String> {
    let cwd = cwd.canonicalize()?;
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(&cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .output();
    let worktree = match output {
        Ok(output) if output.status.success() => {
            use std::os::unix::ffi::OsStringExt;
            let mut path = output.stdout;
            // Git terminates the path with one newline; preserve newlines in its name.
            if path.last() == Some(&b'\n') {
                path.pop();
            }
            std::path::PathBuf::from(std::ffi::OsString::from_vec(path)).canonicalize()?
        }
        Ok(_) => cwd,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => cwd,
        Err(error) => return Err(error.into()),
    };
    let hash = format!(
        "{:x}",
        Sha256::digest(worktree.as_os_str().as_encoded_bytes())
    );
    let short_hash: String = hash.chars().take(16).collect();
    Ok(format!("{}-{short_hash}", owner_target_key(owner)))
}

fn cleanup_target(store: &Store, id: &RequestId) -> Result<()> {
    crate::cache_publish::cleanup_request(&store.path, &id.0);
    let resolve = |config: &Config, request: &Request| target_directory(config, request, false);
    let plan = store.transaction(|state, config| {
        let request = state.find(id)?;
        if request.caller_cargo_target_dir.is_some() {
            return Ok(None);
        }
        let Some(target) = resolve(config, request)? else {
            return Ok(None);
        };
        if target_in_use(state, config, &request.owner, &target)? {
            return Ok(None);
        }
        if config.max_bytes.is_none() {
            return Ok(None);
        }
        Ok(Some(TargetCleanupPlan {
            owner: request.owner.clone(),
            target,
            max_bytes: config.max_bytes,
        }))
    })?;
    let Some(plan) = plan else {
        return Ok(());
    };
    let Some(inspection) = inspect_target_tree(&plan.target)? else {
        return Ok(());
    };
    let too_large =
        inspection.bound_reached || plan.max_bytes.is_some_and(|limit| inspection.bytes > limit);
    if !too_large {
        return Ok(());
    }

    let tombstone = store.transaction(|state, config| {
        if target_in_use(state, config, &plan.owner, &plan.target)? {
            return Ok(None);
        }
        let request = state.find(id)?;
        let Some(confirmed) = resolve(config, request)? else {
            return Ok(None);
        };
        if confirmed != plan.target {
            return Err(Error::new(
                ErrorCode::Configuration,
                "target directory changed before cleanup",
            ));
        }
        let parent = confirmed
            .parent()
            .ok_or_else(|| Error::new(ErrorCode::Configuration, "target has no parent"))?;
        let tombstone = parent.join(format!(".ix-build-cleanup-{}", id.0.replace(':', "-")));
        if tombstone.exists() {
            return Err(Error::new(
                ErrorCode::State,
                "target cleanup staging path already exists",
            ));
        }
        std::fs::rename(&confirmed, &tombstone)?;
        Ok(Some(tombstone))
    })?;
    if let Some(tombstone) = tombstone {
        std::fs::remove_dir_all(tombstone)?;
    }
    Ok(())
}

fn target_in_use(
    state: &crate::model::State,
    config: &Config,
    owner: &str,
    target: &Path,
) -> Result<bool> {
    for candidate in state
        .requests
        .iter()
        .filter(|candidate| candidate.owner == owner && candidate.phase == Phase::Running)
    {
        let recorded = candidate
            .lease_record
            .as_ref()
            .and_then(|lease| lease.cargo_target_dir.as_deref());
        if recorded == Some(target)
            || (recorded.is_none()
                && target_directory(config, candidate, false)?.as_deref() == Some(target))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

struct TargetCleanupPlan {
    owner: String,
    target: std::path::PathBuf,
    max_bytes: Option<u64>,
}

struct TargetInspection {
    bytes: u64,
    bound_reached: bool,
}

fn inspect_target_tree(target: &Path) -> Result<Option<TargetInspection>> {
    const MAX_ENTRIES: usize = 100_000;
    let root_metadata = match std::fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err(Error::new(
            ErrorCode::Configuration,
            "target directory is not a regular directory",
        ));
    }
    let mut pending = vec![target.to_owned()];
    let mut bytes = 0_u64;
    let mut visited = 0_usize;
    let mut bound_reached = false;
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            visited = visited.saturating_add(1);
            if visited > MAX_ENTRIES {
                bound_reached = true;
                break;
            }
            let entry = entry?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                pending.push(path);
            } else if metadata.is_file() {
                bytes = bytes.saturating_add(metadata.len());
            }
        }
        if bound_reached {
            break;
        }
    }
    Ok(Some(TargetInspection {
        bytes,
        bound_reached,
    }))
}

#[cfg(test)]
pub(crate) fn prune(store: &Store) -> Result<usize> {
    prune_exported(store, false)
}

pub(crate) fn prune_exported(store: &Store, exported_only: bool) -> Result<usize> {
    let checkpoint = if exported_only {
        Some(serde_json::from_slice::<crate::model::ExportCheckpoint>(
            &std::fs::read(store.path.join("exported.json"))?,
        )?)
    } else {
        None
    };
    let terminal = store.transaction(|state, _| {
        if checkpoint
            .as_ref()
            .is_some_and(|ack| ack.store_id != state.store_id)
        {
            return Ok(Vec::new());
        }
        let terminal: Vec<_> = state
            .requests
            .iter()
            .filter(|request| {
                request.phase.terminal()
                    && checkpoint.as_ref().is_none_or(|ack| {
                        ack.store_id == state.store_id
                            && state
                                .events
                                .iter()
                                .filter(|e| e.request_id == request.id)
                                .all(|e| {
                                    e.event_id
                                        .rsplit_once(":e")
                                        .and_then(|(_, n)| n.parse::<u64>().ok())
                                        .is_some_and(|n| n <= ack.sequence)
                                })
                    })
            })
            .map(|request| request.id.clone())
            .collect();
        state
            .requests
            .retain(|request| !terminal.contains(&request.id));
        let previous_events = state.events.len();
        state.events.retain(|event| {
            !terminal.contains(&event.request_id)
                && !(checkpoint.as_ref().is_none_or(|ack| {
                    event
                        .event_id
                        .rsplit_once(":e")
                        .and_then(|(_, n)| n.parse::<u64>().ok())
                        .is_some_and(|n| n <= ack.sequence)
                }) && matches!(
                    event.kind.as_str(),
                    "supervisor_restart" | "recovered" | "boot_changed"
                ))
        });
        state.pruned_events = state
            .pruned_events
            .checked_add(
                u64::try_from(previous_events.saturating_sub(state.events.len()))
                    .map_err(|_| Error::new(ErrorCode::State, "pruned event count out of range"))?,
            )
            .ok_or_else(|| Error::new(ErrorCode::State, "pruned event count overflow"))?;
        Ok(terminal)
    })?;
    for id in &terminal {
        for directory in [
            crate::nested_scope::shim_directory(store, id),
            store.path.join(format!("{}.scope-evidence", id.0)),
        ] {
            match std::fs::remove_dir_all(directory) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        for extension in [
            "stdout",
            "stderr",
            "worker.stdout",
            "worker.stderr",
            "notice.json",
            "launch.json",
            "spawn.lock",
            "scope-oom.json",
            "cache-plan.json",
            "cache-publication.json",
        ] {
            match std::fs::remove_file(store.path.join(format!("{}.{extension}", id.0))) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(terminal.len())
}

fn phase_name(phase: Phase) -> &'static str {
    match phase {
        Phase::Queued => "queued",
        Phase::Running => "running",
        Phase::Succeeded => "succeeded",
        Phase::Failed => "failed",
        Phase::TimedOut => "timed_out",
        Phase::Cancelled => "cancelled",
    }
}

pub(crate) fn open(state: &Path, config: &Path) -> Result<Store> {
    Store::open(state, config)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod memory_tests;

#[cfg(test)]
mod sizing_tests;
