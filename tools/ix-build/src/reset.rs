// SPDX-License-Identifier: MIT
//! `ix-build reset`: archive the queue and start an empty one.
//!
//! This is the one recovery path for a store the scheduler cannot use. It never
//! parses the store, so it works on a store that is corrupt, partial or from
//! another schema. Host-level members (policy audit trail, host namespace marker,
//! lock files) are not queue state: reset leaves them where they are.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use ix_trace_rs::implements;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use crate::error::{Error, ErrorCode, Result};

/// Subcommands whose processes hold a lease, a worker claim or a watchdog, or
/// write the store in a loop or once.
const LIVE_SUBCOMMANDS: [&str; 14] = [
    "worker",
    "watchdog",
    "run",
    "wait",
    "worktree-run",
    "scheduler",
    "probe-batch",
    "recover",
    "cancel",
    "queue",
    "install-tools",
    "submit",
    "prune",
    "notify",
];

/// Members that prove the directory is an ix-build store.
const STORE_MARKERS: [&str; 6] = [
    "state.json",
    "snapshot.json",
    "initialized.json",
    "metrics.json",
    "lock",
    "admission.lock",
];

/// One live process that blocks a reset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Blocker {
    pub pid: u32,
    pub subcommand: String,
}

/// Outcome of a completed reset.
#[derive(Debug, serde::Serialize)]
pub(crate) struct Report {
    /// Where the previous queue now lives; null when the store held no queue.
    pub archive: Option<PathBuf>,
    /// The new, empty store.
    pub store: PathBuf,
}

/// The store a process uses: its `--state`, else `IX_BUILD_STATE`, else the default
/// under its `HOME`. `None` means the process may use any store.
fn store_of(args: &[String], environ: &[String]) -> Option<PathBuf> {
    let from_environ = |name: &str| {
        environ
            .iter()
            .find_map(|entry| entry.strip_prefix(name)?.strip_prefix('='))
            .map(PathBuf::from)
    };
    let mut index = 1;
    while index < args.len() {
        let arg = &args[index];
        if let Some(path) = arg.strip_prefix("--state=") {
            return Some(PathBuf::from(path));
        }
        if arg == "--state" {
            return args.get(index + 1).map(PathBuf::from);
        }
        index += 1;
    }
    from_environ("IX_BUILD_STATE")
        .or_else(|| from_environ("HOME").map(|home| home.join(".ix/ix-build/state")))
}

/// The subcommand at its argv position: the first argument after the global flags.
fn subcommand_of(args: &[String]) -> Option<&str> {
    let mut index = 1;
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            "--state" | "--config" => index += 2,
            flag if flag.starts_with("--state=") || flag.starts_with("--config=") => index += 1,
            flag if flag.starts_with('-') => index += 1,
            name => return Some(name),
        }
    }
    None
}

/// Pick the blocking processes out of `(pid, argv, environ)` rows for the store at `state`.
/// A process whose store cannot be determined is treated as possibly using it.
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
        if let Some(store) = store_of(args, environ)
            && crate::writable::resolved(&store) != crate::writable::resolved(state)
        {
            continue;
        }
        let Some(subcommand) = subcommand_of(args).filter(|name| LIVE_SUBCOMMANDS.contains(name))
        else {
            continue;
        };
        found.push(Blocker {
            pid,
            subcommand: subcommand.to_owned(),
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

fn refused(message: String) -> Error {
    Error::new(ErrorCode::State, format!("reset refused: {message}"))
}

/// Move the queue members of `state` to `<state parent>/archive/<UTC>/`, which is
/// on the store's own filesystem, so the move is a rename. Refuses while
/// `blockers` is non-empty, while an install journal exists, while the store
/// locks are held, and for any directory that is not an ix-build store.
#[implements("FR-005-AC-4")]
pub(crate) fn run(state: &Path, unix_seconds: i64, blockers: &[Blocker]) -> Result<Report> {
    if !blockers.is_empty() {
        let listing = blockers
            .iter()
            .map(|blocker| format!("{} ({})", blocker.pid, blocker.subcommand))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(refused(format!(
            "live ix-build processes hold leases or workers: pids {listing}; stop them and retry"
        )));
    }
    let members = match fs::symlink_metadata(state) {
        Ok(_) => {
            let state = crate::writable::private_directory(state)?;
            if state.join(crate::writable::INSTALL_JOURNAL).exists() {
                return Err(refused(format!(
                    "{} holds an unfinished install; run `ix-build install-tools` to roll it back first",
                    state.display()
                )));
            }
            let names = fs::read_dir(&state)?
                .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
                .collect::<std::io::Result<Vec<_>>>()?;
            if !names.is_empty()
                && !names
                    .iter()
                    .any(|name| STORE_MARKERS.contains(&name.as_str()))
            {
                return Err(refused(format!(
                    "{} is not an ix-build store (no state.json, snapshot.json or lock file); nothing was moved",
                    state.display()
                )));
            }
            Some((state, names))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let Some((state, names)) = members else {
        return Ok(Report {
            archive: None,
            store: crate::writable::private_directory(state)?,
        });
    };
    let queue: Vec<_> = names
        .into_iter()
        .filter(|name| !crate::writable::is_host_member(name))
        .collect();
    if queue.is_empty() {
        return Ok(Report {
            archive: None,
            store: state,
        });
    }
    // Hold both store locks so no writer commits while the members move.
    let locks = ["admission.lock", "lock"]
        .into_iter()
        .map(|name| {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .mode(0o600)
                .open(state.join(name))?;
            match file.try_lock() {
                Ok(()) => Ok(file),
                Err(std::fs::TryLockError::WouldBlock) => Err(refused(format!(
                    "{} is locked by a running ix-build; stop it and retry",
                    state.join(name).display()
                ))),
                Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
            }
        })
        .collect::<Result<Vec<_>>>()?;
    let parent = state
        .parent()
        .ok_or_else(|| refused(format!("{} has no parent directory", state.display())))?;
    let archive = crate::writable::private_directory(&parent.join("archive"))?
        .join(archive_name(unix_seconds)?);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&archive)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                refused(format!(
                    "archive {} already exists; retry in a second",
                    archive.display()
                ))
            } else {
                error.into()
            }
        })?;
    for name in queue {
        let target = archive.join(&name);
        fs::rename(state.join(&name), &target).map_err(|error| {
            Error::new(
                ErrorCode::State,
                format!(
                    "cannot archive {} to {}: {error}",
                    state.join(&name).display(),
                    target.display()
                ),
            )
        })?;
    }
    drop(locks);
    Ok(Report {
        archive: Some(archive),
        store: state,
    })
}

/// Run a reset of `state` against the live process table.
pub(crate) fn reset(state: &Path) -> Result<Report> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    let seconds = i64::try_from(now.as_secs())
        .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
    run(state, seconds, &live_blockers(state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ix_trace_rs::trace;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    fn private_store(root: &Path) -> Result<PathBuf> {
        crate::writable::private_directory(&root.join("state"))
    }

    #[test]
    #[trace("FR-005-AC-4")]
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
        let equals_form = argv(&[
            "ix-build",
            "--state=/home/u/.ix/ix-build/state",
            "scheduler",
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
        let other_equals = argv(&["ix-build", "--state=/elsewhere", "worker", "r3", "1"]);
        let status = argv(&["ix-build", "status"]);
        let mentions_run = argv(&["ix-build", "status", "run"]);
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
            (18, equals_form.as_slice(), none.as_slice()),
            (19, other_equals.as_slice(), home.as_slice()),
            (20, mentions_run.as_slice(), home.as_slice()),
        ];
        let found: Vec<_> = blockers(rows, state, 15)
            .into_iter()
            .map(|blocker| (blocker.pid, blocker.subcommand))
            .collect();
        assert_eq!(
            found,
            vec![
                (10, "worker".to_owned()),
                (11, "watchdog".to_owned()),
                (16, "run".to_owned()),
                (18, "scheduler".to_owned()),
            ]
        );
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn a_process_whose_store_is_unknown_blocks_the_reset() {
        let state = Path::new("/home/u/.ix/ix-build/state");
        let unreadable = argv(&["ix-build", "worker", "r1", "1"]);
        let none: Vec<String> = Vec::new();
        let found = blockers([(7, unreadable.as_slice(), none.as_slice())], state, 1);
        assert_eq!(
            found,
            vec![Blocker {
                pid: 7,
                subcommand: "worker".into()
            }]
        );
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn reset_refuses_and_lists_pids_without_touching_the_store() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = private_store(root.path())?;
        fs::write(state.join("state.json"), b"{}")?;
        let blocker = [Blocker {
            pid: 4242,
            subcommand: "worker".into(),
        }];
        let error = run(&state, 0, &blocker)
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "reset ran with live blockers"))?;
        assert!(error.message.contains("4242"), "{}", error.message);
        assert!(state.join("state.json").exists());
        assert!(!root.path().join("archive").exists());
        Ok(())
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn reset_archives_the_queue_beside_the_store_and_keeps_host_level_members() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = private_store(root.path())?;
        fs::write(state.join("state.json"), b"not json at all")?;
        fs::write(state.join("metrics.json"), b"{}")?;
        fs::write(state.join("policy-ledger.json"), b"[]")?;
        fs::write(state.join("policy-backup-abc.json"), b"{}")?;
        fs::write(state.join("host-namespace.json"), b"{}")?;
        let report = run(&state, 1_764_806_400, &[])?;
        let archive = state
            .parent()
            .ok_or_else(|| Error::new(ErrorCode::State, "no parent"))?
            .join("archive/20251204T000000Z");
        assert_eq!(report.archive.as_deref(), Some(archive.as_path()));
        assert!(archive.join("state.json").exists());
        assert!(archive.join("metrics.json").exists());
        assert!(!archive.join("policy-ledger.json").exists());
        let mut left: Vec<_> = fs::read_dir(&state)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<_>>()?;
        left.sort();
        assert_eq!(
            left,
            [
                "admission.lock",
                "host-namespace.json",
                "lock",
                "policy-backup-abc.json",
                "policy-ledger.json"
            ]
        );
        Ok(())
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn reset_refuses_a_directory_that_is_not_a_store_and_moves_nothing() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = private_store(root.path())?;
        fs::create_dir(state.join("project"))?;
        fs::write(state.join("notes.txt"), b"keep")?;
        let error = run(&state, 0, &[])
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "moved a non-store directory"))?;
        assert!(
            error.message.contains("not an ix-build store"),
            "{}",
            error.message
        );
        assert!(state.join("project").is_dir());
        assert!(state.join("notes.txt").is_file());
        assert!(!root.path().join("archive").exists());
        Ok(())
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn reset_refuses_while_an_install_journal_exists() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = private_store(root.path())?;
        fs::write(state.join("state.json"), b"{}")?;
        fs::write(state.join(crate::writable::INSTALL_JOURNAL), b"{}")?;
        let error = run(&state, 0, &[])
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "reset ran over an install journal"))?;
        assert!(error.message.contains("install"), "{}", error.message);
        assert!(state.join("state.json").exists());
        Ok(())
    }

    #[test]
    #[trace("FR-005-AC-4")]
    fn reset_refuses_while_a_writer_holds_the_store_lock() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = private_store(root.path())?;
        fs::write(state.join("state.json"), b"{}")?;
        let held = fs::File::create(state.join("lock"))?;
        held.lock()?;
        let error = run(&state, 0, &[])
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "reset ran under a held lock"))?;
        assert!(error.message.contains("locked"), "{}", error.message);
        assert!(state.join("state.json").exists());
        Ok(())
    }
}
