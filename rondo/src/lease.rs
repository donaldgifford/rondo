//! The writer lease: one writer per store, enforced across processes.
//!
//! A store has exactly one writer. Everything in the slab format that keeps
//! readers consistent (the write sequence, the pending slot, recovery after
//! an interrupted write) assumes it. The lease is what makes it true.
//!
//! The lease is an exclusive advisory lock on a dedicated file,
//! `.rondo.lock`, in the store directory, taken with
//! [`File::try_lock`](std::fs::File::try_lock). The operating system drops the
//! lock when the descriptor is closed, which includes the process ending in
//! any way, so a lease never outlives its writer and never has to be broken.
//!
//! Three rules keep it meaningful:
//!
//! - The lock file is never removed, renamed or replaced. A lock is held on a
//!   file, not on a name, so a writer that replaced the file would hold a
//!   lock nobody else contends for.
//! - Nothing is read from or written to the file, and its presence means
//!   nothing. Only holding the lock is ownership.
//! - Every way to get a writable [`Slab`](crate::slab::Slab) takes a lease
//!   and keeps it alive for as long as the slab is mapped.
//!
//! Readers ([`StoreReader`](crate::reader::StoreReader)) take no lease and are
//! never blocked by one.
//!
//! The lock is advisory: it excludes other rondo writers, not a program that
//! writes to the files without asking.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::{Result, StoreError};

/// Name of the lock file inside a store directory.
pub const LOCK_FILE: &str = ".rondo.lock";

/// Proof that this process is the one writer of a store directory.
///
/// Shared as an `Arc`: the store and each of its writable slabs hold a clone,
/// and the lock is released when the last of them is dropped.
///
/// # Forked processes
///
/// The lock belongs to the open file, which a forked child shares with its
/// parent. The file is opened close-on-exec, so a program this process
/// starts does not keep the lock. A child that forks and does not exec
/// does, for as long as it lives. And while another thread of this process
/// is between `fork` and `exec` of a child, dropping the last clone does
/// not release the lock until that child execs: a process that tries to
/// become the writer in that moment is refused.
#[derive(Debug)]
pub struct WriterLease {
    /// The locked file. Held open for the life of the lease; closing it is
    /// what releases the lock.
    _file: File,
    /// The directory the lease covers, in canonical form.
    dir: PathBuf,
}

impl WriterLease {
    /// Takes the writer lease of a store directory, without waiting.
    ///
    /// The directory must exist. The lock file is created in it if it is not
    /// there yet, and is otherwise left exactly as it is.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::WriterAlreadyActive`] if another writer, in this
    /// process or any other, holds the lease. Returns
    /// [`StoreError::DirectoryAccess`] for any other failure, including a
    /// directory that does not exist.
    pub fn acquire<P: AsRef<Path>>(dir: P) -> Result<Arc<Self>> {
        let dir = dir.as_ref();
        let access = |path: &Path, source| StoreError::DirectoryAccess {
            path: path.display().to_string(),
            source,
        };

        let dir = dir.canonicalize().map_err(|e| access(dir, e))?;
        let lock_path = dir.join(LOCK_FILE);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| access(&lock_path, e))?;

        match file.try_lock() {
            Ok(()) => Ok(Arc::new(Self { _file: file, dir })),
            Err(TryLockError::WouldBlock) => Err(StoreError::WriterAlreadyActive {
                path: dir.display().to_string(),
            }
            .into()),
            Err(TryLockError::Error(e)) => Err(access(&lock_path, e).into()),
        }
    }

    /// Returns the directory this lease covers, in canonical form.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether `path` names a file inside the directory this lease covers.
    ///
    /// The file does not have to exist, but the directory it is in does.
    ///
    /// This is a check that a slab is being opened under the right store,
    /// not what keeps a slab's writer unique. A lease on a store and a lease
    /// on one of its subdirectories are different locks and both cover the
    /// slabs below. Uniqueness comes from the lock each writable
    /// [`Slab`](crate::slab::Slab) holds on its own file.
    #[must_use]
    pub fn covers(&self, path: &Path) -> bool {
        let Some(name) = path.file_name() else {
            return false;
        };
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        parent
            .canonicalize()
            .is_ok_and(|parent| parent.join(name).starts_with(&self.dir))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::RondoError;

    fn is_writer_active(error: &RondoError) -> bool {
        matches!(
            error,
            RondoError::Store(StoreError::WriterAlreadyActive { .. })
        )
    }

    #[test]
    fn test_second_lease_is_refused_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let first = WriterLease::acquire(dir.path()).unwrap();

        let error = WriterLease::acquire(dir.path()).unwrap_err();
        assert!(is_writer_active(&error), "{error}");

        // A clone keeps the lease alive.
        let clone = Arc::clone(&first);
        drop(first);
        assert!(WriterLease::acquire(dir.path()).is_err());

        drop(clone);
        WriterLease::acquire(dir.path()).unwrap();
    }

    #[test]
    fn test_lock_file_is_kept_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join(LOCK_FILE);

        drop(WriterLease::acquire(dir.path()).unwrap());
        assert!(lock_path.exists(), "the lock file stays after release");

        // Whatever is in the file is neither read nor changed.
        std::fs::write(&lock_path, b"not ours to interpret").unwrap();
        drop(WriterLease::acquire(dir.path()).unwrap());
        assert_eq!(std::fs::read(&lock_path).unwrap(), b"not ours to interpret");
    }

    #[test]
    fn test_an_existing_lock_file_is_not_ownership() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(LOCK_FILE), b"").unwrap();
        WriterLease::acquire(dir.path()).unwrap();
    }

    #[test]
    fn test_missing_directory_is_an_io_error_and_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");

        let error = WriterLease::acquire(&missing).unwrap_err();
        assert!(
            matches!(error, RondoError::Store(StoreError::DirectoryAccess { .. })),
            "{error}"
        );
        assert!(!missing.exists());
    }

    #[test]
    fn test_covers_only_files_in_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("schema_0")).unwrap();
        let lease = WriterLease::acquire(dir.path()).unwrap();

        assert!(lease.covers(&dir.path().join("a.slab")));
        assert!(lease.covers(&dir.path().join("schema_0").join("tier_0.slab")));
        assert!(!lease.covers(&other.path().join("a.slab")));
        assert!(
            !lease.covers(
                &dir.path()
                    .join("schema_0")
                    .join("..")
                    .join("..")
                    .join("a.slab")
            )
        );
        assert!(!lease.covers(&dir.path().join("no_such_dir").join("a.slab")));
    }
}
