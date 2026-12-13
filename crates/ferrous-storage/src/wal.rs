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
        Arc, RwLock,
    },
};

use crate::{
    checksum::{crc32c, crc32c_update},
    error::{Result, StorageError},
    page::{PageId, NO_PAGE},
    vfs::{OpenFlags, Vfs, VfsFile},
};

pub const WAL_MAGIC: [u8; 8] = *b"FeWAL\0\0\0";
pub const WAL_VERSION: u32 = 1;
pub const WAL_HEADER_SIZE: usize = 32;
pub const WAL_FRAME_HEADER_SIZE: usize = 24;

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

    fn initial_chain_crc(&self) -> (u32, u32) {
        let enc = self.encode();
        let lo = crc32c(&enc);
        let hi = crc32c_update(self.salt1 ^ self.salt2, &enc);
        (lo, hi)
    }
}

fn frame_chain_crc(prev: (u32, u32), header_prefix: &[u8; 16], page_bytes: &[u8]) -> (u32, u32) {
    let lo = crc32c_update(crc32c_update(prev.0, header_prefix), page_bytes);
    let hi = crc32c_update(crc32c_update(prev.1, page_bytes), header_prefix);
    (lo, hi)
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
    /// For each PageId, sorted list of committed frame numbers.
    page_frames: HashMap<PageId, Vec<u32>>,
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
        let frames = idx.page_frames.get(&page_id)?;
        let pos = frames.partition_point(|&f| f <= self.max_frame);
        if pos == 0 {
            None
        } else {
            Some(frames[pos - 1])
        }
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
    page_size: usize,
    sync_mode: SyncMode,
    read_only: bool,
    index: RwLock<WalIndex>,
    next_reader_id: AtomicU64,
    /// Whether the directory is known to have the file, so that it is not
    /// synced again each time the log starts over.
    dir_synced: AtomicBool,
}

impl<V: Vfs> Drop for Wal<V> {
    fn drop(&mut self) {
        if let Ok(guard) = self.file.read() {
            if let Some(file) = guard.as_ref() {
                let _ = file.unlock();
            }
        }
    }
}

/// Takes the shared lock that tells other processes this one has the WAL open.
///
/// Not where locks are mandatory, as on Windows: a shared lock there stops every
/// write to the file, the holder's included, so the WAL could not be written. There
/// a checkpoint does not see the other processes, as before this lock was added.
fn acquire_wal_shared<F: VfsFile>(file: &F) -> Result<()> {
    if file.locks_are_mandatory() {
        return Ok(());
    }
    #[cfg(target_arch = "wasm32")]
    {
        match file.lock_shared() {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::Unsupported => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Err(StorageError::Busy),
            Err(err) => Err(err.into()),
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match file.lock_shared() {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::Unsupported => return Ok(()),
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
    /// `None` where locks are mandatory: no lock was taken, and none is given back.
    file: Option<&'a F>,
}

impl<'a, F: VfsFile> WalExclusiveGuard<'a, F> {
    fn try_acquire(file: &'a F) -> Result<Option<Self>> {
        // Nobody holds the presence lock there (see `acquire_wal_shared`), and an
        // exclusive lock would stop the reads of other processes.
        if file.locks_are_mandatory() {
            return Ok(Some(Self { file: None }));
        }
        let _ = file.unlock();
        match file.try_lock_exclusive() {
            Ok(true) => Ok(Some(Self { file: Some(file) })),
            Ok(false) => {
                let _ = acquire_wal_shared(file);
                Ok(None)
            }
            Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
                Ok(Some(Self { file: Some(file) }))
            }
            Err(err) => {
                let _ = acquire_wal_shared(file);
                Err(err.into())
            }
        }
    }
}

impl<F: VfsFile> Drop for WalExclusiveGuard<'_, F> {
    fn drop(&mut self) {
        if let Some(file) = self.file {
            let _ = file.unlock();
            let _ = acquire_wal_shared(file);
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

        let file = match vfs.open(&wal_path, flags) {
            Ok(f) => {
                acquire_wal_shared(&f)?;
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
                page_frames: HashMap::new(),
                active_readers: Vec::with_capacity(8),
            }),
            next_reader_id: AtomicU64::new(1),
            dir_synced: AtomicBool::new(false),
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
    /// process modified `<db>.wal` (by comparing file size and the 32-byte
    /// header) and only re-scans frames when an external change is detected.
    ///
    /// Returns `Ok(true)` if the WAL index was reloaded due to an external change.
    pub fn refresh_if_changed(&self) -> Result<bool> {
        // In read-only mode, the WAL file may not have existed at open() time
        // and could be created later by another writer process.
        if self.file.read().unwrap().is_none() {
            if self.read_only && self.vfs.exists(&self.wal_path) {
                if let Ok(opened) = self.vfs.open(&self.wal_path, OpenFlags::READ_ONLY) {
                    acquire_wal_shared(&opened)?;
                    *self.file.write().unwrap() = Some(opened);
                    self.recover()?;
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let header_matches = {
            let guard = self.file.read().unwrap();
            let Some(file) = guard.as_ref() else {
                return Ok(false);
            };
            let len = match file.file_size() {
                Ok(len) => len,
                Err(err)
                    if err.kind() == std::io::ErrorKind::InvalidData
                        || err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    drop(guard);
                    self.recover()?;
                    return Ok(true);
                }
                Err(err) => return Err(err.into()),
            };
            let (expected_len, expected_header) = {
                let idx = self.index.read().unwrap();
                let stride = WAL_FRAME_HEADER_SIZE + self.page_size;
                let expected = if idx.committed_frame == 0 {
                    0
                } else {
                    (WAL_HEADER_SIZE + (idx.committed_frame as usize) * stride) as u64
                };
                (expected, idx.header)
            };
            if len == 0 && expected_len == 0 {
                return Ok(false);
            }
            if (len == WAL_HEADER_SIZE as u64 && expected_len == 0)
                || (len == expected_len && len >= WAL_HEADER_SIZE as u64)
            {
                let mut hdr_buf = [0u8; WAL_HEADER_SIZE];
                file.read_exact_at(0, &mut hdr_buf).is_ok()
                    && WalHeader::decode(&hdr_buf) == Some(expected_header)
            } else {
                false
            }
        };
        if header_matches {
            return Ok(false);
        }
        self.scan_commits(true)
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
        let mut page_frames: HashMap<PageId, Vec<u32>> = HashMap::new();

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
            let expected = frame_chain_crc(chain_crc, prefix, page_bytes);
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
                idx.page_frames.entry(page_id).or_default().extend(frames);
            }
        } else {
            idx.checkpointed_frame = 0;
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

        let file_guard = self.file.read().unwrap();
        let file = file_guard.as_ref().ok_or(StorageError::ReadOnly)?;
        if write_header {
            if header.salt1 == 0 {
                let (s1, s2) = random_salt();
                header.salt1 = s1;
                header.salt2 = s2;
            }
            let hdr_bytes = header.encode();
            file.write_all_at(0, &hdr_bytes)?;
            chain_crc = header.initial_chain_crc();
        }

        let frame_stride = WAL_FRAME_HEADER_SIZE + self.page_size;
        let mut batch = Vec::with_capacity(pages.len() * frame_stride);
        let mut appended: Vec<(PageId, u32)> = Vec::with_capacity(pages.len());

        for (i, &(page_id, data)) in pages.iter().enumerate() {
            debug_assert_eq!(data.len(), self.page_size);
            let frame_no = start_frame + (i as u32) + 1;
            let is_last = i + 1 == pages.len();
            let commit_pages = if is_last { db_size_after_commit } else { 0 };

            let mut prefix = [0u8; 16];
            prefix[0..4].copy_from_slice(&page_id.to_le_bytes());
            prefix[4..8].copy_from_slice(&commit_pages.to_le_bytes());
            prefix[8..12].copy_from_slice(&header.salt1.to_le_bytes());
            prefix[12..16].copy_from_slice(&header.salt2.to_le_bytes());

            chain_crc = frame_chain_crc(chain_crc, &prefix, data);
            batch.extend_from_slice(&prefix);
            batch.extend_from_slice(&pack_crc(chain_crc).to_le_bytes());
            batch.extend_from_slice(data);
            appended.push((page_id, frame_no));
        }

        let start_offset = (WAL_HEADER_SIZE + (start_frame as usize) * frame_stride) as u64;
        file.write_all_at(start_offset, &batch)?;

        if self.sync_mode == SyncMode::Full {
            file.sync_all()?;
            // The file is new to its directory only the first time.
            if write_header && !self.dir_synced.swap(true, Ordering::Relaxed) {
                let _ = self.vfs.sync_dir(&self.wal_path);
            }
        }

        let final_frame = start_frame + pages.len() as u32;
        // Publish atomically to WalIndex.
        {
            let mut idx = self.index.write().unwrap();
            if write_header {
                idx.header = header;
            }
            for (pid, fno) in appended {
                idx.page_frames.entry(pid).or_default().push(fno);
            }
            idx.committed_frame = final_frame;
            idx.committed_crc = chain_crc;
            idx.committed_db_pages = db_size_after_commit;
        }
        Ok(final_frame)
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
                .any(|&f| f > after_frame && f <= idx.committed_frame)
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
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }

        let file_guard = self.file.read().unwrap();
        let file = file_guard.as_ref().ok_or(StorageError::ReadOnly)?;

        // Check whether another process holds this database open. If another
        // process holds the WAL shared lock, we must not overwrite main DB
        // pages or truncate/reset WAL frames out from under its snapshots.
        let Some(_exclusive_guard) = WalExclusiveGuard::try_acquire(file)? else {
            let idx = self.index.read().unwrap();
            return Ok(CheckpointStats {
                wal_frames: idx.committed_frame,
                checkpointed_frames: idx.checkpointed_frame,
                truncated: false,
            });
        };

        let (wal_frames, safe_frame, already_done, to_copy, can_reset) = {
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
                    let pos = frames.partition_point(|&f| f <= safe_frame);
                    if pos > 0 {
                        let latest = frames[pos - 1];
                        if latest > already_done {
                            to_copy.push((page_id, latest));
                        }
                    }
                }
                to_copy.sort_unstable_by_key(|&(pid, _)| pid);
            }
            let can_reset = safe_frame == wal_frames && min_reader.is_none();
            (wal_frames, safe_frame, already_done, to_copy, can_reset)
        };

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

        if !to_copy.is_empty() && self.sync_mode != SyncMode::Off {
            db_file.sync_all()?;
        }

        let mut truncated = false;
        let mut idx = self.index.write().unwrap();
        if safe_frame > already_done {
            idx.checkpointed_frame = safe_frame;
        }
        // Re-check that no reader arrived while we copied pages before resetting WAL.
        if can_reset && idx.active_readers.is_empty() && idx.committed_frame == wal_frames {
            let (s1, s2) = random_salt();
            let next_header = WalHeader {
                page_size: self.page_size as u32,
                checkpoint_seq: idx.header.checkpoint_seq.wrapping_add(1).max(1),
                salt1: s1,
                salt2: s2,
            };
            let hdr_bytes = next_header.encode();
            file.write_all_at(0, &hdr_bytes)?;
            if mode == CheckpointMode::Truncate {
                file.set_len(WAL_HEADER_SIZE as u64)?;
            }
            // The log is not synced here: every page of its frames is in the
            // database file, which was. If the new header or the new length is
            // lost, the frames that come back are either all there under the
            // old header, and say what the file already has, or under a header
            // whose salts are not theirs, and are not read. The next commit
            // syncs the log with its own frames.
            idx.header = next_header;
            idx.generation = idx.generation.wrapping_add(1).max(1);
            idx.committed_frame = 0;
            idx.committed_crc = next_header.initial_chain_crc();
            idx.committed_db_pages = 0;
            idx.checkpointed_frame = 0;
            idx.page_frames.clear();
            truncated = true;
        }

        Ok(CheckpointStats {
            wal_frames,
            checkpointed_frames: safe_frame,
            truncated,
        })
    }

    /// Resets and truncates the WAL to an empty header (used after `VACUUM`
    /// replaces the main database file). Fails with [`StorageError::Busy`] if
    /// any read snapshots or other processes are currently active.
    pub fn reset_empty(&self) -> Result<()> {
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }
        let file_guard = self.file.read().unwrap();
        let file = file_guard.as_ref().ok_or(StorageError::ReadOnly)?;
        let Some(_exclusive_guard) = WalExclusiveGuard::try_acquire(file)? else {
            return Err(StorageError::Busy);
        };
        let mut idx = self.index.write().unwrap();
        if !idx.active_readers.is_empty() {
            return Err(StorageError::Busy);
        }
        let (s1, s2) = random_salt();
        let next_header = WalHeader {
            page_size: self.page_size as u32,
            checkpoint_seq: idx.header.checkpoint_seq.wrapping_add(1).max(1),
            salt1: s1,
            salt2: s2,
        };
        let hdr_bytes = next_header.encode();
        file.write_all_at(0, &hdr_bytes)?;
        file.set_len(WAL_HEADER_SIZE as u64)?;
        if self.sync_mode != SyncMode::Off {
            file.sync_all()?;
        }
        idx.header = next_header;
        idx.generation = idx.generation.wrapping_add(1).max(1);
        idx.committed_frame = 0;
        idx.committed_crc = next_header.initial_chain_crc();
        idx.committed_db_pages = 0;
        idx.checkpointed_frame = 0;
        idx.page_frames.clear();
        Ok(())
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
        let fno = idx.page_frames.get(&page_id)?.last().copied()?;
        Some((idx.generation, fno))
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
}
