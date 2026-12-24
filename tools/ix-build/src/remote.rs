// SPDX-License-Identifier: MIT
//! `ix-build run` through the central queue when `IX_BUILD_QUEUE` names one (SWM-1032).
//! The caller's command line and exit code stay as they are.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::central::{JobSpec, JobState, Reply, Request, call, load_token};
use crate::config::Config;
use crate::error::{Error, ErrorCode, Result};

/// The queue address of this caller, when it uses the central queue.
pub(crate) fn address() -> Option<String> {
    std::env::var("IX_BUILD_QUEUE")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// The token file: `IX_BUILD_QUEUE_TOKEN_FILE`, else `~/.ix/ix-build/queue-token`.
pub(crate) fn token_file() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("IX_BUILD_QUEUE_TOKEN_FILE") {
        return Ok(PathBuf::from(path));
    }
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".ix/ix-build/queue-token"))
        .ok_or_else(|| Error::new(ErrorCode::Configuration, "HOME is not set"))
}

/// Caller settings that travel with the job. Paths of this host's own cache and
/// target, and the queue and lease markers, stay behind.
fn travelling_env(vars: impl Iterator<Item = (String, String)>) -> BTreeMap<String, String> {
    vars.filter(|(name, _)| {
        let wanted =
            name.starts_with("CARGO_") || name.starts_with("RUST") || name.starts_with("IX_BUILD_");
        let local = matches!(
            name.as_str(),
            "CARGO_HOME"
                | "CARGO_TARGET_DIR"
                | "CARGO_BUILD_TARGET_DIR"
                | "CARGO_INSTALL_ROOT"
                | "RUSTUP_HOME"
                | "RUSTC_WRAPPER"
                | "RUSTC_WORKSPACE_WRAPPER"
        ) || name.starts_with("IX_BUILD_QUEUE")
            || name.starts_with("IX_BUILD_LEASE")
            || matches!(
                name.as_str(),
                "IX_BUILD_STATE" | "IX_BUILD_CONFIG" | "IX_BUILD_REQUEST_ID"
            );
        wanted && !local
    })
    .collect()
}

/// Bytes a host needs free to take the job: the named size, else the class default.
fn estimate(config: &Config, class: &str, memory: Option<u64>) -> u64 {
    memory
        .or_else(|| config.memory_per_job_by_class.get(class).copied())
        .or_else(|| config.memory_reserve_per_job_by_class.get(class).copied())
        .unwrap_or(config.memory_reserve_per_job_bytes)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spec(
    config: &Config,
    owner: &str,
    ticket: &str,
    units: u32,
    class: &str,
    memory: Option<u64>,
    command: &[String],
    cwd: &Path,
    vars: impl Iterator<Item = (String, String)>,
) -> Result<JobSpec> {
    let priority = config
        .priority_classes
        .get(class)
        .copied()
        .or_else(|| (class == "periodic").then_some(0))
        .ok_or_else(|| Error::new(ErrorCode::Request, "priority class is not configured"))?;
    Ok(JobSpec {
        owner: owner.to_owned(),
        ticket: ticket.to_owned(),
        class: class.to_owned(),
        units,
        memory,
        estimate: estimate(config, class, memory),
        priority,
        cwd: cwd.to_string_lossy().into_owned(),
        command: command.to_vec(),
        env: travelling_env(vars),
    })
}

fn print(chunks: &Reply) {
    for chunk in &chunks.chunks {
        if chunk.err {
            let mut err = std::io::stderr();
            let _ = err.write_all(chunk.data.as_bytes());
            let _ = err.flush();
        } else {
            let mut out = std::io::stdout();
            let _ = out.write_all(chunk.data.as_bytes());
            let _ = out.flush();
        }
    }
}

/// Submit, stream the output and return the job's exit code.
pub(crate) fn run(address: &str, spec: JobSpec) -> Result<i32> {
    let token = load_token(&token_file()?)?;
    let interrupted = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&interrupted))?;
    }
    let id = call(address, &token, Request::Submit { spec })?
        .id
        .ok_or_else(|| Error::new(ErrorCode::Request, "queue returned no job id"))?;
    eprintln!("request={id} queue={address}");
    let mut from = 0;
    let mut placed = false;
    let mut cancelled = false;
    let mut failures = 0;
    loop {
        if interrupted.load(Ordering::Relaxed) && !cancelled {
            cancelled = true;
            let _ = call(address, &token, Request::Cancel { id });
        }
        match call(address, &token, Request::Poll { id, from }) {
            Ok(reply) => {
                failures = 0;
                if !placed && let Some(host) = &reply.host {
                    placed = true;
                    eprintln!("ix-build: placed on {host}");
                }
                print(&reply);
                from = reply.next;
                if let Some(state) = reply.state
                    && state.is_terminal()
                {
                    return Ok(match state {
                        JobState::Cancelled => 130,
                        _ => reply.exit_code.unwrap_or(1),
                    });
                }
            }
            Err(error) => {
                failures += 1;
                if failures > 20 {
                    let _ = call(address, &token, Request::Cancel { id });
                    return Err(error);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_build_settings_travel_with_a_job() {
        let vars = [
            ("CARGO_BUILD_JOBS", "4"),
            ("CARGO_HOME", "/home/a/.cargo"),
            ("CARGO_TARGET_DIR", "/home/a/target"),
            ("RUSTFLAGS", "-D warnings"),
            ("IX_BUILD_CLASS", "block"),
            ("IX_BUILD_QUEUE", "q:1"),
            ("IX_BUILD_LEASE", "1"),
            ("PATH", "/bin"),
            ("HOME", "/home/a"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()));
        let sent = travelling_env(vars);
        let names: Vec<_> = sent.keys().map(String::as_str).collect();
        assert_eq!(names, ["CARGO_BUILD_JOBS", "IX_BUILD_CLASS", "RUSTFLAGS"]);
    }
}
