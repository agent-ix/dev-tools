// SPDX-License-Identifier: MIT
//! Ordered install stages. Only the binary swap is journaled and rolled back;
//! every other install step is idempotent and simply runs again.
use super::*;
use std::marker::PhantomData;
use std::time::{Duration, Instant};

const JOURNAL: &str = crate::writable::INSTALL_JOURNAL;
const LOCK_WAIT: Duration = Duration::from_secs(30);

pub(super) struct Checked {
    store: crate::store::Store,
}
pub(super) struct Locked;
pub(super) struct Swapped;
pub(super) struct Verified;

pub(super) struct Transaction<S> {
    inner: Option<Inner>,
    stage: PhantomData<S>,
}

struct Inner {
    shared: PathBuf,
    /// Admission and state publication locks, released when the install ends.
    locks: Vec<std::fs::File>,
    journal: Option<Journal>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    stage: String,
    binary: PathBuf,
    original: Original,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Original {
    Missing,
    File { saved: PathBuf },
    Symlink { target: PathBuf },
}

impl Checked {
    /// An interrupted earlier install is rolled back before another begins.
    pub(super) fn new(store: crate::store::Store) -> Result<Self> {
        recover(&store)?;
        Ok(Self { store })
    }

    /// Take the admission grant and the state publication lock, sharing one deadline.
    /// Implements: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-604.
    pub(super) fn lock(self) -> Result<Transaction<Locked>> {
        let started = Instant::now();
        let store = &self.store;
        let acquire = |name| -> Result<std::fs::File> {
            let file = store.open_lock_member(name)?;
            if !crate::blocking_lock::acquire(&file, started + LOCK_WAIT)? {
                return Err(Error::new(
                    ErrorCode::State,
                    "install timed out acquiring the state publication locks; retry in a quiet window",
                ));
            }
            Ok(file)
        };
        let admission = acquire("admission.lock")?;
        let state = acquire("lock")?;
        // Refuse to publish a binary over a store it cannot read.
        match std::fs::read(store.path.join("state.json")) {
            Ok(bytes) => {
                crate::store::decode_state(&bytes, &store.path.join("state.json"))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(Transaction {
            inner: Some(Inner {
                shared: self.store.path,
                locks: vec![admission, state],
                journal: None,
            }),
            stage: PhantomData,
        })
    }
}

impl<S> Transaction<S> {
    fn inner(&mut self) -> Result<&mut Inner> {
        self.inner
            .as_mut()
            .ok_or_else(|| Error::new(ErrorCode::State, "install transaction consumed"))
    }
    /// Simulate a killed installer: release the locks but leave the journal and backup behind.
    #[cfg(test)]
    fn crash(mut self) {
        if let Some(inner) = self.inner.as_mut() {
            inner.journal = None;
            inner.locks.clear();
        }
    }
    fn advance<T>(mut self) -> Transaction<T> {
        Transaction {
            inner: self.inner.take(),
            stage: PhantomData,
        }
    }
}

impl Transaction<Locked> {
    pub(super) fn swap(mut self, source: &Path, target: &Path) -> Result<Transaction<Swapped>> {
        let inner = self.inner()?;
        let backup = inner.shared.join("install-backup");
        std::fs::create_dir_all(&backup)?;
        let original = match std::fs::symlink_metadata(target) {
            Ok(meta) if meta.file_type().is_symlink() => Original::Symlink {
                target: std::fs::read_link(target)?,
            },
            Ok(meta) if meta.is_file() => {
                let saved = backup.join("binary");
                std::fs::copy(target, &saved)?;
                std::fs::File::open(&saved)?.sync_all()?;
                Original::File { saved }
            }
            Ok(_) => {
                return Err(Error::new(
                    ErrorCode::Configuration,
                    "unsupported installed binary type",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Original::Missing,
            Err(error) => return Err(error.into()),
        };
        std::fs::File::open(&backup)?.sync_all()?;
        let mut journal = Journal {
            stage: "before_swap".into(),
            binary: target.to_owned(),
            original,
        };
        write_journal(&inner.shared, &journal)?;
        copy_file_if_changed(source, target)?;
        if let Some(parent) = target.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        journal.stage = "swapped".into();
        write_journal(&inner.shared, &journal)?;
        inner.journal = Some(journal);
        Ok(self.advance())
    }
}

impl Transaction<Swapped> {
    pub(super) fn verify(
        mut self,
        verify: impl FnOnce() -> Result<()>,
    ) -> Result<Transaction<Verified>> {
        self.inner()?;
        verify()?;
        let inner = self.inner()?;
        if let Some(journal) = &mut inner.journal {
            journal.stage = "verified".into();
            write_journal(&inner.shared, journal)?;
        }
        Ok(self.advance())
    }
}

impl Transaction<Verified> {
    pub(super) fn commit(mut self) -> Result<()> {
        let inner = self.inner()?;
        remove_journal(&inner.shared)?;
        inner.journal = None;
        let _ = std::fs::remove_dir_all(inner.shared.join("install-backup"));
        inner.locks.clear();
        Ok(())
    }
}

impl<S> Drop for Transaction<S> {
    fn drop(&mut self) {
        // Locks drop after the rollback, so no grant races the restored binary.
        if let Some(inner) = self.inner.as_mut()
            && let Some(journal) = inner.journal.take()
        {
            match restore(&journal).and_then(|()| remove_journal(&inner.shared)) {
                Ok(()) => {}
                Err(error) => eprintln!(
                    "install rollback failed: {error}; backup retained at {}",
                    inner.shared.join("install-backup").display()
                ),
            }
        }
    }
}

fn write_journal(shared: &Path, journal: &Journal) -> Result<()> {
    crate::writable::publish_file(&shared.join(JOURNAL), &serde_json::to_vec(journal)?, true)?;
    Ok(())
}

fn remove_journal(shared: &Path) -> Result<()> {
    match std::fs::remove_file(shared.join(JOURNAL)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    std::fs::File::open(shared)?.sync_all()?;
    Ok(())
}

fn restore(journal: &Journal) -> Result<()> {
    if !matches!(
        journal.stage.as_str(),
        "before_swap" | "swapped" | "verified"
    ) {
        return Err(Error::new(
            ErrorCode::State,
            "unknown install transaction stage; refusing recovery",
        ));
    }
    let path = &journal.binary;
    match &journal.original {
        Original::File { saved } => {
            let next = path.with_extension("rollback.next");
            std::fs::copy(saved, &next)?;
            std::fs::File::open(&next)?.sync_all()?;
            std::fs::rename(next, path)?;
        }
        Original::Missing | Original::Symlink { .. } => {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            if let Original::Symlink { target } = &journal.original {
                symlink(target, path)?;
            }
        }
    }
    if let Some(parent) = path.parent()
        && parent.exists()
    {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// Roll back an install that died after journaling its binary swap.
fn recover(store: &crate::store::Store) -> Result<()> {
    let shared = &store.path;
    let path = shared.join(JOURNAL);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let _state = store.try_lock_member("lock")?.ok_or_else(|| {
        Error::new(
            ErrorCode::Transition,
            "another install holds the state lock; retry when it has finished",
        )
    })?;
    let journal: Journal = serde_json::from_slice(&bytes).map_err(|error| {
        Error::new(
            ErrorCode::State,
            format!(
                "install journal {} is unreadable ({error}); remove it by hand after checking the installed binary",
                path.display()
            ),
        )
    })?;
    restore(&journal)?;
    remove_journal(shared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ix_trace_rs::trace;

    fn store_of(shared: &Path) -> crate::store::Store {
        crate::store::Store {
            path: shared.to_owned(),
            config_path: shared.with_file_name("policy.json"),
        }
    }

    fn fixture(root: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
        let shared = crate::writable::private_directory(&root.join("shared"))?;
        let target = root.join("installed");
        std::fs::write(&target, b"old binary")?;
        let source = root.join("candidate");
        std::fs::write(&source, b"new binary")?;
        Ok((shared, source, target))
    }

    #[test]
    #[trace("FR-011-AC-7")]
    fn failed_verification_rolls_the_binary_back_and_clears_the_journal() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (shared, source, target) = fixture(root.path())?;
        let swapped = Checked::new(store_of(&shared))?
            .lock()?
            .swap(&source, &target)?;
        assert_eq!(std::fs::read(&target)?, b"new binary");
        let failed = swapped.verify(|| Err(Error::new(ErrorCode::State, "injected")));
        assert!(failed.is_err());
        assert_eq!(std::fs::read(&target)?, b"old binary");
        assert!(!shared.join(JOURNAL).exists());
        Ok(())
    }

    #[test]
    #[trace("FR-011-AC-7")]
    fn committed_install_keeps_the_new_binary_and_leaves_no_journal() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (shared, source, target) = fixture(root.path())?;
        Checked::new(store_of(&shared))?
            .lock()?
            .swap(&source, &target)?
            .verify(|| Ok(()))?
            .commit()?;
        assert_eq!(std::fs::read(&target)?, b"new binary");
        assert!(!shared.join(JOURNAL).exists());
        assert!(!shared.join("install-backup").exists());
        Ok(())
    }

    #[test]
    #[trace("FR-011-AC-7")]
    fn interrupted_install_is_rolled_back_before_the_next_one_begins() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (shared, source, target) = fixture(root.path())?;
        let swapped = Checked::new(store_of(&shared))?
            .lock()?
            .swap(&source, &target)?;
        swapped.crash();
        assert!(shared.join(JOURNAL).exists());
        Checked::new(store_of(&shared))?;
        assert_eq!(std::fs::read(&target)?, b"old binary");
        assert!(!shared.join(JOURNAL).exists());
        Ok(())
    }

    #[test]
    #[trace("FR-011-AC-7")]
    fn corrupt_journal_is_refused_without_touching_the_binary() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (shared, _, target) = fixture(root.path())?;
        std::fs::write(
            shared.join(JOURNAL),
            b"{\"stage\":\"swapped\",\"surprise\":1}",
        )?;
        let error = Checked::new(store_of(&shared))
            .err()
            .ok_or_else(|| Error::new(ErrorCode::State, "corrupt journal accepted"))?;
        assert!(error.message.contains("install-transaction.json"));
        assert_eq!(std::fs::read(&target)?, b"old binary");
        Ok(())
    }
}
