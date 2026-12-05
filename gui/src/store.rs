//! The files this program keeps its own things in. More than one window can be
//! using them at the same time.

use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use serde::{de::DeserializeOwned, Serialize};

/// How long to wait for another window that is writing the same file.
const TRIES: u32 = 50;
const WAIT: Duration = Duration::from_millis(10);

/// Reads a file. There is nothing when it does not exist, or when it makes no
/// sense; then it is put aside, so that writing another loses nothing.
pub fn read<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let bytes = match fs::read(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        bytes => bytes?,
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok(Some(value)),
        Err(_) => {
            put_aside(path)?;
            Ok(None)
        }
    }
}

/// Changes a file, all or nothing. `change` takes what it has now, if it has
/// anything, so what another window wrote in the meantime is not lost.
pub fn update<T: DeserializeOwned + Serialize>(
    path: &Path,
    change: impl FnOnce(Option<T>) -> T,
) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let _lock = lock(path)?;
    let text = serde_json::to_string_pretty(&change(read(path)?))?;
    let tmp = beside(path, &format!(".{}.tmp", std::process::id()));
    let written = write_private(&tmp, &text).and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Gives a file another name, which no file has.
fn put_aside(path: &Path) -> io::Result<()> {
    let name = |number: u32| match number {
        1 => beside(path, ".invalido"),
        _ => beside(path, &format!(".invalido-{number}")),
    };
    let free = (1..)
        .map(name)
        .find(|name| name.symlink_metadata().is_err());
    fs::rename(path, free.expect("numbers do not end"))
}

/// Keeps other windows from changing a file until what this returns is
/// dropped. The lock is on another file, because this one is replaced.
fn lock(path: &Path) -> io::Result<File> {
    let file = private().open(beside(path, ".lock"))?;
    for _ in 0..TRIES {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => thread::sleep(WAIT),
            // Where there are no locks, there is nothing to wait for.
            Err(TryLockError::Error(_)) => return Ok(file),
        }
    }
    let busy = tr!(
        "outra janela do FerrousDB está usando o arquivo",
        "another FerrousDB window is using the file"
    );
    Err(io::Error::new(io::ErrorKind::WouldBlock, busy))
}

fn beside(path: &Path, end: &str) -> PathBuf {
    let mut name = path.file_name().map_or_else(OsString::new, OsString::from);
    name.push(end);
    path.with_file_name(name)
}

/// Opens files that only the person can read: the queries in them may show
/// private data.
fn private() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

fn write_private(path: &Path, text: &str) -> io::Result<()> {
    use io::Write as _;
    let mut file = private().open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let name = format!("ferrous-gui-store-{name}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn names(folder: &Path) -> Vec<String> {
        let names = fs::read_dir(folder).unwrap();
        let mut names: Vec<String> = names
            .map(|one| one.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn add(path: &Path, number: u32) -> io::Result<()> {
        update(path, |had: Option<Vec<u32>>| {
            let mut had = had.unwrap_or_default();
            had.push(number);
            had
        })
    }

    #[test]
    fn what_is_written_is_read_back_and_only_the_owner_can() {
        let folder = folder("back");
        let path = folder.join("nova").join("a.json");
        assert_eq!(read::<Vec<u32>>(&path).unwrap(), None);
        add(&path, 1).unwrap();
        add(&path, 2).unwrap();
        assert_eq!(read(&path).unwrap(), Some(vec![1, 2]));
        assert_eq!(names(&folder.join("nova")), ["a.json", "a.json.lock"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn what_makes_no_sense_is_put_aside_and_never_over_another() {
        let folder = folder("aside");
        let path = folder.join("a.json");
        for (number, text) in [&b"{ isto nao"[..], b"", b"\"\xff\"", b"{}"]
            .iter()
            .enumerate()
        {
            fs::write(&path, text).unwrap();
            add(&path, number as u32).unwrap();
            assert_eq!(read(&path).unwrap(), Some(vec![number as u32]));
        }
        assert_eq!(
            names(&folder),
            [
                "a.json",
                "a.json.invalido",
                "a.json.invalido-2",
                "a.json.invalido-3",
                "a.json.invalido-4",
                "a.json.lock"
            ]
        );
        let first = fs::read(folder.join("a.json.invalido")).unwrap();
        assert_eq!(first, b"{ isto nao");
        fs::remove_dir_all(folder).unwrap();
    }

    /// What cannot be read now may be fine later, so it is left alone.
    #[test]
    fn what_cannot_be_read_is_not_written_over() {
        let folder = folder("unreadable");
        let path = folder.join("a.json");
        // A folder cannot be read as a file, whoever is asking.
        fs::create_dir(&path).unwrap();
        assert!(read::<Vec<u32>>(&path).is_err());
        assert!(add(&path, 1).is_err());
        assert!(path.is_dir());
        assert_eq!(names(&folder), ["a.json", "a.json.lock"]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn changes_made_at_the_same_time_are_all_kept() {
        let folder = folder("together");
        let path = folder.join("a.json");
        thread::scope(|scope| {
            for first in 0..4 {
                let path = &path;
                scope.spawn(move || {
                    for number in 0..10 {
                        // Each one is a window, which would try again.
                        while add(path, first * 100 + number).is_err() {}
                    }
                });
            }
        });
        let had: Vec<u32> = read(&path).unwrap().unwrap();
        assert_eq!(had.len(), 40);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_file_another_window_holds_is_not_waited_for_without_end() {
        let folder = folder("held");
        let path = folder.join("a.json");
        add(&path, 1).unwrap();
        let held = lock(&path).unwrap();
        let err = add(&path, 2).unwrap_err();
        assert!(err.to_string().contains("outra janela"));
        assert_eq!(read(&path).unwrap(), Some(vec![1]));
        drop(held);
        add(&path, 2).unwrap();
        assert_eq!(read(&path).unwrap(), Some(vec![1, 2]));
        fs::remove_dir_all(folder).unwrap();
    }
}
