// SPDX-License-Identifier: MIT
//! Retain fast nested systemd scope outcomes before their launcher exits.

use std::ffi::{OsStr, OsString};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::error::{Error, ErrorCode, Result};
use crate::model::{Phase, RequestId};
use crate::process::Processes;
use crate::store::Store;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Evidence {
    pub scope: String,
    pub memory_max: Option<u64>,
    pub memory_peak: Option<u64>,
    #[serde(default)]
    pub oom_kill_count: u64,
}

/// Install a request-local PATH entry; the host installation stays untouched.
/// Implements: FR-005-AC-4.
pub(crate) fn prepare(
    store: &Store,
    id: &RequestId,
    command: &mut Command,
    explicit: Option<&Path>,
) -> Result<()> {
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let current_exe = std::env::current_exe()?;
    let Some(real) = selected_real(&path, &current_exe, explicit)? else {
        return Ok(());
    };
    let directory = shim_directory(store, id);
    match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {
            std::os::unix::fs::symlink(std::env::current_exe()?, directory.join("systemd-run"))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let paths = std::iter::once(directory).chain(std::env::split_paths(&path));
    command
        .env(
            "PATH",
            std::env::join_paths(paths).map_err(|e| Error::new(ErrorCode::State, e.to_string()))?,
        )
        .env("IX_BUILD_REAL_SYSTEMD_RUN", real);
    Ok(())
}

pub(crate) fn shim_directory(store: &Store, id: &RequestId) -> PathBuf {
    store
        .path
        .join(format!("{}.scope-tools", id.0.replace(':', "-")))
}

pub(crate) fn find_real(path: &OsStr, current_exe: &Path) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join("systemd-run"))
        .filter_map(|path| path.canonicalize().ok())
        .filter(|path| path != current_exe && path.file_name() != Some(OsStr::new("ix-build")))
        .find(|path| {
            std::fs::metadata(path)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

fn selected_real(
    path: &OsStr,
    current_exe: &Path,
    explicit: Option<&Path>,
) -> Result<Option<PathBuf>> {
    match explicit {
        Some(path) => {
            let real = path.canonicalize()?;
            if real == current_exe {
                return Err(Error::new(
                    ErrorCode::State,
                    "explicit systemd-run resolves to ix-build",
                ));
            }
            Ok(Some(real))
        }
        None => Ok(find_real(path, current_exe)),
    }
}

/// Transparent launcher except for retaining the result of local user scopes.
/// Implements: FR-005-AC-4, FR-005-AC-7.
pub(crate) fn run(arguments: &[OsString]) -> Result<i32> {
    let real = std::env::var_os("IX_BUILD_REAL_SYSTEMD_RUN")
        .ok_or_else(|| Error::new(ErrorCode::State, "real systemd-run unavailable"))?;
    let args = arguments.get(1..).unwrap_or_default();
    // Remote/system scopes do not belong to this user's manager.
    let Some(options) = scope_options(args) else {
        return Err(Command::new(real).args(args).exec().into());
    };
    let state = PathBuf::from(
        std::env::var_os("IX_BUILD_LEASE_STATE")
            .ok_or_else(|| Error::new(ErrorCode::State, "scope lease state unavailable"))?,
    );
    let config = PathBuf::from(
        std::env::var_os("IX_BUILD_CONFIG")
            .ok_or_else(|| Error::new(ErrorCode::State, "scope lease policy unavailable"))?,
    );
    let id = RequestId(
        std::env::var("IX_BUILD_REQUEST_ID")
            .map_err(|e| Error::new(ErrorCode::State, e.to_string()))?,
    );
    let store = Store::open(&state, &config)?;
    store.transaction(|state, _| {
        let request = state.find(&id)?;
        if request.phase != Phase::Running
            || !request
                .lease_record
                .as_ref()
                .and_then(|r| r.command.as_ref())
                .is_some_and(|root| Processes::read().command_descendant(root, std::process::id()))
        {
            return Err(Error::new(
                ErrorCode::State,
                "nested scope outside live command tree",
            ));
        }
        Ok(())
    })?;
    let scope = match &options.unit {
        Some(scope) => scope.clone(),
        None => format!("ix-build-nested-{}.scope", crate::store::random_id()?),
    };
    let controller = Path::new(&real)
        .parent()
        .map(|p| p.join("systemctl"))
        .filter(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        });
    let mut command = Command::new(real);
    if options.unit.is_none() {
        command.arg(format!("--unit={scope}"));
    }
    // A unique retained description binds even very short-lived units to this
    // launch. Scope units do not expose a retained Leader PID on all systemd
    // versions. Preserve caller prose and add the request/attempt identity.
    let marker = format!(
        "[ix-build request={} attempt={}]",
        id.0,
        crate::store::random_id()?
    );
    let description = format!(
        "{marker} {}",
        options.description.as_deref().unwrap_or("nested scope")
    );
    // Keep a small parent inside the nested scope. Older systemd releases
    // collect an OOM'ed scope as successful, losing both Result and MemoryMax.
    // The parent reads the kernel counters before the cgroup disappears.
    let saved = shim_directory(&store, &id).join(format!("{}.json", crate::store::random_id()?));
    let helper = std::env::current_exe()?;
    command
        .args(&args[..options.options_end])
        .arg(format!("--description={description}"))
        .arg("--")
        .arg(helper)
        .args(["scope-command", "--evidence"])
        .arg(&saved);
    if options.require_memory_cap {
        command.arg("--require-memory-cap");
    }
    let mut child = command
        .arg("--")
        .args(&args[options.command_start..])
        .spawn()?;
    let mut status = child.wait()?;
    let retained = match std::fs::read(&saved) {
        Ok(bytes) => {
            let evidence: crate::scope_command::OomEvidence = serde_json::from_slice(&bytes)?;
            std::fs::remove_file(&saved)?;
            status = evidence.command_status()?;
            (evidence.oom_kill_count > 0).then_some(Evidence {
                scope: scope.clone(),
                memory_max: evidence.memory_max_bytes,
                memory_peak: evidence.memory_peak_bytes,
                oom_kill_count: evidence.oom_kill_count,
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    // A reused explicit unit name cannot supply evidence for another attempt.
    let evidence = retained.or_else(|| {
        let output = crate::runtime::scope_result_output(&scope, controller.as_deref())?;
        oom_evidence(&scope, &marker, &String::from_utf8_lossy(&output.stdout))
    });
    if let Some(evidence) = evidence {
        let directory = state.join(format!("{}.scope-evidence", id.0));
        std::fs::create_dir_all(&directory)?;
        crate::writable::publish_file(
            &directory.join(format!("{}.json", crate::store::random_id()?)),
            &serde_json::to_vec(&evidence)?,
            false,
        )?;
    }
    if let Some(signal) = status.signal() {
        signal_hook::low_level::emulate_default_handler(signal)?;
    }
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
}

fn oom_evidence(scope: &str, marker: &str, text: &str) -> Option<Evidence> {
    if !text
        .lines()
        .any(|line| line.starts_with(&format!("Description={marker} ")))
        || !text.lines().any(|line| line == "Result=oom-kill")
    {
        return None;
    }
    let value = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|n| *n != u64::MAX)
    };
    Some(Evidence {
        scope: scope.to_owned(),
        memory_max: value("MemoryMax="),
        memory_peak: value("MemoryPeak="),
        oom_kill_count: 0,
    })
}

// Unknown options pass through untouched. Never interpret workload arguments as
// launcher options; systemd-run stops option processing at the command.
#[derive(Debug, PartialEq)]
struct ScopeOptions {
    unit: Option<String>,
    description: Option<String>,
    command_start: usize,
    options_end: usize,
    require_memory_cap: bool,
}

/// Implements: FR-005-AC-4.
fn scope_options(input: &[OsString]) -> Option<ScopeOptions> {
    let mut args = input.iter();
    let (mut user, mut scope, mut unit, mut description) = (false, false, None, None);
    let mut command_start = input.len();
    let mut options_end = input.len();
    let mut require_memory_cap = false;
    while let Some(argument) = args.next() {
        let text = argument.to_str()?;
        if text == "--" {
            command_start = input.len() - args.len();
            options_end = command_start - 1;
            break;
        }
        if !text.starts_with('-') {
            command_start = input.len() - args.len() - 1;
            options_end = command_start;
            break;
        }
        let (key, attached) = text
            .split_once('=')
            .map_or((text, None), |(k, v)| (k, Some(v)));
        match key {
            "--user" => user = true,
            "--scope" => scope = true,
            "--unit"
            | "-u"
            | "--property"
            | "-p"
            | "--description"
            | "--slice"
            | "--expand-environment"
            | "--service-type"
            | "--uid"
            | "--gid"
            | "--nice"
            | "--working-directory"
            | "--setenv"
            | "-E"
            | "--path-property"
            | "--socket-property"
            | "--timer-property"
            | "--on-active"
            | "--on-boot"
            | "--on-startup"
            | "--on-unit-active"
            | "--on-unit-inactive"
            | "--on-calendar" => {
                let value = match attached {
                    Some(value) => value,
                    None => args.next()?.to_str()?,
                };
                if matches!(key, "--unit" | "-u") {
                    unit = Some(if value.ends_with(".scope") {
                        value.to_owned()
                    } else {
                        format!("{value}.scope")
                    });
                }
                if key == "--description" {
                    description = Some(value.to_owned());
                }
                if matches!(key, "--property" | "-p")
                    && let Some(maximum) = value.strip_prefix("MemoryMax=")
                {
                    require_memory_cap = !matches!(maximum, "" | "infinity" | "max");
                }
            }
            "--no-ask-password" | "--slice-inherit" | "--send-sighup" | "--same-dir" | "-d"
            | "--quiet" | "-q" | "--wait" => {}
            _ => return None,
        }
    }
    (user && scope && command_start < input.len()).then_some(ScopeOptions {
        unit,
        description,
        command_start,
        options_end,
        require_memory_cap,
    })
}

pub(crate) fn invoked_as_shim(arguments: &[OsString]) -> bool {
    arguments
        .first()
        .is_some_and(|arg| Path::new(arg).file_name() == Some(OsStr::new("systemd-run")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Provenance: SWM-590. Trace: FR-005-AC-4
    #[test]
    fn options_stop_at_the_workload_and_preserve_passthrough() {
        let options =
            |args: &[&str]| scope_options(&args.iter().map(OsString::from).collect::<Vec<_>>());
        assert_eq!(options(&["--", "/bin/echo", "--user", "--scope"]), None);
        assert_eq!(
            options(&["--user", "--scope", "/bin/program", "--unit=payload"]),
            Some(ScopeOptions {
                unit: None,
                description: None,
                command_start: 2,
                options_end: 2,
                require_memory_cap: false,
            })
        );
        assert_eq!(
            options(&[
                "--user",
                "--scope",
                "-p",
                "MemoryMax=64M",
                "--unit=actual",
                "--",
                "echo",
                "--unit=payload"
            ]),
            Some(ScopeOptions {
                unit: Some("actual.scope".into()),
                description: None,
                command_start: 6,
                options_end: 5,
                require_memory_cap: true,
            })
        );
        assert_eq!(
            options(&["--user", "--scope", "--description", "--", "/bin/workload"]),
            Some(ScopeOptions {
                unit: None,
                description: Some("--".into()),
                command_start: 4,
                options_end: 4,
                require_memory_cap: false,
            })
        );
        assert_eq!(
            options(&["--user", "--scope", "--host=remote", "true"]),
            None
        );
        assert_eq!(
            options(&["--user", "--scope", "--future-option", "true"]),
            None
        );
    }

    /// Provenance: SWM-590. Trace: FR-005-AC-4
    #[test]
    fn real_launcher_resolution_skips_an_inherited_shim() -> Result<()> {
        let root = tempfile::tempdir()?;
        let shim = root.path().join("shim");
        let real = root.path().join("real");
        std::fs::create_dir(&shim)?;
        std::fs::create_dir(&real)?;
        let exe = std::env::current_exe()?;
        std::os::unix::fs::symlink(&exe, shim.join("systemd-run"))?;
        std::os::unix::fs::symlink("/bin/true", real.join("systemd-run"))?;
        let path = std::env::join_paths([shim, real])
            .map_err(|e| Error::new(ErrorCode::State, e.to_string()))?;
        assert_eq!(
            find_real(&path, &exe),
            Some(Path::new("/bin/true").canonicalize()?)
        );
        assert!(
            selected_real(&path, &exe, Some(&root.path().join("missing/systemd-run"))).is_err()
        );
        assert_eq!(
            selected_real(OsStr::new(""), &exe, Some(Path::new("/bin/true")))?,
            Some(Path::new("/bin/true").canonicalize()?)
        );
        Ok(())
    }

    /// Provenance: SWM-590. Trace: FR-005-AC-4
    #[test]
    fn reused_unit_name_cannot_supply_another_attempts_result() {
        let output = "Description=[request-A attempt-1] caller prose\nResult=oom-kill\nMemoryMax=67108864\nMemoryPeak=68000000\n";
        assert!(oom_evidence("same.scope", "[request-A attempt-2]", output).is_none());
        assert!(
            oom_evidence(
                "same.scope",
                "[request-A attempt-1]",
                &output.replace("oom-kill", "success")
            )
            .is_none()
        );
        let actual = oom_evidence("same.scope", "[request-A attempt-1]", output);
        assert!(actual.is_some_and(|e| e.scope == "same.scope"
            && e.memory_max == Some(67108864)
            && e.memory_peak == Some(68000000)));
    }
}
