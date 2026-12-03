//! Keeping the statement log from growing without limit.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// Size in bytes at which the statement log is put aside and a new one
/// started. One earlier log is kept, so the two take about twice this much
/// disk: a log only passes the limit by its last statement.
pub(crate) const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// Path the log at `path` is moved to when it is full.
pub(crate) fn previous_log_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// Moves the log at `path` aside if it holds `limit` bytes or more, replacing
/// the one moved aside before.
///
/// Only a regular file is moved. A link or a device put in its place, such as
/// a link to `/dev/null`, was put there by someone to handle the log their
/// own way.
pub(crate) fn rotate_if_full(path: &Path, limit: u64) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() >= limit => {
            fs::rename(path, previous_log_path(path))
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FerrousDB, FerrousDBError};
    use std::{
        fs::File,
        sync::atomic::{AtomicUsize, Ordering},
    };

    /// A directory of its own for one test, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "ferrous_db-log-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        fn open(&self) -> FerrousDB {
            FerrousDB::open(self.file("data.ferrous")).unwrap()
        }

        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.file(name)).unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_log_is_moved_aside_only_once_it_is_full() {
        let dir = TempDir::new();
        let (log, previous) = (dir.file("a.log"), dir.file("a.log.1"));

        rotate_if_full(&log, 3).unwrap();
        fs::write(&log, "12").unwrap();
        rotate_if_full(&log, 3).unwrap();
        assert!(log.exists() && !previous.exists());

        fs::write(&log, "123").unwrap();
        rotate_if_full(&log, 3).unwrap();
        assert!(!log.exists());
        assert_eq!(dir.read("a.log.1"), "123");

        // Only one earlier log is kept.
        fs::write(&log, "4567").unwrap();
        rotate_if_full(&log, 3).unwrap();
        assert_eq!(dir.read("a.log.1"), "4567");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_log_redirected_by_a_link_is_left_alone() {
        let dir = TempDir::new();
        fs::write(dir.file("elsewhere"), "12345").unwrap();
        std::os::unix::fs::symlink("elsewhere", dir.file("a.log")).unwrap();

        rotate_if_full(&dir.file("a.log"), 3).unwrap();

        assert!(dir.file("a.log").is_symlink());
        assert!(!dir.file("a.log.1").exists());
    }

    #[test]
    fn statements_rotate_the_log_of_the_database() {
        let dir = TempDir::new();
        let mut db = dir.open();
        db.execute_sql("CREATE TABLE t (n INTEGER)").unwrap();
        assert!(!dir.file("ferrousdb.log.1").exists());

        let log = File::options()
            .write(true)
            .open(dir.file("ferrousdb.log"))
            .unwrap();
        log.set_len(MAX_LOG_BYTES).unwrap();
        db.execute_sql("INSERT INTO t (n) VALUES (7)").unwrap();

        let previous = fs::metadata(dir.file("ferrousdb.log.1")).unwrap();
        assert_eq!(previous.len(), MAX_LOG_BYTES);
        let log = dir.read("ferrousdb.log");
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("INSERT INTO t"), "{log}");
    }

    /// The log is not part of any recovery, so failing to put it aside only
    /// makes it longer.
    #[test]
    fn a_log_that_cannot_be_moved_aside_is_still_written() {
        let dir = TempDir::new();
        let mut db = dir.open();
        File::create(dir.file("ferrousdb.log"))
            .and_then(|log| log.set_len(MAX_LOG_BYTES))
            .unwrap();
        fs::create_dir_all(dir.file("ferrousdb.log.1").join("in the way")).unwrap();

        db.execute_sql("CREATE TABLE t (n INTEGER)").unwrap();

        let log = fs::metadata(dir.file("ferrousdb.log")).unwrap();
        assert!(log.len() > MAX_LOG_BYTES);
    }

    #[test]
    fn a_log_that_cannot_be_written_stops_changes_but_not_selects() {
        let dir = TempDir::new();
        let mut db = dir.open();
        db.execute_sql("CREATE TABLE t (n INTEGER)").unwrap();
        fs::remove_file(dir.file("ferrousdb.log")).unwrap();
        fs::create_dir(dir.file("ferrousdb.log")).unwrap();
        let before = db.clone();

        db.execute_sql("SELECT * FROM t").unwrap();
        assert!(matches!(
            db.execute_sql("INSERT INTO t (n) VALUES (1)"),
            Err(FerrousDBError::IoError(_))
        ));
        assert!(db == before);
    }

    #[test]
    fn databases_in_one_directory_have_logs_of_their_own() {
        let dir = TempDir::new();
        for (file, table) in [("data.ferrous", "first"), ("other.ferrous", "second")] {
            let mut db = FerrousDB::open(dir.file(file)).unwrap();
            db.execute_sql(&format!("CREATE TABLE {table} (n INTEGER)"))
                .unwrap();
        }

        let log = dir.read("ferrousdb.log");
        assert!(log.contains("first") && !log.contains("second"), "{log}");
        let log = dir.read("ferrousdb-other.ferrous.log");
        assert!(log.contains("second") && !log.contains("first"), "{log}");
    }

    /// A directory whose name is not valid text used to make every statement
    /// fail, because the log was looked for under a corrected name.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_log_sits_beside_a_database_in_any_directory() {
        use std::os::unix::ffi::OsStrExt;

        let dir = TempDir::new();
        let odd = dir.0.join(std::ffi::OsStr::from_bytes(b"\xff"));
        fs::create_dir(&odd).unwrap();

        let mut db = FerrousDB::open(odd.join("data.ferrous")).unwrap();
        db.execute_sql("CREATE TABLE t (n INTEGER)").unwrap();

        assert!(odd.join("ferrousdb.log").exists());
    }
}
