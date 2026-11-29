// SPDX-License-Identifier: MIT
//! One bounded blocking budget for policy writers and their publication locks.
use super::*;
use std::fs::File;
use std::time::{Duration, Instant};

pub(super) struct WriterWait {
    started: Instant,
    timeout: Duration,
}

impl WriterWait {
    pub(super) fn new(store: &Store) -> Result<Self> {
        let config = if store.config_path.try_exists()? {
            Config::read(&store.config_path)?
        } else {
            Config::default()
        };
        Ok(Self {
            started: Instant::now(),
            timeout: Duration::from_millis(config.policy_writer_wait_ms),
        })
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-507.
    pub(super) fn lock(&self, store: &Store, name: &str) -> Result<File> {
        let lock = store.open_lock_member(name)?;
        if crate::blocking_lock::acquire(&lock, self.started + self.timeout)? {
            return Ok(lock);
        }
        let waited = self.started.elapsed();
        let path = store.path.join(name);
        Err(Error::new(
            ErrorCode::Transition,
            format!(
                "policy writer is busy: lock={} waited_ms={} limit=policy.policy_writer_wait_ms={} holder={}",
                path.display(),
                waited.as_millis(),
                self.timeout.as_millis(),
                holder(&path)
            ),
        ))
    }
}

fn holder(path: &Path) -> String {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(metadata), Ok(locks)) = (
            std::fs::metadata(path),
            std::fs::read_to_string("/proc/locks"),
        ) {
            if let Some(pid) = holder_pid(
                &locks,
                nix::sys::stat::major(metadata.dev()),
                nix::sys::stat::minor(metadata.dev()),
                metadata.ino(),
            ) {
                let command = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                    .unwrap_or_else(|_| "unavailable".into());
                return format!("pid={pid} command={}", command.trim());
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = path;
    "unavailable".into()
}

#[cfg(any(target_os = "linux", test))]
fn holder_pid(locks: &str, dev_major: u64, dev_minor: u64, inode_number: u64) -> Option<u32> {
    for line in locks.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.contains(&"->") {
            continue;
        }
        let Some(index) = fields.iter().position(|field| *field == "FLOCK") else {
            continue;
        };
        let (Some(pid), Some(device)) = (fields.get(index + 3), fields.get(index + 4)) else {
            continue;
        };
        let parts: Vec<_> = device.split(':').collect();
        if let [major, minor, inode] = parts.as_slice()
            && u64::from_str_radix(major, 16).ok() == Some(dev_major)
            && u64::from_str_radix(minor, 16).ok() == Some(dev_minor)
            && inode.parse::<u64>().ok() == Some(inode_number)
            && let Ok(pid) = pid.parse::<u32>()
        {
            return Some(pid);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Trace: FR-011-AC-7. Provenance: SWM-507.
    #[test]
    fn policy_set_acquires_while_short_holders_continuously_retake_lock() -> Result<()> {
        let root = tempfile::tempdir()?;
        let policy = root.path().join("policy.json");
        std::fs::write(&policy, b"{\"hold_ms\":900,\"policy_writer_wait_ms\":2000}")?;
        let store = Store::open(&root.path().join("state"), &policy)?;
        let (ready, started) = std::sync::mpsc::channel();
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| -> Result<()> {
            let churn = scope.spawn(|| -> Result<()> {
                let holder = store.open_lock_member("lock")?;
                holder.lock()?;
                ready
                    .send(())
                    .map_err(|_| Error::new(ErrorCode::State, "fixture disconnected"))?;
                let mut count = 0;
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(2));
                    holder.unlock()?;
                    holder.lock()?;
                    count += 1;
                }
                assert!(count > 0);
                Ok(())
            });
            started
                .recv_timeout(Duration::from_secs(2))
                .map_err(|_| Error::new(ErrorCode::State, "fixture not ready"))?;
            let result = set(&store, "hold_ms", "700");
            stop.store(true, std::sync::atomic::Ordering::Release);
            churn
                .join()
                .map_err(|_| Error::new(ErrorCode::State, "fixture panicked"))??;
            result
        })?;
        assert_eq!(Config::read(&policy)?.hold_ms, 700);
        Ok(())
    }
    /// Trace: FR-011-AC-7. Provenance: SWM-507.
    #[test]
    fn holder_diagnostics_skip_kernel_blocked_waiters_and_other_files() {
        let fixture = "1: -> FLOCK ADVISORY WRITE 99 00:2a:123 0 EOF\n2: FLOCK ADVISORY WRITE 41 00:2a:456 0 EOF\n3: FLOCK ADVISORY WRITE 42 00:2a:123 0 EOF\n";
        assert_eq!(holder_pid(fixture, 0, 42, 123), Some(42));
        assert_eq!(holder_pid(fixture, 0, 42, 456), Some(41));
        assert_eq!(holder_pid(fixture, 0, 42, 789), None);
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-507.
    #[test]
    fn policy_writers_wait_for_a_two_hundred_millisecond_lock_then_succeed() -> Result<()> {
        for action in ["set", "init", "adopt"] {
            let root = tempfile::tempdir()?;
            let state = root.path().join("state");
            let policy = root.path().join("durable.json");
            std::fs::write(&policy, b"{\"hold_ms\":900,\"policy_writer_wait_ms\":1000}")?;
            let store = Store::open(&state, &policy)?;
            std::fs::write(
                state.join("policy.json"),
                b"{\"hold_ms\":500,\"policy_writer_wait_ms\":1000}",
            )?;
            let lock = store
                .try_lock_member("lock")?
                .ok_or_else(|| Error::new(ErrorCode::State, "fixture lock unavailable"))?;
            let released = std::sync::atomic::AtomicBool::new(false);
            std::thread::scope(|scope| -> Result<()> {
                let released_flag = &released;
                let release = scope.spawn(move || {
                    std::thread::sleep(Duration::from_millis(200));
                    released_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    drop(lock);
                });
                match action {
                    "set" => set(&store, "hold_ms", "700")?,
                    "init" => init(&store, || Ok(()))?,
                    "adopt" => adopt_runtime(&state.join("policy.json"), &policy, true)?,
                    _ => unreachable!(),
                }
                assert!(
                    released.load(std::sync::atomic::Ordering::SeqCst),
                    "{action} completed while the writer lock was still held"
                );
                release
                    .join()
                    .map_err(|_| Error::new(ErrorCode::State, "release fixture panicked"))?;
                Ok(())
            })?;
            match action {
                "set" => assert_eq!(Config::read(&policy)?.hold_ms, 700),
                "init" => assert!(state.join("policy-ledger.json").exists()),
                "adopt" => assert_eq!(
                    state.join("policy.json").canonicalize()?,
                    policy.canonicalize()?
                ),
                _ => unreachable!(),
            }
        }
        Ok(())
    }

    /// Trace: FR-011-AC-7. Provenance: SWM-507.
    #[test]
    fn writer_timeout_names_the_lock_and_budget_without_modifying_policy() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("policy.json");
        let original = b"{\"hold_ms\":900,\"policy_writer_wait_ms\":30}";
        std::fs::write(&path, original)?;
        let store = Store::open(&root.path().join("state"), &path)?;
        let _lock = store.try_lock_member("lock")?;
        let started = Instant::now();
        let error = set(&store, "hold_ms", "700")
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "expected timeout"))?;
        assert!(error.message.contains("policy writer is busy"));
        assert!(
            error
                .message
                .contains(&format!("lock={}", store.path.join("lock").display()))
        );
        assert!(error.message.contains("waited_ms="));
        assert!(error.message.contains("policy.policy_writer_wait_ms=30"));
        assert!(error.message.contains("holder="));
        assert!(started.elapsed() >= Duration::from_millis(30));
        assert_eq!(std::fs::read(&path)?, original);
        Ok(())
    }
}
