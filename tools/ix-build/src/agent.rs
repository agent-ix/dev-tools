// SPDX-License-Identifier: MIT
//! Host agent: claims central-queue jobs that fit this host and runs each as a
//! local `ix-build run`, so the host's own admission and sizing still apply (SWM-1032).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use crate::central::{Claimed, Request, call};
use crate::config::Config;
use crate::error::Result;

const POLL: Duration = Duration::from_secs(2);
/// A job this young still grows into its estimate, so the estimate stays reserved.
const GROWTH: Duration = Duration::from_secs(60);

struct Running {
    units: u32,
    estimate: u64,
    started: Instant,
}

#[derive(Default)]
struct Shared {
    running: Mutex<BTreeMap<u64, Running>>,
    cancel: Mutex<BTreeSet<u64>>,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn ids(&self) -> Vec<u64> {
        locked(&self.running).keys().copied().collect()
    }

    /// Units and memory this host can still offer.
    fn free(&self, config: &Config) -> (u32, u64) {
        let running = locked(&self.running);
        let used_units: u32 = running.values().map(|job| job.units).sum();
        let growing: u64 = running
            .values()
            .filter(|job| job.started.elapsed() < GROWTH)
            .map(|job| job.estimate)
            .sum();
        let mut system = sysinfo::System::new();
        system.refresh_memory();
        let memory = system
            .available_memory()
            .saturating_sub(config.memory_reserve_bytes)
            .saturating_sub(growing);
        (config.maximum_units.saturating_sub(used_units), memory)
    }
}

/// Where this agent runs jobs: the same binary, with the host's own store and policy.
pub(crate) struct Host {
    pub(crate) name: String,
    pub(crate) address: String,
    pub(crate) token: String,
    pub(crate) executable: PathBuf,
    pub(crate) state: Option<PathBuf>,
    pub(crate) config: PathBuf,
}

/// Serve the queue until killed.
pub(crate) fn run(host: Host) -> Result<()> {
    let host = Arc::new(host);
    let shared = Arc::new(Shared::default());
    eprintln!("ix-build: host-agent {} -> {}", host.name, host.address);
    let mut config = Config::read(&host.config)?;
    loop {
        // A policy that cannot be read for a moment must not end the agent
        // and orphan its running jobs.
        match Config::read(&host.config) {
            Ok(read) => config = read,
            Err(error) => {
                eprintln!("ix-build: host-agent: policy unreadable, keeping last: {error}")
            }
        }
        match call(
            &host.address,
            &host.token,
            Request::Beat {
                host: host.name.clone(),
                ids: shared.ids(),
            },
        ) {
            Ok(reply) => locked(&shared.cancel).extend(reply.cancel),
            Err(error) => eprintln!("ix-build: host-agent: queue unreachable: {error}"),
        }
        let (free_units, free_memory) = shared.free(&config);
        if free_units > 0 {
            match call(
                &host.address,
                &host.token,
                Request::Claim {
                    host: host.name.clone(),
                    free_memory,
                    free_units,
                },
            ) {
                Ok(reply) => {
                    if let Some(job) = reply.job {
                        start(&host, &shared, job);
                        continue;
                    }
                }
                Err(error) => eprintln!("ix-build: host-agent: claim failed: {error}"),
            }
        }
        std::thread::sleep(POLL);
    }
}

fn start(host: &Arc<Host>, shared: &Arc<Shared>, job: Claimed) {
    if !Path::new(&job.spec.cwd).is_dir() {
        // The source is not on this host; another host may have it.
        let _ = call(
            &host.address,
            &host.token,
            Request::Decline {
                id: job.id,
                host: host.name.clone(),
            },
        );
        return;
    }
    locked(&shared.running).insert(
        job.id,
        Running {
            units: job.spec.units,
            estimate: job.spec.estimate,
            started: Instant::now(),
        },
    );
    let host = Arc::clone(host);
    let shared = Arc::clone(shared);
    std::thread::spawn(move || {
        let id = job.id;
        let code = execute(&host, &shared, &job);
        let mut finished = Err(crate::error::Error::new(
            crate::error::ErrorCode::Io,
            "finish not sent",
        ));
        for _ in 0..5 {
            finished = call(
                &host.address,
                &host.token,
                Request::Finish {
                    id,
                    host: host.name.clone(),
                    exit_code: code,
                },
            )
            .map(|_| ());
            if finished.is_ok() {
                break;
            }
            std::thread::sleep(POLL);
        }
        if let Err(error) = finished {
            eprintln!("ix-build: host-agent: job {id} result lost: {error}");
        }
        locked(&shared.running).remove(&id);
        locked(&shared.cancel).remove(&id);
    });
}

fn local_run(host: &Host, job: &Claimed) -> Command {
    let spec = &job.spec;
    let mut command = Command::new(&host.executable);
    if let Some(state) = &host.state {
        command.arg("--state").arg(state);
    }
    command
        .arg("--config")
        .arg(&host.config)
        .arg("run")
        .args(["--owner", &spec.owner, "--ticket", &spec.ticket])
        .args(["--class", &spec.class])
        .args(["--units", &spec.units.to_string()]);
    if let Some(memory) = spec.memory {
        command.args(["--memory", &memory.to_string()]);
    }
    command
        .arg("--")
        .args(&spec.command)
        .current_dir(&spec.cwd)
        .env_remove("IX_BUILD_QUEUE")
        .envs(&spec.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Send what the command writes. A character split across two reads is held
/// back until it is whole. A queue that no longer places the job here stops it.
fn forward(
    host: &Arc<Host>,
    shared: &Arc<Shared>,
    id: u64,
    err: bool,
    mut source: impl Read + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let host = Arc::clone(host);
    let shared = Arc::clone(shared);
    std::thread::spawn(move || {
        let mut buffer = [0_u8; 8192];
        let mut held: Vec<u8> = Vec::new();
        while let Ok(read) = source.read(&mut buffer) {
            if read == 0 {
                break;
            }
            held.extend_from_slice(&buffer[..read]);
            let whole = match std::str::from_utf8(&held) {
                Ok(_) => held.len(),
                Err(error) if error.error_len().is_none() => error.valid_up_to(),
                Err(_) => held.len(),
            };
            let data = String::from_utf8_lossy(&held[..whole]).into_owned();
            held.drain(..whole);
            if data.is_empty() {
                continue;
            }
            let sent = call(
                &host.address,
                &host.token,
                Request::Output {
                    id,
                    host: host.name.clone(),
                    err,
                    data,
                },
            );
            if let Err(error) = sent
                && error.message.contains("is not held by")
            {
                locked(&shared.cancel).insert(id);
            }
        }
        if !held.is_empty() {
            let data = String::from_utf8_lossy(&held).into_owned();
            let _ = call(
                &host.address,
                &host.token,
                Request::Output {
                    id,
                    host: host.name.clone(),
                    err,
                    data,
                },
            );
        }
    })
}

fn execute(host: &Arc<Host>, shared: &Arc<Shared>, job: &Claimed) -> i32 {
    let mut child: Child = match local_run(host, job).spawn() {
        Ok(child) => child,
        Err(error) => {
            let data = format!(
                "ix-build: host {} could not start the job: {error}\n",
                host.name
            );
            let _ = call(
                &host.address,
                &host.token,
                Request::Output {
                    id: job.id,
                    host: host.name.clone(),
                    err: true,
                    data,
                },
            );
            return 127;
        }
    };
    let readers: Vec<_> = [
        child
            .stdout
            .take()
            .map(|out| forward(host, shared, job.id, false, out)),
        child
            .stderr
            .take()
            .map(|err| forward(host, shared, job.id, true, err)),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut terminated: Option<Instant> = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        if locked(&shared.cancel).contains(&job.id) {
            match terminated {
                None => {
                    let _ = kill(Pid::from_raw(child.id().cast_signed()), Signal::SIGTERM);
                    terminated = Some(Instant::now());
                }
                Some(since) if since.elapsed() > Duration::from_secs(30) => {
                    let _ = child.kill();
                }
                Some(_) => {}
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    for reader in readers {
        let _ = reader.join();
    }
    status.map_or(127, |status| {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
    })
}
