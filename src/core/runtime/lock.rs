//! Exclusive use of a database file.
//!
//! Every save rewrites the whole file, so two sessions on one file would
//! silently undo each other's changes. A database is therefore locked for as
//! long as it is open.
//!
//! The lock is the operating system's (`flock` on Unix) on a file beside the
//! database, `<database>.lock`. It cannot be on the database file itself,
//! which each save replaces by renaming another over it. The system drops the
//! lock when its holder dies, however it dies, so a leftover lock file means
//! nothing and is never removed: removing it would let one session lock the
//! removed file while another locks a new one.
//!
//! A database that cannot be locked is not opened. That includes one in a
//! read-only directory with no lock file yet, and one on a filesystem without
//! locks: working unlocked would bring the silent loss back.

use std::{
    fmt,
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::core::error_handling::FerrousDBError;

/// The lock on an open database, shared by every copy of the database and
/// released when the last one is dropped. The default holds nothing, for
/// databases that live only in memory.
///
/// It is not part of the contents of the database, so all locks are equal.
#[derive(Clone, Default)]
pub(crate) struct DatabaseLock(Option<Arc<HeldLock>>);

struct HeldLock {
    file: File,
    path: PathBuf,
}

impl DatabaseLock {
    /// Locks the database at `path`, which must come from [`resolve`] so that
    /// every way of naming a file leads to the same lock.
    pub(crate) fn acquire(path: &Path) -> Result<Self, FerrousDBError> {
        let lock_path = lock_path(path);
        let failed = |err| explain(err, format!("cannot lock '{}'", path.display()));

        let file = open_lock_file(&lock_path).map_err(failed)?;
        match file.try_lock() {
            Ok(()) => Ok(DatabaseLock(Some(Arc::new(HeldLock {
                file,
                path: lock_path,
            })))),
            Err(TryLockError::WouldBlock) => Err(FerrousDBError::DatabaseLocked {
                path: path.display().to_string(),
            }),
            Err(TryLockError::Error(err)) => Err(failed(err).into()),
        }
    }

    /// Fails if the lock file was moved, removed or replaced. Another session may
    /// then have opened the database, so saving could undo its changes.
    pub(crate) fn check(&self) -> Result<(), FerrousDBError> {
        match &self.0 {
            Some(lock) if !lock.is_in_place()? => Err(io::Error::other(format!(
                "the lock file '{}' was moved or removed while the database was open; \
                 open the database again",
                lock.path.display()
            ))
            .into()),
            _ => Ok(()),
        }
    }
}

impl PartialEq for DatabaseLock {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl fmt::Debug for DatabaseLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.0.as_ref().map(|lock| &lock.path);
        f.debug_tuple("DatabaseLock").field(&path).finish()
    }
}

impl HeldLock {
    /// Whether the locked file is still the one other sessions would lock.
    #[cfg(unix)]
    fn is_in_place(&self) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;

        let locked = self.file.metadata()?;
        match fs::metadata(&self.path) {
            Ok(found) => Ok((found.dev(), found.ino()) == (locked.dev(), locked.ino())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// The standard library has no stable way to tell outside Unix.
    #[cfg(not(unix))]
    fn is_in_place(&self) -> io::Result<bool> {
        Ok(true)
    }
}

impl Drop for HeldLock {
    /// Closing the file is not enough: a child process being started by
    /// another thread shares it for a moment, which would keep it locked.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// The absolute path of the file `path` names, with all symbolic links
/// followed. The file may not exist yet, but its directory must.
pub(crate) fn resolve(path: &Path) -> Result<PathBuf, FerrousDBError> {
    follow(path).map_err(|err| explain(err, format!("cannot open '{}'", path.display())).into())
}

fn follow(path: &Path) -> io::Result<PathBuf> {
    let mut path = path.to_path_buf();
    loop {
        match fs::canonicalize(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            resolved => return resolved,
        }
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        // Either a link to a file that does not exist, which is followed by
        // hand, or the file itself. Links in a circle are an error above.
        match fs::read_link(&path) {
            Ok(target) => path = parent.join(target),
            Err(_) => {
                let name = path.file_name().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "it does not name a file")
                })?;
                return Ok(fs::canonicalize(parent)?.join(name));
            }
        }
    }
}

pub(crate) fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    let opened = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path);
    match opened {
        // Locking does not write, so a lock file that belongs to another user
        // will do.
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            File::open(path).map_err(|_| err)
        }
        opened => opened,
    }
}

fn explain(err: io::Error, context: String) -> io::Error {
    io::Error::new(err.kind(), format!("{context}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FerrousDB;

    #[test]
    fn the_lock_is_not_part_of_the_saved_data() {
        let dir = std::env::temp_dir().join(format!("ferrous_db-saved-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let locked = FerrousDB::open(dir.join("data.ferrous")).unwrap();
        let free = FerrousDB::in_memory();
        assert_eq!(locked.to_bytes().unwrap(), free.to_bytes().unwrap());
        drop(locked);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn locks_do_not_affect_equality() {
        let dir = std::env::temp_dir().join(format!("ferrous_db-lock-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let held = DatabaseLock::acquire(&dir.join("data.ferrous")).unwrap();
        assert_eq!(held, DatabaseLock::default());
        drop(held);
        fs::remove_dir_all(&dir).unwrap();
    }
}
