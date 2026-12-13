//! The lock of who writes the database.
//!
//! One process writes at a time, and holds a lock for as long as its transaction
//! is open. Where a lock stops only other locks, it is on the database file.
//! Where it stops reads too, as on Windows, nobody else could read a page of the
//! database meanwhile. There it is on a file of its own, `<database>.wal.lock`,
//! and the database file has the one that says who has the database open, which
//! leaves it to be read (`presence_on`, in `wal.rs`).
//!
//! A version before this one locks the database file to write, on any system. So
//! where that has the other lock, it does not write while this one has the
//! database open.
//!
//! As with any lock file, one that is left over means nothing, and it is never
//! removed: one process could lock the removed file while another locks a new one.

use super::*;

impl<V: Vfs> Pager<V> {
    /// The file of the writers' lock, where it is not the database file.
    pub(super) fn open_writer_lock(
        vfs: &V,
        db_path: &Path,
        db_file: &V::File,
        read_only: bool,
    ) -> Result<Option<V::File>> {
        if read_only || !db_file.locks_are_mandatory() {
            return Ok(None);
        }
        let mut path = wal::wal_path_for(db_path).into_os_string();
        path.push(".lock");
        let file = vfs.open(Path::new(&path), OpenFlags::READ_WRITE_CREATE)?;
        Ok(Some(file))
    }

    /// What a writer locks for as long as its transaction is open.
    pub(super) fn writer_lock(&self) -> &V::File {
        self.writer_lock.as_ref().unwrap_or(&self.db_file)
    }
}
