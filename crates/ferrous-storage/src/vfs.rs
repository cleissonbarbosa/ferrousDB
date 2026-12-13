//! Virtual File System (VFS) abstraction for FerrousDB.
//!
//! Every disk operation in the storage engine goes through [`Vfs`] and
//! [`VfsFile`]. Three implementations are provided:
//! - [`OsVfs`]: real OS files using positional I/O (`pread`/`pwrite` on Unix,
//!   `seek_read`/`seek_write` on Windows) and OS file locks (`File::lock*`).
//! - [`MemoryVfs`]: in-memory filesystem used by `Database::in_memory()` so
//!   memory databases execute the exact same Pager/WAL/B+Tree code paths.
//! - [`FaultInjectVfs`]: deterministic crash/power-loss/torn-write simulator
//!   for Deterministic Simulation Testing (DST).

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
};

/// Flags controlling how a file is opened through a [`Vfs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFlags {
    pub read: bool,
    pub write: bool,
    pub create: bool,
}

impl OpenFlags {
    pub const READ_WRITE_CREATE: Self = Self {
        read: true,
        write: true,
        create: true,
    };

    pub const READ_ONLY: Self = Self {
        read: true,
        write: false,
        create: false,
    };
}

/// Pluggable filesystem abstraction.
pub trait Vfs: Send + Sync + 'static {
    type File: VfsFile;

    fn open(&self, path: &Path, flags: OpenFlags) -> io::Result<Self::File>;
    fn delete(&self, path: &Path) -> io::Result<()>;
    fn exists(&self, path: &Path) -> bool;
    fn sync_dir(&self, path: &Path) -> io::Result<()>;
}

/// What Windows answers to who reads or writes what another handle has locked:
/// `ERROR_LOCK_VIOLATION`.
const LOCK_VIOLATION: i32 = 33;

/// Whether `file` was not read or written because of a lock on it, where locks
/// do that.
pub(crate) fn is_lock_violation<F: VfsFile>(file: &F, err: &io::Error) -> bool {
    file.locks_are_mandatory() && err.raw_os_error() == Some(LOCK_VIOLATION)
}

/// Positional-I/O file handle with shared/exclusive locking.
pub trait VfsFile: Send + Sync + 'static {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()>;
    fn sync_all(&self) -> io::Result<()>;
    fn file_size(&self) -> io::Result<u64>;
    fn set_len(&self, size: u64) -> io::Result<()>;
    fn lock_shared(&self) -> io::Result<()>;
    fn lock_exclusive(&self) -> io::Result<()>;
    fn try_lock_exclusive(&self) -> io::Result<bool>;
    fn unlock(&self) -> io::Result<()>;

    /// As [`VfsFile::sync_all`], for what was written and how to find it: it may
    /// leave out the time of the last change, and the like.
    fn sync_data(&self) -> io::Result<()> {
        self.sync_all()
    }

    /// Whether a write, and the sync of it, take much less where the file already
    /// had bytes than where it grew, which the file system has to write down as
    /// well. Then a log is worth making longer than it has to be, and leaving as
    /// long as it is when it starts over.
    fn faster_in_place(&self) -> bool {
        false
    }

    /// Reads the first bytes of the file, as many as there are for `buf`, and
    /// says how many that is.
    fn read_start(&self, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.file_size()?.min(buf.len() as u64) as usize;
        self.read_exact_at(0, &mut buf[..len])?;
        Ok(len)
    }

    /// Whether a lock also stops reads and writes, as on Windows (`LockFileEx`),
    /// rather than only other locks, as `flock` does on Unix. Under a mandatory
    /// shared lock nobody can write the file, not even the handle that holds it;
    /// under an exclusive one only that handle can read or write it. A file whose
    /// locks are mandatory cannot be both locked for as long as it is open and
    /// written, which is what the WAL does with its lock where they are not.
    fn locks_are_mandatory(&self) -> bool {
        false
    }

    /// Whether what a crash loses of a file that was never synced is missing
    /// from it, or reads as zeros, as on a file system. Then a database that was
    /// being made when the power failed is told from one that is damaged, and a
    /// new one needs no sync before its first commit.
    ///
    /// Not so where the bytes are changed on their way to the disk: zeros that
    /// do not decrypt may as well be of another key.
    fn lost_bytes_are_zeros(&self) -> bool {
        false
    }
}

/// Object-safe wrapper around a boxed [`VfsFile`] for custom plugin VFS backends
/// (e.g. WASM OPFS `FileSystemSyncAccessHandle`, cloud storage, custom IO).
pub struct DynVfsFile(pub Box<dyn VfsFile>);

impl VfsFile for DynVfsFile {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_exact_at(offset, buf)
    }

    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.0.write_all_at(offset, buf)
    }

    fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }

    fn file_size(&self) -> io::Result<u64> {
        self.0.file_size()
    }

    fn sync_data(&self) -> io::Result<()> {
        self.0.sync_data()
    }

    fn faster_in_place(&self) -> bool {
        self.0.faster_in_place()
    }

    fn read_start(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read_start(buf)
    }

    fn set_len(&self, size: u64) -> io::Result<()> {
        self.0.set_len(size)
    }

    fn lock_shared(&self) -> io::Result<()> {
        self.0.lock_shared()
    }

    fn lock_exclusive(&self) -> io::Result<()> {
        self.0.lock_exclusive()
    }

    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.0.try_lock_exclusive()
    }

    fn unlock(&self) -> io::Result<()> {
        self.0.unlock()
    }

    fn locks_are_mandatory(&self) -> bool {
        self.0.locks_are_mandatory()
    }

    fn lost_bytes_are_zeros(&self) -> bool {
        self.0.lost_bytes_are_zeros()
    }
}

/// Object-safe [`Vfs`] backend trait for dynamic plugin filesystems.
pub trait DynVfsBackend: Send + Sync + 'static {
    fn open(&self, path: &Path, flags: OpenFlags) -> io::Result<Box<dyn VfsFile>>;
    fn delete(&self, path: &Path) -> io::Result<()>;
    fn exists(&self, path: &Path) -> bool;
    fn sync_dir(&self, path: &Path) -> io::Result<()>;
}

/// Concrete [`Vfs`] adapter wrapping any [`DynVfsBackend`].
#[derive(Clone)]
pub struct DynVfs(Arc<dyn DynVfsBackend>);

impl DynVfs {
    pub fn new(backend: Arc<dyn DynVfsBackend>) -> Self {
        Self(backend)
    }
}

impl Vfs for DynVfs {
    type File = DynVfsFile;

    fn open(&self, path: &Path, flags: OpenFlags) -> io::Result<Self::File> {
        self.0.open(path, flags).map(DynVfsFile)
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        self.0.delete(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.0.exists(path)
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.0.sync_dir(path)
    }
}

// ---------------------------------------------------------------------------
// OsVfs
// ---------------------------------------------------------------------------

/// Operating-system filesystem implementation.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsVfs;

pub struct OsFile {
    file: File,
}

/// Opens a file so that reading it does not write down when it was last read,
/// which Linux does, by default, for the first read after each write: a commit
/// looks at the log before it writes there, and that was half of looking.
///
/// `None` where it cannot be done. Only who owns a file may ask for it.
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64"
    )
))]
fn open_without_access_time(options: &OpenOptions, path: &Path) -> Option<File> {
    use std::os::unix::fs::OpenOptionsExt;
    const O_NOATIME: i32 = 0o1_000_000;
    options.clone().custom_flags(O_NOATIME).open(path).ok()
}

#[cfg(not(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64"
    )
)))]
fn open_without_access_time(_: &OpenOptions, _: &Path) -> Option<File> {
    None
}

impl Vfs for OsVfs {
    type File = OsFile;

    fn open(&self, path: &Path, flags: OpenFlags) -> io::Result<Self::File> {
        let mut options = OpenOptions::new();
        options
            .read(flags.read)
            .write(flags.write)
            .create(flags.create);
        if let Some(file) = open_without_access_time(&options, path) {
            return Ok(OsFile { file });
        }
        let file = options.open(path)?;
        Ok(OsFile { file })
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            if let Some(parent) = path.parent() {
                let dir = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                if let Ok(handle) = File::open(dir) {
                    let _ = handle.sync_all();
                }
            }
        }
        #[cfg(not(unix))]
        let _ = path;
        Ok(())
    }
}

impl VfsFile for OsFile {
    /// In one call to the system: a file gives less than is asked only where it
    /// ends.
    #[cfg(unix)]
    fn read_start(&self, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::unix::fs::FileExt;
        loop {
            match self.file.read_at(buf, 0) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                read => return read,
            }
        }
    }

    #[cfg(unix)]
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        self.file.read_exact_at(buf, offset)
    }

    #[cfg(windows)]
    fn read_exact_at(&self, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            let n = self.file.seek_read(buf, offset)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF reading file",
                ));
            }
            offset += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    fn read_exact_at(&self, _offset: u64, _buf: &mut [u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "OsFile positional read is unsupported on this target",
        ))
    }

    #[cfg(unix)]
    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        self.file.write_all_at(buf, offset)
    }

    #[cfg(windows)]
    fn write_all_at(&self, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            let n = self.file.seek_write(buf, offset)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            offset += n as u64;
            buf = &buf[n..];
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    fn write_all_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "OsFile positional write is unsupported on this target",
        ))
    }

    fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    fn sync_data(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    /// On ext4, half the time of a sync, and a third of that of a write.
    fn faster_in_place(&self) -> bool {
        cfg!(target_os = "linux")
    }

    fn file_size(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_len(&self, size: u64) -> io::Result<()> {
        self.file.set_len(size)
    }

    fn lock_shared(&self) -> io::Result<()> {
        self.file.lock_shared()
    }

    fn lock_exclusive(&self) -> io::Result<()> {
        self.file.lock()
    }

    fn try_lock_exclusive(&self) -> io::Result<bool> {
        match self.file.try_lock() {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(err)) => Err(err),
        }
    }

    fn unlock(&self) -> io::Result<()> {
        self.file.unlock()
    }

    fn locks_are_mandatory(&self) -> bool {
        cfg!(windows)
    }

    fn lost_bytes_are_zeros(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// MemoryVfs
// ---------------------------------------------------------------------------

/// Shared in-memory filesystem.
///
/// Its locks are advisory, as on Unix, unless it is made by
/// [`MemoryVfs::with_mandatory_locks`], whose files follow the rules of Windows.
#[derive(Debug, Default, Clone)]
pub struct MemoryVfs {
    files: Arc<Mutex<HashMap<PathBuf, Arc<MemFileInner>>>>,
    mandatory_locks: bool,
}

#[derive(Debug, Default)]
struct MemFileInner {
    data: RwLock<Vec<u8>>,
    /// Lock state: `0` = unlocked, `>0` = shared readers, `-1` = exclusive writer.
    lock_state: Mutex<i32>,
}

#[derive(Debug, Clone)]
pub struct MemoryFile {
    inner: Arc<MemFileInner>,
    writable: bool,
    held_lock: Arc<Mutex<i8>>, // 0 none, 1 shared, -1 exclusive
    mandatory_locks: bool,
}

impl MemoryVfs {
    pub fn new() -> Self {
        Self::default()
    }

    /// A filesystem in memory whose locks are mandatory, as on Windows: a shared
    /// lock stops every write to the file, and an exclusive lock stops reads and
    /// writes through any other handle. It shows on any system what fails on
    /// Windows only.
    pub fn with_mandatory_locks() -> Self {
        Self {
            mandatory_locks: true,
            ..Self::default()
        }
    }

    /// Reads the raw bytes of a file in memory (useful for inspection and fuzzing).
    pub fn snapshot_bytes(&self, path: &Path) -> Option<Vec<u8>> {
        let map = self.files.lock().unwrap();
        let file = map.get(path)?;
        let bytes = file.data.read().unwrap().clone();
        Some(bytes)
    }

    /// Seeds a file in memory with exact bytes (useful for corruption/fuzz tests).
    pub fn seed_bytes(&self, path: impl Into<PathBuf>, bytes: Vec<u8>) {
        let mut map = self.files.lock().unwrap();
        let inner = Arc::new(MemFileInner {
            data: RwLock::new(bytes),
            lock_state: Mutex::new(0),
        });
        map.insert(path.into(), inner);
    }
}

impl Vfs for MemoryVfs {
    type File = MemoryFile;

    fn open(&self, path: &Path, flags: OpenFlags) -> io::Result<Self::File> {
        let mut map = self.files.lock().unwrap();
        let inner = if let Some(existing) = map.get(path) {
            Arc::clone(existing)
        } else if flags.create {
            let fresh = Arc::new(MemFileInner::default());
            map.insert(path.to_path_buf(), Arc::clone(&fresh));
            fresh
        } else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("memory file not found: {}", path.display()),
            ));
        };
        Ok(MemoryFile {
            inner,
            writable: flags.write,
            held_lock: Arc::new(Mutex::new(0)),
            mandatory_locks: self.mandatory_locks,
        })
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        let mut map = self.files.lock().unwrap();
        map.remove(path);
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        self.files.lock().unwrap().contains_key(path)
    }

    fn sync_dir(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for MemoryFile {
    fn drop(&mut self) {
        let _ = self.unlock();
    }
}

impl MemoryFile {
    /// Fails where Windows refuses the access with `ERROR_LOCK_VIOLATION`
    /// (os error 33), if the locks of this file are mandatory.
    fn check_mandatory_lock(&self, write: bool) -> io::Result<()> {
        if !self.mandatory_locks {
            return Ok(());
        }
        let held = *self.held_lock.lock().unwrap();
        let state = *self.inner.lock_state.lock().unwrap();
        let refused = if state < 0 {
            held != -1
        } else {
            write && state > 0
        };
        if refused {
            return Err(io::Error::from_raw_os_error(LOCK_VIOLATION));
        }
        Ok(())
    }
}

impl VfsFile for MemoryFile {
    fn locks_are_mandatory(&self) -> bool {
        self.mandatory_locks
    }

    fn lost_bytes_are_zeros(&self) -> bool {
        true
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.check_mandatory_lock(false)?;
        let data = self.inner.data.read().unwrap();
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range overflow"))?;
        if end > data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF in MemoryFile",
            ));
        }
        buf.copy_from_slice(&data[start..end]);
        Ok(())
    }

    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "MemoryFile opened read-only",
            ));
        }
        self.check_mandatory_lock(true)?;
        let mut data = self.inner.data.write().unwrap();
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range overflow"))?;
        if end > data.len() {
            data.resize(end, 0);
        }
        data[start..end].copy_from_slice(buf);
        Ok(())
    }

    fn sync_all(&self) -> io::Result<()> {
        Ok(())
    }

    fn file_size(&self) -> io::Result<u64> {
        Ok(self.inner.data.read().unwrap().len() as u64)
    }

    fn set_len(&self, size: u64) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "MemoryFile opened read-only",
            ));
        }
        self.check_mandatory_lock(true)?;
        let mut data = self.inner.data.write().unwrap();
        let len = usize::try_from(size)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "size overflow"))?;
        data.resize(len, 0);
        Ok(())
    }

    fn lock_shared(&self) -> io::Result<()> {
        let mut held = self.held_lock.lock().unwrap();
        if self.mandatory_locks && *held != 0 {
            // Windows gives a handle both locks, and keeps both: the exclusive
            // one is not turned into a shared one, and each has to be let go.
            return Err(io::Error::other("this handle has a lock already"));
        }
        if *held == 1 {
            return Ok(());
        }
        let mut state = self.inner.lock_state.lock().unwrap();
        if *held == -1 {
            *state = 1;
            *held = 1;
            return Ok(());
        }
        if *state < 0 {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "exclusive lock held",
            ));
        }
        *state += 1;
        *held = 1;
        Ok(())
    }

    fn lock_exclusive(&self) -> io::Result<()> {
        if !self.try_lock_exclusive()? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "lock already held",
            ));
        }
        Ok(())
    }

    fn try_lock_exclusive(&self) -> io::Result<bool> {
        let mut held = self.held_lock.lock().unwrap();
        if *held == -1 {
            // On Windows not even the handle that has the lock is given it again.
            return Ok(!self.mandatory_locks);
        }
        let mut state = self.inner.lock_state.lock().unwrap();
        if *held == 1 {
            if *state == 1 {
                *state = -1;
                *held = -1;
                return Ok(true);
            }
            return Ok(false);
        }
        if *state == 0 {
            *state = -1;
            *held = -1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn unlock(&self) -> io::Result<()> {
        let mut held = self.held_lock.lock().unwrap();
        if *held == 0 {
            return Ok(());
        }
        let mut state = self.inner.lock_state.lock().unwrap();
        if *held == -1 {
            *state = 0;
        } else if *held == 1 {
            *state = (*state - 1).max(0);
        }
        *held = 0;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// FaultInjectVfs (Deterministic Simulation Testing)
// ---------------------------------------------------------------------------

/// Fault-injecting in-memory filesystem for crash-recovery testing (DST).
///
/// Each file separates `volatile` (written but not yet `sync_all`'d) from
/// `durable` (persisted at `sync_all`). Calling [`FaultInjectVfs::power_loss`]
/// discards all unsynced bytes—and can optionally leave a torn 512-byte sector
/// write—simulating an unexpected machine crash.
#[derive(Debug, Clone)]
pub struct FaultInjectVfs {
    state: Arc<FaultVfsState>,
}

#[derive(Debug, Default)]
struct FaultVfsState {
    files: Mutex<HashMap<PathBuf, Arc<FaultFileInner>>>,
    /// When `> 0`, counts down remaining successful writes before failing with EIO.
    fail_after_writes: AtomicU64,
    fail_armed: AtomicBool,
    /// When set, simulates a torn write of `N` bytes on the failing write.
    torn_bytes: AtomicU64,
    total_writes: AtomicU64,
    total_syncs: AtomicU64,
}

#[derive(Debug, Default)]
struct FaultFileInner {
    volatile: RwLock<Vec<u8>>,
    durable: RwLock<Vec<u8>>,
    lock_state: Mutex<i32>,
}

#[derive(Debug, Clone)]
pub struct FaultInjectFile {
    vfs: Arc<FaultVfsState>,
    inner: Arc<FaultFileInner>,
    writable: bool,
    held_lock: Arc<Mutex<i8>>,
}

impl Default for FaultInjectVfs {
    fn default() -> Self {
        Self::new()
    }
}

impl FaultInjectVfs {
    pub fn new() -> Self {
        Self {
            state: Arc::new(FaultVfsState::default()),
        }
    }

    /// Arms a deterministic write failure after `remaining` successful writes.
    /// If `torn_bytes > 0`, the failing write writes only `torn_bytes` before
    /// returning `io::ErrorKind::Other` (simulating a torn sector write).
    pub fn arm_write_failure(&self, remaining: u64, torn_bytes: u64) {
        self.state
            .fail_after_writes
            .store(remaining, Ordering::SeqCst);
        self.state.torn_bytes.store(torn_bytes, Ordering::SeqCst);
        self.state.fail_armed.store(true, Ordering::SeqCst);
    }

    /// Disarms any pending injected failure.
    pub fn disarm(&self) {
        self.state.fail_armed.store(false, Ordering::SeqCst);
    }

    pub fn total_writes(&self) -> u64 {
        self.state.total_writes.load(Ordering::SeqCst)
    }

    pub fn total_syncs(&self) -> u64 {
        self.state.total_syncs.load(Ordering::SeqCst)
    }

    /// Simulates a sudden power loss: every file reverts to its last `sync_all`
    /// durable image (keeping any torn prefix if `preserve_torn_volatile` is
    /// true for files that had unsynced data) and all locks are dropped.
    pub fn power_loss(&self) {
        self.disarm();
        let files = self.state.files.lock().unwrap();
        for inner in files.values() {
            let durable = inner.durable.read().unwrap().clone();
            *inner.volatile.write().unwrap() = durable;
            *inner.lock_state.lock().unwrap() = 0;
        }
    }

    /// Simulates a crash that also flushed a torn prefix of the volatile buffer
    /// into durable storage for `path` (e.g., 512 bytes of a 4096-byte page).
    pub fn power_loss_with_torn_tail(&self, path: &Path, partial_bytes: usize) {
        self.disarm();
        let files = self.state.files.lock().unwrap();
        for (p, inner) in files.iter() {
            let mut durable = inner.durable.read().unwrap().clone();
            if p == path {
                let volatile = inner.volatile.read().unwrap();
                if volatile.len() > durable.len() {
                    let take = (durable.len() + partial_bytes).min(volatile.len());
                    durable.extend_from_slice(&volatile[durable.len()..take]);
                } else {
                    // Apply partial diff bytes from the first differing offset
                    if let Some(first_diff) = durable
                        .iter()
                        .zip(volatile.iter())
                        .position(|(a, b)| a != b)
                    {
                        let end = (first_diff + partial_bytes).min(volatile.len());
                        durable[first_diff..end].copy_from_slice(&volatile[first_diff..end]);
                    }
                }
            }
            *inner.durable.write().unwrap() = durable.clone();
            *inner.volatile.write().unwrap() = durable;
            *inner.lock_state.lock().unwrap() = 0;
        }
    }

    /// Returns a cloned copy of the current durable image of `path`.
    pub fn durable_bytes(&self, path: &Path) -> Option<Vec<u8>> {
        let files = self.state.files.lock().unwrap();
        let inner = files.get(path)?;
        let bytes = inner.durable.read().unwrap().clone();
        Some(bytes)
    }
}

impl Vfs for FaultInjectVfs {
    type File = FaultInjectFile;

    fn open(&self, path: &Path, flags: OpenFlags) -> io::Result<Self::File> {
        let mut files = self.state.files.lock().unwrap();
        let inner = if let Some(existing) = files.get(path) {
            Arc::clone(existing)
        } else if flags.create {
            let fresh = Arc::new(FaultFileInner::default());
            files.insert(path.to_path_buf(), Arc::clone(&fresh));
            fresh
        } else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("fault-vfs file not found: {}", path.display()),
            ));
        };
        Ok(FaultInjectFile {
            vfs: Arc::clone(&self.state),
            inner,
            writable: flags.write,
            held_lock: Arc::new(Mutex::new(0)),
        })
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        self.state.files.lock().unwrap().remove(path);
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        self.state.files.lock().unwrap().contains_key(path)
    }

    fn sync_dir(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for FaultInjectFile {
    fn drop(&mut self) {
        let _ = self.unlock();
    }
}

impl VfsFile for FaultInjectFile {
    fn faster_in_place(&self) -> bool {
        true
    }

    fn lost_bytes_are_zeros(&self) -> bool {
        true
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let data = self.inner.volatile.read().unwrap();
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range overflow"))?;
        if end > data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF in FaultInjectFile",
            ));
        }
        buf.copy_from_slice(&data[start..end]);
        Ok(())
    }

    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "FaultInjectFile opened read-only",
            ));
        }
        if self.vfs.fail_armed.load(Ordering::SeqCst) {
            let prev = loop {
                let cur = self.vfs.fail_after_writes.load(Ordering::SeqCst);
                let next = cur.saturating_sub(1);
                if self
                    .vfs
                    .fail_after_writes
                    .compare_exchange(cur, next, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    break cur;
                }
            };
            if prev == 0 {
                let torn = self.vfs.torn_bytes.load(Ordering::SeqCst) as usize;
                if torn > 0 {
                    let prefix = torn.min(buf.len());
                    let start = offset as usize;
                    let end = start + prefix;
                    let mut data = self.inner.volatile.write().unwrap();
                    if end > data.len() {
                        data.resize(end, 0);
                    }
                    data[start..end].copy_from_slice(&buf[..prefix]);
                    // Persist torn bytes to simulate power failure mid-sector
                    let mut durable = self.inner.durable.write().unwrap();
                    if end > durable.len() {
                        durable.resize(end, 0);
                    }
                    durable[start..end].copy_from_slice(&buf[..prefix]);
                }
                return Err(io::Error::other("injected write fault"));
            }
        }
        self.vfs.total_writes.fetch_add(1, Ordering::SeqCst);
        let mut data = self.inner.volatile.write().unwrap();
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range overflow"))?;
        if end > data.len() {
            data.resize(end, 0);
        }
        data[start..end].copy_from_slice(buf);
        Ok(())
    }

    fn sync_all(&self) -> io::Result<()> {
        self.vfs.total_syncs.fetch_add(1, Ordering::SeqCst);
        let vol = self.inner.volatile.read().unwrap().clone();
        *self.inner.durable.write().unwrap() = vol;
        Ok(())
    }

    fn file_size(&self) -> io::Result<u64> {
        Ok(self.inner.volatile.read().unwrap().len() as u64)
    }

    fn set_len(&self, size: u64) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "FaultInjectFile opened read-only",
            ));
        }
        let mut data = self.inner.volatile.write().unwrap();
        data.resize(size as usize, 0);
        Ok(())
    }

    fn lock_shared(&self) -> io::Result<()> {
        let mut held = self.held_lock.lock().unwrap();
        if *held == 1 {
            return Ok(());
        }
        let mut state = self.inner.lock_state.lock().unwrap();
        if *state < 0 {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "exclusive lock held",
            ));
        }
        *state += 1;
        *held = 1;
        Ok(())
    }

    fn lock_exclusive(&self) -> io::Result<()> {
        if !self.try_lock_exclusive()? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "lock already held",
            ));
        }
        Ok(())
    }

    fn try_lock_exclusive(&self) -> io::Result<bool> {
        let mut held = self.held_lock.lock().unwrap();
        if *held == -1 {
            return Ok(true);
        }
        let mut state = self.inner.lock_state.lock().unwrap();
        if *state == 0 {
            *state = -1;
            *held = -1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn unlock(&self) -> io::Result<()> {
        let mut held = self.held_lock.lock().unwrap();
        if *held == 0 {
            return Ok(());
        }
        let mut state = self.inner.lock_state.lock().unwrap();
        if *held == -1 {
            *state = 0;
        } else if *held == 1 {
            *state = (*state - 1).max(0);
        }
        *held = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_vfs_roundtrip_and_locks() {
        let vfs = MemoryVfs::new();
        let path = Path::new("test.db");
        let f1 = vfs.open(path, OpenFlags::READ_WRITE_CREATE).unwrap();
        f1.write_all_at(0, b"hello world").unwrap();

        let f2 = vfs.open(path, OpenFlags::READ_ONLY).unwrap();
        let mut buf = [0u8; 5];
        f2.read_exact_at(6, &mut buf).unwrap();
        assert_eq!(&buf, b"world");

        f1.lock_shared().unwrap();
        f2.lock_shared().unwrap();
        assert!(!f1.try_lock_exclusive().unwrap());
        f2.unlock().unwrap();
        assert!(f1.try_lock_exclusive().unwrap());
        assert!(f2.lock_shared().is_err());
        f1.unlock().unwrap();
        f2.lock_shared().unwrap();
    }

    #[test]
    fn fault_inject_vfs_drops_unsynced_writes_on_power_loss() {
        let vfs = FaultInjectVfs::new();
        let path = Path::new("crash.db");
        let f = vfs.open(path, OpenFlags::READ_WRITE_CREATE).unwrap();
        f.write_all_at(0, b"AAAA").unwrap();
        f.sync_all().unwrap();
        f.write_all_at(0, b"BBBB").unwrap(); // not synced

        vfs.power_loss();

        let f2 = vfs.open(path, OpenFlags::READ_ONLY).unwrap();
        let mut buf = [0u8; 4];
        f2.read_exact_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"AAAA");
    }
}
