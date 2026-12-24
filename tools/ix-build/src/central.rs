// SPDX-License-Identifier: MIT
//! Central build queue: one queue, builds placed by free memory and units (SWM-1032).
//!
//! The queue server holds jobs and hands each to the host agent that claims it
//! with room. It never runs a command. Hosts keep their own admission, sizing
//! and supervision: an agent runs a claimed job as a local `ix-build run`.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, ErrorCode, Result};

/// A running job whose host stays silent this long goes back to the queue.
const LEASE_MS: u64 = 60_000;
/// Finished jobs kept for late pollers.
const KEEP_TERMINAL: usize = 200;
const MAX_REQUEST_BYTES: u64 = 4 * 1024 * 1024;
/// Output the queue keeps for one job; the rest is dropped with a note.
const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Only the host a job is placed on may report on it.
fn holds(job: &Job, host: &str) -> bool {
    job.host.as_deref() == Some(host)
}
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// What a caller asked for, with the placement facts resolved from its policy.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct JobSpec {
    pub(crate) owner: String,
    pub(crate) ticket: String,
    pub(crate) class: String,
    pub(crate) units: u32,
    /// Explicit memory size of the caller, passed on to the host's `run`.
    pub(crate) memory: Option<u64>,
    /// Bytes a host needs free to take the job.
    pub(crate) estimate: u64,
    pub(crate) priority: u32,
    pub(crate) cwd: String,
    pub(crate) command: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
}

/// Where a job is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JobState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobState {
    pub(crate) fn is_terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

/// One slice of a job's output, in arrival order.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Chunk {
    pub(crate) err: bool,
    pub(crate) data: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Job {
    id: u64,
    spec: JobSpec,
    state: JobState,
    host: Option<String>,
    declined: Vec<String>,
    /// Output is transient: it is not part of the durable record.
    #[serde(skip)]
    chunks: Vec<Chunk>,
    #[serde(skip)]
    output_bytes: usize,
    exit_code: Option<i32>,
    cancel: bool,
    moving: bool,
    touched_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
struct HostSeen {
    seen_ms: u64,
    free_memory: u64,
    free_units: u32,
}

/// All jobs; the one durable record of the central queue.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Queue {
    next_id: u64,
    jobs: BTreeMap<u64, Job>,
    #[serde(skip)]
    hosts: BTreeMap<String, HostSeen>,
}

/// A request to the queue server.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Request {
    /// Add a job.
    Submit { spec: JobSpec },
    /// Read a job's state and its output from chunk `from`.
    Poll { id: u64, from: usize },
    /// Cancel a job.
    Cancel { id: u64 },
    /// Stop a running job on its host and place it again on another host.
    Move { id: u64 },
    /// A host with this much room asks for the best job that fits.
    Claim {
        host: String,
        free_memory: u64,
        free_units: u32,
    },
    /// A host cannot run a claimed job (for example its directory is absent).
    Decline { id: u64, host: String },
    /// Append output of a running job.
    Output {
        id: u64,
        host: String,
        err: bool,
        data: String,
    },
    /// A host finished a job.
    Finish {
        id: u64,
        host: String,
        exit_code: i32,
    },
    /// A host is alive and runs these jobs.
    Beat { host: String, ids: Vec<u64> },
    /// All jobs and the hosts seen.
    Status,
}

#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    token: String,
    #[serde(flatten)]
    request: Request,
}

/// A job handed to a host.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Claimed {
    pub(crate) id: u64,
    pub(crate) spec: JobSpec,
}

/// The answer to a request; only the fields of that request are filled.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Reply {
    pub(crate) ok: bool,
    pub(crate) error: Option<String>,
    pub(crate) id: Option<u64>,
    pub(crate) state: Option<JobState>,
    pub(crate) host: Option<String>,
    pub(crate) note: Option<String>,
    pub(crate) exit_code: Option<i32>,
    pub(crate) chunks: Vec<Chunk>,
    pub(crate) next: usize,
    pub(crate) job: Option<Claimed>,
    /// Ids the caller of a host operation must stop.
    pub(crate) cancel: Vec<u64>,
    pub(crate) status: Option<serde_json::Value>,
}

impl Reply {
    fn ok() -> Self {
        Self {
            ok: true,
            ..Self::default()
        }
    }

    fn failed(message: impl Into<String>) -> Self {
        Self {
            error: Some(message.into()),
            ..Self::default()
        }
    }
}

impl Queue {
    fn submit(&mut self, spec: JobSpec, now: u64) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.jobs.insert(
            id,
            Job {
                id,
                spec,
                state: JobState::Queued,
                host: None,
                declined: Vec::new(),
                chunks: Vec::new(),
                output_bytes: 0,
                exit_code: None,
                cancel: false,
                moving: false,
                touched_ms: now,
            },
        );
        let terminal: Vec<u64> = self
            .jobs
            .values()
            .filter(|job| job.state.is_terminal())
            .map(|job| job.id)
            .collect();
        for old in terminal
            .iter()
            .take(terminal.len().saturating_sub(KEEP_TERMINAL))
        {
            self.jobs.remove(old);
        }
        id
    }

    /// Requeue running jobs whose host went silent. True when anything changed.
    fn expire(&mut self, now: u64) -> bool {
        let mut changed = false;
        for job in self.jobs.values_mut() {
            if job.state == JobState::Running && now.saturating_sub(job.touched_ms) > LEASE_MS {
                let host = job.host.take().unwrap_or_default();
                if job.cancel {
                    job.state = JobState::Cancelled;
                    job.exit_code = Some(130);
                } else {
                    job.state = JobState::Queued;
                    job.moving = false;
                    job.chunks.push(Chunk {
                        err: true,
                        data: format!("ix-build: host {host} stopped answering; job requeued\n"),
                    });
                }
                changed = true;
            }
        }
        changed
    }

    /// Hand the best waiting job that fits this host: highest priority first,
    /// then oldest. A job that does not fit is skipped, so smaller work fills gaps.
    fn claim(
        &mut self,
        host: &str,
        free_memory: u64,
        free_units: u32,
        now: u64,
    ) -> Option<Claimed> {
        self.hosts.insert(
            host.to_owned(),
            HostSeen {
                seen_ms: now,
                free_memory,
                free_units,
            },
        );
        let id = self
            .jobs
            .values()
            .filter(|job| {
                job.state == JobState::Queued
                    && !job.declined.iter().any(|declined| declined == host)
                    && job.spec.units <= free_units
                    && job.spec.estimate <= free_memory
            })
            .min_by_key(|job| (std::cmp::Reverse(job.spec.priority), job.id))
            .map(|job| job.id)?;
        let job = self.jobs.get_mut(&id)?;
        job.state = JobState::Running;
        job.host = Some(host.to_owned());
        job.touched_ms = now;
        Some(Claimed {
            id,
            spec: job.spec.clone(),
        })
    }

    fn decline(&mut self, id: u64, host: &str) {
        if let Some(job) = self.jobs.get_mut(&id)
            && job.state == JobState::Running
            && job.host.as_deref() == Some(host)
        {
            job.state = JobState::Queued;
            job.host = None;
            job.declined.push(host.to_owned());
        }
    }

    fn cancel(&mut self, id: u64) {
        if let Some(job) = self.jobs.get_mut(&id) {
            match job.state {
                JobState::Queued => {
                    job.state = JobState::Cancelled;
                    job.exit_code = Some(130);
                }
                JobState::Running => job.cancel = true,
                _ => {}
            }
        }
    }

    fn cancelled(&self, ids: &[u64]) -> Vec<u64> {
        ids.iter()
            .copied()
            .filter(|id| {
                self.jobs
                    .get(id)
                    .is_some_and(|job| job.cancel || job.moving)
            })
            .collect()
    }

    fn poll(&self, id: u64, from: usize) -> Reply {
        let Some(job) = self.jobs.get(&id) else {
            return Reply::failed(format!("no job {id}"));
        };
        let note = (job.state == JobState::Queued && !job.declined.is_empty())
            .then(|| format!("declined by {}", job.declined.join(", ")));
        Reply {
            id: Some(id),
            state: Some(job.state),
            host: job.host.clone(),
            note,
            exit_code: job.exit_code,
            chunks: job.chunks.iter().skip(from).cloned().collect(),
            next: job.chunks.len(),
            ..Reply::ok()
        }
    }

    fn status(&self) -> serde_json::Value {
        let jobs: Vec<_> = self
            .jobs
            .values()
            .map(|job| {
                serde_json::json!({
                    "id": job.id,
                    "state": job.state,
                    "host": job.host,
                    "owner": job.spec.owner,
                    "ticket": job.spec.ticket,
                    "class": job.spec.class,
                    "priority": job.spec.priority,
                    "units": job.spec.units,
                    "estimate": job.spec.estimate,
                    "declined": job.declined,
                })
            })
            .collect();
        serde_json::json!({ "jobs": jobs, "hosts": self.hosts })
    }

    /// Apply one request. The flag says the durable record changed.
    fn apply(&mut self, request: Request, now: u64) -> (Reply, bool) {
        let expired = self.expire(now);
        let (reply, changed) = match request {
            Request::Submit { spec } => {
                let id = self.submit(spec, now);
                (
                    Reply {
                        id: Some(id),
                        ..Reply::ok()
                    },
                    true,
                )
            }
            Request::Poll { id, from } => (self.poll(id, from), false),
            Request::Cancel { id } => {
                self.cancel(id);
                (Reply::ok(), true)
            }
            Request::Move { id } => match self.jobs.get_mut(&id) {
                Some(job) if job.state == JobState::Running => {
                    job.moving = true;
                    (Reply::ok(), true)
                }
                _ => (Reply::failed(format!("job {id} is not running")), false),
            },
            Request::Claim {
                host,
                free_memory,
                free_units,
            } => {
                let job = self.claim(&host, free_memory, free_units, now);
                let changed = job.is_some();
                (Reply { job, ..Reply::ok() }, changed)
            }
            Request::Decline { id, host } => {
                self.decline(id, &host);
                (Reply::ok(), true)
            }
            Request::Output {
                id,
                host,
                err,
                data,
            } => match self.jobs.get_mut(&id) {
                Some(job) if job.state == JobState::Running && holds(job, &host) => {
                    job.touched_ms = now;
                    if job.output_bytes < MAX_OUTPUT_BYTES {
                        job.output_bytes += data.len();
                        job.chunks.push(Chunk { err, data });
                        if job.output_bytes >= MAX_OUTPUT_BYTES {
                            job.chunks.push(Chunk {
                                err: true,
                                data: "ix-build: output truncated by the queue\n".into(),
                            });
                        }
                    }
                    let cancel = self.cancelled(&[id]);
                    (
                        Reply {
                            cancel,
                            ..Reply::ok()
                        },
                        false,
                    )
                }
                _ => (
                    Reply::failed(format!("job {id} is not held by {host}")),
                    false,
                ),
            },
            Request::Finish {
                id,
                host,
                exit_code,
            } => match self.jobs.get_mut(&id) {
                Some(job)
                    if job.state == JobState::Running
                        && holds(job, &host)
                        && job.moving
                        && !job.cancel =>
                {
                    let host = job.host.take().unwrap_or_default();
                    job.chunks.push(Chunk {
                        err: true,
                        data: format!("ix-build: job moved off host {host}\n"),
                    });
                    job.declined.push(host);
                    job.moving = false;
                    job.state = JobState::Queued;
                    (Reply::ok(), true)
                }
                Some(job) if job.state == JobState::Running && holds(job, &host) => {
                    job.state = if job.cancel {
                        JobState::Cancelled
                    } else if exit_code == 0 {
                        JobState::Succeeded
                    } else {
                        JobState::Failed
                    };
                    job.exit_code = Some(exit_code);
                    (Reply::ok(), true)
                }
                _ => (
                    Reply::failed(format!("job {id} is not held by {host}")),
                    false,
                ),
            },
            Request::Beat { host, ids } => {
                for id in &ids {
                    if let Some(job) = self.jobs.get_mut(id)
                        && job.state == JobState::Running
                        && job.host.as_deref() == Some(host.as_str())
                    {
                        job.touched_ms = now;
                    }
                }
                let cancel = self.cancelled(&ids);
                (
                    Reply {
                        cancel,
                        ..Reply::ok()
                    },
                    false,
                )
            }
            Request::Status => (
                Reply {
                    status: Some(self.status()),
                    ..Reply::ok()
                },
                false,
            ),
        };
        (reply, changed || expired)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The shared token, one line in a file readable only by its owner.
pub(crate) fn load_token(path: &Path) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let unreadable = |error: std::io::Error| {
        Error::new(
            ErrorCode::Configuration,
            format!("queue token file {}: {error}", path.display()),
        )
    };
    let mode = std::fs::metadata(path)
        .map_err(unreadable)?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(Error::new(
            ErrorCode::Configuration,
            format!(
                "queue token file {} must be readable only by its owner (chmod 600)",
                path.display()
            ),
        ));
    }
    let token = std::fs::read_to_string(path).map_err(unreadable)?;
    let token = token.trim().to_owned();
    if token.is_empty() {
        return Err(Error::new(
            ErrorCode::Configuration,
            format!("queue token file {} is empty", path.display()),
        ));
    }
    Ok(token)
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

struct Server {
    queue: Mutex<Queue>,
    token: [u8; 32],
    path: Option<PathBuf>,
}

impl Server {
    fn handle(&self, line: &str) -> Reply {
        let envelope: Envelope = match serde_json::from_str(line) {
            Ok(envelope) => envelope,
            Err(error) => return Reply::failed(format!("bad request: {error}")),
        };
        if digest(&envelope.token) != self.token {
            return Reply::failed("unauthorized");
        }
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (reply, changed) = queue.apply(envelope.request, now_ms());
        if changed
            && let Some(path) = &self.path
            && let Err(error) = save(&queue, path)
        {
            eprintln!("ix-build: queue snapshot failed: {error}");
        }
        reply
    }
}

fn save(queue: &Queue, path: &Path) -> Result<()> {
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec(queue)?)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

fn load(path: &Path, now: u64) -> Result<Queue> {
    if !path.exists() {
        return Ok(Queue::default());
    }
    let mut queue: Queue = serde_json::from_slice(&std::fs::read(path)?)?;
    // Running jobs get a fresh lease so their agents can reconnect.
    for job in queue.jobs.values_mut() {
        job.touched_ms = now;
    }
    Ok(queue)
}

fn connection(server: &Server, stream: &TcpStream) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut line = String::new();
    BufReader::new(stream.take(MAX_REQUEST_BYTES)).read_line(&mut line)?;
    let mut bytes = serde_json::to_vec(&server.handle(&line))?;
    bytes.push(b'\n');
    let mut writer = stream;
    writer.write_all(&bytes)?;
    Ok(())
}

fn serve_on(listener: TcpListener, server: Server) -> Result<()> {
    let server = Arc::new(server);
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let server = Arc::clone(&server);
        std::thread::spawn(move || {
            if let Err(error) = connection(&server, &stream) {
                eprintln!("ix-build: queue connection: {error}");
            }
        });
    }
    Ok(())
}

/// Run the queue server until killed.
pub(crate) fn serve(listen: &str, data: &Path, token_file: &Path) -> Result<()> {
    let token = digest(&load_token(token_file)?);
    std::fs::create_dir_all(data)?;
    let path = data.join("queue.json");
    let queue = load(&path, now_ms())?;
    let listener = TcpListener::bind(listen)?;
    eprintln!(
        "ix-build: queue-server listening on {}",
        listener.local_addr()?
    );
    serve_on(
        listener,
        Server {
            queue: Mutex::new(queue),
            token,
            path: Some(path),
        },
    )
}

/// Send one request and return the checked reply.
pub(crate) fn call(address: &str, token: &str, request: Request) -> Result<Reply> {
    let socket = address.to_socket_addrs()?.next().ok_or_else(|| {
        Error::new(
            ErrorCode::Configuration,
            format!("queue address {address} does not resolve"),
        )
    })?;
    let stream = TcpStream::connect_timeout(&socket, Duration::from_secs(5))?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut bytes = serde_json::to_vec(&Envelope {
        token: token.to_owned(),
        request,
    })?;
    bytes.push(b'\n');
    let mut writer = &stream;
    writer.write_all(&bytes)?;
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    let reply: Reply = serde_json::from_str(&line)?;
    if reply.ok {
        Ok(reply)
    } else {
        Err(Error::new(
            ErrorCode::Request,
            reply
                .error
                .unwrap_or_else(|| "queue refused the request".into()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(class: &str, priority: u32, units: u32, estimate: u64) -> JobSpec {
        JobSpec {
            owner: "qa".into(),
            ticket: "SWM-1032".into(),
            class: class.into(),
            units,
            memory: None,
            estimate,
            priority,
            cwd: "/work".into(),
            command: vec!["true".into()],
            env: BTreeMap::new(),
        }
    }

    const GIB: u64 = 1 << 30;

    #[test]
    fn a_host_gets_the_highest_priority_job_that_fits_and_smaller_work_fills_gaps() {
        let mut queue = Queue::default();
        let small_old = queue.submit(spec("periodic", 0, 1, GIB), 1);
        let big_high = queue.submit(spec("must-fix", 3, 1, 12 * GIB), 2);
        let small_high = queue.submit(spec("point", 2, 1, GIB), 3);
        // A host with 4 GiB free cannot take the big job: the next fitting job goes.
        let first = queue.claim("terra", 4 * GIB, 4, 10).map(|c| c.id);
        assert_eq!(first, Some(small_high));
        // A host with room takes the highest priority first.
        assert_eq!(
            queue.claim("titan", 32 * GIB, 4, 11).map(|c| c.id),
            Some(big_high)
        );
        assert_eq!(
            queue.claim("titan", 32 * GIB, 4, 12).map(|c| c.id),
            Some(small_old)
        );
        assert!(queue.claim("titan", 32 * GIB, 4, 13).is_none());
    }

    #[test]
    fn units_bound_a_claim_and_a_declined_job_goes_to_another_host() {
        let mut queue = Queue::default();
        let id = queue.submit(spec("point", 2, 3, GIB), 1);
        assert!(queue.claim("terra", 8 * GIB, 2, 2).is_none());
        assert_eq!(queue.claim("terra", 8 * GIB, 4, 3).map(|c| c.id), Some(id));
        queue.decline(id, "terra");
        assert!(queue.claim("terra", 8 * GIB, 4, 4).is_none());
        assert_eq!(queue.claim("titan", 8 * GIB, 4, 5).map(|c| c.id), Some(id));
    }

    #[test]
    fn a_silent_host_loses_its_job_to_the_queue() {
        let mut queue = Queue::default();
        let id = queue.submit(spec("point", 2, 1, GIB), 0);
        assert!(queue.claim("terra", 8 * GIB, 4, 1).is_some());
        let (_, changed) = queue.apply(Request::Status, LEASE_MS + 2);
        assert!(changed);
        assert_eq!(queue.jobs[&id].state, JobState::Queued);
        assert_eq!(
            queue.claim("titan", 8 * GIB, 4, LEASE_MS + 3).map(|c| c.id),
            Some(id)
        );
    }

    #[test]
    fn cancel_ends_a_queued_job_and_tells_the_host_of_a_running_one() {
        let mut queue = Queue::default();
        let queued = queue.submit(spec("point", 2, 1, GIB), 0);
        queue.cancel(queued);
        assert_eq!(queue.jobs[&queued].state, JobState::Cancelled);
        let running = queue.submit(spec("point", 2, 1, GIB), 1);
        assert!(queue.claim("terra", 8 * GIB, 4, 2).is_some());
        queue.cancel(running);
        let (reply, _) = queue.apply(
            Request::Beat {
                host: "terra".into(),
                ids: vec![running],
            },
            3,
        );
        assert_eq!(reply.cancel, vec![running]);
        let (_, _) = queue.apply(
            Request::Finish {
                id: running,
                host: "terra".into(),
                exit_code: 143,
            },
            4,
        );
        assert_eq!(queue.jobs[&running].state, JobState::Cancelled);
    }

    #[test]
    fn a_moved_job_is_stopped_and_placed_on_another_host() {
        let mut queue = Queue::default();
        let id = queue.submit(spec("periodic", 0, 1, GIB), 0);
        assert!(queue.claim("terra", 8 * GIB, 4, 1).is_some());
        let (reply, _) = queue.apply(Request::Move { id }, 2);
        assert!(reply.ok);
        let (beat, _) = queue.apply(
            Request::Beat {
                host: "terra".into(),
                ids: vec![id],
            },
            3,
        );
        assert_eq!(beat.cancel, vec![id]);
        queue.apply(
            Request::Finish {
                id,
                host: "terra".into(),
                exit_code: 143,
            },
            4,
        );
        assert_eq!(queue.jobs[&id].state, JobState::Queued);
        assert!(queue.claim("terra", 8 * GIB, 4, 5).is_none());
        assert_eq!(queue.claim("titan", 8 * GIB, 4, 6).map(|c| c.id), Some(id));
        let (queued_move, _) = queue.apply(Request::Move { id: id + 1 }, 7);
        assert!(!queued_move.ok);
    }

    /// Trace: FR-018-AC-5, FR-018-AC-10.
    #[test]
    fn a_host_that_lost_its_job_cannot_report_on_it() {
        let mut queue = Queue::default();
        let id = queue.submit(spec("point", 2, 1, GIB), 0);
        assert!(queue.claim("terra", 8 * GIB, 4, 1).is_some());
        // terra goes silent, titan takes the job over.
        assert!(queue.claim("titan", 8 * GIB, 4, LEASE_MS + 2).map(|c| c.id) == Some(id));
        let report = |host: &str| Request::Output {
            id,
            host: host.into(),
            err: false,
            data: "x".into(),
        };
        assert!(!queue.apply(report("terra"), LEASE_MS + 3).0.ok);
        assert!(queue.apply(report("titan"), LEASE_MS + 3).0.ok);
        let finish = |host: &str| Request::Finish {
            id,
            host: host.into(),
            exit_code: 1,
        };
        assert!(!queue.apply(finish("terra"), LEASE_MS + 4).0.ok);
        assert_eq!(queue.jobs[&id].state, JobState::Running);
        assert!(queue.apply(finish("titan"), LEASE_MS + 5).0.ok);
        assert_eq!(queue.jobs[&id].state, JobState::Failed);
    }

    /// Trace: FR-018-AC-6.
    #[test]
    fn a_cancelled_job_whose_host_went_silent_ends_instead_of_restarting() {
        let mut queue = Queue::default();
        let id = queue.submit(spec("point", 2, 1, GIB), 0);
        assert!(queue.claim("terra", 8 * GIB, 4, 1).is_some());
        queue.cancel(id);
        queue.apply(Request::Status, LEASE_MS + 2);
        assert_eq!(queue.jobs[&id].state, JobState::Cancelled);
        assert!(queue.claim("titan", 8 * GIB, 4, LEASE_MS + 3).is_none());
    }

    /// Trace: FR-018-AC-2.
    #[test]
    fn a_token_file_readable_by_others_is_refused() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let path = root.path().join("token");
        std::fs::write(&path, "secret\n")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        assert!(load_token(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        assert_eq!(load_token(&path)?, "secret");
        Ok(())
    }

    #[test]
    fn the_server_checks_the_token_and_routes_a_job_from_caller_to_host_and_back() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?.to_string();
        let server = Server {
            queue: Mutex::new(Queue::default()),
            token: digest("secret"),
            path: None,
        };
        std::thread::spawn(move || serve_on(listener, server));

        assert!(call(&address, "wrong", Request::Status).is_err());
        let id = call(
            &address,
            "secret",
            Request::Submit {
                spec: spec("point", 2, 1, GIB),
            },
        )?
        .id
        .ok_or_else(|| Error::new(ErrorCode::Request, "no id"))?;
        let claimed = call(
            &address,
            "secret",
            Request::Claim {
                host: "terra".into(),
                free_memory: 8 * GIB,
                free_units: 2,
            },
        )?
        .job
        .ok_or_else(|| Error::new(ErrorCode::Request, "nothing claimed"))?;
        assert_eq!(claimed.id, id);
        call(
            &address,
            "secret",
            Request::Output {
                id,
                host: "terra".into(),
                err: false,
                data: "built\n".into(),
            },
        )?;
        call(
            &address,
            "secret",
            Request::Finish {
                id,
                host: "terra".into(),
                exit_code: 0,
            },
        )?;
        let polled = call(&address, "secret", Request::Poll { id, from: 0 })?;
        assert_eq!(polled.state, Some(JobState::Succeeded));
        assert_eq!(polled.host.as_deref(), Some("terra"));
        assert_eq!(polled.chunks.len(), 1);
        assert_eq!(polled.chunks[0].data, "built\n");
        Ok(())
    }
}
