// SPDX-License-Identifier: MIT
//! Per-process Linux memory with conservative procfs fallbacks.

use std::path::Path;

use crate::error::{Error, ErrorCode, Result};
use crate::model::MemoryMetric;

/// None means the process no longer has a live address space, not an unreadable one.
pub(super) fn read(proc_root: &Path, pid: u32) -> Result<Option<(u64, MemoryMetric)>> {
    read_with(proc_root, pid, |path| std::fs::read_to_string(path))
}

pub(super) fn read_with(
    proc_root: &Path,
    pid: u32,
    mut read_file: impl FnMut(&Path) -> std::io::Result<String>,
) -> Result<Option<(u64, MemoryMetric)>> {
    let directory = proc_root.join(pid.to_string());
    let smaps = directory.join("smaps_rollup");
    let smaps_failure = match read_file(&smaps) {
        Ok(contents) => {
            if let Some(bytes) = parse_kib(&contents, "Pss_Anon:") {
                return Ok(Some((bytes, MemoryMetric::PssAnon)));
            }
            "errno=none missing or invalid Pss_Anon".to_owned()
        }
        Err(error) => {
            if error.raw_os_error() == Some(nix::errno::Errno::ESRCH as i32) {
                return Ok(None);
            }
            io_detail(&error)
        }
    };
    let status = directory.join("status");
    let status_failure = match read_file(&status) {
        Ok(contents) => {
            for (field, metric) in [
                ("RssAnon:", MemoryMetric::RssAnon),
                ("VmRSS:", MemoryMetric::Rss),
            ] {
                if let Some(bytes) = parse_kib(&contents, field) {
                    return Ok(Some((bytes, metric)));
                }
            }
            "errno=none missing or invalid RssAnon and VmRSS".to_owned()
        }
        Err(error) => io_detail(&error),
    };
    // Recheck after both reads: exit/exec can race either procfs access.
    if super::exited_process_memory(proc_root, pid).is_some() {
        return Ok(None);
    }
    Err(Error::new(
        ErrorCode::State,
        format!(
            "command-tree memory unavailable pid={pid}; tried {} ({smaps_failure}), {} ({status_failure}), {} (live or unverifiable)",
            smaps.display(),
            status.display(),
            directory.join("stat").display()
        ),
    ))
}

fn io_detail(error: &std::io::Error) -> String {
    format!(
        "errno={:?} kind={:?}: {error}",
        error.raw_os_error(),
        error.kind()
    )
}

fn parse_kib(contents: &str, field: &str) -> Option<u64> {
    let mut fields = contents.lines().filter_map(|line| line.strip_prefix(field));
    let mut words = fields.next()?.split_whitespace();
    let kib = words.next()?.parse::<u64>().ok()?;
    if words.next()? != "kB" || words.next().is_some() || fields.next().is_some() {
        return None;
    }
    kib.checked_mul(1024)
}

#[cfg(test)]
mod tests;
