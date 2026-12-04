// SPDX-License-Identifier: MIT
//! `ix-build reset`: archive the whole store and start an empty queue.
//!
//! This is the one recovery path for a store the scheduler cannot use. It never
//! parses the store, so it works on a store that is corrupt, partial or from
//! another schema.

use std::path::{Path, PathBuf};

use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use crate::error::{Error, ErrorCode, Result};

/// Subcommands whose processes hold a lease, a worker claim or a watchdog.
const LIVE_SUBCOMMANDS: [&str; 5] = ["worker", "watchdog", "run", "wait", "worktree-run"];

/// One live process that blocks a reset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Blocker {
    pub pid: u32,
    pub subcommand: String,
}

/// Outcome of a completed reset.
#[derive(Debug, serde::Serialize)]
pub(crate) struct Report {
    /// Where the previous store now lives.
    pub archive: PathBuf,
    /// The new, empty store.
    pub store: PathBuf,
}

/// The store a process uses: its `--state`, else `IX_BUILD_STATE`, else the default under its `HOME`.
fn store_of(args: &[String], environ: &[String]) -> Option<PathBuf> {
    let from_environ = |name: &str| {
        environ
            .iter()
            .find_map(|entry| entry.strip_prefix(name)?.strip_prefix('='))
            .map(PathBuf::from)
    };
    args.iter()
        .position(|arg| arg == "--state")
        .and_then(|index| args.get(index + 1))
        .map(PathBuf::from)
        .or_else(|| from_environ("IX_BUILD_STATE"))
        .or_else(|| from_environ("HOME").map(|home| home.join(".ix/ix-build/state")))
}

/// Pick the blocking processes out of `(pid, argv, environ)` rows for the store at `state`.
pub(crate) fn blockers<'a>(
    rows: impl IntoIterator<Item = (u32, &'a [String], &'a [String])>,
    state: &Path,
    own_pid: u32,
) -> Vec<Blocker> {
    let mut found = Vec::new();
    for (pid, args, environ) in rows {
        let is_tool = args
            .first()
            .and_then(|program| Path::new(program).file_name())
            .is_some_and(|name| name == "ix-build");
        if pid == own_pid || !is_tool {
            continue;
        }
        if store_of(args, environ).is_none_or(|store| {
            crate::writable::resolved(&store) != crate::writable::resolved(state)
        }) {
            continue;
        }
        let Some(subcommand) = args
            .iter()
            .skip(1)
            .find(|arg| LIVE_SUBCOMMANDS.contains(&arg.as_str()))
        else {
            continue;
        };
        found.push(Blocker {
            pid,
            subcommand: subcommand.clone(),
        });
    }
    found.sort_by_key(|blocker| blocker.pid);
    found
}

fn live_blockers(state: &Path) -> Vec<Blocker> {
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_environ(UpdateKind::Always),
    );
    let text = |parts: &[std::ffi::OsString]| -> Vec<String> {
        parts
            .iter()
            .map(|part| part.to_string_lossy().into_owned())
            .collect()
    };
    let rows: Vec<(u32, Vec<String>, Vec<String>)> = system
        .processes()
        .iter()
        .map(|(pid, process)| (pid.as_u32(), text(process.cmd()), text(process.environ())))
        .collect();
    blockers(
        rows.iter()
            .map(|(pid, args, environ)| (*pid, args.as_slice(), environ.as_slice())),
        state,
        std::process::id(),
    )
}

/// Archive directory name for a UTC instant: `YYYYmmddTHHMMSSZ`.
pub(crate) fn archive_name(unix_seconds: i64) -> Result<String> {
    chrono::DateTime::from_timestamp(unix_seconds, 0)
        .map(|time| time.format("%Y%m%dT%H%M%SZ").to_string())
        .ok_or_else(|| Error::new(ErrorCode::State, "clock is outside the supported range"))
}

/// Move `state` to `archive_root/<stamp>` and create an empty store at `state`.
/// Refuses while `blockers` is non-empty.
pub(crate) fn run(
    state: &Path,
    archive_root: &Path,
    unix_seconds: i64,
    blockers: &[Blocker],
) -> Result<Report> {
    if !blockers.is_empty() {
        let listing = blockers
            .iter()
            .map(|blocker| format!("{} ({})", blocker.pid, blocker.subcommand))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Error::new(
            ErrorCode::State,
            format!(
                "reset refused: live ix-build processes hold leases or workers: pids {listing}; stop them and retry"
            ),
        ));
    }
    let archive = archive_root.join(archive_name(unix_seconds)?);
    if archive.exists() {
        return Err(Error::new(
            ErrorCode::State,
            format!(
                "archive {} already exists; retry in a second",
                archive.display()
            ),
        ));
    }
    crate::writable::private_directory(archive_root)?;
    match std::fs::rename(state, &archive) {
        Ok(()) => {}
        // Nothing to archive: an empty store is all that is needed.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(Error::new(
                ErrorCode::State,
                format!(
                    "cannot archive store {} to {}: {error}",
                    state.display(),
                    archive.display()
                ),
            ));
        }
    }
    crate::writable::private_directory(state)?;
    Ok(Report {
        archive,
        store: state.to_owned(),
    })
}

/// Run a reset of `state` against the live process table.
pub(crate) fn reset(state: &Path, archive_root: &Path) -> Result<Report> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let seconds = i64::try_from(now.as_secs())
        .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    run(state, archive_root, seconds, &live_blockers(state))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    #[test]
    fn live_workers_watchdogs_and_runs_block_but_other_stores_and_tools_do_not() {
        let state = Path::new("/home/u/.ix/ix-build/state");
        let worker = argv(&[
            "/bin/ix-build",
            "--state",
            "/home/u/.ix/ix-build/state",
            "worker",
            "r1",
            "1",
        ]);
        let watchdog = argv(&["ix-build", "watchdog", "r1", "1"]);
        let home = argv(&["HOME=/home/u"]);
        let other_home = argv(&["HOME=/home/other"]);
        let environment_store = argv(&[
            "HOME=/home/other",
            "IX_BUILD_STATE=/home/u/.ix/ix-build/state",
        ]);
        let none: Vec<String> = Vec::new();
        let by_environment = argv(&["ix-build", "run", "--", "true"]);
        let elsewhere = argv(&["ix-build", "wait", "r9"]);
        let other_store = argv(&["ix-build", "--state", "/elsewhere", "worker", "r2", "1"]);
        let status = argv(&["ix-build", "status"]);
        let unrelated = argv(&["cargo", "worker"]);
        let own = argv(&["ix-build", "run", "--", "true"]);
        let rows = [
            (10, worker.as_slice(), none.as_slice()),
            (11, watchdog.as_slice(), home.as_slice()),
            (12, other_store.as_slice(), home.as_slice()),
            (13, status.as_slice(), home.as_slice()),
            (14, unrelated.as_slice(), home.as_slice()),
            (15, own.as_slice(), home.as_slice()),
            (16, by_environment.as_slice(), environment_store.as_slice()),
            (17, elsewhere.as_slice(), other_home.as_slice()),
        ];
        let found = blockers(rows, state, 15);
        assert_eq!(
            found,
            vec![
                Blocker {
                    pid: 10,
                    subcommand: "worker".into()
                },
                Blocker {
                    pid: 11,
                    subcommand: "watchdog".into()
                },
                Blocker {
                    pid: 16,
                    subcommand: "run".into()
                },
            ]
        );
    }

    #[test]
    fn reset_refuses_and_lists_pids_without_touching_the_store() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path().join("state");
        std::fs::create_dir(&state)?;
        std::fs::write(state.join("state.json"), b"{}")?;
        let blocker = [Blocker {
            pid: 4242,
            subcommand: "worker".into(),
        }];
        let error = run(&state, &root.path().join("archive"), 0, &blocker)
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "reset ran with live blockers"))?;
        assert!(error.message.contains("4242"), "{}", error.message);
        assert!(state.join("state.json").exists());
        assert!(!root.path().join("archive").exists());
        Ok(())
    }

    #[test]
    fn reset_archives_every_member_and_leaves_an_empty_store() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path().join("state");
        std::fs::create_dir(&state)?;
        std::fs::write(state.join("state.json"), b"not json at all")?;
        std::fs::write(state.join("metrics.json"), b"{}")?;
        let report = run(&state, &root.path().join("archive"), 1_764_806_400, &[])?;
        assert_eq!(
            report.archive,
            root.path().join("archive").join("20251204T000000Z")
        );
        assert!(report.archive.join("state.json").exists());
        assert!(report.archive.join("metrics.json").exists());
        assert_eq!(std::fs::read_dir(&state)?.count(), 0);
        Ok(())
    }
}
