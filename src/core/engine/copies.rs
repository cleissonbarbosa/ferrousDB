//! Copies of a database in other files.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use crate::core::{
    db::{replace_file, temp_path, FerrousDB},
    error_handling::FerrousDBError,
    lock::{self, DatabaseLock},
};

impl FerrousDB {
    /// Writes the database, as it is now, to another file, which is replaced
    /// if it exists. The copy is complete or it is not made.
    ///
    /// It fails if the other file is this database, or one that is open. It
    /// also fails while a transaction is open, as what it changed is not to be
    /// kept yet.
    pub fn save_copy(&self, path: impl AsRef<Path>) -> Result<(), FerrousDBError> {
        if self.in_transaction() {
            return Err(FerrousDBError::ParseError(
                "A copy cannot be made while a transaction is open".to_string(),
            ));
        }
        let path = lock::resolve(path.as_ref())?;
        if path.is_dir() {
            return Err(io::Error::from(io::ErrorKind::IsADirectory).into());
        }
        if self.path() == Some(&path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a database cannot be a copy of itself",
            )
            .into());
        }
        // Nor one of the files beside it, without which it is not safe.
        let beside = |own: &PathBuf| [lock::lock_path(own), temp_path(own)].contains(&path);
        if self.path().is_some_and(beside) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a database cannot be a copy of itself",
            )
            .into());
        }
        // Without a lock file nobody has it open, and one left beside every
        // copy would be of no use.
        let _lock = match lock::lock_path(&path).exists() {
            true => Some(DatabaseLock::acquire(&path)?),
            false => None,
        };
        let encoded = self.file_bytes()?;
        replace_file(&path, &encoded, self.path().unwrap_or(&path))?;
        if fs::read(&path)? != encoded {
            return Err(io::Error::other("what was written is not what is in the file").into());
        }
        Ok(())
    }
}
