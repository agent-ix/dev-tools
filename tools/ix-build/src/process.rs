// SPDX-License-Identifier: MIT
//! Process identity and conservative recovery of isolated supervisor groups.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use nix::sys::signal::{Signal, killpg};
use nix::unistd::{Pid, getpgid};
use sysinfo::{ProcessRefreshKind, ProcessStatus, RefreshKind, System};

use crate::error::{Error, ErrorCode, Result};
use crate::model::{ProcessIdentity, RequestId};

mod memory;

/// Read the unconverted Linux kernel birth token. comm may contain ')' or spaces.
/// Implements: FR-005-AC-4. Provenance: SWM-622.
pub(crate) fn start_ticks_at(root: &std::path::Path, pid: u32) -> Option<u64> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(root.join(pid.to_string()).join("stat"))
        .ok()?
        .take(16_385)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 16_384 {
        return None;
    }
    let command_end = bytes.iter().rposition(|byte| *byte == b')')?;
    let field = bytes
        .get(command_end + 1..)?
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty())
        .nth(19)?; // stat field 22, after pid and (comm).
    std::str::from_utf8(field).ok()?.parse().ok()
}

/// Tokens read before a sysinfo census fence PID reuse while collecting metadata.
pub(crate) fn birth_ticks() -> BTreeMap<u32, u64> {
    if !cfg!(target_os = "linux") {
        return BTreeMap::new();
    }
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            Some((pid, start_ticks_at(std::path::Path::new("/proc"), pid)?))
        })
        .collect()
}

pub(crate) fn stable_start_ticks(before: &BTreeMap<u32, u64>, pid: u32) -> Option<u64> {
    let ticks = *before.get(&pid)?;
    (start_ticks_at(std::path::Path::new("/proc"), pid) == Some(ticks)).then_some(ticks)
}

pub(crate) fn boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub(crate) fn pid_namespace() -> Result<Option<String>> {
    if cfg!(target_os = "linux") {
        Ok(Some(
            std::fs::read_link("/proc/self/ns/pid")?
                .to_string_lossy()
                .into_owned(),
        ))
    } else {
        Ok(None)
    }
}

pub(crate) struct NamespaceSnapshot {
    namespaces: BTreeSet<String>,
    complete: bool,
}

impl NamespaceSnapshot {
    pub(crate) fn alive(&self, namespace: &str) -> Option<bool> {
        if self.namespaces.contains(namespace) {
            Some(true)
        } else if self.complete {
            Some(false)
        } else {
            None
        }
    }
}

#[cfg(test)]
fn namespace_alive_at(root: &std::path::Path, namespace: &str) -> Result<bool> {
    namespaces_at(root)?
        .alive(namespace)
        .ok_or_else(|| Error::new(ErrorCode::State, "PID namespace liveness is unknown"))
}

pub(crate) fn namespaces_at(root: &std::path::Path) -> Result<NamespaceSnapshot> {
    use std::os::unix::fs::{DirEntryExt, MetadataExt};
    // Every live foreign PID namespace has its original PID 1. Unlike ns/pid,
    // status/NSpid is readable for other users' non-dumpable host processes.
    // Host tasks and non-init members cannot hide a foreign namespace's init.
    // An init cannot be replaced: its exit kills the namespace's members.
    let mut incomplete = false;
    let mut namespaces = BTreeSet::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
            continue;
        }
        let listed_inode = entry.ino();
        let foreign_init = std::fs::read_to_string(entry.path().join("status"))
            .ok()
            .and_then(|status| {
                let values = status
                    .lines()
                    .find_map(|line| line.strip_prefix("NSpid:"))?
                    .split_whitespace()
                    .map(str::parse::<u32>)
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .ok()?;
                (!values.is_empty() && values.iter().all(|pid| *pid > 0))
                    .then(|| values.len() > 1 && values.last() == Some(&1))
            });
        let gone = || {
            !entry.path().exists()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .parse::<i32>()
                    .is_ok_and(|pid| {
                        getpgid(Some(Pid::from_raw(pid))) == Err(nix::errno::Errno::ESRCH)
                    })
        };
        let observed = std::fs::read_link(entry.path().join("ns/pid"));
        match observed {
            Ok(value) => {
                namespaces.insert(value.to_string_lossy().into_owned());
            }
            Err(_) => {
                if foreign_init != Some(false) && !gone() {
                    incomplete = true;
                }
            }
        }
        match std::fs::metadata(entry.path()) {
            Ok(metadata) if metadata.ino() == listed_inode => {}
            _ => {
                if foreign_init != Some(false) && !gone() {
                    incomplete = true;
                }
            }
        }
    }
    Ok(NamespaceSnapshot {
        namespaces,
        complete: !incomplete,
    })
}

pub(crate) fn watchdog_memory_metric() -> crate::model::MemoryMetric {
    if cfg!(target_os = "linux") {
        crate::model::MemoryMetric::PssAnon
    } else {
        crate::model::MemoryMetric::Rss
    }
}

pub(crate) fn owned_child_exited(child: &std::process::Child) -> Result<bool> {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    // NOWAIT pins the PID until cleanup/reaping; procfs argv visibility is not
    // required to establish ownership of a direct Child handle.
    waitid(
        WaitId::Pid(Pid::from_child(child)),
        WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
    )
    .map(|status| status.is_some())
    .map_err(|error| Error::new(ErrorCode::Io, error.to_string()))
}

pub(crate) fn child_is_owned(child: &std::process::Child) -> Result<bool> {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    match waitid(
        WaitId::Pid(Pid::from_child(child)),
        WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
    ) {
        Ok(_) => Ok(true),
        Err(rustix::io::Errno::CHILD) => Ok(false),
        Err(error) => Err(Error::new(ErrorCode::Io, error.to_string())),
    }
}

/// Only a kernel ESRCH result proves that no process can still fork in a group.
/// Permission errors and reused group IDs retain occupancy conservatively.
pub(crate) fn group_absent(group: u32) -> bool {
    i32::try_from(group).ok().is_some_and(|group| {
        group > 0 && killpg(Pid::from_raw(group), None) == Err(nix::errno::Errno::ESRCH)
    })
}

pub(crate) struct Processes {
    rows: BTreeMap<u32, Row>,
    complete: bool,
}

struct Row {
    start: u64,
    start_ticks: Option<u64>,
    group: Option<u32>,
    parent: Option<u32>,
    memory_bytes: u64,
    arguments: Vec<String>,
    zombie: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdentityState {
    Matching,
    Absent,
    Different,
    Unavailable,
}

impl Processes {
    /// Verify a caller belongs to the live command tree, including its birth identity.
    /// Implements: FR-005-AC-4. Provenance: SWM-380B.
    pub(crate) fn command_descendant(&self, root: &ProcessIdentity, mut pid: u32) -> bool {
        if self.rows.get(&root.pid).is_none_or(|row| {
            root.birth_matches(row.start, row.start_ticks) != Some(true) || row.zombie
        }) {
            return false;
        }
        for _ in 0..self.rows.len() {
            if pid == root.pid {
                return true;
            }
            let Some(parent) = self.rows.get(&pid).and_then(|row| row.parent) else {
                return false;
            };
            pid = parent;
        }
        false
    }

    pub(crate) fn self_identity() -> Result<ProcessIdentity> {
        Self::read_workers(&[])
            .member_identity(std::process::id())
            .ok_or_else(|| Error::new(ErrorCode::State, "cannot verify launcher identity"))
    }
    #[cfg(test)]
    pub(crate) fn test_snapshot(
        rows: impl IntoIterator<Item = (ProcessIdentity, u32, Vec<String>)>,
    ) -> Self {
        Self {
            rows: rows
                .into_iter()
                .map(|(identity, group, arguments)| {
                    (
                        identity.pid,
                        Row {
                            start: identity.started_seconds,
                            start_ticks: identity.started_ticks,
                            group: Some(group),
                            parent: None,
                            memory_bytes: 0,
                            arguments,
                            zombie: false,
                        },
                    )
                })
                .collect(),
            complete: true,
        }
    }

    pub(crate) fn read() -> Self {
        let births = birth_ticks();
        let system = System::new_with_specifics(
            // Linux tasks share one address space. Including TIDs counts a
            // rustc's memory once per compiler thread instead of once per PID.
            RefreshKind::nothing().with_processes(ProcessRefreshKind::everything().without_tasks()),
        );
        Self::from_system(system, &births)
    }

    pub(crate) fn read_workers(pids: &[u32]) -> Self {
        let births = if cfg!(target_os = "linux") {
            pids.iter()
                .copied()
                .chain([std::process::id()])
                .filter_map(|pid| Some((pid, start_ticks_at(std::path::Path::new("/proc"), pid)?)))
                .collect()
        } else {
            BTreeMap::new()
        };
        let mut pids: Vec<_> = pids.iter().copied().map(sysinfo::Pid::from_u32).collect();
        pids.push(sysinfo::Pid::from_u32(std::process::id()));
        let mut system = System::new();
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&pids),
            true,
            ProcessRefreshKind::everything().without_tasks(),
        );
        Self::from_system(system, &births)
    }

    fn from_system(system: System, births: &BTreeMap<u32, u64>) -> Self {
        let rows: BTreeMap<u32, Row> = system
            .processes()
            .iter()
            .map(|(pid, process)| {
                let number = pid.as_u32();
                let native_group = i32::try_from(number)
                    .ok()
                    .map(|number| getpgid(Some(Pid::from_raw(number))));
                let gone = matches!(native_group, Some(Err(nix::errno::Errno::ESRCH)));
                let group = native_group
                    .and_then(std::result::Result::ok)
                    .and_then(|group| u32::try_from(group.as_raw()).ok());
                (
                    number,
                    Row {
                        start: process.start_time(),
                        start_ticks: stable_start_ticks(births, number),
                        group,
                        parent: process.parent().map(|parent| parent.as_u32()),
                        memory_bytes: process.memory(),
                        arguments: process
                            .cmd()
                            .iter()
                            .map(|arg| arg.to_string_lossy().into_owned())
                            .collect(),
                        zombie: process.status() == ProcessStatus::Zombie || gone,
                    },
                )
            })
            .collect();
        let complete = rows.contains_key(&std::process::id());
        Self { rows, complete }
    }

    pub(crate) fn identity(&self, identity: &ProcessIdentity, id: &RequestId) -> IdentityState {
        self.role_identity(identity, id, "worker", identity.pid)
    }

    pub(crate) fn role_identity(
        &self,
        identity: &ProcessIdentity,
        id: &RequestId,
        role: &str,
        group: u32,
    ) -> IdentityState {
        if !self.complete {
            return IdentityState::Unavailable;
        }
        let Some(row) = self.rows.get(&identity.pid) else {
            return IdentityState::Absent;
        };
        if row.zombie {
            return IdentityState::Absent;
        }
        if row.arguments.is_empty() || row.group.is_none() {
            return IdentityState::Unavailable;
        }
        let Some(birth_matches) = identity.birth_matches(row.start, row.start_ticks) else {
            return IdentityState::Unavailable;
        };
        if birth_matches
            && row.group == Some(group)
            && row.arguments.iter().any(|argument| argument == &id.0)
            && row.arguments.iter().any(|argument| argument == role)
        {
            IdentityState::Matching
        } else {
            IdentityState::Different
        }
    }

    /// Describe failed identity reads without exposing command arguments.
    pub(crate) fn identity_detail(&self, identity: &ProcessIdentity) -> String {
        let row = self.rows.get(&identity.pid);
        let resources = identity_resources_at(std::path::Path::new("/proc"), identity.pid);
        format!(
            "pid={} expected_birth={} observed_birth={:?} expected_ticks={:?} observed_ticks={:?} group={:?} command_readable={} census_complete={} {resources}",
            identity.pid,
            identity.started_seconds,
            row.map(|row| row.start),
            identity.started_ticks,
            row.and_then(|row| row.start_ticks),
            row.and_then(|row| row.group),
            row.is_some_and(|row| !row.arguments.is_empty()),
            self.complete
        )
    }

    pub(crate) fn current(&self) -> Result<ProcessIdentity> {
        self.current_member(std::process::id())
    }

    pub(crate) fn current_member(&self, group: u32) -> Result<ProcessIdentity> {
        let pid = std::process::id();
        let row = self
            .rows
            .get(&pid)
            .ok_or_else(|| Error::new(ErrorCode::State, "cannot verify supervisor identity"))?;
        if row.group != Some(group) {
            return Err(Error::new(
                ErrorCode::State,
                "supervisor must own an isolated process group",
            ));
        }
        self.member_identity(pid)
            .ok_or_else(|| Error::new(ErrorCode::State, "cannot verify supervisor birth token"))
    }

    /// Provenance: SWM-412. Trace: FR-005-AC-4
    pub(crate) fn memory_unavailable_detail(&self, root: Option<&ProcessIdentity>) -> String {
        if cfg!(target_os = "linux") {
            return memory::read(
                std::path::Path::new("/proc"),
                root.map_or(std::process::id(), |r| r.pid),
            )
            .err()
            .map_or_else(
                || "command-tree process census or birth identity unavailable".into(),
                |error| error.to_string(),
            );
        }
        if !self.complete {
            return "process table unavailable: cannot enumerate command descendants (check sandbox visibility)".into();
        }
        let pid = root.map_or(std::process::id(), |r| r.pid);
        format!(
            "process RSS interface unavailable for command pid={pid} or its descendants (check sandbox visibility)"
        )
    }

    pub(crate) fn can_sample_memory(&self) -> bool {
        self.can_sample_memory_at(std::path::Path::new("/proc"))
    }

    fn can_sample_memory_at(&self, proc_root: &std::path::Path) -> bool {
        self.complete
            && (!cfg!(target_os = "linux")
                || memory::read(proc_root, std::process::id()).is_ok_and(|value| value.is_some()))
    }

    pub(crate) fn group_has_live_members(&self, group: u32, excluding: Option<u32>) -> bool {
        self.group_has_live_members_excluding(group, excluding.as_slice())
    }

    pub(crate) fn group_has_live_members_excluding(&self, group: u32, excluding: &[u32]) -> bool {
        if !self.complete {
            return true;
        }
        self.rows.iter().any(|(pid, row)| {
            (row.group == Some(group) || row.group.is_none())
                && !row.zombie
                && !excluding.contains(pid)
        })
    }

    pub(crate) fn member_identity(&self, pid: u32) -> Option<ProcessIdentity> {
        let row = self.rows.get(&pid).filter(|row| !row.zombie)?;
        if cfg!(target_os = "linux") && row.start_ticks.is_none() {
            return None;
        }
        Some(ProcessIdentity {
            pid,
            started_seconds: row.start,
            started_ticks: row.start_ticks,
        })
    }

    pub(crate) fn birth_identity_absent(&self, identity: &ProcessIdentity) -> bool {
        self.birth_identity_absent_with(identity, |pid| {
            i32::try_from(pid).is_ok_and(|pid| {
                pid > 0
                    && nix::sys::signal::kill(Pid::from_raw(pid), None)
                        == Err(nix::errno::Errno::ESRCH)
            })
        })
    }

    fn birth_identity_absent_with(
        &self,
        identity: &ProcessIdentity,
        kernel_absent: impl FnOnce(u32) -> bool,
    ) -> bool {
        if !self.complete {
            return false;
        }
        match self.rows.get(&identity.pid) {
            Some(row) => {
                row.zombie || identity.birth_matches(row.start, row.start_ticks) == Some(false)
            }
            None => kernel_absent(identity.pid),
        }
    }

    pub(crate) fn command_memory_sample(
        &self,
        root: &ProcessIdentity,
    ) -> Option<crate::model::MemorySample> {
        self.command_memory_sample_result(root).ok()
    }

    pub(crate) fn command_memory_sample_result(
        &self,
        root: &ProcessIdentity,
    ) -> Result<crate::model::MemorySample> {
        self.command_memory_sample_at(root, std::path::Path::new("/proc"))
    }

    /// Implements: FR-005-AC-4. Provenance: SWM-380B.
    fn command_memory_sample_at(
        &self,
        root: &ProcessIdentity,
        proc_root: &std::path::Path,
    ) -> Result<crate::model::MemorySample> {
        use crate::model::MemoryMetric;
        let Some(root_row) = self.rows.get(&root.pid) else {
            return Err(Error::new(
                ErrorCode::State,
                format!(
                    "command-tree root missing from process census pid={}",
                    root.pid
                ),
            ));
        };
        if root.birth_matches(root_row.start, root_row.start_ticks) != Some(true) {
            return Err(Error::new(
                ErrorCode::State,
                format!(
                    "command-tree root birth identity changed or unavailable pid={} expected={} observed={} expected_ticks={:?} observed_ticks={:?}",
                    root.pid,
                    root.started_seconds,
                    root_row.start,
                    root.started_ticks,
                    root_row.start_ticks
                ),
            ));
        }
        let mut measurements = BTreeMap::new();
        let mut failures = Vec::new();
        let mut sample = self
            .command_memory_sample_with(root, watchdog_memory_metric(), |pid, row| {
                let measured = if cfg!(target_os = "linux") {
                    memory::read(proc_root, pid)
                } else {
                    Ok(Some((row.memory_bytes, MemoryMetric::Rss)))
                };
                match measured {
                    Ok(Some((bytes, metric))) => {
                        measurements.insert(pid, metric);
                        Some(bytes)
                    }
                    Ok(None) => Some(0), // Exited since the census: no address space remains.
                    Err(error) => {
                        failures.push(error.to_string());
                        Some(0) // Keep readable members enforcing their cap this poll.
                    }
                }
            })
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::State,
                    format!("command-tree memory sum unavailable root_pid={}", root.pid),
                )
            })?;
        if measurements.is_empty() && !failures.is_empty() {
            return Err(Error::new(ErrorCode::State, failures.join("; ")));
        }
        sample.contributors.retain_mut(|row| {
            row.metric = measurements.get(&row.pid).copied();
            row.metric.is_some()
        });
        // Keep aggregate wire spellings readable by already-running older workers.
        // Exact accounting for each process lives in its optional contributor metric.
        if measurements
            .values()
            .any(|metric| *metric != MemoryMetric::PssAnon)
        {
            sample.metric = MemoryMetric::Rss;
        }
        Ok(sample)
    }

    /// Diagnostic total RSS, independent from anonymous memory enforcement.
    pub(crate) fn command_rss_bytes(&self, root: &ProcessIdentity) -> Option<u64> {
        if !self.complete {
            return None;
        }
        self.command_memory_sample_with(root, crate::model::MemoryMetric::Rss, |_, row| {
            Some(row.memory_bytes)
        })
        .map(|sample| sample.bytes)
    }

    /// Implements: FR-005-AC-4. Provenance: SWM-380B.
    fn command_memory_sample_with(
        &self,
        root: &ProcessIdentity,
        metric: crate::model::MemoryMetric,
        mut memory: impl FnMut(u32, &Row) -> Option<u64>,
    ) -> Option<crate::model::MemorySample> {
        let row = self.rows.get(&root.pid)?;
        if root.birth_matches(row.start, row.start_ticks) != Some(true) {
            return None;
        }
        let mut members = BTreeSet::from([root.pid]);
        let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (pid, row) in &self.rows {
            if let Some(parent) = row.parent {
                children.entry(parent).or_default().push(*pid);
            }
        }
        let mut pending: Vec<_> = members.iter().copied().collect();
        while let Some(parent) = pending.pop() {
            for child in children.get(&parent).into_iter().flatten() {
                if members.insert(*child) {
                    pending.push(*child);
                }
            }
        }
        let mut total = 0_u64;
        let mut contributors = Vec::new();
        for (pid, row) in &self.rows {
            if members.contains(pid) && !row.zombie {
                let bytes = memory(*pid, row)?;
                total = total.checked_add(bytes)?;
                contributors.push(crate::model::ProcessMemory {
                    pid: *pid,
                    bytes,
                    metric: Some(metric),
                });
            }
        }
        Some(crate::model::MemorySample {
            bytes: total,
            metric,
            contributors,
        })
    }

    pub(crate) fn signal_member_owned(
        &self,
        identity: &ProcessIdentity,
        id: &RequestId,
        role: &str,
        group: u32,
        signal: Signal,
    ) -> Result<()> {
        let own_group = group == identity.pid
            && u32::try_from(nix::unistd::getpgrp().as_raw()).ok() == Some(group);
        if identity.pid != std::process::id()
            || (!own_group
                && self.role_identity(identity, id, role, group) != IdentityState::Matching)
        {
            return Err(Error::new(
                ErrorCode::State,
                "process identity unverified; refusing group signal",
            ));
        }
        // The current process pins its own PID/PGID even if procfs stops
        // exposing argv. Losing that visibility must not disable cleanup.
        let pid = i32::try_from(group)
            .map_err(|_| Error::new(ErrorCode::State, "process ID out of range"))?;
        killpg(Pid::from_raw(pid), signal)
            .map_err(|error| Error::new(ErrorCode::Io, format!("group signal failed: {error}")))
    }

    pub(crate) fn group_memory_events_files(&self, group: u32) -> BTreeSet<PathBuf> {
        self.group_memory_events_files_with(group, cgroup_memory_events_file)
    }

    pub(crate) fn command_memory_events_files(&self, root: &ProcessIdentity) -> BTreeSet<PathBuf> {
        if !self.complete {
            return BTreeSet::new();
        }
        let inherited = cgroup_memory_events_file(std::process::id());
        self.command_memory_sample_with(root, crate::model::MemoryMetric::Rss, |_, row| {
            Some(row.memory_bytes)
        })
        .into_iter()
        .flat_map(|sample| sample.contributors)
        .filter_map(|row| cgroup_memory_events_file(row.pid))
        .filter(|path| Some(path) != inherited.as_ref())
        .collect()
    }

    fn group_memory_events_files_with(
        &self,
        group: u32,
        mut events_file: impl FnMut(u32) -> Option<PathBuf>,
    ) -> BTreeSet<PathBuf> {
        if !self.complete {
            return BTreeSet::new();
        }
        // The watchdog remains outside the lease's systemd scope. Its inherited
        // cgroup can contain old or unrelated OOM counters from the outer lane.
        let inherited = events_file(group);
        self.rows
            .iter()
            .filter(|(_, row)| row.group == Some(group) && !row.zombie)
            .filter_map(|(pid, _)| events_file(*pid))
            .filter(|path| Some(path) != inherited.as_ref())
            .collect()
    }
}

fn identity_resources_at(root: &std::path::Path, pid: u32) -> String {
    if !cfg!(target_os = "linux") {
        return "namespace=platform-native errno=unavailable (native process census)".into();
    }
    let directory = root.join(pid.to_string());
    let namespace = std::fs::read_link(directory.join("ns/pid"))
        .map(|path| path.display().to_string())
        .unwrap_or_else(|error| format!("unreadable errno={:?} ({error})", error.raw_os_error()));
    let reads: Vec<_> = ["stat", "cmdline"]
        .into_iter()
        .map(|name| match std::fs::read(directory.join(name)) {
            Ok(bytes) => format!("{name}_bytes={} errno=none", bytes.len()),
            Err(error) => format!(
                "{name}=unreadable errno={:?} ({error})",
                error.raw_os_error()
            ),
        })
        .collect();
    format!("namespace={namespace} {}", reads.join(" "))
}

#[cfg(test)]
fn anonymous_memory_bytes(proc_root: &std::path::Path, pid: u32) -> Option<u64> {
    memory::read(proc_root, pid)
        .ok()
        .map(|value| value.map_or(0, |(bytes, _)| bytes))
}

fn exited_process_memory(proc_root: &std::path::Path, pid: u32) -> Option<u64> {
    exited_process_memory_with(proc_root, pid, |pid| {
        i32::try_from(pid).is_ok_and(|native| {
            getpgid(Some(Pid::from_raw(native))) == Err(nix::errno::Errno::ESRCH)
        })
    })
}

fn exited_process_memory_with(
    proc_root: &std::path::Path,
    pid: u32,
    is_gone: impl FnOnce(u32) -> bool,
) -> Option<u64> {
    if let Ok(stat) = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat"))
        && stat
            .rsplit_once(')')
            .and_then(|(_, tail)| tail.split_whitespace().next())
            .is_some_and(|state| matches!(state, "Z" | "X"))
    {
        return Some(0);
    }
    is_gone(pid).then_some(0)
}

pub(crate) fn cgroup_memory_events_file(pid: u32) -> Option<PathBuf> {
    let membership = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let relative = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?;
    Some(
        std::path::Path::new("/sys/fs/cgroup")
            .join(relative.trim_start_matches('/'))
            .join("memory.events"),
    )
}

pub(crate) fn oom_kill_count_from_file(path: &std::path::Path) -> Option<u64> {
    let events = std::fs::read_to_string(path).ok()?;
    parse_oom_kill_count(&events)
}

fn parse_oom_kill_count(events: &str) -> Option<u64> {
    events.lines().find_map(|line| {
        let (name, value) = line.split_once(char::is_whitespace)?;
        (name == "oom_kill")
            .then(|| value.trim().parse().ok())
            .flatten()
    })
}

#[cfg(test)]
mod tests {
    fn regression_drifting_timestamp_snapshot() -> Result<(Processes, ProcessIdentity)> {
        let root = ProcessIdentity {
            pid: 16,
            started_seconds: 1_796_001_224,
            started_ticks: Some(123_456),
        };
        let mut processes =
            Processes::test_snapshot([(root.clone(), 16, vec!["worker".into(), "token".into()])]);
        let row = processes
            .rows
            .get_mut(&16)
            .ok_or_else(|| Error::new(ErrorCode::State, "fixture root missing"))?;
        row.start += 1;
        row.memory_bytes = 4096;
        Ok((processes, root))
    }

    /// Trace: FR-005-AC-4. Provenance: SWM-622.
    #[test]
    fn swm622_birth_ticks_survive_one_second_epoch_drift() -> Result<()> {
        let (processes, root) = regression_drifting_timestamp_snapshot()?;
        assert_eq!(
            processes.role_identity(&root, &RequestId("token".into()), "worker", 16),
            IdentityState::Matching
        );
        assert!(!processes.birth_identity_absent_with(&root, |_| false));
        assert!(processes.command_descendant(&root, 16));
        assert_eq!(processes.command_rss_bytes(&root), Some(4096));
        Ok(())
    }

    /// Trace: FR-005-AC-4. Provenance: SWM-622.
    #[test]
    fn swm622_tick_identity_rejects_same_second_pid_reuse_and_retains_unknown() -> Result<()> {
        let (mut processes, root) = regression_drifting_timestamp_snapshot()?;
        let id = RequestId("token".into());
        let row = processes
            .rows
            .get_mut(&16)
            .ok_or_else(|| Error::new(ErrorCode::State, "fixture root missing"))?;
        row.start = root.started_seconds;
        row.start_ticks = Some(123_457);
        assert_eq!(processes.identity(&root, &id), IdentityState::Different);
        assert!(!processes.command_descendant(&root, 16));
        assert_eq!(processes.command_rss_bytes(&root), None);
        assert!(processes.birth_identity_absent_with(&root, |_| false));
        processes
            .rows
            .get_mut(&16)
            .ok_or_else(|| Error::new(ErrorCode::State, "fixture root missing"))?
            .start_ticks = None;
        assert_eq!(processes.identity(&root, &id), IdentityState::Unavailable);
        assert!(!processes.birth_identity_absent_with(&root, |_| false));
        assert!(processes.group_has_live_members(16, None));
        Ok(())
    }

    /// Trace: FR-005-AC-4. Provenance: SWM-622.
    #[test]
    fn swm622_raw_proc_ticks_and_eight_memory_polls_ignore_epoch_drift() -> Result<()> {
        let root_dir = tempfile::tempdir()?;
        let directory = root_dir.path().join("16");
        std::fs::create_dir(&directory)?;
        // Linux stat's comm is parenthesized and can itself contain ')'.
        let stat = format!("16 (cargo ) worker) S {}123456 0 0", "0 ".repeat(18));
        std::fs::write(directory.join("stat"), stat)?;
        assert_eq!(start_ticks_at(root_dir.path(), 16), Some(123_456));
        std::fs::write(directory.join("status"), "RssAnon: 4 kB\n")?;
        let (processes, root) = regression_drifting_timestamp_snapshot()?;
        for _ in 0..8 {
            if cfg!(target_os = "linux") {
                let sample = processes.command_memory_sample_at(&root, root_dir.path())?;
                assert_eq!(sample.bytes, 4096);
                assert_eq!(sample.contributors[0].pid, 16);
            } else {
                assert_eq!(processes.command_rss_bytes(&root), Some(4096));
            }
        }
        for invalid in ["16 (bad) S", "16 (bad) S invalid", "16 no terminator"] {
            std::fs::write(directory.join("stat"), invalid)?;
            assert_eq!(start_ticks_at(root_dir.path(), 16), None);
        }
        std::fs::remove_file(directory.join("stat"))?;
        assert_eq!(start_ticks_at(root_dir.path(), 16), None);
        Ok(())
    }

    /// Real sysinfo conversion under a private btime mount; no host clock changes.
    /// Trace: FR-005-AC-4. Provenance: SWM-622.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "Linux bwrap btime fault-injection lane; run explicitly"]
    fn swm622_sysinfo_btime_shift_preserves_kernel_identity() -> Result<()> {
        const ENV: &str = "IX_BUILD_SWM622_BTIME_FIXTURE";
        if let Some(path) = std::env::var_os(ENV) {
            let old = Processes::self_identity()?;
            assert!(old.started_ticks.is_some());
            std::fs::write(path, "btime 1795826447\n")?;
            let new = Processes::self_identity()?;
            assert_eq!(new.started_seconds, old.started_seconds + 1);
            assert_eq!(new.started_ticks, old.started_ticks);
            assert_eq!(old, new);
            assert!(Processes::read().command_rss_bytes(&old).is_some());
            eprintln!("btime injection: before={old:?} after={new:?}");
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let stat = root.path().join("stat");
        std::fs::write(&stat, "btime 1795826446\n")?;
        let output = std::process::Command::new("bwrap")
            .args(["--die-with-parent", "--ro-bind", "/", "/", "--bind"])
            .arg(root.path())
            .arg(root.path())
            .args([
                "--unshare-user",
                "--unshare-pid",
                "--proc",
                "/proc",
                "--ro-bind",
            ])
            .arg(&stat)
            .arg("/proc/stat")
            .arg("--")
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                "process::tests::swm622_sysinfo_btime_shift_preserves_kernel_identity",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ENV, &stat)
            .output()?;
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        eprintln!("{}", String::from_utf8_lossy(&output.stderr));
        Ok(())
    }

    /// Trace: FR-005-AC-4. Provenance: SWM-570.
    #[cfg(target_os = "linux")]
    #[test]
    fn fake_proc_identity_diagnostics_keep_namespace_and_errno() -> Result<()> {
        let root = tempfile::tempdir()?;
        let task = root.path().join("77");
        std::fs::create_dir_all(task.join("ns"))?;
        std::os::unix::fs::symlink("pid:[fixture]", task.join("ns/pid"))?;
        std::fs::write(task.join("stat"), "fake-stat")?;
        // A directory makes cmdline fail even when the test user is privileged.
        std::fs::create_dir(task.join("cmdline"))?;
        let detail = identity_resources_at(root.path(), 77);
        assert!(detail.contains("namespace=pid:[fixture]"), "{detail}");
        assert!(detail.contains("stat_bytes=9 errno=none"), "{detail}");
        assert!(
            detail.contains("cmdline=unreadable errno=Some(21)"),
            "{detail}"
        );
        Ok(())
    }

    /// Provenance: SWM-400. Trace: FR-005-AC-4
    #[test]
    fn missing_client_row_requires_kernel_absence_not_visibility_loss() {
        let client = crate::model::ProcessIdentity {
            pid: 42,
            started_seconds: 7,
            started_ticks: None,
        };
        let snapshot = super::Processes::test_snapshot(vec![]);
        assert!(!snapshot.birth_identity_absent_with(&client, |_| false));
        assert!(snapshot.birth_identity_absent_with(&client, |_| true));
        let reused = super::Processes::test_snapshot(vec![(
            crate::model::ProcessIdentity {
                pid: 42,
                started_seconds: 8,
                started_ticks: None,
            },
            42,
            vec!["unrelated".into()],
        )]);
        assert!(reused.birth_identity_absent_with(&client, |_| false));
    }
    use super::*;

    /// Trace: FR-005-AC-4
    #[test]
    fn namespace_scan_distinguishes_live_extinct_and_unverifiable() -> Result<()> {
        let root = tempfile::tempdir()?;
        let ns = root.path().join("11/ns");
        std::fs::create_dir_all(&ns)?;
        std::os::unix::fs::symlink("pid:[host]", ns.join("pid"))?;
        assert!(namespace_alive_at(root.path(), "pid:[host]")?);
        assert!(!namespace_alive_at(root.path(), "pid:[extinct]")?);
        std::fs::create_dir(root.path().join("22"))?;
        assert!(namespace_alive_at(root.path(), "pid:[extinct]").is_err());
        assert!(namespace_alive_at(root.path(), "pid:[host]")?);
        Ok(())
    }

    /// Provenance: SWM-421. Trace: FR-005-AC-4
    #[test]
    fn host_tasks_without_readable_namespace_links_cannot_hide_a_foreign_namespace() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("11"))?;
        std::fs::write(
            root.path().join("11/status"),
            "Name:\thost-root\nNSpid:\t11\n",
        )?;
        std::fs::create_dir_all(root.path().join("22/ns"))?;
        std::fs::write(
            root.path().join("22/status"),
            "Name:\tnamespace-init\nNSpid:\t22\t1\n",
        )?;
        std::os::unix::fs::symlink("pid:[live]", root.path().join("22/ns/pid"))?;
        assert_eq!(namespaces_at(root.path())?.alive("pid:[dead]"), Some(false));
        assert_eq!(namespaces_at(root.path())?.alive("pid:[live]"), Some(true));
        std::fs::remove_file(root.path().join("22/ns/pid"))?;
        assert_eq!(namespaces_at(root.path())?.alive("pid:[dead]"), None);
        Ok(())
    }

    /// Provenance: SWM-380. Trace: FR-005-AC-4
    #[cfg(target_os = "linux")]
    #[test]
    fn process_snapshot_counts_a_threaded_address_space_once() -> Result<()> {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let child_barrier = barrier.clone();
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let tid = nix::unistd::gettid().as_raw();
            let _ = send.send(tid);
            child_barrier.wait();
        });
        let tid = receive
            .recv()
            .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
        let processes = Processes::read();
        barrier.wait();
        worker
            .join()
            .map_err(|_| Error::new(ErrorCode::State, "thread fixture panicked"))?;
        assert!(processes.rows.contains_key(&std::process::id()));
        assert!(!processes.rows.contains_key(
            &u32::try_from(tid).map_err(|error| Error::new(ErrorCode::State, error.to_string()))?
        ));
        Ok(())
    }

    /// Provenance: SWM-379. Trace: FR-005-AC-4
    #[test]
    fn scope_events_exclude_the_watchdogs_inherited_cgroup() {
        let processes = Processes::test_snapshot([
            (
                ProcessIdentity {
                    pid: 77,
                    started_seconds: 1,
                    started_ticks: None,
                },
                77,
                vec![],
            ),
            (
                ProcessIdentity {
                    pid: 78,
                    started_seconds: 1,
                    started_ticks: None,
                },
                77,
                vec![],
            ),
            (
                ProcessIdentity {
                    pid: 79,
                    started_seconds: 1,
                    started_ticks: None,
                },
                79,
                vec![],
            ),
        ]);
        let files = processes.group_memory_events_files_with(77, |pid| match pid {
            77 => Some("/sys/fs/cgroup/session.scope/memory.events".into()),
            78 => Some("/sys/fs/cgroup/run-u123.scope/memory.events".into()),
            79 => Some("/sys/fs/cgroup/run-u456.scope/memory.events".into()),
            _ => None,
        });
        assert_eq!(
            files,
            BTreeSet::from([PathBuf::from("/sys/fs/cgroup/run-u123.scope/memory.events")])
        );
    }

    /// Provenance: SWM-380B. Trace: FR-005-AC-4
    #[test]
    fn nested_ix_build_invocation_stays_in_command_tree_when_an_outside_process_is_missing()
    -> Result<()> {
        let command = ProcessIdentity {
            pid: 77,
            started_seconds: 1,
            started_ticks: None,
        };
        let nested = ProcessIdentity {
            pid: 78,
            started_seconds: 1,
            started_ticks: None,
        };
        let outside = ProcessIdentity {
            pid: 88,
            started_seconds: 1,
            started_ticks: None,
        };
        let mut processes = Processes::test_snapshot([
            (command.clone(), 77, vec!["cargo".into()]),
            (nested.clone(), 77, vec!["ix-build".into(), "run".into()]),
            (outside, 88, vec!["unrelated".into()]),
        ]);
        // Model a global census failure caused by a process outside this tree.
        processes.complete = false;
        processes
            .rows
            .get_mut(&nested.pid)
            .ok_or_else(|| Error::new(ErrorCode::State, "nested invocation fixture missing"))?
            .parent = Some(command.pid);
        assert!(processes.command_descendant(&command, nested.pid));
        for identity in [&command, &nested] {
            processes
                .rows
                .get_mut(&identity.pid)
                .ok_or_else(|| Error::new(ErrorCode::State, "command fixture missing"))?
                .memory_bytes = 1_048_576;
        }
        let proc_root = tempfile::tempdir()?;
        for identity in [&command, &nested] {
            let process_dir = proc_root.path().join(identity.pid.to_string());
            std::fs::create_dir(&process_dir)?;
            std::fs::write(process_dir.join("smaps_rollup"), "Pss_Anon: 1024 kB\n")?;
        }

        let sample = processes.command_memory_sample_at(&command, proc_root.path())?;
        assert_eq!(sample.bytes, 2_097_152);
        assert_eq!(sample.contributors.len(), 2);
        assert_eq!(sample.contributors[0].pid, command.pid);
        assert_eq!(sample.contributors[1].pid, nested.pid);

        let mut request =
            crate::metrics::tests::request(1, "fixture".into(), crate::model::Phase::Running);
        crate::watchdog::observe_memory_sample(&mut request, sample, 1_048_576);
        assert_eq!(request.stop, Some(crate::model::StopReason::MemoryCap));
        Ok(())
    }

    /// Trace: FR-005-AC-4
    #[test]
    fn unavailable_process_population_never_proves_group_exit() {
        let processes = Processes {
            rows: BTreeMap::new(),
            complete: false,
        };
        assert!(processes.group_has_live_members(77, None));
        assert_eq!(
            processes.identity(
                &ProcessIdentity {
                    pid: 77,
                    started_seconds: 1,
                    started_ticks: None,
                },
                &RequestId("token".into())
            ),
            IdentityState::Unavailable
        );
    }

    /// Trace: FR-005-AC-4
    #[test]
    fn reused_pid_never_authorizes_a_signal_or_claims_exit() {
        let processes = Processes {
            complete: true,
            rows: BTreeMap::from([(
                77,
                Row {
                    start: 100,
                    start_ticks: None,
                    parent: None,
                    group: Some(77),
                    memory_bytes: 4_096,
                    arguments: vec!["unrelated".into()],
                    zombie: false,
                },
            )]),
        };
        let identity = ProcessIdentity {
            pid: 77,
            started_seconds: 100,
            started_ticks: None,
        };
        let id = RequestId("secret-token".into());
        assert_eq!(processes.identity(&identity, &id), IdentityState::Different);
        assert!(processes.group_has_live_members(77, None));
        assert_eq!(
            processes
                .signal_member_owned(&identity, &id, "worker", identity.pid, Signal::SIGTERM)
                .map_err(|error| error.code),
            Err(ErrorCode::State)
        );
    }

    #[test]
    fn rss_fallback_counts_only_the_command_tree_not_its_shared_group() {
        let processes = Processes {
            complete: true,
            rows: BTreeMap::from([
                (
                    77,
                    Row {
                        start: 1,
                        start_ticks: None,
                        group: Some(77),
                        memory_bytes: 100,
                        parent: None,
                        arguments: vec!["watchdog".into()],
                        zombie: false,
                    },
                ),
                (
                    78,
                    Row {
                        start: 1,
                        start_ticks: None,
                        group: Some(77),
                        memory_bytes: 600,
                        parent: None,
                        arguments: vec!["cargo".into()],
                        zombie: false,
                    },
                ),
                (
                    79,
                    Row {
                        start: 1,
                        start_ticks: None,
                        group: Some(77),
                        memory_bytes: 900,
                        parent: None,
                        arguments: vec!["unrelated".into()],
                        zombie: false,
                    },
                ),
            ]),
        };
        assert_eq!(
            processes
                .command_memory_sample_with(
                    &ProcessIdentity {
                        pid: 78,
                        started_seconds: 1,
                        started_ticks: None,
                    },
                    crate::model::MemoryMetric::Rss,
                    |_, row| Some(row.memory_bytes)
                )
                .map(|sample| sample.bytes),
            Some(600)
        );
    }

    /// Provenance: SWM-380. Trace: FR-005-AC-4
    #[test]
    fn linux_anonymous_accounting_excludes_shared_file_and_tmpfs_mappings() -> Result<()> {
        let root = tempfile::tempdir()?;
        let parent_pid = std::process::id();
        let child_pid = u32::try_from(nix::unistd::getppid().as_raw())
            .map_err(|error| Error::new(ErrorCode::State, error.to_string()))?;
        for pid in [parent_pid, child_pid] {
            let directory = root.path().join(pid.to_string());
            std::fs::create_dir(&directory)?;
            std::fs::write(
                directory.join("stat"),
                format!("{pid} (live fixture) R 77 77 77\n"),
            )?;
            std::fs::write(
                directory.join("smaps_rollup"),
                "Rss: 1000 kB\nPss: 600 kB\nPss_Anon: 100 kB\nPss_File: 200 kB\nPss_Shmem: 300 kB\n",
            )?;
        }
        let mut processes = Processes::test_snapshot([
            (
                ProcessIdentity {
                    pid: parent_pid,
                    started_seconds: 1,
                    started_ticks: None,
                },
                77,
                vec![],
            ),
            (
                ProcessIdentity {
                    pid: child_pid,
                    started_seconds: 1,
                    started_ticks: None,
                },
                77,
                vec![],
            ),
        ]);
        if let Some(descendant) = processes.rows.get_mut(&child_pid) {
            descendant.parent = Some(parent_pid);
            descendant.group = Some(child_pid);
        } else {
            return Err(Error::new(ErrorCode::State, "descendant fixture missing"));
        }
        assert_eq!(
            processes
                .command_memory_sample_with(
                    &ProcessIdentity {
                        pid: parent_pid,
                        started_seconds: 1,
                        started_ticks: None,
                    },
                    crate::model::MemoryMetric::PssAnon,
                    |pid, _| anonymous_memory_bytes(root.path(), pid)
                )
                .map(|sample| sample.bytes),
            Some(204_800)
        );
        std::fs::write(
            root.path()
                .join(parent_pid.to_string())
                .join("smaps_rollup"),
            "Rss: 999999 kB\nPss_Anon: invalid kB\n",
        )?;
        assert_eq!(
            processes
                .command_memory_sample_with(
                    &ProcessIdentity {
                        pid: parent_pid,
                        started_seconds: 1,
                        started_ticks: None,
                    },
                    crate::model::MemoryMetric::PssAnon,
                    |pid, _| anonymous_memory_bytes(root.path(), pid)
                )
                .map(|sample| sample.bytes),
            None
        );
        Ok(())
    }

    /// Provenance: SWM-392. Trace: FR-005-AC-4
    #[test]
    fn child_becoming_a_zombie_during_memory_sampling_does_not_fail_live_cargo() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cargo = ProcessIdentity {
            pid: 78,
            started_seconds: 1,
            started_ticks: None,
        };
        // Use an existing PID so ESRCH alone cannot hide this race.
        let rustc = std::process::id();
        std::fs::create_dir(root.path().join("78"))?;
        std::fs::write(root.path().join("78/smaps_rollup"), "Pss_Anon: 100 kB\n")?;
        std::fs::create_dir(root.path().join(rustc.to_string()))?;
        std::fs::write(
            root.path().join(rustc.to_string()).join("stat"),
            format!("{rustc} (rustc) Z 78 77 77\n"),
        )?;
        let mut processes = Processes::test_snapshot([
            (cargo.clone(), 77, vec!["cargo".into()]),
            (
                ProcessIdentity {
                    pid: rustc,
                    started_seconds: 1,
                    started_ticks: None,
                },
                77,
                vec!["rustc".into()],
            ),
        ]);
        processes
            .rows
            .get_mut(&rustc)
            .ok_or_else(|| Error::new(ErrorCode::State, "fixture child missing"))?
            .parent = Some(78);
        let sample = processes.command_memory_sample_with(
            &cargo,
            crate::model::MemoryMetric::PssAnon,
            |pid, _| anonymous_memory_bytes(root.path(), pid),
        );
        assert_eq!(sample.map(|sample| sample.bytes), Some(102_400));
        std::fs::write(
            root.path().join(rustc.to_string()).join("stat"),
            format!("{rustc} (rustc) R 78 77 77\n"),
        )?;
        assert_eq!(
            anonymous_memory_bytes(root.path(), rustc),
            None,
            "a live unreadable task must remain unknown"
        );
        Ok(())
    }

    /// Provenance: SWM-394. Trace: FR-005-AC-4
    #[test]
    fn empty_smaps_from_an_exiting_child_is_not_lost_supervision() -> Result<()> {
        let root = tempfile::tempdir()?;
        let pid = std::process::id();
        let path = root.path().join(pid.to_string());
        std::fs::create_dir(&path)?;
        std::fs::write(
            path.join("stat"),
            format!("{pid} (compiler child) Z 78 77 77\n"),
        )?;
        std::fs::write(path.join("smaps_rollup"), "")?;
        assert_eq!(
            anonymous_memory_bytes(root.path(), pid),
            Some(0),
            "an empty successful read from a zombie must not invalidate its live parent's memory cap"
        );
        std::fs::write(
            path.join("stat"),
            format!("{pid} (compiler child) R 78 77 77\n"),
        )?;
        assert_eq!(
            anonymous_memory_bytes(root.path(), pid),
            None,
            "an unreadable live child must remain unavailable"
        );
        Ok(())
    }

    /// Provenance: SWM-394. Trace: FR-005-AC-4
    #[test]
    fn esrch_from_a_still_running_task_means_its_address_space_is_gone() -> Result<()> {
        let root = tempfile::tempdir()?;
        let pid = std::process::id();
        let path = root.path().join(pid.to_string());
        std::fs::create_dir(&path)?;
        // Native reproduction: the task remains R with vsize/RSS0 after
        // exiting its mm, before becoming Z or losing its PID/group.
        std::fs::write(path.join("stat"), format!("{pid} (true) R 78 77 77\n"))?;
        let value = memory::read_with(root.path(), pid, |_| {
            Err(std::io::Error::from_raw_os_error(
                nix::errno::Errno::ESRCH as i32,
            ))
        });
        assert_eq!(value?, None);
        let denied = memory::read_with(root.path(), pid, |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert!(
            denied.is_err(),
            "an unreadable live address space must remain unavailable"
        );
        Ok(())
    }

    /// Provenance: SWM-394. Trace: FR-005-AC-4
    #[test]
    fn task_disappearing_after_a_running_stat_is_rechecked_by_the_kernel_probe() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("23");
        std::fs::create_dir(&path)?;
        std::fs::write(path.join("stat"), "23 (short lived) R 8 11 11\n")?;
        assert_eq!(
            exited_process_memory_with(root.path(), 23, |_| true),
            Some(0)
        );
        assert_eq!(exited_process_memory_with(root.path(), 23, |_| false), None);
        Ok(())
    }

    /// Provenance: SWM-394. Trace: FR-005-AC-4
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "native Linux procfs/PID-namespace churn lane"]
    fn namespace_local_memory_sampling_survives_short_lived_children() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let root = Processes::self_identity()?;
        let done = Arc::new(AtomicBool::new(false));
        let finished = done.clone();
        let child_thread = std::thread::spawn(move || -> std::io::Result<()> {
            let result = (|| {
                for _ in 0..2000 {
                    std::process::Command::new("/usr/bin/true").status()?;
                }
                Ok(())
            })();
            finished.store(true, Ordering::Relaxed);
            result
        });
        let mut failed = None;
        let mut samples = 0;
        while !done.load(Ordering::Relaxed) {
            let processes = Processes::read();
            let sample =
                processes.command_memory_sample_with(&root, watchdog_memory_metric(), |pid, _| {
                    let value = anonymous_memory_bytes(std::path::Path::new("/proc"), pid);
                    if value.is_none() {
                        eprintln!(
                            "failed memory pid={pid} stat={:?} smaps={:?}",
                            std::fs::read_to_string(format!("/proc/{pid}/stat")),
                            std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
                        );
                    }
                    value
                });
            if sample.is_none() {
                failed = Some(format!(
                    "root={root:?}, observed={:?}",
                    processes.rows.get(&root.pid).map(|row| row.start)
                ));
                break;
            }
            samples += 1;
        }
        child_thread
            .join()
            .map_err(|_| Error::new(ErrorCode::State, "churn fixture panicked"))??;
        assert!(failed.is_none(), "{failed:?}");
        assert!(samples > 0);
        Ok(())
    }

    /// Provenance: SWM-392. Trace: FR-005-AC-4
    #[cfg(target_os = "linux")]
    #[test]
    fn kernel_zombie_smaps_error_does_not_abort_the_outer_cargo_tree() -> Result<()> {
        use std::process::{Command, Stdio};
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let processes = Processes::read();
        let root = processes
            .member_identity(std::process::id())
            .ok_or_else(|| Error::new(ErrorCode::State, "fixture parent missing"))?;
        assert!(processes.member_identity(child.id()).is_some());
        drop(child.stdin.take());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !owned_child_exited(&child)? {
            if std::time::Instant::now() >= deadline {
                child.kill()?;
                child.wait()?;
                return Err(Error::new(
                    ErrorCode::State,
                    "fixture did not become a zombie",
                ));
            }
            std::thread::yield_now();
        }
        let sample = processes.command_memory_sample(&root);
        assert!(child.wait()?.success());
        assert!(
            sample.is_some(),
            "a dead compiler child must contribute zero, not terminate its live parent"
        );
        Ok(())
    }

    #[test]
    fn cgroup_oom_kill_event_is_distinguished_from_a_manual_signal() {
        assert_eq!(
            parse_oom_kill_count("low 0\nhigh 0\nmax 1\noom 1\noom_kill 1\n"),
            Some(1)
        );
        assert_eq!(
            parse_oom_kill_count("low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\n"),
            Some(0)
        );
        assert_eq!(parse_oom_kill_count("low 0\nmax 1\n"), None);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod memory_tree_tests {
    use super::*;
    use crate::model::MemoryMetric;

    /// Provenance: SWM-554 (1), (2), (3). Trace: FR-005-AC-4
    #[cfg(target_os = "linux")]
    #[test]
    fn partial_tree_preserves_readable_bytes_and_per_process_metrics() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let parent = std::process::id();
        let child = u32::try_from(nix::unistd::getppid().as_raw())
            .map_err(|e| Error::new(ErrorCode::State, e.to_string()))?;
        let identity = ProcessIdentity {
            pid: parent,
            started_seconds: 1,
            started_ticks: None,
        };
        let mut processes = Processes::test_snapshot([
            (identity.clone(), parent, vec![]),
            (
                ProcessIdentity {
                    pid: child,
                    started_seconds: 1,
                    started_ticks: None,
                },
                parent,
                vec![],
            ),
        ]);
        processes
            .rows
            .get_mut(&child)
            .ok_or_else(|| Error::new(ErrorCode::State, "missing child"))?
            .parent = Some(parent);
        for pid in [parent, child] {
            let path = directory.path().join(pid.to_string());
            std::fs::create_dir(&path)?;
            std::fs::write(path.join("stat"), format!("{pid} (live) R 1 1 1\n"))?;
        }
        std::fs::write(
            directory
                .path()
                .join(parent.to_string())
                .join("smaps_rollup"),
            "Pss_Anon: 100 kB\n",
        )?;
        let status = directory.path().join(child.to_string()).join("status");
        std::fs::write(&status, "RssAnon: 200 kB\nVmRSS: 900 kB\n")?;
        let sample = processes.command_memory_sample_at(&identity, directory.path())?;
        assert_eq!(sample.bytes, 307_200);
        assert_eq!(sample.metric, MemoryMetric::Rss);
        let wire = serde_json::to_value(&sample)?;
        assert_eq!(wire["metric"], "rss");
        assert!(
            wire["contributors"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["metric"] == "rss_anon"))
        );
        assert_eq!(sample.contributors.len(), 2);
        assert_eq!(
            sample
                .contributors
                .iter()
                .find(|r| r.pid == child)
                .and_then(|r| r.metric),
            Some(MemoryMetric::RssAnon)
        );
        std::fs::remove_file(status)?;
        let partial = processes.command_memory_sample_at(&identity, directory.path())?;
        assert_eq!(partial.bytes, 102_400);
        assert_eq!(partial.metric, MemoryMetric::PssAnon);
        assert_eq!(partial.contributors.len(), 1);
        std::fs::remove_file(
            directory
                .path()
                .join(parent.to_string())
                .join("smaps_rollup"),
        )?;
        let error = processes
            .command_memory_sample_at(&identity, directory.path())
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "expected no measurement"))?;
        assert!(error.message.contains(&format!("pid={child}")));
        assert!(error.message.contains(&format!("pid={parent}")));
        Ok(())
    }
}
