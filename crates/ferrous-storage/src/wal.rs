//! Write-Ahead Log (WAL) with multi-reader Snapshot Isolation and checkpointing.
//!
//! File layout (`<db>.wal`):
//! - 32-byte `WalHeader`: magic, version, page_size, checkpoint_seq, salt1,
//!   salt2, CRC-32C.
//! - Sequential frames (`1..=N`), each `24 + page_size` bytes:
//!   - `page_id: u32`
//!   - `db_size_after_commit: u32` (`> 0` marks the final commit frame of a tx)
//!   - `salt1: u32`, `salt2: u32`
//!   - `cumulative_crc: u64` (chained 64-bit CRC-32C across frames)
//!   - `page_bytes: [u8; page_size]`
//! - What is after the last frame is not a frame: it has not the salts of the
//!   header, or not the CRC. There may be zeros, written ahead so that the
//!   next commits do not make the file longer, or frames from before a reset.
//!
//! Concurrency guarantees:
//! - Any number of concurrent readers can hold [`ReadSnapshot`]s simultaneously
//!   without blocking a writer or each other.
//! - Checkpointing only writes back frames `<= min(active_reader_marks)` so no
//!   active reader's snapshot is ever overwritten in the main DB file.
//! - Resetting/truncating the WAL happens only when all committed frames are
//!   checkpointed and no readers are active.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
};

use crate::{
    checksum::{crc32c, crc32c_update},
    error::{Result, StorageError},
    page::{KnownPages, PageId, NO_PAGE},
    pager::PageBuildHasher,
    vfs::{OpenFlags, Vfs, VfsFile},
};

pub const WAL_MAGIC: [u8; 8] = *b"FeWAL\0\0\0";
pub const WAL_VERSION: u32 = 1;
pub const WAL_HEADER_SIZE: usize = 32;
pub const WAL_FRAME_HEADER_SIZE: usize = 24;

/// What a frame has before its CRC: the page, the pages of the database, and
/// the salts.
const FRAME_PREFIX_SIZE: usize = 16;

/// The zeros written ahead are as many as the log has bytes, within these.
const LEAST_ROOM: usize = 256 * 1024;
const MOST_ROOM: usize = 1024 * 1024;

/// A log that is longer than this is cut when it starts over, where another is
/// left as long as it was, for the next frames to be written over the old ones.
const MOST_LEFT: u64 = 16 * 1024 * 1024;

/// The frames are written this many bytes at a time, at least one.
const AT_ONCE: usize = 64 * 1024;

/// Durability policy on transaction commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    /// Fsync WAL on every commit and main DB on every checkpoint (crash-safe).
    #[default]
    Full,
    /// Fsync only on checkpoint; WAL writes rely on OS page cache.
    Normal,
    /// Never call fsync (for ephemeral/testing workloads).
    Off,
}

/// Strategy used when checkpointing WAL frames back to the main DB file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointMode {
    /// Checkpoint as many frames as possible without blocking active readers.
    Passive,
    /// Checkpoint and reset/truncate the WAL if no readers block it.
    Truncate,
}

/// Summary of a checkpoint operation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckpointStats {
    /// Total committed frames in the WAL before checkpoint.
    pub wal_frames: u32,
    /// Frames safely written back to the main database file.
    pub checkpointed_frames: u32,
    /// Whether the WAL was reset/truncated after checkpointing all frames.
    pub truncated: bool,
}

/// One committed WAL frame exported for incremental replication or CDC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalFrameRecord {
    pub frame_no: u32,
    pub page_id: PageId,
    /// Non-zero on the final frame of a committed transaction.
    pub db_size_after_commit: u32,
    pub page_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WalHeader {
    page_size: u32,
    checkpoint_seq: u32,
    salt1: u32,
    salt2: u32,
}

impl WalHeader {
    fn encode(&self) -> [u8; WAL_HEADER_SIZE] {
        let mut buf = [0u8; WAL_HEADER_SIZE];
        buf[0..8].copy_from_slice(&WAL_MAGIC);
        buf[8..12].copy_from_slice(&WAL_VERSION.to_le_bytes());
        buf[12..16].copy_from_slice(&self.page_size.to_le_bytes());
        buf[16..20].copy_from_slice(&self.checkpoint_seq.to_le_bytes());
        buf[20..24].copy_from_slice(&self.salt1.to_le_bytes());
        buf[24..28].copy_from_slice(&self.salt2.to_le_bytes());
        let crc = crc32c(&buf[0..28]);
        buf[28..32].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    fn decode(buf: &[u8; WAL_HEADER_SIZE]) -> Option<Self> {
        if buf[0..8] != WAL_MAGIC {
            return None;
        }
        let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        if version != WAL_VERSION {
            return None;
        }
        let stored_crc = u32::from_le_bytes(buf[28..32].try_into().unwrap());
        if stored_crc != crc32c(&buf[0..28]) {
            return None;
        }
        Some(Self {
            page_size: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            checkpoint_seq: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            salt1: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
            salt2: u32::from_le_bytes(buf[24..28].try_into().unwrap()),
        })
    }

    /// Whether what starts with `prefix` was written as a frame after this
    /// header, rather than before it or ahead of any.
    fn has_frame(&self, prefix: &[u8]) -> bool {
        let salts = [self.salt1.to_le_bytes(), self.salt2.to_le_bytes()];
        prefix.get(8..FRAME_PREFIX_SIZE) == Some(salts.as_flattened())
    }

    fn initial_chain_crc(&self) -> (u32, u32) {
        let enc = self.encode();
        let lo = crc32c(&enc);
        let hi = crc32c_update(self.salt1 ^ self.salt2, &enc);
        (lo, hi)
    }
}

/// What is known of the checksums that pages have inside.
#[derive(Debug, Clone, Copy)]
enum Sums {
    Right,
    Any,
}

/// The first is of the prefix and then the page, and the second of the page
/// and then the prefix. `over_page` goes on over the page with the first, so
/// that its bytes are gone over at most once for both.
fn frame_chain_crc(
    prev: (u32, u32),
    header_prefix: &[u8; 16],
    pages: &KnownPages,
    over_page: impl FnOnce(u32) -> u32,
) -> (u32, u32) {
    let before_page = crc32c_update(prev.0, header_prefix);
    let lo = over_page(before_page);
    let after_page = lo ^ pages.over(before_page ^ prev.1);
    (lo, crc32c_update(after_page, header_prefix))
}

fn pack_crc(pair: (u32, u32)) -> u64 {
    u64::from(pair.0) | (u64::from(pair.1) << 32)
}

fn unpack_crc(val: u64) -> (u32, u32) {
    (val as u32, (val >> 32) as u32)
}

fn random_salt() -> (u32, u32) {
    #[cfg(not(target_arch = "wasm32"))]
    let bytes = {
        let mut b = [0u8; 8];
        if getrandom::fill(&mut b).is_err() {
            b = 0x9E37_79B9_7F4A_7C15u64.to_le_bytes();
        }
        b
    };
    #[cfg(target_arch = "wasm32")]
    let bytes = {
        static COUNTER: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0x9E37_79B9_7F4A_7C15);
        let v = COUNTER.fetch_add(0xBF58_476D_1CE4_E5B9, std::sync::atomic::Ordering::Relaxed);
        v.to_le_bytes()
    };
    let s1 = u32::from_le_bytes(bytes[0..4].try_into().unwrap()).max(1);
    let s2 = u32::from_le_bytes(bytes[4..8].try_into().unwrap()).max(1);
    (s1, s2)
}

/// Derives `<db>.wal` from `<db>`.
pub fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".wal");
    PathBuf::from(os)
}

/// The size of the pages in the log beside `db_path`, if there is one that has
/// any.
pub(crate) fn page_size_beside<V: Vfs>(vfs: &V, db_path: &Path) -> Option<usize> {
    let path = wal_path_for(db_path);
    if !vfs.exists(&path) {
        return None;
    }
    let file = vfs.open(&path, OpenFlags::READ_ONLY).ok()?;
    let mut header = [0u8; WAL_HEADER_SIZE];
    file.read_exact_at(0, &mut header).ok()?;
    let page_size = WalHeader::decode(&header)?.page_size;
    // As large as the header of a database can say.
    u16::try_from(page_size).ok().map(usize::from)
}

/// The frames that have a page, in order. Most pages of a transaction are
/// written once before the log starts over, and take no more memory than this.
#[derive(Debug, Default)]
struct Frames {
    /// `0` if there is none: the first frame is `1`.
    first: u32,
    rest: Vec<u32>,
}

impl Frames {
    fn push(&mut self, frame: u32) {
        match self.first {
            0 => self.first = frame,
            _ => self.rest.push(frame),
        }
    }

    fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        let first = Some(self.first).filter(|&frame| frame != 0);
        first.into_iter().chain(self.rest.iter().copied())
    }

    /// The last one that is not after `mark`.
    fn up_to(&self, mark: u32) -> Option<u32> {
        match self.rest.partition_point(|&frame| frame <= mark) {
            0 => Some(self.first).filter(|first| (1..=mark).contains(first)),
            count => Some(self.rest[count - 1]),
        }
    }
}

type PageFrames = HashMap<PageId, Frames, PageBuildHasher>;

/// In-memory index of all committed WAL frames and active reader marks.
#[derive(Debug)]
struct WalIndex {
    header: WalHeader,
    /// Incremented every time the WAL is reset/truncated so buffer pool cache
    /// keys never alias frames from an earlier WAL generation.
    generation: u64,
    /// Last valid committed frame number (`0` = empty WAL).
    committed_frame: u32,
    /// Chain checksum at `committed_frame`.
    committed_crc: (u32, u32),
    /// Database page count as of `committed_frame` (`0` if WAL is empty).
    committed_db_pages: u32,
    /// Highest frame already synced into the main DB file.
    checkpointed_frame: u32,
    /// Highest frame known to be on the disk in the log itself. The ones that
    /// were found in the file may not be: who wrote them may not have synced.
    synced_frame: u32,
    /// For each PageId, sorted list of committed frame numbers.
    page_frames: PageFrames,
    /// Active concurrent readers: `(reader_id, max_frame)`.
    active_readers: Vec<(u64, u32)>,
}

/// Snapshot held by an active reader. Drops its read mark automatically.
pub struct ReadSnapshot<V: Vfs> {
    wal: Arc<Wal<V>>,
    reader_id: u64,
    max_frame: u32,
    generation: u64,
    db_pages: u32,
}

impl<V: Vfs> ReadSnapshot<V> {
    pub fn max_frame(&self) -> u32 {
        self.max_frame
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Database page count recorded by the WAL at this snapshot, or `0` if no
    /// WAL frames are visible (caller reads `DbHeader` from main file).
    pub fn wal_db_pages(&self) -> u32 {
        self.db_pages
    }

    /// Looks up the latest WAL frame `<= max_frame` containing `page_id`.
    pub fn find_frame(&self, page_id: PageId) -> Option<u32> {
        if self.max_frame == 0 {
            return None;
        }
        let idx = self.wal.index.read().unwrap();
        idx.page_frames.get(&page_id)?.up_to(self.max_frame)
    }

    /// [`ReadSnapshot::find_frame`] of each page, with `0` for `None`.
    pub(crate) fn find_frames(&self, page_ids: &[PageId]) -> Vec<u32> {
        let idx = self.wal.index.read().unwrap();
        let frame_of = |page_id| idx.page_frames.get(page_id)?.up_to(self.max_frame);
        page_ids
            .iter()
            .map(|id| frame_of(id).unwrap_or(0))
            .collect()
    }

    /// Reads the raw bytes of a WAL frame (`frame_no >= 1`) into `buf`.
    pub fn read_frame(&self, frame_no: u32, buf: &mut [u8]) -> Result<()> {
        self.wal.read_frame_bytes(frame_no, buf)
    }
}

impl<V: Vfs> Drop for ReadSnapshot<V> {
    fn drop(&mut self) {
        let mut idx = self.wal.index.write().unwrap();
        if let Some(pos) = idx
            .active_readers
            .iter()
            .rposition(|&(id, _)| id == self.reader_id)
        {
            idx.active_readers.swap_remove(pos);
        }
    }
}

/// Write-Ahead Log manager bound to a database file.
pub struct Wal<V: Vfs> {
    vfs: Arc<V>,
    wal_path: PathBuf,
    file: RwLock<Option<V::File>>,
    /// The database file, as the pager has it open.
    db_file: Option<Arc<V::File>>,
    page_size: usize,
    sync_mode: SyncMode,
    read_only: bool,
    index: RwLock<WalIndex>,
    next_reader_id: AtomicU64,
    /// Whether the directory is known to have the file, so that it is not
    /// synced again each time the log starts over.
    dir_synced: AtomicBool,
    /// Whether a commit made the file longer. From the next one that has to,
    /// it is made longer than that: a program that commits once does not need
    /// it.
    grew: AtomicBool,
    /// Whether there may be something after the last frame: zeros written here,
    /// or the frames of before the log started over.
    has_room: AtomicBool,
    /// How long the file is, if nobody else made it longer.
    len: AtomicU64,
    presence: Presence,
    /// What the pages of a commit are put together in, kept for the next one.
    batch: Mutex<Vec<u8>>,
    pages: KnownPages,
}

impl<V: Vfs> Drop for Wal<V> {
    fn drop(&mut self) {
        if let Ok(guard) = self.file.read() {
            if let Some(file) = guard.as_ref() {
                if let Some(locked) = self.presence_on(file) {
                    let _ = locked.unlock();
                }
                if self.has_room.load(Ordering::Relaxed) && !file.locks_are_mandatory() {
                    self.take_room_off(file);
                }
            }
        }
    }
}

/// What is known from the shared lock that this process has while the log is
/// open, which is on the log or on the database file ([`presence_on`]).
///
/// The log starts over, and the database file is written, only under an
/// exclusive lock. So while the shared one is held, the header of the log stays
/// as it is, and others can only add frames to it.
#[derive(Debug, Default)]
struct Presence {
    held: AtomicBool,
    /// How many times the lock was let go of.
    lapses: AtomicU64,
    /// What `lapses` was, and one more, when the header was last read and was
    /// the one in the index.
    seen: AtomicU64,
}

impl Presence {
    fn take<F: VfsFile>(&self, file: &F) -> Result<()> {
        let held = acquire_wal_shared(file);
        let is_held = matches!(held, Ok(true));
        self.held.store(is_held, Ordering::SeqCst);
        held.map(|_| ())
    }

    fn let_go<F: VfsFile>(&self, file: &F) {
        self.held.store(false, Ordering::SeqCst);
        self.lapses.fetch_add(1, Ordering::SeqCst);
        let _ = file.unlock();
    }

    fn lapses(&self) -> u64 {
        self.lapses.load(Ordering::SeqCst)
    }

    /// Says that the header was seen to be the known one, at some time after
    /// `lapses` was asked for.
    fn saw_header(&self, lapses: u64) {
        self.seen.store(lapses + 1, Ordering::SeqCst);
    }

    /// Whether the header has to be as it was when it was last seen.
    fn keeps_header(&self) -> bool {
        self.held.load(Ordering::SeqCst)
            && self.seen.load(Ordering::SeqCst) == self.lapses().wrapping_add(1)
    }
}

/// The file that has the presence lock: the log.
///
/// Not where locks are mandatory, as on Windows: a shared lock there stops every
/// write to the file, the holder's included, so the log could not be written. It
/// is on the database file there, which everybody goes on reading, and which is
/// written only by who is alone and has the exclusive lock.
///
/// `None` if that file is not known, or its locks are not of the same kind: then
/// a checkpoint does not see the other processes.
fn presence_on<'a, F: VfsFile>(db_file: Option<&'a F>, log: &'a F) -> Option<&'a F> {
    match log.locks_are_mandatory() {
        true => db_file.filter(|db_file| db_file.locks_are_mandatory()),
        false => Some(log),
    }
}

/// Takes the shared lock that tells other processes this one has the WAL open,
/// and says whether there is one to hold.
fn acquire_wal_shared<F: VfsFile>(file: &F) -> Result<bool> {
    #[cfg(target_arch = "wasm32")]
    {
        match file.lock_shared() {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::Unsupported => Ok(false),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Err(StorageError::Busy),
            Err(err) => Err(err.into()),
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match file.lock_shared() {
                Ok(()) => return Ok(true),
                Err(err) if err.kind() == std::io::ErrorKind::Unsupported => return Ok(false),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return Err(StorageError::Busy);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
}

/// Restores the WAL presence shared lock when dropped.
struct WalExclusiveGuard<'a, F: VfsFile> {
    /// `None` where there is no such lock: none was taken, and none is given back.
    file: Option<&'a F>,
    presence: &'a Presence,
}

impl<'a, F: VfsFile> WalExclusiveGuard<'a, F> {
    /// `file` is the one that [`presence_on`] says.
    fn try_acquire(file: Option<&'a F>, presence: &'a Presence) -> Result<Option<Self>> {
        let Some(file) = file else {
            return Ok(Some(Self { file, presence }));
        };
        presence.let_go(file);
        // It takes the shared one back if this is not the one returned.
        let guard = Self {
            file: Some(file),
            presence,
        };
        match file.try_lock_exclusive() {
            Ok(true) => Ok(Some(guard)),
            Ok(false) => Ok(None),
            Err(err) if err.kind() == std::io::ErrorKind::Unsupported => Ok(Some(guard)),
            Err(err) => Err(err.into()),
        }
    }
}

impl<F: VfsFile> Drop for WalExclusiveGuard<'_, F> {
    fn drop(&mut self) {
        if let Some(file) = self.file {
            self.presence.let_go(file);
            let _ = self.presence.take(file);
        }
    }
}

impl<V: Vfs> Wal<V> {
    /// Opens (or creates) the WAL for `db_path` and replays any committed
    /// frames into the in-memory `WalIndex`.
    pub fn open(
        vfs: Arc<V>,
        db_path: &Path,
        page_size: usize,
        sync_mode: SyncMode,
        read_only: bool,
    ) -> Result<Arc<Self>> {
        Self::open_beside(vfs, db_path, None, page_size, sync_mode, read_only)
    }

    /// Opens the log as [`Wal::open`] does, beside a database file that is open.
    /// Where the presence lock is on that file, it has to be this same handle.
    pub(crate) fn open_beside(
        vfs: Arc<V>,
        db_path: &Path,
        db_file: Option<Arc<V::File>>,
        page_size: usize,
        sync_mode: SyncMode,
        read_only: bool,
    ) -> Result<Arc<Self>> {
        let wal_path = wal_path_for(db_path);
        let flags = if read_only {
            if vfs.exists(&wal_path) {
                OpenFlags::READ_ONLY
            } else {
                // Read-only with no existing WAL: create a dummy empty in-memory-like view
                // only when file exists; otherwise open read-write-create fails on read-only FS.
                // If no WAL exists in read-only mode, we still open if possible or error on open.
                OpenFlags::READ_ONLY
            }
        } else {
            OpenFlags::READ_WRITE_CREATE
        };

        let presence = Presence::default();
        let file = match vfs.open(&wal_path, flags) {
            Ok(f) => {
                if let Some(locked) = presence_on(db_file.as_deref(), &f) {
                    presence.take(locked)?;
                }
                Some(f)
            }
            Err(err) if read_only && err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(StorageError::Io(err)),
        };

        let default_header = WalHeader {
            page_size: page_size as u32,
            checkpoint_seq: 1,
            salt1: 0,
            salt2: 0,
        };
        let initial_crc = (0, 0);

        let wal = Arc::new(Self {
            vfs,
            wal_path,
            file: RwLock::new(file),
            db_file,
            page_size,
            sync_mode,
            read_only,
            index: RwLock::new(WalIndex {
                header: default_header,
                generation: 1,
                committed_frame: 0,
                committed_crc: initial_crc,
                committed_db_pages: 0,
                checkpointed_frame: 0,
                synced_frame: 0,
                page_frames: PageFrames::default(),
                active_readers: Vec::with_capacity(8),
            }),
            next_reader_id: AtomicU64::new(1),
            dir_synced: AtomicBool::new(false),
            grew: AtomicBool::new(false),
            has_room: AtomicBool::new(false),
            len: AtomicU64::new(0),
            presence,
            batch: Mutex::default(),
            pages: KnownPages::of_size(page_size),
        });

        wal.recover()?;
        Ok(wal)
    }

    pub fn page_size(&self) -> usize {
        self.page_size
    }

    pub fn wal_path(&self) -> &Path {
        &self.wal_path
    }

    /// The file that has the presence lock, where `log` is this log.
    fn presence_on<'a>(&'a self, log: &'a V::File) -> Option<&'a V::File> {
        presence_on(self.db_file.as_deref(), log)
    }

    /// Safe read-path WAL refresh: only re-scans `<db>.wal` for external-process
    /// commits when no in-process readers currently hold snapshots, preventing
    /// any mutation of `WalIndex` underneath active snapshots.
    pub fn refresh_if_changed_idle(&self) -> Result<bool> {
        {
            let idx = self.index.read().unwrap();
            if !idx.active_readers.is_empty() {
                return Ok(false);
            }
        }
        self.refresh_if_changed()
    }

    /// Fast refresh before a read or write transaction: checks whether another
    /// process modified `<db>.wal` (by comparing the 32-byte header, and what
    /// comes after the last frame) and only re-scans frames when an external
    /// change is detected.
    ///
    /// Returns `Ok(true)` if the WAL index was reloaded due to an external change.
    pub fn refresh_if_changed(&self) -> Result<bool> {
        // In read-only mode, the WAL file may not have existed at open() time
        // and could be created later by another writer process.
        if self.file.read().unwrap().is_none() {
            if self.read_only && self.vfs.exists(&self.wal_path) {
                if let Ok(opened) = self.vfs.open(&self.wal_path, OpenFlags::READ_ONLY) {
                    if let Some(locked) = self.presence_on(&opened) {
                        self.presence.take(locked)?;
                    }
                    *self.file.write().unwrap() = Some(opened);
                    self.recover()?;
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let as_known = {
            let guard = self.file.read().unwrap();
            let Some(file) = guard.as_ref() else {
                return Ok(false);
            };
            match self.is_as_known(file) {
                Ok(as_known) => as_known,
                Err(err)
                    if err.kind() == std::io::ErrorKind::InvalidData
                        || err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    drop(guard);
                    self.recover()?;
                    return Ok(true);
                }
                Err(err) => return Err(err.into()),
            }
        };
        if as_known {
            return Ok(false);
        }
        self.scan_commits(true)
    }

    /// Whether the file has the header and the frames that the index has, and
    /// no others.
    fn is_as_known(&self, file: &V::File) -> std::io::Result<bool> {
        let (frames, header) = {
            let idx = self.index.read().unwrap();
            (idx.committed_frame, idx.header)
        };
        if frames > 0 && self.presence.keeps_header() {
            return self.ends_with(file, &header, frames);
        }
        let lapses = self.presence.lapses();
        // An empty log, as it is most of the time that a database is only
        // read, is known from this alone.
        let mut start = [0u8; WAL_HEADER_SIZE + FRAME_PREFIX_SIZE];
        let read = file.read_start(&mut start)?;
        if read == 0 && frames == 0 {
            return Ok(true);
        }
        let (found, first) = start[..read].split_at(read.min(WAL_HEADER_SIZE));
        let found = found.try_into().ok().and_then(WalHeader::decode);
        if found != Some(header) {
            return Ok(false);
        }
        self.presence.saw_header(lapses);
        if frames == 0 {
            return Ok(!header.has_frame(first));
        }
        self.ends_with(file, &header, frames)
    }

    /// Whether the file has no frame of `header` after the first `frames`.
    fn ends_with(&self, file: &V::File, header: &WalHeader, frames: u32) -> std::io::Result<bool> {
        let end = self.end_of(frames);
        let mut next = [0u8; FRAME_PREFIX_SIZE];
        // It is longer than its frames most of the time, and then there is no
        // need to ask.
        if self.len.load(Ordering::Relaxed) >= end + next.len() as u64
            && file.read_exact_at(end, &mut next).is_ok()
        {
            return Ok(!header.has_frame(&next));
        }
        let len = file.file_size()?;
        if len < end + FRAME_PREFIX_SIZE as u64 {
            return Ok(len == end);
        }
        file.read_exact_at(end, &mut next)?;
        Ok(!header.has_frame(&next))
    }

    /// Where the first `frames` of the log end.
    fn end_of(&self, frames: u32) -> u64 {
        let frame_stride = (WAL_FRAME_HEADER_SIZE + self.page_size) as u64;
        WAL_HEADER_SIZE as u64 + u64::from(frames) * frame_stride
    }

    /// Writes zeros from `end`, where the last frame ends, for the next commits
    /// to be written in their place. `buffer` is to be used for it.
    ///
    /// If they cannot be written, the next commits make the file longer.
    fn make_room(&self, file: &V::File, end: u64, buffer: &mut Vec<u8>) {
        self.has_room.store(true, Ordering::Relaxed);
        buffer.clear();
        buffer.resize(64 * 1024, 0);
        let room = (end as usize).clamp(LEAST_ROOM, MOST_ROOM) as u64;
        for at in (end..end + room).step_by(buffer.len()) {
            if file.write_all_at(at, buffer).is_err() {
                return;
            }
            self.len
                .fetch_max(at + buffer.len() as u64, Ordering::Relaxed);
        }
    }

    /// Takes off what is after the last frame, unless some other process has
    /// the log open or changed it.
    fn take_room_off(&self, file: &V::File) {
        if self.index.is_poisoned() {
            return;
        }
        self.presence.let_go(file);
        if !matches!(file.try_lock_exclusive(), Ok(true)) {
            return;
        }
        if matches!(self.is_as_known(file), Ok(true)) {
            let _ = file.set_len(self.end_of(self.committed_frames()));
        }
        let _ = file.unlock();
    }

    /// Scans the WAL file from the beginning and rebuilds `WalIndex` up to the
    /// last valid committed transaction. Uncommitted or torn trailing frames
    /// are safely ignored.
    pub fn recover(&self) -> Result<()> {
        self.scan_commits(false).map(|_| ())
    }

    /// Refreshes from the last committed frame when the WAL is still in the same
    /// cycle. Appended frames keep the same generation and existing read marks.
    fn scan_commits(&self, incremental: bool) -> Result<bool> {
        let guard = self.file.read().unwrap();
        let Some(file) = guard.as_ref() else {
            return Ok(false);
        };
        let reset_empty_index = || {
            let mut idx = self.index.write().unwrap();
            if idx.committed_frame > 0 || !idx.page_frames.is_empty() {
                if !idx.active_readers.is_empty() {
                    return Err(StorageError::Busy);
                }
                idx.generation = idx.generation.wrapping_add(1).max(1);
                idx.committed_frame = 0;
                idx.committed_crc = idx.header.initial_chain_crc();
                idx.committed_db_pages = 0;
                idx.checkpointed_frame = 0;
                idx.synced_frame = 0;
                idx.page_frames.clear();
                return Ok(true);
            }
            Ok(false)
        };
        let len = match file.file_size() {
            Ok(len) => len,
            Err(err)
                if err.kind() == std::io::ErrorKind::InvalidData
                    || err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                // Torn/uninitialized encrypted WAL header from a crash before first sync.
                return reset_empty_index();
            }
            Err(err) => return Err(err.into()),
        };
        if len < WAL_HEADER_SIZE as u64 {
            // Empty or truncated before header: fresh WAL.
            return reset_empty_index();
        }
        let mut hdr_buf = [0u8; WAL_HEADER_SIZE];
        if let Err(err) = file.read_exact_at(0, &mut hdr_buf) {
            if err.kind() == std::io::ErrorKind::InvalidData
                || err.kind() == std::io::ErrorKind::UnexpectedEof
            {
                // Torn WAL header block -> 0 committed frames.
                return reset_empty_index();
            }
            return Err(err.into());
        }
        let Some(header) = WalHeader::decode(&hdr_buf) else {
            // Corrupt/uninitialized header -> treat WAL as having 0 valid commits.
            return reset_empty_index();
        };
        if header.page_size as usize != self.page_size {
            return Err(StorageError::Corrupt(format!(
                "WAL page size {} does not match database page size {}",
                header.page_size, self.page_size
            )));
        }

        let frame_stride = WAL_FRAME_HEADER_SIZE + self.page_size;
        let max_possible = ((len as usize) - WAL_HEADER_SIZE) / frame_stride;

        let (continuing, start_frame, mut chain_crc, mut committed_db_pages) = {
            let idx = self.index.read().unwrap();
            let same_cycle = idx.header == header
                || (idx.committed_frame == 0
                    && idx.header.salt1 == 0
                    && idx.header.checkpoint_seq == header.checkpoint_seq);
            let continuing =
                incremental && same_cycle && max_possible >= idx.committed_frame as usize;
            if continuing && idx.committed_frame > 0 {
                (
                    true,
                    idx.committed_frame,
                    idx.committed_crc,
                    idx.committed_db_pages,
                )
            } else {
                (continuing, 0, header.initial_chain_crc(), 0)
            }
        };
        let mut committed_frame = start_frame;
        let mut committed_crc = chain_crc;
        let mut page_frames = PageFrames::default();

        // Pending frames of the transaction currently being scanned.
        let mut pending: Vec<(PageId, u32)> = Vec::new();
        let mut frame_buf = vec![0u8; frame_stride];

        for i in start_frame as usize..max_possible {
            let frame_no = (i + 1) as u32;
            let offset = (WAL_HEADER_SIZE + i * frame_stride) as u64;
            if file.read_exact_at(offset, &mut frame_buf).is_err() {
                break;
            }
            let page_id = u32::from_le_bytes(frame_buf[0..4].try_into().unwrap());
            let db_size = u32::from_le_bytes(frame_buf[4..8].try_into().unwrap());
            let salt1 = u32::from_le_bytes(frame_buf[8..12].try_into().unwrap());
            let salt2 = u32::from_le_bytes(frame_buf[12..16].try_into().unwrap());
            let stored_crc = u64::from_le_bytes(frame_buf[16..24].try_into().unwrap());

            // Salt mismatch marks end of valid WAL cycle (older frames after reset).
            if salt1 != header.salt1 || salt2 != header.salt2 {
                break;
            }
            let prefix: &[u8; 16] = frame_buf[0..16].try_into().unwrap();
            let page_bytes = &frame_buf[WAL_FRAME_HEADER_SIZE..];
            let expected = frame_chain_crc(chain_crc, prefix, &self.pages, |before| {
                crc32c_update(before, page_bytes)
            });
            if unpack_crc(stored_crc) != expected {
                // Torn write or corruption: stop recovery at the previous commit.
                break;
            }
            chain_crc = expected;
            pending.push((page_id, frame_no));

            if db_size > 0 {
                // Valid commit boundary! Publish all frames of this transaction.
                for (pid, fno) in pending.drain(..) {
                    page_frames.entry(pid).or_default().push(fno);
                }
                committed_frame = frame_no;
                committed_crc = chain_crc;
                committed_db_pages = db_size;
            }
        }

        let mut idx = self.index.write().unwrap();
        let changed = idx.header != header || idx.committed_frame != committed_frame;
        if !continuing && changed {
            if idx.committed_frame > 0 && !idx.active_readers.is_empty() {
                return Err(StorageError::Busy);
            }
            idx.generation = idx.generation.wrapping_add(1).max(1);
        }
        idx.header = header;
        idx.committed_frame = committed_frame;
        idx.committed_crc = committed_crc;
        idx.committed_db_pages = committed_db_pages;
        if continuing {
            for (page_id, frames) in page_frames {
                let known = idx.page_frames.entry(page_id).or_default();
                frames.iter().for_each(|frame| known.push(frame));
            }
        } else {
            idx.checkpointed_frame = 0;
            idx.synced_frame = 0;
            idx.page_frames = page_frames;
        }
        Ok(changed)
    }

    /// Acquires a point-in-time read snapshot. Does not block writers or other
    /// readers.
    pub fn begin_read(self: &Arc<Self>) -> ReadSnapshot<V> {
        let reader_id = self.next_reader_id.fetch_add(1, Ordering::Relaxed);
        let mut idx = self.index.write().unwrap();
        let max_frame = idx.committed_frame;
        let generation = idx.generation;
        let db_pages = idx.committed_db_pages;
        idx.active_readers.push((reader_id, max_frame));
        ReadSnapshot {
            wal: Arc::clone(self),
            reader_id,
            max_frame,
            generation,
            db_pages,
        }
    }

    /// Returns the number of committed frames currently in the WAL.
    pub fn committed_frames(&self) -> u32 {
        self.index.read().unwrap().committed_frame
    }

    /// Says that the directory was synced after the file of the log was made
    /// in it, so that the first commit does not sync it again.
    pub(crate) fn mark_dir_synced(&self) {
        self.dir_synced.store(true, Ordering::Relaxed);
    }

    /// Returns the current WAL generation (monotonically incremented on reset/recovery).
    pub fn generation(&self) -> u64 {
        self.index.read().unwrap().generation
    }

    /// Appends a batch of modified pages as one atomic committed transaction.
    ///
    /// Caller MUST hold the database writer lock!
    /// `pages` must be non-empty; the final frame is tagged with
    /// `db_size_after_commit`.
    pub fn append_commit(
        &self,
        pages: &[(PageId, &[u8])],
        db_size_after_commit: u32,
    ) -> Result<u32> {
        let file_guard = self.file.read().unwrap();
        let file = file_guard.as_ref().ok_or(StorageError::ReadOnly)?;
        self.append_commit_to(file, pages, Sums::Any, db_size_after_commit, true)
    }

    /// [`Wal::append_commit`] of pages that each have their checksum, and of a
    /// header that was just encoded: their bytes are not gone over again.
    pub(crate) fn append_stamped(
        &self,
        pages: &[(PageId, &[u8])],
        db_size_after_commit: u32,
    ) -> Result<u32> {
        let file_guard = self.file.read().unwrap();
        let file = file_guard.as_ref().ok_or(StorageError::ReadOnly)?;
        self.append_commit_to(file, pages, Sums::Right, db_size_after_commit, true)
    }

    /// `more` says whether others are to come after it in the log.
    fn append_commit_to(
        &self,
        file: &V::File,
        pages: &[(PageId, &[u8])],
        sums: Sums,
        db_size_after_commit: u32,
        more: bool,
    ) -> Result<u32> {
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }
        debug_assert!(!pages.is_empty());
        debug_assert!(db_size_after_commit >= 2);

        // Snapshot WAL header & current frame watermark (safe: writer is exclusive).
        let (mut header, start_frame, mut chain_crc, write_header) = {
            let idx = self.index.read().unwrap();
            (
                idx.header,
                idx.committed_frame,
                idx.committed_crc,
                idx.committed_frame == 0,
            )
        };

        if write_header {
            self.len.store(file.file_size()?, Ordering::Relaxed);
        }
        let len = self.len.load(Ordering::Relaxed);

        if write_header {
            if header.salt1 == 0 {
                let (s1, s2) = random_salt();
                header.salt1 = s1;
                header.salt2 = s2;
            }
            let hdr_bytes = header.encode();
            file.write_all_at(0, &hdr_bytes)?;
            chain_crc = header.initial_chain_crc();
            // A checkpoint leaves its frames after the header, on the disk if
            // not in the file. With the header of before, the first ones are
            // read again if the power goes when only others were written over,
            // and the database file has had newer pages since. So the new
            // header is on the disk before that, once for each checkpoint.
            let used = header.checkpoint_seq > 1 || len > WAL_HEADER_SIZE as u64;
            if used && self.sync_mode != SyncMode::Off {
                file.sync_data()?;
            }
        }

        // The frames are written some at a time, so that a large transaction
        // is not all in memory once more. None counts before the last one,
        // which is what says that they are a commit.
        let frame_stride = WAL_FRAME_HEADER_SIZE + self.page_size;
        let at_once = (AT_ONCE / frame_stride).max(1);
        let mut batch = match self.batch.lock() {
            Ok(mut kept) => std::mem::take(&mut *kept),
            Err(_) => Vec::new(),
        };
        batch.clear();
        batch.reserve(pages.len().min(at_once) * frame_stride);
        let mut offset = self.end_of(start_frame);

        let last = pages.len() - 1;
        for (i, &(page_id, data)) in pages.iter().enumerate() {
            debug_assert_eq!(data.len(), self.page_size);
            let commit_pages = if i == last { db_size_after_commit } else { 0 };

            let mut prefix = [0u8; 16];
            prefix[0..4].copy_from_slice(&page_id.to_le_bytes());
            prefix[4..8].copy_from_slice(&commit_pages.to_le_bytes());
            prefix[8..12].copy_from_slice(&header.salt1.to_le_bytes());
            prefix[12..16].copy_from_slice(&header.salt2.to_le_bytes());

            chain_crc = frame_chain_crc(chain_crc, &prefix, &self.pages, |before| match sums {
                Sums::Right => self.pages.update(before, page_id, data),
                Sums::Any => crc32c_update(before, data),
            });
            batch.extend_from_slice(&prefix);
            batch.extend_from_slice(&pack_crc(chain_crc).to_le_bytes());
            batch.extend_from_slice(data);
            if (i + 1) % at_once == 0 || i == last {
                file.write_all_at(offset, &batch)?;
                offset += batch.len() as u64;
                batch.clear();
            }
        }

        if offset > len {
            self.len.store(offset, Ordering::Relaxed);
            let grows = more && file.faster_in_place();
            if grows && self.grew.swap(true, Ordering::Relaxed) {
                self.make_room(file, offset, &mut batch);
            }
        }
        if self.sync_mode == SyncMode::Full {
            self.sync_log(file, write_header)?;
        }
        if let Ok(mut kept) = self.batch.lock() {
            *kept = batch;
        }

        let final_frame = start_frame + pages.len() as u32;
        // Publish atomically to WalIndex.
        {
            let mut idx = self.index.write().unwrap();
            if write_header {
                idx.header = header;
            }
            idx.page_frames.reserve(pages.len());
            for (&(pid, _), frame) in pages.iter().zip(start_frame + 1..) {
                idx.page_frames.entry(pid).or_default().push(frame);
            }
            idx.committed_frame = final_frame;
            idx.committed_crc = chain_crc;
            idx.committed_db_pages = db_size_after_commit;
            if self.sync_mode == SyncMode::Full {
                idx.synced_frame = final_frame;
            }
        }
        Ok(final_frame)
    }

    /// Syncs the log, and the first time its directory too, if that may not
    /// have the file yet.
    fn sync_log(&self, file: &V::File, may_be_new: bool) -> Result<()> {
        if may_be_new && !self.dir_synced.swap(true, Ordering::Relaxed) {
            file.sync_all()?;
            let _ = self.vfs.sync_dir(&self.wal_path);
        } else {
            file.sync_data()?;
        }
        Ok(())
    }

    /// Reads the page payload of frame `frame_no` (`>= 1`).
    pub fn read_frame_bytes(&self, frame_no: u32, buf: &mut [u8]) -> Result<()> {
        debug_assert!(frame_no >= 1);
        debug_assert_eq!(buf.len(), self.page_size);
        let file_guard = self.file.read().unwrap();
        let file = file_guard
            .as_ref()
            .ok_or_else(|| StorageError::Corrupt("missing WAL file for frame read".into()))?;
        let frame_stride = WAL_FRAME_HEADER_SIZE + self.page_size;
        let offset = (WAL_HEADER_SIZE
            + ((frame_no - 1) as usize) * frame_stride
            + WAL_FRAME_HEADER_SIZE) as u64;
        file.read_exact_at(offset, buf)?;
        Ok(())
    }

    /// Returns the set of `PageId`s modified in committed WAL frames strictly
    /// after `after_frame` within `expected_generation`. Returns `None` if the
    /// WAL generation changed (meaning a truncate/reset occurred since `after_frame`).
    pub fn pages_modified_since(
        &self,
        expected_generation: u64,
        after_frame: u32,
    ) -> Option<std::collections::HashSet<PageId>> {
        let idx = self.index.read().unwrap();
        if idx.generation != expected_generation {
            return None;
        }
        let mut modified = std::collections::HashSet::new();
        for (&pid, frames) in &idx.page_frames {
            if frames
                .iter()
                .any(|f| f > after_frame && f <= idx.committed_frame)
            {
                modified.insert(pid);
            }
        }
        Some(modified)
    }

    /// Exports all committed WAL frames strictly after `after_frame` in frame order,
    /// suitable for streaming physical replication to a replica database.
    pub fn export_frames_since(&self, after_frame: u32) -> Result<Vec<WalFrameRecord>> {
        let idx = self.index.read().unwrap();
        let committed = idx.committed_frame;
        if after_frame >= committed {
            return Ok(Vec::new());
        }
        let file_guard = self.file.read().unwrap();
        let file = file_guard
            .as_ref()
            .ok_or_else(|| StorageError::Corrupt("missing WAL file for export".into()))?;
        let frame_stride = WAL_FRAME_HEADER_SIZE + self.page_size;
        let mut out = Vec::with_capacity((committed - after_frame) as usize);
        let mut raw = vec![0u8; frame_stride];
        for fno in (after_frame + 1)..=committed {
            let offset = (WAL_HEADER_SIZE + ((fno - 1) as usize) * frame_stride) as u64;
            file.read_exact_at(offset, &mut raw)?;
            let page_id = u32::from_le_bytes(raw[0..4].try_into().unwrap());
            let db_size_after_commit = u32::from_le_bytes(raw[4..8].try_into().unwrap());
            out.push(WalFrameRecord {
                frame_no: fno,
                page_id,
                db_size_after_commit,
                page_bytes: raw[WAL_FRAME_HEADER_SIZE..].to_vec(),
            });
        }
        Ok(out)
    }

    /// Checkpoints committed WAL frames back into `db_file` without disturbing
    /// any active readers.
    ///
    /// Caller MUST hold the database writer lock!
    pub fn checkpoint(&self, db_file: &V::File, mode: CheckpointMode) -> Result<CheckpointStats> {
        self.checkpoint_as(db_file, |_| mode)
    }

    /// Asks for the lock that only who is alone with the database has. `None` if
    /// another process has it open.
    fn try_be_alone<'a>(
        &'a self,
        log: &'a V::File,
    ) -> Result<Option<WalExclusiveGuard<'a, V::File>>> {
        WalExclusiveGuard::try_acquire(self.presence_on(log), &self.presence)
    }

    /// Makes a new database file with `write`, which needs the exclusive lock
    /// where the presence lock is on that file.
    pub(crate) fn make_db_file(&self, write: impl FnOnce() -> Result<()>) -> Result<()> {
        let file_guard = self.file.read().unwrap();
        let log = file_guard.as_ref().ok_or(StorageError::ReadOnly)?;
        let _exclusive_guard = match log.locks_are_mandatory() {
            true => Some(self.try_be_alone(log)?.ok_or(StorageError::Busy)?),
            false => None,
        };
        write()
    }

    /// The checkpoint of a log that is full, which leaves the file as long as
    /// it is where the next frames are better written over the old ones.
    pub(crate) fn checkpoint_full(&self, db_file: &V::File) -> Result<CheckpointStats> {
        self.checkpoint_as(db_file, |file| {
            let short = || file.file_size().is_ok_and(|len| len <= MOST_LEFT);
            match file.faster_in_place() && short() {
                true => CheckpointMode::Passive,
                false => CheckpointMode::Truncate,
            }
        })
    }

    fn checkpoint_as(
        &self,
        db_file: &V::File,
        mode: impl FnOnce(&V::File) -> CheckpointMode,
    ) -> Result<CheckpointStats> {
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }

        let file_guard = self.file.read().unwrap();
        let file = file_guard.as_ref().ok_or(StorageError::ReadOnly)?;

        // Check whether another process holds this database open. If another
        // process holds the WAL shared lock, we must not overwrite main DB
        // pages or truncate/reset WAL frames out from under its snapshots.
        let Some(_exclusive_guard) = self.try_be_alone(file)? else {
            let idx = self.index.read().unwrap();
            return Ok(CheckpointStats {
                wal_frames: idx.committed_frame,
                checkpointed_frames: idx.checkpointed_frame,
                truncated: false,
            });
        };
        self.checkpoint_alone(file, db_file, mode(file))
    }

    /// Commits `pages` as [`Wal::append_stamped`] does, once `put_new` has put
    /// in the database file, for good, the pages that the commit adds after its
    /// end and that are not in `pages`, and checkpoints it.
    ///
    /// `None`, with nothing done, if another process has the database open or
    /// somebody here is reading it. An error is of the commit, which was not
    /// made. One of the checkpoint is inside: the log has the commit, and the
    /// next checkpoint starts again.
    pub(crate) fn commit_alone(
        &self,
        db_file: &V::File,
        pages: &[(PageId, &[u8])],
        db_size_after_commit: u32,
        put_new: impl FnOnce() -> Result<()>,
    ) -> Result<Option<Result<CheckpointStats>>> {
        let file_guard = self.file.read().unwrap();
        let file = file_guard.as_ref().ok_or(StorageError::ReadOnly)?;
        let Some(_exclusive_guard) = self.try_be_alone(file)? else {
            return Ok(None);
        };
        if !self.index.read().unwrap().active_readers.is_empty() {
            return Ok(None);
        }
        put_new()?;
        let before = self.committed_frames();
        if let Err(err) =
            self.append_commit_to(file, pages, Sums::Right, db_size_after_commit, false)
        {
            // The disk may be full, and this may be most of what fills it.
            let end = self.end_of(before);
            if file.file_size().is_ok_and(|len| len > end) {
                let _ = file.set_len(end);
            }
            return Err(err);
        }
        let mode = CheckpointMode::Truncate;
        Ok(Some(self.checkpoint_alone(file, db_file, mode)))
    }

    /// The checkpoint, when no other process has the database open.
    fn checkpoint_alone(
        &self,
        file: &V::File,
        db_file: &V::File,
        mode: CheckpointMode,
    ) -> Result<CheckpointStats> {
        let (wal_frames, safe_frame, already_done, synced, db_pages, to_copy, can_reset) = {
            let idx = self.index.read().unwrap();
            let wal_frames = idx.committed_frame;
            if wal_frames == 0 {
                return Ok(CheckpointStats::default());
            }
            // Never overwrite a page in the main DB with a version newer than
            // the oldest active reader's snapshot.
            let min_reader = idx.active_readers.iter().map(|&(_, f)| f).min();
            let safe_frame = match min_reader {
                Some(mark) => wal_frames.min(mark),
                None => wal_frames,
            };
            let already_done = idx.checkpointed_frame;
            let mut to_copy: Vec<(PageId, u32)> = Vec::new();
            if safe_frame > already_done {
                for (&page_id, frames) in &idx.page_frames {
                    let latest = frames.up_to(safe_frame);
                    if let Some(latest) = latest.filter(|&frame| frame > already_done) {
                        to_copy.push((page_id, latest));
                    }
                }
                to_copy.sort_unstable_by_key(|&(pid, _)| pid);
            }
            let can_reset = safe_frame == wal_frames && min_reader.is_none();
            (
                wal_frames,
                safe_frame,
                already_done,
                idx.synced_frame,
                idx.committed_db_pages,
                to_copy,
                can_reset,
            )
        };

        // The log is on the disk before any page is written over: if the power
        // fails half way, it is what makes the database whole again. A commit
        // of `SyncMode::Normal` is synced here for the first time, as is one of
        // another process, of which it is not known if it was.
        if synced < safe_frame && self.sync_mode != SyncMode::Off {
            self.sync_log(file, true)?;
            self.index.write().unwrap().synced_frame = wal_frames;
        }

        // Commits write dirty pages in page-number order. Copy adjacent
        // runs in bounded blocks when the selected snapshot's frames are
        // consecutive as well. Never span a skipped or superseded frame.
        let frame_stride = WAL_FRAME_HEADER_SIZE + self.page_size;
        let max_run = (256 * 1024 / frame_stride).max(1);
        let mut buf = Vec::new();
        let mut pending = to_copy.as_slice();
        while let Some(&(page_id, frame_no)) = pending.first() {
            let mut run = 1;
            while run < pending.len().min(max_run)
                && pending[run].0 - page_id == run as u32
                && pending[run].1.checked_sub(frame_no) == Some(run as u32)
            {
                run += 1;
            }
            let frame_offset = (WAL_HEADER_SIZE
                + ((frame_no - 1) as usize) * frame_stride
                + WAL_FRAME_HEADER_SIZE) as u64;
            let len = run * frame_stride - WAL_FRAME_HEADER_SIZE;
            if buf.len() < len {
                buf.resize(len, 0);
            }
            file.read_exact_at(frame_offset, &mut buf[..len])?;
            for i in 1..run {
                let start = i * frame_stride;
                buf.copy_within(start..start + self.page_size, i * self.page_size);
            }
            let offset = u64::from(page_id) * self.page_size as u64;
            db_file.write_all_at(offset, &buf[..run * self.page_size])?;
            pending = &pending[run..];
        }

        // The file may have more pages than the database: a `VACUUM` left it
        // with fewer, or a crash left there some that were never committed. Who
        // reads it as it was is not here, or not all would be copied.
        let end = u64::from(db_pages) * self.page_size as u64;
        let longer = safe_frame == wal_frames && db_file.file_size()? > end;
        if longer {
            db_file.set_len(end)?;
        }

        if (longer || !to_copy.is_empty()) && self.sync_mode != SyncMode::Off {
            db_file.sync_all()?;
        }

        let mut truncated = false;
        let mut idx = self.index.write().unwrap();
        if safe_frame > already_done {
            idx.checkpointed_frame = safe_frame;
        }
        // Re-check that no reader arrived while we copied pages before resetting WAL.
        if can_reset && idx.active_readers.is_empty() && idx.committed_frame == wal_frames {
            self.start_over(file, &mut idx, mode)?;
            truncated = true;
        }

        Ok(CheckpointStats {
            wal_frames,
            checkpointed_frames: safe_frame,
            truncated,
        })
    }

    /// Gives the log a new header, after which it has no frames.
    fn start_over(&self, file: &V::File, idx: &mut WalIndex, mode: CheckpointMode) -> Result<()> {
        let (s1, s2) = random_salt();
        let next_header = WalHeader {
            page_size: self.page_size as u32,
            checkpoint_seq: idx.header.checkpoint_seq.wrapping_add(1).max(1),
            salt1: s1,
            salt2: s2,
        };
        let hdr_bytes = next_header.encode();
        file.write_all_at(0, &hdr_bytes)?;
        match mode {
            CheckpointMode::Truncate => file.set_len(WAL_HEADER_SIZE as u64)?,
            CheckpointMode::Passive => self.has_room.store(true, Ordering::Relaxed),
        }
        // A checkpoint does not sync the log now: every page of its frames is
        // in the database file, which was. If the new header or the new length is
        // lost, the frames that come back are either all there under the
        // old header, and say what the file already has, or under a header
        // whose salts are not theirs, and are not read. The next commit
        // syncs the new header before it writes over any of them, and the
        // log with its own frames.
        idx.header = next_header;
        idx.generation = idx.generation.wrapping_add(1).max(1);
        idx.committed_frame = 0;
        idx.committed_crc = next_header.initial_chain_crc();
        idx.committed_db_pages = 0;
        idx.checkpointed_frame = 0;
        idx.synced_frame = 0;
        idx.page_frames.clear();
        Ok(())
    }

    /// Resets and truncates the WAL to an empty header (used after `VACUUM`
    /// replaces the main database file). Fails with [`StorageError::Busy`] if
    /// any read snapshots or other processes are currently active.
    pub fn reset_empty(&self) -> Result<()> {
        self.reset_empty_and(|| Ok(()))
    }

    /// Empties the log, and then runs `write`, which may write over the database
    /// file: nobody else opens it before that ends.
    pub(crate) fn reset_empty_and(&self, write: impl FnOnce() -> Result<()>) -> Result<()> {
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }
        let file_guard = self.file.read().unwrap();
        let file = file_guard.as_ref().ok_or(StorageError::ReadOnly)?;
        let Some(_exclusive_guard) = self.try_be_alone(file)? else {
            return Err(StorageError::Busy);
        };
        let mut idx = self.index.write().unwrap();
        if !idx.active_readers.is_empty() {
            return Err(StorageError::Busy);
        }
        self.start_over(file, &mut idx, CheckpointMode::Truncate)?;
        drop(idx);
        if self.sync_mode != SyncMode::Off {
            file.sync_all()?;
        }
        write()
    }

    /// Deletes the WAL file if empty (used on clean shutdown after full truncate).
    pub fn remove_if_empty(&self) -> Result<()> {
        let idx = self.index.read().unwrap();
        if idx.committed_frame == 0 && idx.active_readers.is_empty() && !self.read_only {
            let _ = self.vfs.delete(&self.wal_path);
        }
        Ok(())
    }

    /// Reads the latest committed page (ignoring readers) — used by the writer
    /// before starting a new write transaction.
    pub fn latest_frame(&self, page_id: PageId) -> Option<(u64, u32)> {
        let idx = self.index.read().unwrap();
        let fno = idx.page_frames.get(&page_id)?.up_to(u32::MAX)?;
        Some((idx.generation, fno))
    }

    /// The generation of the log and the last committed frame of each page that
    /// is in it.
    pub(crate) fn latest_frames(&self) -> (u64, HashMap<PageId, u32, PageBuildHasher>) {
        let idx = self.index.read().unwrap();
        let latest = |(&id, frames): (&PageId, &Frames)| Some((id, frames.up_to(u32::MAX)?));
        let latest = idx.page_frames.iter().filter_map(latest).collect();
        (idx.generation, latest)
    }

    /// Returns committed db page count if WAL has commits, or `NO_PAGE` (0).
    pub fn committed_db_pages(&self) -> u32 {
        let idx = self.index.read().unwrap();
        if idx.committed_frame > 0 {
            idx.committed_db_pages
        } else {
            NO_PAGE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{page::DEFAULT_PAGE_SIZE, vfs::FaultInjectVfs};

    #[test]
    fn checkpoint_runs_respect_snapshot_gaps_and_overwritten_frames() {
        let vfs = Arc::new(FaultInjectVfs::new());
        let path = Path::new("runs.ferrous");
        let db = vfs.open(path, OpenFlags::READ_WRITE_CREATE).unwrap();
        let ps = DEFAULT_PAGE_SIZE;
        let wal = Wal::open(vfs, path, ps, SyncMode::Full, false).unwrap();
        // More than two checkpoint buffers, and one untouched page.
        db.write_all_at(0, &vec![0; 151 * ps]).unwrap();
        let data: Vec<_> = (1..=150u8).map(|n| vec![n; ps]).collect();
        let pages: Vec<_> = data
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 10)
            .map(|(i, page)| (i as u32 + 1, page.as_slice()))
            .collect();
        wal.append_commit(&pages, 151).unwrap();
        let old = wal.begin_read();
        let newer = vec![200; ps];
        wal.append_commit(&[(65, &newer), (66, &newer), (33, &newer)], 151)
            .unwrap();
        let check = |changed: &[usize]| {
            let mut actual = vec![0; ps];
            for id in 1..=150 {
                db.read_exact_at((id * ps) as u64, &mut actual).unwrap();
                let expected = if changed.contains(&id) {
                    200
                } else if id == 11 {
                    0
                } else {
                    id as u8
                };
                assert!(actual.iter().all(|&byte| byte == expected), "page {id}");
            }
        };
        assert!(
            !wal.checkpoint(&db, CheckpointMode::Truncate)
                .unwrap()
                .truncated
        );
        check(&[]);
        drop(old);
        assert!(
            wal.checkpoint(&db, CheckpointMode::Truncate)
                .unwrap()
                .truncated
        );
        check(&[33, 65, 66]);
    }

    #[test]
    fn wal_commit_snapshot_isolation_and_checkpoint() {
        let vfs = Arc::new(FaultInjectVfs::new());
        let db_path = Path::new("snap.ferrous");
        let db_file = vfs.open(db_path, OpenFlags::READ_WRITE_CREATE).unwrap();
        // Initialize 2 pages in main file with byte pattern 0x11.
        db_file
            .write_all_at(0, &vec![0x11u8; DEFAULT_PAGE_SIZE * 2])
            .unwrap();
        db_file.sync_all().unwrap();

        let wal = Wal::open(
            Arc::clone(&vfs),
            db_path,
            DEFAULT_PAGE_SIZE,
            SyncMode::Full,
            false,
        )
        .unwrap();

        // Tx 1 writes Page 1 = 0x22.
        let p1_v1 = vec![0x22u8; DEFAULT_PAGE_SIZE];
        wal.append_commit(&[(1, &p1_v1)], 2).unwrap();

        // Reader A opens snapshot at Tx 1.
        let snap_a = wal.begin_read();
        assert_eq!(snap_a.find_frame(1), Some(1));

        // Tx 2 writes Page 1 = 0x33.
        let p1_v2 = vec![0x33u8; DEFAULT_PAGE_SIZE];
        wal.append_commit(&[(1, &p1_v2)], 2).unwrap();

        // Reader B opens snapshot at Tx 2.
        let snap_b = wal.begin_read();
        assert_eq!(snap_b.find_frame(1), Some(2));
        // Reader A still sees Tx 1!
        assert_eq!(snap_a.find_frame(1), Some(1));

        // Passive checkpoint while Reader A is alive must NOT checkpoint frame 2
        // and must NOT truncate the WAL.
        let stats = wal.checkpoint(&db_file, CheckpointMode::Truncate).unwrap();
        assert_eq!(stats.checkpointed_frames, 1);
        assert!(!stats.truncated);

        let mut buf = vec![0u8; DEFAULT_PAGE_SIZE];
        snap_a
            .read_frame(snap_a.find_frame(1).unwrap(), &mut buf)
            .unwrap();
        assert_eq!(buf[0], 0x22);
        snap_b
            .read_frame(snap_b.find_frame(1).unwrap(), &mut buf)
            .unwrap();
        assert_eq!(buf[0], 0x33);

        // Once both readers drop, checkpoint writes frame 2 to main DB and truncates WAL.
        drop(snap_a);
        drop(snap_b);
        let stats = wal.checkpoint(&db_file, CheckpointMode::Truncate).unwrap();
        assert_eq!(stats.checkpointed_frames, 2);
        assert!(stats.truncated);

        db_file
            .read_exact_at(DEFAULT_PAGE_SIZE as u64, &mut buf)
            .unwrap();
        assert_eq!(buf[0], 0x33);
    }

    #[test]
    fn wal_recovery_ignores_torn_tail_and_preserves_last_commit() {
        let vfs = Arc::new(FaultInjectVfs::new());
        let db_path = Path::new("crash.ferrous");
        let wal = Wal::open(
            Arc::clone(&vfs),
            db_path,
            DEFAULT_PAGE_SIZE,
            SyncMode::Full,
            false,
        )
        .unwrap();

        let p1 = vec![0xAAu8; DEFAULT_PAGE_SIZE];
        wal.append_commit(&[(1, &p1)], 2).unwrap();

        // Arm a torn write (512 bytes) on the very next write (Tx 2).
        vfs.arm_write_failure(0, 512);
        let p2 = vec![0xBBu8; DEFAULT_PAGE_SIZE];
        assert!(wal.append_commit(&[(1, &p2)], 2).is_err());

        // Simulate abrupt power loss and reopen WAL.
        vfs.power_loss();
        drop(wal);

        let recovered = Wal::open(
            Arc::clone(&vfs),
            db_path,
            DEFAULT_PAGE_SIZE,
            SyncMode::Full,
            false,
        )
        .unwrap();
        assert_eq!(recovered.committed_frames(), 1);
        let snap = recovered.begin_read();
        let mut buf = vec![0u8; DEFAULT_PAGE_SIZE];
        snap.read_frame(snap.find_frame(1).unwrap(), &mut buf)
            .unwrap();
        assert_eq!(buf[0], 0xAA);
    }

    const DB: &str = "room.ferrous";
    const PAGE: usize = 512;

    fn open(vfs: &Arc<FaultInjectVfs>) -> Arc<Wal<FaultInjectVfs>> {
        Wal::open(Arc::clone(vfs), Path::new(DB), PAGE, SyncMode::Full, false).unwrap()
    }

    fn len(vfs: &FaultInjectVfs) -> usize {
        vfs.durable_bytes(&wal_path_for(Path::new(DB)))
            .unwrap()
            .len()
    }

    /// Commits pages 1 to `count`, each full of `mark`.
    fn commit(wal: &Wal<FaultInjectVfs>, count: u32, mark: u8) -> Result<u32> {
        let page = [mark; PAGE];
        let pages: Vec<_> = (1..=count).map(|id| (id, &page[..])).collect();
        wal.append_commit(&pages, count + 1)
    }

    /// How many frames there are, and the mark of page 1.
    fn read(wal: &Arc<Wal<FaultInjectVfs>>) -> (u32, u8) {
        let snapshot = wal.begin_read();
        let Some(frame) = snapshot.find_frame(1) else {
            return (snapshot.max_frame(), 0);
        };
        let mut page = [0; PAGE];
        snapshot.read_frame(frame, &mut page).unwrap();
        assert_eq!(page, [page[0]; PAGE]);
        (snapshot.max_frame(), page[0])
    }

    #[test]
    fn commits_are_written_where_the_file_has_room() {
        let vfs = Arc::new(FaultInjectVfs::new());
        let exact = |frames: usize| WAL_HEADER_SIZE + frames * (WAL_FRAME_HEADER_SIZE + PAGE);
        let wal = open(&vfs);
        // A program that commits once does not need any.
        commit(&wal, 3, 1).unwrap();
        assert_eq!(len(&vfs), exact(3));
        commit(&wal, 3, 2).unwrap();
        let long = len(&vfs);
        assert!(long >= exact(6) + LEAST_ROOM);
        for mark in 3..100 {
            commit(&wal, 3, mark).unwrap();
            assert_eq!(len(&vfs), long);
            assert!(!wal.refresh_if_changed().unwrap());
        }
        assert_eq!(read(&wal), (297, 99));
        assert_eq!(read(&open(&vfs)), (297, 99));
        drop(wal);
        // What was not used is not left behind.
        let wal = open(&vfs);
        assert_eq!(read(&wal), (297, 99));
        let path = wal_path_for(Path::new(DB));
        let file = vfs.open(&path, OpenFlags::READ_ONLY).unwrap();
        assert_eq!(file.file_size().unwrap(), exact(297) as u64);
    }

    /// Two programs with the same log: each sees what the other commits in the
    /// room there is, and neither takes it off with what the other put there.
    #[test]
    fn the_room_is_of_whoever_commits() {
        for first_to_close in [0, 1] {
            let vfs = Arc::new(FaultInjectVfs::new());
            let mut open_ones = vec![open(&vfs), open(&vfs)];
            for mark in 1..20u8 {
                let [one, other] = &open_ones[..] else {
                    unreachable!()
                };
                commit(one, 2, mark).unwrap();
                assert!(other.refresh_if_changed().unwrap());
                assert!(!other.refresh_if_changed().unwrap());
                assert_eq!(read(other), (4 * u32::from(mark) - 2, mark));
                commit(other, 2, mark + 100).unwrap();
                if mark < 19 {
                    assert!(one.refresh_if_changed().unwrap());
                    assert_eq!(read(one), (4 * u32::from(mark), mark + 100));
                }
            }
            // The first of them does not know of the last commit.
            let closed = open_ones.remove(first_to_close);
            drop(closed);
            let left = open_ones.pop().unwrap();
            assert_eq!(left.refresh_if_changed().unwrap(), first_to_close == 1);
            assert_eq!(read(&left), (76, 119));
            drop(left);
            assert_eq!(read(&open(&vfs)), (76, 119));
        }
    }

    /// One that knows of the header, and of no frame after it, sees the first.
    #[test]
    fn the_first_frame_after_a_reset_is_seen() {
        for mode in [CheckpointMode::Passive, CheckpointMode::Truncate] {
            let vfs = Arc::new(FaultInjectVfs::new());
            let db = vfs
                .open(Path::new(DB), OpenFlags::READ_WRITE_CREATE)
                .unwrap();
            let wal = open(&vfs);
            commit(&wal, 2, 1).unwrap();
            commit(&wal, 2, 2).unwrap();
            assert!(wal.checkpoint(&db, mode).unwrap().truncated);
            let other = open(&vfs);
            assert!(!other.refresh_if_changed().unwrap());
            commit(&wal, 1, 3).unwrap();
            assert!(other.refresh_if_changed().unwrap());
            assert_eq!(read(&other), (1, 3));
        }
    }

    /// Nobody else is there when the last one closes, but somebody was.
    #[test]
    fn what_another_committed_is_not_taken_off() {
        let vfs = Arc::new(FaultInjectVfs::new());
        let wal = open(&vfs);
        for mark in 1..4 {
            commit(&wal, 2, mark).unwrap();
        }
        let other = open(&vfs);
        commit(&other, 2, 9).unwrap();
        drop(other);
        drop(wal);
        assert_eq!(read(&open(&vfs)), (8, 9));
    }

    /// The header is not read again while the lock is held. It is once the lock
    /// was let go of, as a checkpoint does for a moment to see if it is alone.
    #[test]
    fn a_log_that_started_over_behind_our_back_is_noticed() {
        let vfs = Arc::new(FaultInjectVfs::new());
        let db = vfs
            .open(Path::new(DB), OpenFlags::READ_WRITE_CREATE)
            .unwrap();
        let wal = open(&vfs);
        commit(&wal, 2, 1).unwrap();
        for (mark, count) in [(2, 2), (4, 1), (6, 3)] {
            assert!(!wal.refresh_if_changed().unwrap());
            assert!(wal.presence.keeps_header());
            let file = wal.file.read().unwrap();
            let file = file.as_ref().unwrap();
            let other = open(&vfs);
            let refused = other.checkpoint(&db, CheckpointMode::Passive).unwrap();
            assert!(!refused.truncated);

            wal.presence.let_go(file);
            let done = other.checkpoint(&db, CheckpointMode::Passive).unwrap();
            assert!(done.truncated);
            // As many frames as there were, or fewer, or more.
            commit(&other, count, mark).unwrap();
            wal.presence.take(file).unwrap();
            assert!(!wal.presence.keeps_header());
            assert!(wal.refresh_if_changed().unwrap());
            assert_eq!(read(&wal), read(&other));
            commit(&wal, 2, mark + 1).unwrap();
            assert!(other.refresh_if_changed().unwrap());
            assert_eq!(read(&other), read(&wal));
        }
    }

    /// The frames from before a reset that left the file long are not read as
    /// new ones, nor taken for a sign that there are.
    #[test]
    fn old_frames_are_not_new_ones() {
        let vfs = Arc::new(FaultInjectVfs::new());
        let db = vfs
            .open(Path::new(DB), OpenFlags::READ_WRITE_CREATE)
            .unwrap();
        let wal = open(&vfs);
        for mark in 1..30 {
            commit(&wal, 3, mark).unwrap();
            if mark % 4 == 0 {
                let done = wal.checkpoint(&db, CheckpointMode::Passive).unwrap();
                assert!(done.truncated);
                assert!(!wal.refresh_if_changed().unwrap());
                assert_eq!(read(&open(&vfs)).0, 0);
            }
            let frames = u32::from(mark) % 4 * 3;
            let mark = if frames == 0 { 0 } else { mark };
            assert_eq!(read(&wal), (frames, mark));
            assert_eq!(read(&open(&vfs)), (frames, mark));
        }
    }

    /// Wherever the power fails, the commits that were told of are there, and
    /// one that was not is there whole or not at all.
    #[test]
    fn commits_in_the_room_outlive_a_crash() {
        let sizes = [1u32, 3, 2, 1, 4, 2, 1, 3, 1, 2];
        let mut stopped = 0;
        for at in 0.. {
            for torn in [0, 10, 24, 300, 600, 1_500] {
                for power_goes in [true, false] {
                    let vfs = Arc::new(FaultInjectVfs::new());
                    let wal = open(&vfs);
                    vfs.arm_write_failure(at, torn);
                    let mut told = (0, 0);
                    let mut tried = (0, 0);
                    for (size, mark) in sizes.into_iter().zip(1..) {
                        tried = (told.0 + size, mark);
                        match commit(&wal, size, mark) {
                            Ok(frames) => told = (frames, mark),
                            Err(_) => break,
                        }
                    }
                    vfs.disarm();
                    if told == tried && at > 60 {
                        // Past the last write.
                        assert!(stopped > 100, "{stopped}");
                        return;
                    }
                    stopped += usize::from(told != tried);
                    if power_goes {
                        vfs.power_loss();
                    }
                    std::mem::forget(wal);
                    let wal = open(&vfs);
                    let found = read(&wal);
                    assert!(found == told || found == tried, "{at} {torn}: {found:?}");
                    // And the next ones go after it.
                    let after = commit(&wal, 2, 77).unwrap();
                    assert_eq!(after, found.0 + 2);
                    commit(&wal, 2, 78).unwrap();
                    vfs.power_loss();
                    assert_eq!(read(&open(&vfs)), (after + 2, 78));
                }
            }
        }
    }
}
