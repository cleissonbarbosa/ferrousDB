//! Keeping the permissions of a file that is replaced by a new one.

use std::{
    fs::{self, File},
    io,
    path::Path,
};

/// Gives `replacement` the permissions of the file at `original`, if there is
/// one. Call it before writing: a private database must not be readable by
/// others even while it is being saved.
///
/// The owner and the group are kept when the system allows it. Without that,
/// a private database saved once by root could not be read by its owner again.
pub(crate) fn keep_permissions(original: &Path, replacement: &File) -> io::Result<()> {
    let metadata = match fs::metadata(original) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{fchown, MetadataExt};
        // Separate calls, because the group can often be kept when the owner
        // cannot.
        let _ = fchown(replacement, Some(metadata.uid()), None);
        let _ = fchown(replacement, None, Some(metadata.gid()));
    }
    replacement.set_permissions(metadata.permissions())
}

/// Takes from `log` the permissions that others do not have on `database`,
/// whose values it repeats. It is left as it is if that is not possible, as
/// when it belongs to someone else.
pub(crate) fn keep_as_private(database: &Path, log: &File) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let (Ok(database), Ok(metadata)) = (fs::metadata(database), log.metadata()) else {
            return;
        };
        let mode = metadata.permissions().mode() & 0o777;
        let private = mode & (database.permissions().mode() | 0o600);
        // Not a device put in its place, such as `/dev/null`.
        if metadata.is_file() && private != mode {
            let _ = log.set_permissions(fs::Permissions::from_mode(private));
        }
    }
    #[cfg(not(unix))]
    let _ = (database, log);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{ColumnSchema, FerrousDB};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn saving_keeps_the_permissions_of_the_file() {
        let dir = std::env::temp_dir().join(format!("ferrous_db-mode-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.ferrous");
        let mut db = FerrousDB::open(&path).unwrap();
        let schema = vec![ColumnSchema::new("n".to_string(), "INTEGER".to_string())];
        db.create_table("first", schema.clone()).unwrap();

        for (table, mode) in [("a", 0o600), ("b", 0o640), ("c", 0o444)] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let before = fs::metadata(&path).unwrap();
            db.create_table(table, schema.clone()).unwrap();

            let after = fs::metadata(&path).unwrap();
            assert_ne!(after.ino(), before.ino(), "the file was not replaced");
            assert_eq!(after.mode() & 0o7777, mode);
            assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_log_is_no_more_public_than_the_database() {
        let dir = std::env::temp_dir().join(format!("ferrous_db-logmode-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (path, log) = (dir.join("data.ferrous"), dir.join("ferrousdb.log"));
        let mut db = FerrousDB::open(&path).unwrap();
        db.execute_sql("CREATE TABLE t (n INTEGER)").unwrap();

        let set = |path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        let mode = |path| fs::metadata(path).unwrap().mode() & 0o777;
        for (database, before, after) in [
            (0o600, 0o644, 0o600),
            (0o640, 0o666, 0o640),
            // What the owner keeps more private stays so, and stays writable.
            (0o644, 0o600, 0o600),
            (0o444, 0o644, 0o644),
        ] {
            set(&path, database);
            set(&log, before);
            db.execute_sql("SELECT * FROM t").unwrap();
            assert_eq!(mode(&log), after, "{database:o} {before:o}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
