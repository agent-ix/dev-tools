// SPDX-License-Identifier: MIT
//! Bounded kernel-queued flock acquisition, without detached blocking threads.
use crate::error::{Error, ErrorCode, Result};
use std::fs::File;
use std::os::fd::AsFd;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Block on the inherited open description. The parent retains its clone, so
/// process exit transfers the acquired lock without an unlock/relock window.
pub(crate) fn inherited() -> Result<()> {
    let file: File = std::io::stdin().as_fd().try_clone_to_owned()?.into();
    file.lock()?;
    Ok(())
}

#[cfg(not(test))]
fn helper() -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("blocking-lock");
    Ok(command)
}

#[cfg(test)]
fn helper() -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args(["--exact", "blocking_lock::tests::lock_child", "--ignored"]);
    Ok(command)
}

/// Return false only after cancelling and reaping a waiter at the shared deadline.
/// The caller must drop `file` on timeout, including an acquisition/deadline race.
pub(crate) fn acquire(file: &File, deadline: Instant) -> Result<bool> {
    if Instant::now() >= deadline {
        return Ok(false);
    }
    let mut child = helper()?
        .stdin(Stdio::from(file.try_clone()?))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(true),
            Ok(Some(_)) => return Err(Error::new(ErrorCode::Io, "blocking lock helper failed")),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            result => {
                // No surviving waiter can acquire after the caller returns.
                let _ = child.kill();
                child.wait()?;
                result?;
                return Ok(false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trace: FR-011-AC-7. Subprocess entry point, invoked by the real helper.
    #[test]
    #[ignore = "blocking lock subprocess entry point"]
    fn lock_child() -> Result<()> {
        inherited()
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-507.
    #[test]
    fn blocking_waiter_times_out_without_leaving_a_late_lock() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("lock");
        let holder = File::create(&path)?;
        holder.lock()?;
        let waiter = File::options().read(true).write(true).open(&path)?;
        assert!(!acquire(
            &waiter,
            Instant::now() + Duration::from_millis(50)
        )?);
        drop(waiter);
        drop(holder);
        let next = File::options().read(true).write(true).open(path)?;
        next.try_lock()
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        Ok(())
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-507.
    #[test]
    fn acquired_lock_stays_with_parent_until_its_last_description_closes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("lock");
        let parent = File::create(&path)?;
        assert!(acquire(&parent, Instant::now() + Duration::from_secs(2))?);
        let clone = parent.try_clone()?;
        let contender = File::options().read(true).write(true).open(path)?;
        assert!(matches!(
            contender.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(parent);
        assert!(matches!(
            contender.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(clone);
        contender
            .try_lock()
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        Ok(())
    }
}
