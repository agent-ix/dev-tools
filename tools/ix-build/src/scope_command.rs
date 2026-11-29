// SPDX-License-Identifier: MIT
//! Keep memory-only scopes alive through the command's final memory.events read.

use std::ffi::OsString;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::error::{Error, ErrorCode, Result};
use crate::model::CommandOutcome;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OomEvidence {
    pub outcome: CommandOutcome,
    pub oom_kill_count: u64,
    pub memory_peak_bytes: Option<u64>,
    #[serde(default)]
    pub memory_max_bytes: Option<u64>,
}

impl OomEvidence {
    pub(crate) fn command_status(&self) -> Result<std::process::ExitStatus> {
        let raw = match self.outcome {
            CommandOutcome {
                code: Some(code @ 0..=255),
                signal: None,
            } => code * 256,
            CommandOutcome {
                code: None,
                signal: Some(signal @ 1..=127),
            } => signal,
            _ => {
                return Err(Error::new(
                    ErrorCode::State,
                    "invalid saved scope command outcome",
                ));
            }
        };
        Ok(std::process::ExitStatus::from_raw(raw))
    }
}

/// Implements: FR-005-AC-4, FR-005-AC-7.
pub(crate) fn run(evidence: &Path, command: &[OsString], require_memory_cap: bool) -> Result<i32> {
    let events = crate::process::cgroup_memory_events_file(std::process::id());
    run_with_events(evidence, command, require_memory_cap, events.as_deref())
}

/// Implements: FR-005-AC-4, FR-005-AC-7.
fn run_with_events(
    evidence: &Path,
    command: &[OsString],
    require_memory_cap: bool,
    events: Option<&Path>,
) -> Result<i32> {
    let program = command
        .first()
        .ok_or_else(|| Error::new(ErrorCode::Request, "empty scope command"))?;
    let memory_max_bytes = verified_memory_max(events, require_memory_cap)?;
    let status = Command::new(program).args(&command[1..]).status()?;
    // This small parent is still in the scope after the workload exits. systemd
    // cannot collect its cgroup until the final kernel counters are durable.
    let count = events.and_then(crate::process::oom_kill_count_from_file);
    if count.is_none() {
        eprintln!(
            "ix-build: nested scope memory OOM evidence unavailable; preserving workload outcome"
        );
    }
    let oom_kill_count = count.unwrap_or(0);
    let memory_peak_bytes = events
        .and_then(Path::parent)
        .and_then(|parent| std::fs::read_to_string(parent.join("memory.peak")).ok())
        .and_then(|value| value.trim().parse().ok());
    crate::writable::publish_file(
        evidence,
        &serde_json::to_vec(&OomEvidence {
            outcome: CommandOutcome {
                code: status.code(),
                signal: status.signal(),
            },
            oom_kill_count,
            memory_peak_bytes,
            memory_max_bytes,
        })?,
        true,
    )?;
    // The supervisor uses the saved typed outcome, including signals ignored by
    // Rust itself (SIGPIPE) and realtime signals not in nix's Signal enum.
    Ok(status.code().unwrap_or(1))
}

/// Implements: FR-005-AC-4.
fn verified_memory_max(events: Option<&Path>, required: bool) -> Result<Option<u64>> {
    let maximum = events
        .and_then(Path::parent)
        .and_then(|parent| std::fs::read_to_string(parent.join("memory.max")).ok())
        .and_then(|text| text.trim().parse::<u64>().ok());
    if required && maximum.is_none() {
        return Err(Error::new(
            ErrorCode::State,
            "IB_REFUSED_CAP_UNAVAILABLE: nested scope requested MemoryMax but its kernel memory.max is unavailable or unlimited; workload not started",
        ));
    }
    Ok(maximum)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Provenance: SWM-590. Trace: FR-005-AC-4, FR-005-AC-7
    #[test]
    fn unavailable_controller_preserves_uncapped_outcome_and_refuses_capped_payload() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let saved = root.path().join("evidence.json");
        let marker = root.path().join("started");
        let command = [
            OsString::from("/bin/sh"),
            OsString::from("-c"),
            OsString::from("touch \"$1\"; exit 17"),
            OsString::from("--"),
            marker.as_os_str().to_owned(),
        ];
        let error = run_with_events(&saved, &command, true, None)
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "missing required cap was accepted"))?;
        assert!(error.message.contains("IB_REFUSED_CAP_UNAVAILABLE"));
        assert!(!marker.exists());
        assert!(!saved.exists());
        assert_eq!(run_with_events(&saved, &command, false, None)?, 17);
        assert!(marker.exists());
        let evidence: OomEvidence = serde_json::from_slice(&std::fs::read(saved)?)?;
        assert_eq!(evidence.command_status()?.code(), Some(17));
        assert_eq!(evidence.oom_kill_count, 0);
        assert_eq!(evidence.memory_max_bytes, None);
        Ok(())
    }

    /// Provenance: SWM-590. Trace: FR-005-AC-7
    #[test]
    fn helper_preserves_unix_argument_bytes() -> Result<()> {
        use std::os::unix::ffi::OsStringExt;
        let root = tempfile::tempdir()?;
        let saved = root.path().join("evidence.json");
        let output = root.path().join("argument");
        let command = [
            OsString::from("/bin/sh"),
            OsString::from("-c"),
            OsString::from("printf '%s' \"$1\" > \"$2\""),
            OsString::from("--"),
            OsString::from_vec(vec![0xff]),
            output.as_os_str().to_owned(),
        ];
        assert_eq!(run_with_events(&saved, &command, false, None)?, 0);
        assert_eq!(std::fs::read(output)?, vec![0xff]);
        Ok(())
    }

    /// Provenance: SWM-590. Trace: FR-005-AC-4
    #[test]
    fn missing_or_unlimited_kernel_cap_is_explicitly_unavailable() -> Result<()> {
        let root = tempfile::tempdir()?;
        let events = root.path().join("memory.events");
        assert!(verified_memory_max(None, true).is_err());
        assert_eq!(verified_memory_max(None, false)?, None);
        assert!(verified_memory_max(Some(&events), true).is_err());
        std::fs::write(root.path().join("memory.max"), "max\n")?;
        assert!(verified_memory_max(Some(&events), true).is_err());
        assert_eq!(verified_memory_max(Some(&events), false)?, None);
        std::fs::write(root.path().join("memory.max"), "67108864\n")?;
        assert_eq!(verified_memory_max(Some(&events), true)?, Some(67108864));
        Ok(())
    }

    /// Provenance: SWM-435. Trace: FR-005-AC-4
    #[test]
    fn saved_outcomes_preserve_exit_codes_sigpipe_and_realtime_signals() -> Result<()> {
        for (json, code, signal) in [
            (
                r#"{"outcome":{"code":75,"signal":null},"oom_kill_count":0,"memory_peak_bytes":null}"#,
                Some(75),
                None,
            ),
            (
                r#"{"outcome":{"code":null,"signal":13},"oom_kill_count":0,"memory_peak_bytes":null}"#,
                None,
                Some(13),
            ),
            (
                r#"{"outcome":{"code":null,"signal":34},"oom_kill_count":0,"memory_peak_bytes":null}"#,
                None,
                Some(34),
            ),
        ] {
            let evidence: OomEvidence = serde_json::from_str(json)?;
            let status = evidence.command_status()?;
            assert_eq!(status.code(), code);
            assert_eq!(status.signal(), signal);
        }
        Ok(())
    }
}
