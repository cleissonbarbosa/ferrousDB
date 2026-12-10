//! Databases whose file is encrypted, as [`Database::open_encrypted`] writes it.
//!
//! [`Database::open_encrypted`]: crate::Database::open_encrypted

use std::{
    fmt,
    fs::File,
    io::{self, Read},
    path::Path,
};

use ferrous_storage::{decrypt_file, encrypt_file, is_authentication_failure, is_encrypted};

use crate::core::{db::FerrousDB, error_handling::FerrousDBError};

/// The 256-bit key the file of a database is encrypted with. It is kept with
/// the database to write the file again, and never shown: its `Debug` has no
/// bytes.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Key([u8; 32]);

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key(..)")
    }
}

impl Key {
    pub(crate) fn bytes(&self) -> [u8; 32] {
        self.0
    }

    /// Refuses a file that is there and is not encrypted. The key would be
    /// of no use to read it, and saving would encrypt a file nobody asked to.
    pub(crate) fn fits(&self, path: &Path) -> Result<(), FerrousDBError> {
        let mut start = Vec::with_capacity(8);
        match File::open(path) {
            Ok(file) => file.take(8).read_to_end(&mut start)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        if start.is_empty() || is_encrypted(&start) {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "'{}' is not encrypted: open it with FerrousDB::open, without a key",
                path.display()
            ),
        )
        .into())
    }

    /// The contents of an encrypted file whose bytes are `bytes`.
    pub(crate) fn open(&self, bytes: &[u8], path: &Path) -> Result<Vec<u8>, FerrousDBError> {
        decrypt_file(bytes, self.0).map_err(|err| match is_authentication_failure(&err) {
            true => FerrousDBError::WrongKey {
                path: path.display().to_string(),
            },
            false => FerrousDBError::CorruptDatabase {
                path: path.display().to_string(),
                reason: err.to_string(),
            },
        })
    }

    /// The bytes of an encrypted file whose contents are `plain`.
    fn seal(&self, plain: &[u8]) -> Result<Vec<u8>, FerrousDBError> {
        Ok(encrypt_file(plain, self.0)?)
    }
}

impl FerrousDB {
    /// Opens the database stored at `path`, whose file is encrypted with `key`
    /// as [`Database::open_encrypted`](crate::Database::open_encrypted) writes
    /// it, and loads its contents. It is [`FerrousDB::open`] otherwise: a
    /// missing file is a new database, and the file is locked.
    ///
    /// Whatever it writes is encrypted with `key`: the file, its copies
    /// ([`FerrousDB::save_copy`]), and the temporary file of each save. It
    /// keeps no statement log, which would have the statements in plain text.
    ///
    /// A key that does not open the file is a [`FerrousDBError::WrongKey`]. A
    /// file that is there and is not encrypted is refused.
    pub fn open_encrypted(path: impl AsRef<Path>, key: [u8; 32]) -> Result<Self, FerrousDBError> {
        Self::open_keyed(path.as_ref(), Some(Key(key)))
    }

    /// Whether the file of the database is encrypted: it was opened with
    /// [`FerrousDB::open_encrypted`].
    pub fn is_encrypted(&self) -> bool {
        self.key().is_some()
    }

    /// What the file of the database is to have, as it is now: encrypted with
    /// its key, if it has one.
    pub(crate) fn file_bytes(&self) -> Result<Vec<u8>, FerrousDBError> {
        let plain = self.to_bytes()?;
        match self.key() {
            Some(key) => key.seal(&plain),
            None => Ok(plain),
        }
    }
}
