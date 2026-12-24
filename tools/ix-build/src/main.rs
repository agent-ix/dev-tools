// SPDX-License-Identifier: MIT
//! Shared persistent build admission and safe supervision (FR-005).
#![forbid(unsafe_code)]

mod agent;
mod blocking_lock;
mod build_disk;
mod build_info;
mod build_slice;
mod cache_publish;
mod cargo_home;
mod central;
mod config;
mod diagnostics;
mod error;
mod exporter;
mod install;
mod kache_wrapper;
#[cfg(any(target_os = "macos", test))]
mod macos_memory;
mod memory_history;
#[cfg(test)]
mod memory_policy_tests;
mod memory_pressure;
mod metrics;
mod model;
mod nested_scope;
mod policy;
mod probe_batch;
mod process;
mod provenance;
mod queue;
mod record;
mod recovery;
mod remote;
mod reset;
mod runtime;
mod sample;
mod scheduler;
mod scope_command;
mod scope_properties;
mod sizing;
mod store;
mod swap_io;
mod telemetry;
mod watchdog;
mod writable;

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use clap::{Parser, Subcommand};
use ix_trace_rs::implements;
use nix::fcntl::{Flock, FlockArg};

use crate::error::Result;
use crate::model::RequestId;

const DEFAULT_CARGO_CLASS: &str = "point";
const DEFAULT_CARGO_TICKET: &str = "MANUAL";

fn parse_memory(input: &str) -> std::result::Result<u64, String> {
    let split = input
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(input.len());
    let number = input[..split]
        .parse::<u64>()
        .map_err(|_| "memory must be a positive integer size".to_owned())?;
    let multiplier = match input[split..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" => 1000,
        "mb" => 1_000_000,
        "gb" => 1_000_000_000,
        "kib" => 1024,
        "mib" => 1_048_576,
        "gib" => 1_073_741_824,
        _ => return Err("memory unit must be B, KB, MB, GB, KiB, MiB or GiB".into()),
    };
    number
        .checked_mul(multiplier)
        .filter(|bytes| *bytes > 0)
        .ok_or_else(|| "memory size is zero or overflows bytes".into())
}

#[derive(Parser)]
#[command(version = build_info::VERSION, about = "Fair persistent build admission for shared hosts")]
struct Cli {
    /// State directory (not a request lifecycle filter).
    #[arg(long, global = true)]
    state: Option<PathBuf>,
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    #[command(hide = true)]
    CacheRun { plan: PathBuf },
    #[command(hide = true)]
    CacheProbe { plan: PathBuf },
    #[command(hide = true)]
    ScopeCommand {
        #[arg(long)]
        evidence: PathBuf,
        #[arg(long)]
        require_memory_cap: bool,
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<OsString>,
    },
    /// List stable error codes, or validate one code spelling.
    ErrorCodes { code: Option<String> },
    /// Enqueue once, supervise the command, and return its exact outcome.
    Run {
        #[arg(long)]
        owner: Option<String>,
        #[arg(long)]
        ticket: Option<String>,
        #[arg(long, default_value_t = 1)]
        units: u32,
        #[arg(long)]
        class: Option<String>,
        /// Explicit total reservation and hard cap, e.g. 16GiB; policy bounded.
        #[arg(long, value_parser = parse_memory)]
        memory: Option<u64>,
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Run a bounded ordered manifest of fresh-process probes under this admission.
    ProbeBatch {
        /// JSON manifest with one to 30 probe commands.
        #[arg(long)]
        manifest: PathBuf,
        /// New directory for the batch record and per-probe output artifacts.
        #[arg(long)]
        output: PathBuf,
    },
    /// Enqueue and return a request id while its detached supervisor runs.
    Submit {
        #[arg(long)]
        owner: Option<String>,
        #[arg(long)]
        ticket: Option<String>,
        #[arg(long, default_value_t = 1)]
        units: u32,
        #[arg(long)]
        class: Option<String>,
        /// Explicit total reservation and hard cap, e.g. 16GiB; policy bounded.
        #[arg(long, value_parser = parse_memory)]
        memory: Option<u64>,
        /// Shell command run once at completion; receives request id, state, exit code.
        #[arg(long)]
        notify_command: Option<String>,
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Print a redacted JSON snapshot of capacity, requests and transitions.
    Status,
    /// Pause or resume admission without cancelling or reordering requests.
    Queue {
        #[command(subcommand)]
        command: QueueAction,
    },
    /// Cancel a queued or running request, preserving the lease through cleanup.
    Cancel { request: String },
    /// Recover durable queued requests and verify orphaned running groups.
    Recover {
        /// Preview foreign leases without writing state, policy or logs.
        #[arg(long)]
        dry_run: bool,
        /// Explicitly release one uncertain lease after checking live evidence.
        #[arg(long, requires = "reason")]
        release: Option<String>,
        /// Auditable operator explanation for an explicit release.
        #[arg(long, requires = "release")]
        reason: Option<String>,
    },
    /// Archive the queue under `archive/` next to the store directory and start an empty queue.
    /// Refuses while any lease, worker or watchdog is alive.
    Reset,
    /// Reattach to an accepted request without submitting its command again.
    Wait { request: String },
    #[command(hide = true)]
    Notify { request: String },
    /// Remove terminal requests/events after the monitoring consumer saved them.
    Prune {
        #[arg(long)]
        exported_only: bool,
    },
    /// Export Prometheus text metrics to stdout or an atomic textfile-collector path.
    Metrics {
        #[arg(long)]
        output: Option<PathBuf>,
    },
    #[command(hide = true)]
    MetricsCollect,
    #[command(hide = true)]
    BlockingLock,
    #[command(hide = true)]
    MetricsPublish {
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Sample configured read-only host sources into Prometheus text.
    Sample {
        #[arg(long)]
        output: PathBuf,
    },
    /// Finish host setup after installing the ix-build binary.
    InstallTools {
        /// Stable rollout owner recorded on this host.
        #[arg(long)]
        owner: String,
        /// Explicitly transfer from the previously recorded rollout owner.
        #[arg(long)]
        transfer_from: Option<String>,
    },
    /// Compare installed CLI versions against the pinned tool manifest.
    CheckInstall {
        #[arg(long)]
        manifest: Option<PathBuf>,
    },
    /// Admit an arch-test command under a stable per-repository slot owner.
    WorktreeRun {
        #[arg(long)]
        repository: String,
        #[arg(long)]
        slot: u32,
        #[arg(long)]
        ticket: Option<String>,
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Show or initialize the effective host policy.
    Policy {
        #[command(subcommand)]
        command: PolicyAction,
    },
    /// Run the central build queue (SWM-1032). Bind to a private network address.
    QueueServer {
        #[arg(long, default_value = "127.0.0.1:7420")]
        listen: String,
        /// Directory for the queue record.
        #[arg(long)]
        data: PathBuf,
        /// File holding the shared token.
        #[arg(long)]
        token_file: PathBuf,
    },
    /// Claim central-queue jobs that fit this host and run them locally.
    HostAgent {
        /// Queue server address, `host:port`; default `IX_BUILD_QUEUE`.
        #[arg(long)]
        queue: Option<String>,
        /// Host name shown in placement; default the machine's host name.
        #[arg(long)]
        host: Option<String>,
    },
    /// Stop a running central-queue job and place it on another host. A session
    /// command must resume from state it keeps outside the host.
    QueueMove {
        id: u64,
        /// Queue server address, `host:port`; default `IX_BUILD_QUEUE`.
        #[arg(long)]
        queue: Option<String>,
    },
    /// Print the central queue's jobs and hosts as JSON.
    QueueStatus {
        /// Queue server address, `host:port`; default `IX_BUILD_QUEUE`.
        #[arg(long)]
        queue: Option<String>,
    },
    #[command(hide = true)]
    Worker {
        request: String,
        generation: Option<u64>,
    },
    #[command(hide = true)]
    Scheduler,
    #[command(hide = true)]
    Watchdog { request: String, generation: u64 },
    #[command(hide = true)]
    Parking,
}

#[derive(Subcommand)]
enum QueueAction {
    /// Durably hold admissions; running leases finish and queued requests retain order.
    Pause {
        /// Age in milliseconds after which monitoring alerts (default fifteen minutes).
        #[arg(long, default_value_t = 900_000, value_parser = clap::value_parser!(u64).range(1..=86_400_000))]
        alert_after_ms: u64,
    },
    /// Release a durable operator hold, including one retained after a crash.
    Resume,
}

#[derive(Subcommand)]
enum PolicyAction {
    /// Validate and atomically update one policy key, with backup and audit hash.
    Set { key: String, value: String },
    /// Print effective values and default/configured provenance as JSON.
    Show,
    /// Write visible measured defaults only if policy is absent; preserve edits.
    Init,
}

/// Trace: FR-011-AC-7. Provenance: SWM-600.
fn require_state_directory(state: &std::path::Path) -> Result<()> {
    if !state.is_dir() {
        let hint = match state.file_name().and_then(OsStr::to_str) {
            Some("running" | "queued" | "failed" | "succeeded" | "cancelled" | "timed_out") => {
                "; --state is a directory, not a lifecycle filter; drop --state and filter status JSON requests by their state field"
            }
            _ => "; drop --state to use the host's shared state directory",
        };
        return Err(error::Error::new(
            error::ErrorCode::State,
            format!(
                "state directory {} does not exist or is not a directory{hint}",
                state.display()
            ),
        ));
    }
    Ok(())
}

/// Resolve state and policy paths without creating anything.
/// Explicit flags win over environment variables, which win over the host defaults
/// `~/.ix/ix-build/state` and `~/.ix/ix-build/policy.json`.
fn resolve_paths(
    state_flag: Option<&std::path::Path>,
    config_flag: Option<&std::path::Path>,
    mut env: impl FnMut(&str) -> Option<PathBuf>,
) -> Result<(PathBuf, PathBuf)> {
    let home = env("HOME");
    let explicit = state_flag
        .map(PathBuf::from)
        .or_else(|| env("IX_BUILD_STATE"));
    let state = writable::state_path(explicit.as_deref(), home.as_deref())?;
    let config = match config_flag
        .map(PathBuf::from)
        .or_else(|| env("IX_BUILD_CONFIG"))
    {
        Some(config) => config,
        None => writable::policy_path(home.as_deref())?,
    };
    Ok((state, config))
}

/// Resolve status/wait inputs for an existing store.
fn read_only_paths(
    state: Option<&std::path::Path>,
    config: Option<&std::path::Path>,
) -> Result<(PathBuf, PathBuf)> {
    let (state, config) = resolve_paths(state, config, |name| {
        std::env::var_os(name).map(PathBuf::from)
    })?;
    require_state_directory(&state)?;
    Ok((state, config))
}

impl Action {
    fn reads_existing_state(&self) -> bool {
        matches!(
            self,
            Action::Status
                | Action::Wait { .. }
                | Action::Notify { .. }
                | Action::Metrics { .. }
                | Action::MetricsCollect
                | Action::MetricsPublish { .. }
        )
    }
}

#[implements("FR-016-AC-5")]
fn execute(cli: Cli) -> Result<i32> {
    if let Action::ProbeBatch { manifest, output } = &cli.command {
        return probe_batch::run(manifest, output);
    }
    match &cli.command {
        Action::QueueServer {
            listen,
            data,
            token_file,
        } => return central::serve(listen, data, token_file).map(|()| 0),
        Action::QueueStatus { queue } => {
            let address = queue_address(queue.as_deref())?;
            let token = central::load_token(&remote::token_file()?)?;
            let reply = central::call(&address, &token, central::Request::Status)?;
            println!("{}", serde_json::to_string_pretty(&reply.status)?);
            return Ok(0);
        }
        Action::QueueMove { id, queue } => {
            let address = queue_address(queue.as_deref())?;
            let token = central::load_token(&remote::token_file()?)?;
            central::call(&address, &token, central::Request::Move { id: *id })?;
            println!("moving job {id}");
            return Ok(0);
        }
        Action::HostAgent { queue, host } => {
            let address = queue_address(queue.as_deref())?;
            let (_, config) = resolve_paths(cli.state.as_deref(), cli.config.as_deref(), |name| {
                std::env::var_os(name).map(PathBuf::from)
            })?;
            ensure_policy(&config)?;
            return agent::run(agent::Host {
                name: host
                    .clone()
                    .or_else(sysinfo::System::host_name)
                    .unwrap_or_else(|| "localhost".to_owned()),
                address,
                token: central::load_token(&remote::token_file()?)?,
                executable: std::env::current_exe()?,
                state: cli.state.clone(),
                config,
            })
            .map(|()| 0);
        }
        _ => {}
    }
    let read_existing = cli.command.reads_existing_state();
    if let Action::Metrics {
        output: Some(output),
    } = &cli.command
        && let Err(error) = read_only_paths(cli.state.as_deref(), cli.config.as_deref())
    {
        // A dashboard must show a failing exporter, not only old data. This
        // covers the host's own state as well as an explicit one.
        let _ = exporter::write_failure(output);
        return Err(error);
    }
    if read_existing || matches!(&cli.command, Action::ErrorCodes { .. }) {
        let explicit = cli
            .state
            .clone()
            .or_else(|| std::env::var_os("IX_BUILD_STATE").map(PathBuf::from));
        if let Some(state) = explicit {
            require_state_directory(&writable::state_path(Some(&state), None)?)?;
        }
    }
    if let Action::CacheProbe { plan } = &cli.command {
        return cache_publish::run_probe(plan);
    }
    if let Action::CacheRun { plan } = &cli.command {
        return cache_publish::run(plan);
    }
    if let Action::WorktreeRun {
        repository,
        slot,
        ticket,
        command,
    } = cli.command
    {
        if !valid_worktree_repository(&repository) || slot == 0 {
            return Err(error::Error::new(
                error::ErrorCode::Request,
                "worktree-run requires a repository and a positive slot number",
            ));
        }
        let (state, config) = resolve_paths(cli.state.as_deref(), cli.config.as_deref(), |name| {
            std::env::var_os(name).map(PathBuf::from)
        })?;
        let store = runtime::open(&state, &config)?;
        let _slot_lock = lock_worktree_slot(&store.path, &repository, slot)?;
        return execute(Cli {
            state: Some(store.path),
            config: Some(store.config_path),
            command: Action::Run {
                owner: Some(format!("arch-test:{repository}:slot-{slot}")),
                ticket,
                units: 1,
                class: Some("arch-test".to_owned()),
                memory: None,
                command,
            },
        });
    }
    if let Action::InstallTools {
        owner,
        transfer_from,
    } = &cli.command
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| error::Error::new(error::ErrorCode::Configuration, "HOME is not set"))?;
        return install::install_tools(
            &home,
            &std::env::current_exe()?,
            std::env::var_os("PATH").as_deref(),
            owner,
            transfer_from.as_deref(),
        )
        .map(|()| 0);
    }
    if let Action::CheckInstall { manifest } = &cli.command {
        return install::check_install(manifest.as_deref(), cli.state.as_deref());
    }
    if let Action::Sample { output } = &cli.command {
        let config = cli.config.as_deref().ok_or_else(|| {
            error::Error::new(error::ErrorCode::Configuration, "--config is required")
        })?;
        return sample::run(config, output);
    }
    if matches!(cli.command, Action::Parking) {
        // EOF follows the watchdog's exit, including SIGKILL. No state access is needed.
        std::io::copy(&mut std::io::stdin(), &mut std::io::sink())?;
        return Ok(0);
    }
    if let Action::ScopeCommand {
        evidence,
        require_memory_cap,
        command,
    } = &cli.command
    {
        return scope_command::run(evidence, command, *require_memory_cap);
    }
    if matches!(&cli.command, Action::BlockingLock) {
        blocking_lock::inherited()?;
        return Ok(0);
    }
    if let Action::ErrorCodes { code } = &cli.command {
        let codes = match code {
            Some(code) => vec![
                ix_build::wire::Code::ALL
                    .iter()
                    .copied()
                    .find(|item| item.as_str() == code)
                    .ok_or_else(|| {
                        error::Error::new(error::ErrorCode::Request, "unknown error code")
                    })?,
            ],
            None => ix_build::wire::Code::ALL.to_vec(),
        };
        println!(
            "{}",
            serde_json::to_string(&codes.iter().map(|code| code.as_str()).collect::<Vec<_>>())?
        );
        return Ok(0);
    }
    if matches!(
        &cli.command,
        Action::Metrics { .. } | Action::MetricsCollect | Action::MetricsPublish { .. }
    ) {
        // Resolved without creating policies or stores.
        let (state, config) = resolve_paths(cli.state.as_deref(), cli.config.as_deref(), |name| {
            std::env::var_os(name).map(PathBuf::from)
        })?;
        if let Action::Metrics { output } = &cli.command {
            let text = exporter::collect(&state, &config, output.as_deref())?;
            if output.is_none() {
                print!("{text}");
            }
            return Ok(0);
        }
        if let Action::MetricsPublish { output } = &cli.command {
            print!("{}", exporter::publish(&state, &config, output.as_deref())?);
            return Ok(0);
        }
        if matches!(&cli.command, Action::MetricsCollect) {
            let started = std::time::Instant::now();
            let policy = config::Config::read(&config)?;
            let sampling_deadline =
                started + std::time::Duration::from_millis(policy.cache.observation_timeout_ms);
            let store = store::Store::open_existing(&state, &config)?;
            print!("{}", runtime::metrics_before(&store, sampling_deadline)?);
            return Ok(0);
        }
    }
    if matches!(&cli.command, Action::Reset) {
        let (state, _) = resolve_paths(cli.state.as_deref(), cli.config.as_deref(), |name| {
            std::env::var_os(name).map(PathBuf::from)
        })?;
        let report = reset::reset(&state)?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(0);
    }
    if let Action::Recover {
        dry_run,
        release,
        reason,
        ..
    } = &cli.command
        && (*dry_run || release.is_some())
    {
        // Resolved without creating policies or stores.
        let (state, config) = resolve_paths(cli.state.as_deref(), cli.config.as_deref(), |name| {
            std::env::var_os(name).map(PathBuf::from)
        })?;
        let store = store::Store::open_existing(&state, &config)?;
        let report = recovery::run(&store, release.as_deref(), reason.as_deref(), *dry_run)?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(if report.refused() { 2 } else { 0 });
    }
    let (state, config) = if read_existing {
        read_only_paths(cli.state.as_deref(), cli.config.as_deref())?
    } else {
        resolve_paths(cli.state.as_deref(), cli.config.as_deref(), |name| {
            std::env::var_os(name).map(PathBuf::from)
        })?
    };
    if let Action::Policy { command } = &cli.command {
        match command {
            PolicyAction::Show => {
                ensure_policy(&config)?;
                eprintln!("state: {}\npolicy: {}", state.display(), config.display());
                println!("{}", serde_json::to_string_pretty(&policy::show(&config)?)?);
                return Ok(0);
            }
            PolicyAction::Init => {
                writable::private_directory(&state)?;
                let store = store::Store {
                    path: state,
                    config_path: config.clone(),
                };
                policy::init(&store, || ensure_policy(&config))?;
                return Ok(0);
            }
            PolicyAction::Set { key, value } => {
                let store = store::Store::open(&state, &config)?;
                policy::set(&store, key, value)?;
                return Ok(0);
            }
        }
    }
    let store = if read_existing {
        store::Store::inspect(&state, &config)?
    } else {
        ensure_policy(&config)?;
        runtime::open(&state, &config)?
    };
    match cli.command {
        Action::ErrorCodes { .. } => Ok(0),
        Action::QueueServer { .. }
        | Action::QueueStatus { .. }
        | Action::QueueMove { .. }
        | Action::HostAgent { .. } => {
            unreachable!("central queue commands handled before opening the store")
        }
        Action::Reset => unreachable!("reset handled before opening the store"),
        Action::Parking | Action::BlockingLock => Ok(0),
        Action::ScopeCommand { .. }
        | Action::CacheRun { .. }
        | Action::CacheProbe { .. }
        | Action::ProbeBatch { .. } => Ok(0),
        Action::Run {
            owner,
            ticket,
            units,
            class,
            memory,
            command,
        } => {
            crate::cargo_home::check_command(&command)?;
            if let Some(mut nested) = runtime::nested_command(&store, &command)? {
                return Err(nested.exec().into());
            }
            let owner = owner.unwrap_or_else(default_owner);
            let ticket = ticket.unwrap_or_else(default_ticket);
            let class_name = class.as_deref().unwrap_or("periodic");
            if let Some(address) = remote::address() {
                let spec = remote::spec(
                    &config::Config::read(&store.config_path)?,
                    &owner,
                    &ticket,
                    units,
                    class_name,
                    memory,
                    &command,
                    &std::env::current_dir()?,
                    std::env::vars(),
                )?;
                return remote::run(&address, spec);
            }
            let priority = runtime::priority_for_class(&store, class_name)?;
            let id = runtime::enqueue_with_memory(
                &store,
                &owner,
                &ticket,
                units,
                priority,
                Some(class_name),
                &command,
                memory,
            )?;
            eprintln!("request={} output={}", id.0, store.path.display());
            let workers = runtime::spawn_worker(&store, &id)?.into_iter().collect();
            wait_and_report(&store, &id, workers)
        }
        Action::Submit {
            owner,
            ticket,
            units,
            class,
            memory,
            notify_command,
            command,
        } => {
            crate::cargo_home::check_command(&command)?;
            if let Some(mut nested) = runtime::nested_command(&store, &command)? {
                return Err(nested.exec().into());
            }
            runtime::check_submit_namespace(&store)?;
            let owner = owner.unwrap_or_else(default_owner);
            let ticket = ticket.unwrap_or_else(default_ticket);
            let class_name = class.as_deref().unwrap_or("periodic");
            let priority = runtime::priority_for_class(&store, class_name)?;
            let (_, config) = store.snapshot()?;
            let notify_command = notify_command
                .or_else(|| std::env::var("IX_BUILD_NOTIFY_COMMAND").ok())
                .or(config.completion_notification_command);
            if notify_command.as_ref().is_some_and(|command| {
                command.trim().is_empty() || command.len() > 32_768 || command.contains('\0')
            }) {
                return Err(error::Error::new(
                    error::ErrorCode::Request,
                    "completion notification command must be nonempty and at most 32768 bytes",
                ));
            }
            let id = runtime::enqueue_with_memory_and_notification(
                &store,
                &owner,
                &ticket,
                units,
                priority,
                Some(class_name),
                &command,
                memory,
                notify_command.as_deref(),
                true,
            )?;
            runtime::start_submitted_worker(&store, &id)?;
            println!("request={}", id.0);
            if let Err(error) = scheduler::ensure(&store) {
                eprintln!(
                    "ix-build: scheduler start deferred request={}: {error}",
                    id.0
                );
            }
            if notify_command.is_some()
                && let Err(error) = spawn_notification_waiter(&store, &id)
            {
                eprintln!(
                    "ix-build: completion notification waiter not started request={}: {error}",
                    id.0
                );
            }
            Ok(0)
        }
        Action::Status => {
            write_stdout(format_args!(
                "{}\n",
                serde_json::to_string(&runtime::status(&store)?)?
            ))?;
            Ok(0)
        }
        Action::Queue { command } => {
            match command {
                QueueAction::Pause { alert_after_ms } => {
                    println!(
                        "{}",
                        serde_json::to_string(&queue::pause(&store, alert_after_ms)?)?
                    );
                }
                QueueAction::Resume => {
                    queue::resume(&store)?;
                    scheduler::ensure(&store)?;
                }
            }
            Ok(0)
        }
        Action::Cancel { request } => {
            let id = RequestId(request);
            runtime::cancel(&store, &id)?;
            runtime::wait(&store, &id, Vec::new())?;
            let (state, _) = store.snapshot()?;
            if state.find(&id)?.phase == model::Phase::Cancelled {
                write_stdout(format_args!("cancelled: group gone request={}\n", id.0))?;
            } else {
                write_stdout(format_args!(
                    "request={} state={:?}\n",
                    id.0,
                    state.find(&id)?.phase
                ))?;
            }
            Ok(0)
        }
        Action::Recover { .. } => {
            for id in runtime::recover(&store)? {
                runtime::spawn_worker(&store, &id)?;
            }
            scheduler::ensure(&store)?;
            println!("{}", serde_json::to_string(&runtime::status(&store)?)?);
            Ok(0)
        }
        Action::Wait { request } => wait_and_report(&store, &RequestId(request), Vec::new()),
        Action::Notify { request } => {
            let id = RequestId(request);
            let _ = runtime::wait(&store, &id, Vec::new());
            let _ = runtime::dispatch_completion_notification(&store, &id);
            Ok(0)
        }
        Action::Prune { exported_only } => {
            println!("{}", runtime::prune_exported(&store, exported_only)?);
            Ok(0)
        }
        Action::MetricsPublish { .. } | Action::MetricsCollect | Action::Metrics { .. } => {
            unreachable!("metrics handled before scheduler setup")
        }
        Action::Sample { .. } => unreachable!("sample handled before opening scheduler state"),
        Action::InstallTools { .. } | Action::CheckInstall { .. } => {
            unreachable!("installation commands handled before opening scheduler state")
        }
        Action::WorktreeRun { .. } => unreachable!("worktree command normalized at entry"),
        Action::Policy { .. } => {
            unreachable!("policy commands handled before opening scheduler state")
        }
        Action::Worker {
            request,
            generation,
        } => {
            runtime::worker(&store, &RequestId(request), generation)?;
            Ok(0)
        }
        Action::Scheduler => {
            scheduler::run(&store)?;
            Ok(0)
        }
        Action::Watchdog {
            request,
            generation,
        } => {
            watchdog::run(&store, &RequestId(request), generation)?;
            Ok(0)
        }
    }
}

fn queue_address(flag: Option<&str>) -> Result<String> {
    flag.map(str::to_owned)
        .or_else(remote::address)
        .ok_or_else(|| {
            error::Error::new(
                error::ErrorCode::Configuration,
                "queue address missing: pass --queue or set IX_BUILD_QUEUE",
            )
        })
}

/// A downstream reader ending its input is a successful end of a status stream.
/// Provenance: SWM-561. Implements: FR-005-AC-4.
fn write_stdout(arguments: std::fmt::Arguments<'_>) -> Result<()> {
    use std::io::Write;
    match std::io::stdout().lock().write_fmt(arguments) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn wait_and_report(
    store: &store::Store,
    id: &RequestId,
    workers: Vec<std::process::Child>,
) -> Result<i32> {
    let (exit_code, _) = runtime::wait_with_output(store, id, workers)?;
    let (state, config) = store.snapshot()?;
    let request = state.find(id)?;
    match sizing::result_line(&state, request, &config, runtime::clock_ms()?) {
        Ok(line) => eprintln!("{line}"),
        Err(error) => eprintln!("result unavailable request={}: {error}", id.0),
    }
    let failure = diagnostics::Failure {
        request_id: id.0.clone(),
        class: request.class.clone(),
        diagnostic: request.trace.diagnostic.clone(),
    };
    if failure.diagnostic.code.is_some() {
        let _ = failure.emit(&store.path);
    }
    Ok(exit_code)
}

fn spawn_notification_waiter(store: &store::Store, id: &RequestId) -> Result<std::process::Child> {
    Ok(Command::new(store.service_binary()?)
        .arg("--state")
        .arg(&store.path)
        .arg("--config")
        .arg(&store.config_path)
        .arg("notify")
        .arg(&id.0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()?)
}

fn valid_worktree_repository(repository: &str) -> bool {
    !repository.is_empty()
        && repository != "."
        && repository != ".."
        && repository
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn lock_worktree_slot(state: &std::path::Path, repository: &str, slot: u32) -> Result<Flock<File>> {
    let lock_dir = state.join("arch-test/slots");
    std::fs::create_dir_all(&lock_dir)?;
    std::fs::set_permissions(&lock_dir, std::fs::Permissions::from_mode(0o700))?;
    let lock_path = lock_dir.join(format!("{repository}-slot-{slot}.lock"));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)?;
    Flock::lock(file, FlockArg::LockExclusive)
        .map_err(|(_, error)| error::Error::new(error::ErrorCode::Io, error.to_string()))
}

fn ensure_policy(path: &std::path::Path) -> Result<()> {
    let current_exe = std::env::current_exe()?;
    ensure_policy_with_discovery(path, std::env::var_os("PATH").as_deref(), &current_exe)
}

fn ensure_policy_with_discovery(
    path: &std::path::Path,
    search_path: Option<&OsStr>,
    current_exe: &std::path::Path,
) -> Result<()> {
    if path.exists() {
        crate::config::Config::read(path)?;
        return Ok(());
    }
    let mut policy = crate::config::Config::measured_default()?;
    policy.target_root = policy.target_root.map(std::path::absolute).transpose()?;
    policy.real_cargo =
        search_path.and_then(|search_path| discover_real_cargo(search_path, current_exe));
    let parent = path.parent().ok_or_else(|| {
        crate::error::Error::new(
            crate::error::ErrorCode::Configuration,
            "policy path has no parent",
        )
    })?;
    let parent = if parent.as_os_str().is_empty() {
        std::path::Path::new(".")
    } else {
        parent
    };
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
    {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let bytes = serde_json::to_vec_pretty(&policy)?;
    if writable::publish_file(path, &bytes, false)? {
        eprintln!("Wrote default policy to {}", path.display());
    } else {
        config::Config::read(path)?;
    }
    Ok(())
}

fn discover_real_cargo(search_path: &OsStr, current_exe: &std::path::Path) -> Option<PathBuf> {
    let current_exe = current_exe.canonicalize().ok()?;
    std::env::split_paths(search_path).find_map(|directory| {
        let candidate = directory.join("cargo");
        let resolved = candidate.canonicalize().ok()?;
        if resolved == current_exe || resolved.file_name() == Some(OsStr::new("ix-build")) {
            return None;
        }
        let metadata = std::fs::metadata(&resolved).ok()?;
        if !metadata.is_file() {
            return None;
        }
        use std::os::unix::fs::PermissionsExt;
        (metadata.permissions().mode() & 0o111 != 0).then_some(candidate)
    })
}

fn read_shim_config(path: &std::path::Path) -> Result<config::Config> {
    let current_exe = std::env::current_exe()?;
    read_shim_config_with_discovery(path, std::env::var_os("PATH").as_deref(), &current_exe)
}

fn read_shim_config_with_discovery(
    path: &std::path::Path,
    search_path: Option<&OsStr>,
    current_exe: &std::path::Path,
) -> Result<config::Config> {
    ensure_policy_with_discovery(path, search_path, current_exe)?;
    config::Config::read(path)
}

fn default_owner() -> String {
    if let Some(owner) = std::env::var_os("IX_BUILD_OWNER") {
        return owner.to_string_lossy().into_owned();
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "unknown".to_owned());
    let host = sysinfo::System::host_name().unwrap_or_else(|| "localhost".to_owned());
    let cwd = std::env::current_dir().ok();
    derive_owner(&user, &host, cwd.as_deref())
}

fn derive_owner(user: &str, host: &str, cwd: Option<&std::path::Path>) -> String {
    let directory = cwd
        .and_then(std::path::Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "workspace".to_owned());
    format!("{user}@{host}:{directory}")
}

fn cargo_shim_owner(
    mut read_env: impl FnMut(&str) -> Option<String>,
    fallback: impl FnOnce() -> String,
) -> String {
    read_env("IX_BUILD_OWNER").unwrap_or_else(fallback)
}

fn default_ticket() -> String {
    if let Some(ticket) = std::env::var_os("IX_BUILD_TICKET") {
        return ticket.to_string_lossy().into_owned();
    }
    let branch = Command::new("git")
        .args(["branch", "--show-current"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned());
    branch
        .as_deref()
        .and_then(ticket_from_branch)
        .unwrap_or_else(|| "-".to_owned())
}

fn ticket_from_branch(branch: &str) -> Option<String> {
    let bytes = branch.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        if !bytes[start].is_ascii_alphabetic() {
            start += 1;
            continue;
        }
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
            end += 1;
        }
        if end < bytes.len() && bytes[end] == b'-' {
            let digits = end + 1;
            let mut stop = digits;
            while stop < bytes.len() && bytes[stop].is_ascii_digit() {
                stop += 1;
            }
            if stop > digits {
                return Some(branch[start..stop].to_ascii_uppercase());
            }
        }
        start = end.max(start + 1);
    }
    None
}

fn is_cargo_invocation(arguments: &[OsString]) -> bool {
    arguments
        .first()
        .and_then(|argument| PathBuf::from(argument).file_name().map(OsStr::to_owned))
        .is_some_and(|name| name == "cargo")
}

struct CargoShimInvocation<'a> {
    arguments: &'a [OsString],
    real_cargo: &'a std::path::Path,
    config_path: &'a std::path::Path,
    state_path: &'a std::path::Path,
    class: &'a str,
    owner: &'a str,
    ticket: &'a str,
    in_lease: bool,
}

fn cargo_shim_command(invocation: CargoShimInvocation<'_>) -> Result<Command> {
    let CargoShimInvocation {
        arguments,
        real_cargo,
        config_path,
        state_path,
        class,
        owner,
        ticket,
        in_lease,
    } = invocation;
    let real_cargo_path = real_cargo;
    let real_cargo_resolved = real_cargo_path.canonicalize()?;
    let executable = std::env::current_exe()?.canonicalize()?;
    if real_cargo_resolved == executable {
        return Err(error::Error::new(
            error::ErrorCode::Configuration,
            "real_cargo resolves to ix-build",
        ));
    }
    if in_lease {
        let mut command = Command::new(real_cargo_path);
        command.arg0("cargo");
        command.args(arguments.iter().skip(1));
        return Ok(command);
    }
    let mut command = Command::new(executable);
    command
        .arg("--state")
        .arg(state_path)
        .arg("--config")
        .arg(config_path)
        .arg("run")
        .arg("--owner")
        .arg(owner)
        .arg("--ticket")
        .arg(ticket)
        .arg("--class")
        .arg(class)
        .arg("--")
        .arg(real_cargo_path)
        .args(arguments.iter().skip(1));
    Ok(command)
}

fn cargo_shim(arguments: &[OsString]) -> Result<i32> {
    if cargo_read_only(arguments) {
        let real_cargo = nested_real_cargo()?;
        let mut command = Command::new(real_cargo);
        command.arg0("cargo").args(arguments.iter().skip(1));
        return Err(command.exec().into());
    }
    crate::cargo_home::check_command(&["cargo".to_owned()])?;
    if std::env::var_os("IX_BUILD_REQUEST_ID").is_some()
        && std::env::var_os("IX_BUILD_LEASE_STATE").is_some()
    {
        let real_cargo = nested_real_cargo()?;
        let (state, config) =
            resolve_paths(None, None, |name| std::env::var_os(name).map(PathBuf::from))?;
        let store = runtime::open(&state, &config)?;
        let command: Vec<_> = std::iter::once(real_cargo.to_string_lossy().into_owned())
            .chain(
                arguments
                    .iter()
                    .skip(1)
                    .map(|arg| arg.to_string_lossy().into_owned()),
            )
            .collect();
        if let Some(mut nested) = runtime::nested_command(&store, &command)? {
            nested.arg0("cargo");
            return Err(nested.exec().into());
        }
    }
    if inside_admitted_run(|name| std::env::var(name).ok()) {
        // No state resolution, creation, probing or policy initialization here.
        // The outer runner already owns admission and target configuration.
        let real_cargo = nested_real_cargo()?;
        let mut command = cargo_shim_command(CargoShimInvocation {
            arguments,
            real_cargo: &real_cargo,
            config_path: std::path::Path::new(""),
            state_path: std::path::Path::new(""),
            class: "",
            owner: "",
            ticket: "",
            in_lease: true,
        })?;
        return Err(command.exec().into());
    }
    let (state_path, config_path) =
        resolve_paths(None, None, |name| std::env::var_os(name).map(PathBuf::from))?;
    let config = read_shim_config(&config_path)?;
    let real_cargo = config.real_cargo.as_deref().ok_or_else(|| {
        error::Error::new(
            error::ErrorCode::Configuration,
            "real_cargo is not configured",
        )
    })?;
    let class = cargo_shim_class(|name| std::env::var(name).ok());
    let owner = cargo_shim_owner(|name| std::env::var(name).ok(), default_owner);
    let ticket = std::env::var_os("IX_BUILD_TICKET")
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| DEFAULT_CARGO_TICKET.into());
    let mut command = cargo_shim_command(CargoShimInvocation {
        arguments,
        real_cargo,
        config_path: &config_path,
        state_path: &state_path,
        class: &class,
        owner: &owner,
        ticket: &ticket,
        in_lease: false,
    })?;
    let error = command.exec();
    Err(error.into())
}

/// Cargo queries preserve the caller's streams without opening an admission store.
fn cargo_read_only(arguments: &[OsString]) -> bool {
    let mut arguments = arguments.iter().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--color" | "--config" | "-C" | "-Z") => {
                arguments.next();
            }
            Some(
                "--verbose" | "-v" | "-vv" | "--quiet" | "-q" | "--locked" | "--offline"
                | "--frozen",
            ) => {}
            Some(value)
                if value.starts_with('+')
                    || value.starts_with("--color=")
                    || value.starts_with("--config=") => {}
            Some(
                "metadata" | "--version" | "-V" | "locate-project" | "pkgid" | "tree" | "help"
                | "--help" | "-h",
            ) => return true,
            _ => return false,
        }
    }
    false
}

fn inside_admitted_run(mut env: impl FnMut(&str) -> Option<String>) -> bool {
    env("IX_BUILD_LEASE").as_deref() == Some("1")
}

fn nested_real_cargo() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("IX_BUILD_REAL_CARGO") {
        return Ok(PathBuf::from(path));
    }
    std::env::var_os("PATH")
        .as_deref()
        .and_then(|path| discover_real_cargo(path, &std::env::current_exe().ok()?))
        .ok_or_else(|| error::Error::new(error::ErrorCode::Configuration, "real cargo not found"))
}

fn cargo_shim_class(mut read_env: impl FnMut(&str) -> Option<String>) -> String {
    read_env("IX_BUILD_CLASS").unwrap_or_else(|| DEFAULT_CARGO_CLASS.to_owned())
}

fn main() {
    let arguments: Vec<_> = std::env::args_os().collect();
    if nested_scope::invoked_as_shim(&arguments) {
        let code = match nested_scope::run(&arguments) {
            Ok(code) => code,
            Err(error) => {
                eprintln!("ix-build: nested scope: {error}");
                2
            }
        };
        std::process::exit(code);
    }
    if is_cargo_invocation(&arguments) {
        let code = match cargo_shim(&arguments) {
            Ok(code) => code,
            Err(error) => {
                if inside_admitted_run(|name| std::env::var(name).ok()) {
                    // The admitted outer request owns the ledger. Even failure
                    // to locate/exec Cargo must not touch a nested store.
                    let failure =
                        diagnostics::unscoped(&error, format!("nested-{}", std::process::id()));
                    if let Some(message) = failure.diagnostic.message {
                        eprintln!("{message}");
                    }
                } else {
                    emit_error(&error, None);
                }
                2
            }
        };
        std::process::exit(code);
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) if error.use_stderr() => {
            let failure = error::Error::new(
                error::ErrorCode::Request,
                format!("invalid command line: {:?}", error.kind()),
            );
            // No accepted command exists yet: diagnostics must not initialize
            // host state, including malformed read-only invocations.
            if let Some(message) = diagnostics::unscoped(&failure, "invalid-command-line".into())
                .diagnostic
                .message
            {
                eprintln!("{message}");
            }
            std::process::exit(2);
        }
        Err(error) => {
            let _ = error.print();
            std::process::exit(0);
        }
    };
    let state = cli.state.clone();
    let read_only = cli.command.reads_existing_state()
        || matches!(
            &cli.command,
            Action::ErrorCodes { .. } | Action::Recover { dry_run: true, .. }
        );
    let code = match execute(cli) {
        Ok(code) => code,
        Err(error) => {
            if read_only {
                if let Some(message) = diagnostics::unscoped(&error, "dry-run".into())
                    .diagnostic
                    .message
                {
                    eprintln!("{message}");
                }
            } else {
                emit_error(&error, state.as_deref());
            }
            2
        }
    };
    std::process::exit(code);
}

fn emit_error(error: &error::Error, explicit_state: Option<&std::path::Path>) {
    let id = format!(
        "unadmitted-{}-{}",
        std::process::id(),
        runtime::now_ms().unwrap_or(0)
    );
    let failure = diagnostics::unscoped(error, id);
    let path = explicit_state.map(PathBuf::from).or_else(|| {
        resolve_paths(None, None, |name| std::env::var_os(name).map(PathBuf::from))
            .ok()
            .map(|paths| paths.0)
    });
    if let Some(path) = path {
        let _ = failure.emit(&path);
    } else if let Some(message) = failure.diagnostic.message {
        eprintln!("{message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Provenance: SWM-374. Trace: FR-011-AC-7
    #[test]
    fn nested_markers_require_the_lease_marker() {
        assert!(inside_admitted_run(
            |key| (key == "IX_BUILD_LEASE").then(|| "1".into())
        ));
        assert!(!inside_admitted_run(|_| None));
        assert!(!inside_admitted_run(
            |key| (key == "IX_BUILD_LEASE").then(|| "0".into())
        ));
        assert!(!inside_admitted_run(|key| match key {
            "CARGO_TARGET_DIR" => Some("/work/target".into()),
            "CARGO_BUILD_JOBS" | "RUST_TEST_THREADS" => Some("4".into()),
            _ => None,
        }));
    }

    #[test]
    fn run_accepts_named_class_without_owner_or_ticket_flags() {
        let parsed = Cli::try_parse_from([
            "ix-build", "run", "--class", "must-fix", "--", "cargo", "test",
        ]);
        assert!(
            matches!(parsed, Ok(Cli { command: Action::Run { owner: None, ticket: None, class: Some(class), .. }, .. }) if class == "must-fix")
        );
    }

    #[test]
    fn class_defaults_are_distinct_for_direct_run_and_cargo_shim() {
        assert_eq!(cargo_shim_class(|_| None), "point");
        assert_eq!(cargo_shim_class(|_| Some("block".to_owned())), "block");
        let direct_run = Cli::try_parse_from(["ix-build", "run", "--", "true"]);
        assert!(matches!(
            direct_run,
            Ok(Cli {
                command: Action::Run { class: None, .. },
                ..
            })
        ));
    }

    /// Trace: FR-016-AC-1, FR-016-AC-5.
    #[test]
    fn probe_batch_cli_requires_manifest_and_new_output_path() {
        assert!(matches!(
            Cli::try_parse_from([
                "ix-build",
                "probe-batch",
                "--manifest",
                "probes.json",
                "--output",
                "results",
            ]),
            Ok(Cli {
                command: Action::ProbeBatch { manifest, output },
                ..
            }) if manifest.as_path() == std::path::Path::new("probes.json")
                && output.as_path() == std::path::Path::new("results")
        ));
        assert!(
            Cli::try_parse_from(["ix-build", "probe-batch", "--manifest", "probes.json"]).is_err()
        );
        assert!(Cli::try_parse_from(["ix-build", "probe-batch", "--output", "results"]).is_err());
    }

    #[test]
    fn per_slot_worktree_runner_is_a_distinct_arch_test_command() {
        let parsed = Cli::try_parse_from([
            "ix-build",
            "worktree-run",
            "--repository",
            "quire",
            "--slot",
            "3",
            "--ticket",
            "QSL-3541",
            "--",
            "cargo",
            "test",
        ]);
        assert!(matches!(
            parsed,
            Ok(Cli {
                command: Action::WorktreeRun {
                    repository,
                    slot: 3,
                    ticket: Some(ticket),
                    command,
                },
                ..
            }) if repository == "quire"
                && ticket == "QSL-3541"
                && command == ["cargo", "test"]
        ));
    }

    #[test]
    fn install_and_version_check_commands_accept_the_documented_inputs() {
        assert!(matches!(
            Cli::try_parse_from(["ix-build", "install-tools", "--owner", "rollout"]),
            Ok(Cli {
                command: Action::InstallTools { .. },
                ..
            })
        ));
        assert!(matches!(
            Cli::try_parse_from(["ix-build", "check-install", "--manifest", "pins.json"]),
            Ok(Cli { command: Action::CheckInstall { manifest: Some(path) }, .. }) if path == std::path::Path::new("pins.json")
        ));
    }

    #[test]
    fn worktree_slot_repository_label_rejects_paths() {
        assert!(valid_worktree_repository("quire-cli"));
        assert!(!valid_worktree_repository("../quire-cli"));
        assert!(!valid_worktree_repository(""));
    }

    #[test]
    fn same_arch_test_slot_cannot_be_acquired_twice() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path().join("state");
        let _first = lock_worktree_slot(&state, "quire-cli", 2)?;
        let lock_path = state.join("arch-test/slots/quire-cli-slot-2.lock");
        let second_file = OpenOptions::new().read(true).write(true).open(lock_path)?;
        let second = Flock::lock(second_file, FlockArg::LockExclusiveNonblock);
        assert!(second.is_err());
        Ok(())
    }

    #[test]
    fn ticket_is_derived_from_a_ticket_branch_prefix() {
        assert_eq!(
            ticket_from_branch("tooling/qsl-3541-w1-2").as_deref(),
            Some("QSL-3541")
        );
        assert_eq!(ticket_from_branch("feature/no-ticket"), None);
    }

    #[test]
    fn cargo_shim_owner_uses_the_same_per_worktree_default_as_run() {
        let expected = derive_owner(
            "qa",
            "builder",
            Some(std::path::Path::new("/repo/worktrees/topic-a")),
        );
        assert_eq!(expected, "qa@builder:topic-a");
        assert_eq!(
            cargo_shim_owner(|_| None, || expected.clone()),
            "qa@builder:topic-a"
        );
        assert_eq!(
            cargo_shim_owner(
                |_| Some("override-owner".to_owned()),
                || "unused".to_owned()
            ),
            "override-owner"
        );
    }

    #[test]
    fn fresh_shim_policy_discovers_cargo_after_skipping_the_shim_binary() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = tempfile::tempdir()?;
        let shim_dir = root.path().join("shim");
        let cargo_dir = root.path().join("real");
        std::fs::create_dir(&shim_dir)?;
        std::fs::create_dir(&cargo_dir)?;
        let current_exe = std::env::current_exe()?;
        symlink(&current_exe, shim_dir.join("cargo"))?;
        let real_cargo = cargo_dir.join("cargo");
        let cargo_target = cargo_dir.join("cargo.real");
        std::fs::write(&cargo_target, "#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(&cargo_target, std::fs::Permissions::from_mode(0o755))?;
        symlink(&cargo_target, &real_cargo)?;
        let search_path = std::env::join_paths([&shim_dir, &cargo_dir]).map_err(|error| {
            error::Error::new(error::ErrorCode::Configuration, error.to_string())
        })?;
        let config_path = root.path().join("config/ix-build/policy.json");

        let config =
            read_shim_config_with_discovery(&config_path, Some(&search_path), &current_exe)?;

        assert_eq!(config.real_cargo, Some(real_cargo));
        assert!(config_path.exists());
        Ok(())
    }

    #[test]
    fn cargo_shim_executes_real_cargo_directly_inside_a_lease() -> Result<()> {
        let arguments = ["cargo", "test", "-p", "ix-build"]
            .into_iter()
            .map(OsString::from)
            .collect::<Vec<_>>();
        assert!(is_cargo_invocation(&arguments));
        let root = tempfile::tempdir()?;
        let real_cargo = root.path().join("cargo");
        std::os::unix::fs::symlink("/bin/echo", &real_cargo)?;
        let owner = derive_owner("qa", "builder", Some(std::path::Path::new("/repo/topic-a")));
        let command = cargo_shim_command(CargoShimInvocation {
            arguments: &arguments,
            real_cargo: &real_cargo,
            config_path: std::path::Path::new("/policy.json"),
            state_path: std::path::Path::new("/state"),
            class: DEFAULT_CARGO_CLASS,
            owner: &owner,
            ticket: DEFAULT_CARGO_TICKET,
            in_lease: true,
        })?;
        assert_eq!(command.get_program(), real_cargo.as_os_str());
        let actual: Vec<_> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert_eq!(actual, ["test", "-p", "ix-build"]);
        Ok(())
    }

    /// Trace: FR-011-AC-7
    #[test]
    fn absent_run_class_defaults_to_periodic() {
        let parsed = Cli::try_parse_from(["ix-build", "run", "--", "true"]);
        assert!(matches!(
            parsed,
            Ok(Cli {
                command: Action::Run {
                    class: None,
                    owner: None,
                    ticket: None,
                    ..
                },
                ..
            })
        ));
    }

    /// Provenance: SWM-406. Trace: FR-005-AC-1
    #[test]
    fn run_accepts_a_bounded_explicit_memory_request() {
        assert!(
            Cli::try_parse_from([
                "ix-build", "run", "--memory", "16GiB", "--", "cargo", "test"
            ])
            .is_ok()
        );
        for (text, bytes) in [
            ("16GiB", 17_179_869_184),
            ("16GB", 16_000_000_000),
            ("64MiB", 67_108_864),
            ("1", 1),
        ] {
            assert_eq!(parse_memory(text), Ok(bytes));
        }
        for text in ["0", "-1GiB", "1.5GiB", "18446744073709551615GiB", "12watts"] {
            assert!(parse_memory(text).is_err(), "{text}");
        }
    }

    #[test]
    fn cargo_shim_queues_the_real_binary_with_documented_defaults() -> Result<()> {
        let arguments = ["cargo", "check"]
            .into_iter()
            .map(OsString::from)
            .collect::<Vec<_>>();
        let real_cargo = std::path::Path::new("/bin/echo").canonicalize()?;
        let owner = derive_owner("qa", "builder", Some(std::path::Path::new("/repo/topic-a")));
        let command = cargo_shim_command(CargoShimInvocation {
            arguments: &arguments,
            real_cargo: &real_cargo,
            config_path: std::path::Path::new("/policy/policy.json"),
            state_path: std::path::Path::new("/state"),
            class: DEFAULT_CARGO_CLASS,
            owner: &owner,
            ticket: DEFAULT_CARGO_TICKET,
            in_lease: false,
        })?;
        assert!(
            command
                .get_envs()
                .all(|(key, _)| key != OsStr::new("CARGO_TARGET_DIR"))
        );
        let actual: Vec<_> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            actual,
            [
                "--state",
                "/state",
                "--config",
                "/policy/policy.json",
                "run",
                "--owner",
                "qa@builder:topic-a",
                "--ticket",
                "MANUAL",
                "--class",
                "point",
                "--",
                real_cargo.to_string_lossy().as_ref(),
                "check"
            ]
        );
        Ok(())
    }
}

#[cfg(test)]
mod path_resolution_tests {
    use super::*;

    fn env(
        home: &std::path::Path,
        extra: &[(&str, PathBuf)],
    ) -> impl FnMut(&str) -> Option<PathBuf> {
        let mut vars = vec![("HOME".to_owned(), home.to_owned())];
        vars.extend(
            extra
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone())),
        );
        move |name| {
            vars.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    /// Trace: FR-011-AC-7
    #[test]
    fn defaults_are_the_one_host_store_and_policy_under_home_and_nothing_is_created() -> Result<()>
    {
        let home = std::path::PathBuf::from("/home/fixture");
        let (state, config) = resolve_paths(None, None, env(&home, &[]))?;
        assert_eq!(state, home.join(".ix/ix-build/state"));
        assert_eq!(config, home.join(".ix/ix-build/policy.json"));
        assert!(!state.exists());
        Ok(())
    }

    /// Trace: FR-011-AC-7
    #[test]
    fn a_home_under_the_system_temporary_directory_refuses_the_default_store() -> Result<()> {
        for home in [
            std::env::temp_dir().join("lane-home"),
            PathBuf::from("/tmp/lane-home"),
        ] {
            let error = resolve_paths(None, None, env(&home, &[]))
                .err()
                .ok_or_else(|| {
                    error::Error::new(error::ErrorCode::State, "temporary default store accepted")
                })?;
            assert!(
                error.message.contains("system temporary directory"),
                "{}",
                error.message
            );
        }
        Ok(())
    }

    /// Trace: FR-011-AC-7
    #[test]
    fn explicit_paths_win_but_a_temporary_store_is_refused() -> Result<()> {
        let home = std::path::PathBuf::from("/home/fixture");
        let elsewhere = std::path::PathBuf::from("/home/fixture/other");
        let (state, config) = resolve_paths(
            Some(&elsewhere),
            Some(std::path::Path::new("/home/fixture/p.json")),
            env(&home, &[("IX_BUILD_STATE", "/home/fixture/ignored".into())]),
        )?;
        assert_eq!(state, elsewhere);
        assert_eq!(config, std::path::PathBuf::from("/home/fixture/p.json"));
        let temporary = std::env::temp_dir().join("ix-build-store");
        let error = resolve_paths(Some(&temporary), None, env(&home, &[]))
            .err()
            .ok_or_else(|| {
                error::Error::new(error::ErrorCode::State, "temporary store accepted")
            })?;
        assert!(error.message.contains("temporary"), "{}", error.message);
        let error = resolve_paths(
            None,
            None,
            env(&home, &[("IX_BUILD_STATE", "/tmp/state".into())]),
        )
        .err()
        .ok_or_else(|| error::Error::new(error::ErrorCode::State, "temporary store accepted"))?;
        assert!(error.message.contains("temporary"), "{}", error.message);
        Ok(())
    }
}
