// SPDX-License-Identifier: MIT
//! Hand-written procfs fallback values and read-error evidence.

use super::*;

/// Provenance: SWM-554 (1), (2), (4), (5). Trace: FR-005-AC-4
#[test]
fn denied_smaps_uses_anonymous_rss_and_retains_exact_errno_on_total_failure() -> Result<()> {
    let root = tempfile::tempdir()?;
    let pid = std::process::id();
    let directory = root.path().join(pid.to_string());
    std::fs::create_dir(&directory)?;
    std::fs::write(directory.join("stat"), format!("{pid} (live) R 1 1 1\n"))?;
    let sample = read_with(root.path(), pid, |path| {
        if path.ends_with("smaps_rollup") {
            Err(std::io::Error::from_raw_os_error(13))
        } else {
            Ok("RssAnon: 321 kB\nVmRSS: 999 kB\n".into())
        }
    })?;
    assert_eq!(sample, Some((328_704, MemoryMetric::RssAnon)));
    let error = read_with(root.path(), pid, |_| {
        Err(std::io::Error::from_raw_os_error(13))
    })
    .err()
    .ok_or_else(|| Error::new(ErrorCode::State, "expected unavailable memory"))?;
    assert!(error.message.contains(&format!("pid={pid}")), "{error}");
    assert!(error.message.contains("errno=Some(13)"), "{error}");
    for file in ["smaps_rollup", "status", "stat"] {
        assert!(
            error
                .message
                .contains(&directory.join(file).display().to_string()),
            "{error}"
        );
    }
    Ok(())
}

/// Provenance: SWM-554 (2), (4). Trace: FR-005-AC-4
#[test]
fn missing_pss_and_older_kernel_status_use_conservative_resident_bytes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let pid = std::process::id();
    for (status, expected) in [
        (
            "RssAnon: 200 kB\nVmRSS: 500 kB\n",
            (204_800, MemoryMetric::RssAnon),
        ),
        ("VmRSS: 500 kB\n", (512_000, MemoryMetric::Rss)),
        (
            "RssAnon: invalid kB\nVmRSS: 500 kB\n",
            (512_000, MemoryMetric::Rss),
        ),
        ("RssAnon: 0 kB\nVmRSS: 500 kB\n", (0, MemoryMetric::RssAnon)),
    ] {
        let sample = read_with(root.path(), pid, |path| {
            Ok(if path.ends_with("status") {
                status.into()
            } else {
                "Rss: 500 kB\n".into()
            })
        })?;
        assert_eq!(sample, Some(expected));
    }
    for value in [
        "RssAnon: -1 kB\n",
        "RssAnon: 1 MB\n",
        "RssAnon: 1 kB\nRssAnon: 2 kB\n",
        "RssAnon: 18446744073709551615 kB\n",
    ] {
        assert_eq!(parse_kib(value, "RssAnon:"), None);
    }
    Ok(())
}

/// Provenance: SWM-554 (1). Trace: FR-005-AC-4
#[test]
fn exited_or_zombie_pid_is_skipped_after_failed_memory_reads() -> Result<()> {
    let root = tempfile::tempdir()?;
    let pid = std::process::id();
    let directory = root.path().join(pid.to_string());
    std::fs::create_dir(&directory)?;
    std::fs::write(directory.join("stat"), format!("{pid} (zombie) Z 1 1 1\n"))?;
    assert_eq!(read(root.path(), pid)?, None);
    assert_eq!(read(root.path(), 2_000_000_000)?, None);
    assert_eq!(
        read_with(root.path(), pid, |_| Err(
            std::io::Error::from_raw_os_error(3)
        ))?,
        None
    );
    Ok(())
}

/// Provenance: SWM-554 (2). Trace: FR-005-AC-4
#[cfg(target_os = "linux")]
#[test]
#[ignore = "native Linux ptrace-denied lane without CAP_SYS_PTRACE"]
fn real_non_dumpable_process_uses_status_when_ptrace_read_is_denied() -> Result<()> {
    use std::process::{Command, Stdio};
    let root = tempfile::tempdir()?;
    let marker = root.path().join("ready");
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "process::memory::tests::non_dumpable_fixture",
            "--ignored",
            "--test-threads=4",
        ])
        .env("IX_BUILD_NON_DUMPABLE_MARKER", &marker)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let result = (|| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !marker.exists() {
            if child.try_wait()?.is_some() || std::time::Instant::now() >= deadline {
                return Err(Error::new(
                    ErrorCode::State,
                    "non-dumpable fixture did not become ready",
                ));
            }
            std::thread::yield_now();
        }
        let native =
            i32::try_from(child.id()).map_err(|e| Error::new(ErrorCode::State, e.to_string()))?;
        let pid = nix::unistd::Pid::from_raw(native);
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGSTOP)
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        let stopped = nix::sys::wait::waitpid(pid, Some(nix::sys::wait::WaitPidFlag::WUNTRACED))
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        assert!(matches!(
            stopped,
            nix::sys::wait::WaitStatus::Stopped(_, nix::sys::signal::Signal::SIGSTOP)
        ));
        let directory = std::path::Path::new("/proc").join(child.id().to_string());
        let denied = std::fs::read_to_string(directory.join("smaps_rollup"))
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "expected real ptrace denial"))?;
        assert_eq!(denied.raw_os_error(), Some(13));
        let status = std::fs::read_to_string(directory.join("status"))?;
        let expected = parse_kib(&status, "RssAnon:")
            .ok_or_else(|| Error::new(ErrorCode::State, "fixture lacks RssAnon"))?;
        let measured = read(std::path::Path::new("/proc"), child.id())?;
        assert!(expected > 0);
        assert_eq!(measured, Some((expected, MemoryMetric::RssAnon)));
        Ok(())
    })();
    drop(child.stdin.take());
    child.kill().ok();
    child.wait()?;
    result
}

/// Provenance: SWM-554. Trace: FR-005-AC-4
#[cfg(target_os = "linux")]
#[test]
#[ignore = "subprocess fixture for real ptrace-denied memory sampling"]
fn non_dumpable_fixture() -> Result<()> {
    use std::io::Read;
    nix::sys::prctl::set_dumpable(false)
        .map_err(|error| Error::new(ErrorCode::Io, error.to_string()))?;
    let marker = std::env::var_os("IX_BUILD_NON_DUMPABLE_MARKER")
        .ok_or_else(|| Error::new(ErrorCode::State, "fixture marker missing"))?;
    std::fs::write(marker, "ready")?;
    let mut byte = [0];
    let _read = std::io::stdin().read(&mut byte)?;
    Ok(())
}

/// Provenance: SWM-554 (4). Trace: FR-005-AC-4
#[cfg(target_os = "linux")]
#[test]
fn startup_probe_accepts_status_fallback_and_rejects_no_measurement() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let pid = std::process::id();
    let path = directory.path().join(pid.to_string());
    std::fs::create_dir(&path)?;
    std::fs::write(path.join("stat"), format!("{pid} (live) R 1 1 1\n"))?;
    std::fs::create_dir(path.join("smaps_rollup"))?; // A read fails even under root.
    std::fs::write(path.join("status"), "RssAnon: 64 kB\n")?;
    let processes = crate::process::Processes::test_snapshot([]);
    assert!(processes.can_sample_memory_at(directory.path()));
    std::fs::remove_file(path.join("status"))?;
    assert!(!processes.can_sample_memory_at(directory.path()));
    Ok(())
}
