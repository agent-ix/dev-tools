// SPDX-License-Identifier: MIT
//! A bounded guardian owns each probe group independently of its caller's lifetime.

use std::ffi::OsString;
use std::io::{Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};

use super::{OUTPUT_LIMIT, unavailable};
use crate::error::Result;

const CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Probe {
    program: OsString,
    arguments: Vec<OsString>,
    environment: Vec<(OsString, Option<OsString>)>,
    clear_environment: bool,
    cwd: Option<PathBuf>,
    timeout_ms: u64,
    output: PathBuf,
    errors: PathBuf,
}

pub(super) fn capture(
    command: &mut Command,
    deadline: Instant,
    clear_environment: bool,
) -> Result<Vec<u8>> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(unavailable)?;
    let output_file = tempfile::NamedTempFile::new()?;
    let errors_file = tempfile::NamedTempFile::new()?;
    let mut output = output_file.reopen()?;
    let errors = errors_file.reopen()?;
    let probe = Probe {
        program: command.get_program().to_owned(),
        arguments: command.get_args().map(OsString::from).collect(),
        environment: command
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.map(OsString::from)))
            .collect(),
        clear_environment,
        cwd: command.get_current_dir().map(Path::to_owned),
        timeout_ms: u64::try_from(remaining.as_millis()).map_err(|_| unavailable())?,
        output: output_file.path().to_owned(),
        errors: errors_file.path().to_owned(),
    };
    let bytes = serde_json::to_vec(&probe)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > OUTPUT_LIMIT {
        return Err(unavailable());
    }
    let mut plan = tempfile::NamedTempFile::new()?;
    plan.write_all(&bytes)?;
    let mut guardian = guardian_command(plan.path())?;
    // Stdio::piped creates a CLOEXEC pipe. Only this supervising parent owns its
    // writer; the guardian and its descendants cannot keep that writer alive.
    let mut child = guardian
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let mut reaped = false;
    let result = (|| {
        loop {
            if output.metadata()?.len() > OUTPUT_LIMIT
                || errors.metadata()?.len() > OUTPUT_LIMIT
                || Instant::now() >= deadline
            {
                return Err(unavailable());
            }
            if let Some(status) = child.try_wait()? {
                reaped = true;
                return if status.success() {
                    Ok(())
                } else {
                    Err(unavailable())
                };
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })();
    // EOF also reaches the guardian if cancellation kills this parent. The
    // guardian survives the caller's group and kills/reaps its own probe group.
    drop(child.stdin.take());
    if !reaped {
        child.wait()?;
    }
    result?;
    output.rewind()?;
    let mut bytes = Vec::new();
    output.take(OUTPUT_LIMIT + 1).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > OUTPUT_LIMIT {
        return Err(unavailable());
    }
    Ok(bytes)
}

pub(super) fn run(path: &Path) -> Result<i32> {
    let file = std::fs::File::open(path)?;
    let probe: Probe = serde_json::from_reader(file.take(OUTPUT_LIMIT))?;
    if probe.timeout_ms == 0 || probe.timeout_ms > 3_600_000 {
        return Err(unavailable());
    }
    #[cfg(target_os = "linux")]
    nix::sys::prctl::set_child_subreaper(true).map_err(|_| unavailable())?;
    let cancelled = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, cancelled.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, cancelled.clone())?;
    // Keep child exits waitable even if the supervising shell ignored SIGCHLD.
    // This handler observes the signal but never reaps the pinned leader.
    signal_hook::flag::register(
        signal_hook::consts::SIGCHLD,
        Arc::new(AtomicBool::new(false)),
    )?;
    let input = std::io::stdin();
    nix::fcntl::fcntl(
        &input,
        nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
    )
    .map_err(|_| unavailable())?;
    let mut input = input.lock();
    let output = std::fs::OpenOptions::new()
        .write(true)
        .open(&probe.output)?;
    let errors = std::fs::OpenOptions::new()
        .write(true)
        .open(&probe.errors)?;
    // Both sides retain open descriptors. Unlink before starting the probe so
    // parent death cannot strand these private exchange files.
    std::fs::remove_file(path)?;
    std::fs::remove_file(&probe.output)?;
    std::fs::remove_file(&probe.errors)?;
    let mut command = Command::new(&probe.program);
    command
        .args(&probe.arguments)
        .stdin(Stdio::null())
        .process_group(0)
        .stdout(output)
        .stderr(errors);
    if probe.clear_environment {
        command.env_clear();
    }
    for (name, value) in &probe.environment {
        if let Some(value) = value {
            command.env(name, value);
        } else {
            command.env_remove(name);
        }
    }
    if let Some(cwd) = &probe.cwd {
        command.current_dir(cwd);
    }
    let deadline = Instant::now() + Duration::from_millis(probe.timeout_ms);
    let mut child = command.spawn()?;
    let group = Pid::from_raw(i32::try_from(child.id()).map_err(|_| unavailable())?);
    let completed = (|| {
        loop {
            let mut byte = [0];
            match input.read(&mut byte) {
                Ok(0) => return Err(unavailable()),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
            if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
                return Err(unavailable());
            }
            if crate::process::owned_child_exited(&child)? {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })();
    // NOWAIT leaves the owned group leader pinned even after it exits. Signal
    // that group once before reaping, so a recycled PID can never be targeted.
    let signalled = if crate::process::child_is_owned(&child).unwrap_or(false) {
        match killpg(group, Signal::SIGKILL) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
            Err(_) => Err(unavailable()),
        }
    } else {
        // An unexpected wait failure must never authorize a recycled PGID.
        Err(unavailable())
    };
    let status = child.wait();
    let cleanup = reap_group(group);
    signalled?;
    let status = status?;
    cleanup?;
    Ok(if completed.is_ok() && status.success() {
        0
    } else {
        1
    })
}

fn reap_group(group: Pid) -> Result<()> {
    let deadline = Instant::now() + CLEANUP_TIMEOUT;
    loop {
        if Instant::now() >= deadline {
            return Err(unavailable());
        }
        match waitpid(Pid::from_raw(-group.as_raw()), Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => {}
            Ok(_) => continue,
            Err(nix::errno::Errno::ECHILD)
                if crate::process::group_absent(
                    u32::try_from(group.as_raw()).map_err(|_| unavailable())?,
                ) =>
            {
                return Ok(());
            }
            Err(nix::errno::Errno::ECHILD) | Err(nix::errno::Errno::EINTR) => {}
            Err(_) => return Err(unavailable()),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(not(test))]
fn guardian_command(plan: &Path) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("cache-probe").arg(plan);
    Ok(command)
}

// The unit harness has no CLI main. Its subprocess fixture calls the same
// guardian entry point, with the same pipes, group ownership and cleanup.
#[cfg(test)]
fn guardian_command(plan: &Path) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([
            "--ignored",
            "--exact",
            "cache_publish::probe::tests::guardian_fixture",
            "--nocapture",
        ])
        .env("IX_BUILD_PROBE_FIXTURE_PLAN", plan);
    Ok(command)
}

#[cfg(test)]
mod tests {
    /// Provenance: SWM-473 AC7; subprocess entry exercises the production guardian.
    #[test]
    #[ignore = "launched only by the unit probe adapter with its private plan"]
    fn guardian_fixture() -> super::Result<()> {
        let path =
            std::env::var_os("IX_BUILD_PROBE_FIXTURE_PLAN").ok_or_else(super::unavailable)?;
        let code = super::run(std::path::Path::new(&path))?;
        std::process::exit(code);
    }
}
