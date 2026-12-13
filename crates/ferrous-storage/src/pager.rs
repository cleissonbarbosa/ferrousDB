//! Pager, Clock-Sweep Buffer Pool, and Write Transactions with O(dirty) Savepoints.
//!
//! Architecture:
//! - Clean pages are cached in `BufferPool` keyed by `(wal_generation, page_id, wal_frame)`.
//!   Because cache keys include the exact WAL generation and frame version, concurrent
//!   readers at different snapshots share the same pool safely without ever observing
//!   stale or future page images.
//! - Every read goes through a [`ReadView`] backed by a WAL [`ReadSnapshot`].
//! - Mutations go through a [`WriteTx`] holding the exclusive writer lock. Pages
//!   modified in a transaction live in `WriteTx::dirty` and are flushed atomically
//!   to the WAL on [`WriteTx::commit`].
//! - Savepoints record only pre-images of pages first dirtied *after* the savepoint,
//!   making `SAVEPOINT` $O(1)$ and `ROLLBACK TO` $O(\text{dirty pages since savepoint})$.

use std::{
    borrow::Cow,
    collections::{hash_map::Entry, HashMap, HashSet},
    hash::{BuildHasherDefault, Hasher},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, RwLock},
    time::Duration,
};

#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

#[derive(Clone, Copy)]
struct Deadline {
    #[cfg(not(target_arch = "wasm32"))]
    until: Instant,
}

impl Deadline {
    fn after(timeout: Duration) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self {
                until: Instant::now() + timeout,
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = timeout;
            Self {}
        }
    }

    fn expired(self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Instant::now() >= self.until
        }
        #[cfg(target_arch = "wasm32")]
        {
            true
        }
    }

    fn remaining(self) -> Duration {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.until.saturating_duration_since(Instant::now())
        }
        #[cfg(target_arch = "wasm32")]
        {
            Duration::ZERO
        }
    }
}

use crate::{
    error::{Result, StorageError},
    page::{
        stamp_page_checksum, verify_page_checksum, DbHeader, FreelistTrunk, PageId, PageKind,
        SlottedPageMut, DEFAULT_PAGE_SIZE, NO_PAGE,
    },
    vfs::{OpenFlags, Vfs, VfsFile},
    wal::{CheckpointMode, CheckpointStats, ReadSnapshot, SyncMode, Wal, WalFrameRecord},
};

/// Configuration for opening a paged database.
#[derive(Debug, Clone)]
pub struct OpenOptions {
    pub page_size: u16,
    pub cache_bytes: usize,
    pub wal_autocheckpoint: u32,
    pub sync_mode: SyncMode,
    pub busy_timeout: Duration,
    pub read_only: bool,
    /// Optional 256-bit key enabling transparent XChaCha20-Poly1305 encryption at rest.
    pub encryption_key: Option<[u8; 32]>,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            page_size: DEFAULT_PAGE_SIZE as u16,
            cache_bytes: 16 * 1024 * 1024, // 16 MiB
            wal_autocheckpoint: 1000,      // ~4 MiB
            sync_mode: SyncMode::Full,
            busy_timeout: Duration::from_secs(5),
            read_only: false,
            encryption_key: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Hashing of page numbers
// ---------------------------------------------------------------------------

/// Hashes the keys of the maps of pages: one multiplication for each word,
/// where the default hasher takes many rounds. The keys are page numbers and
/// frame numbers, which are dense and below the size of the file, so nobody
/// picks them to collide.
#[derive(Default, Clone, Copy)]
pub(crate) struct PageHasher(u64);

impl PageHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl Hasher for PageHasher {
    #[inline]
    fn finish(&self) -> u64 {
        // The tables take their buckets from the low bits and their tags from
        // the high ones: fold them so that both see every bit of the key.
        self.0 ^ (self.0 >> 32)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.add(u64::from_le_bytes(word));
        }
    }

    #[inline]
    fn write_u32(&mut self, number: u32) {
        self.add(u64::from(number));
    }

    #[inline]
    fn write_u64(&mut self, number: u64) {
        self.add(number);
    }

    #[inline]
    fn write_usize(&mut self, number: usize) {
        self.add(number as u64);
    }
}

pub(crate) type PageBuildHasher = BuildHasherDefault<PageHasher>;
type PageSet = HashSet<PageId, PageBuildHasher>;

/// A page of zeros, in one allocation.
fn zero_page(page_size: usize) -> Arc<[u8]> {
    std::iter::repeat_n(0u8, page_size).collect()
}

/// The bytes of a page of a write set, to be changed. A reader that still
/// holds the page keeps what it read: the write set gets a copy of its own.
fn unshared(page: &mut Arc<[u8]>) -> &mut [u8] {
    if Arc::get_mut(page).is_none() {
        *page = Arc::from(&page[..]);
    }
    Arc::get_mut(page).expect("the page was just made the only one")
}

// ---------------------------------------------------------------------------
// Clock-Sweep Buffer Pool
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    wal_generation: u64,
    page_id: PageId,
    /// `0` means the image came from the main DB file; `> 0` is the WAL frame.
    wal_frame: u32,
}

struct PoolSlot {
    key: CacheKey,
    data: Arc<[u8]>,
    referenced: bool,
}

struct BufferPool {
    capacity: usize,
    slots: Vec<PoolSlot>,
    index: HashMap<CacheKey, usize, PageBuildHasher>,
    clock_hand: usize,
}

impl BufferPool {
    fn new(capacity: usize) -> Self {
        let capacity = capacity.max(32);
        Self {
            capacity,
            slots: Vec::with_capacity(capacity.min(1024)),
            index: HashMap::with_capacity_and_hasher(capacity.min(1024), Default::default()),
            clock_hand: 0,
        }
    }

    fn get(&mut self, key: CacheKey) -> Option<Arc<[u8]>> {
        let &pos = self.index.get(&key)?;
        self.slots[pos].referenced = true;
        Some(Arc::clone(&self.slots[pos].data))
    }

    fn insert(&mut self, key: CacheKey, data: Arc<[u8]>) {
        if let Some(&pos) = self.index.get(&key) {
            self.slots[pos].data = data;
            self.slots[pos].referenced = true;
            return;
        }
        if self.slots.len() < self.capacity {
            let pos = self.slots.len();
            self.slots.push(PoolSlot {
                key,
                data,
                referenced: true,
            });
            self.index.insert(key, pos);
            return;
        }
        // Clock-Sweep eviction.
        loop {
            let pos = self.clock_hand;
            self.clock_hand = (self.clock_hand + 1) % self.slots.len();
            if self.slots[pos].referenced {
                self.slots[pos].referenced = false;
            } else {
                let old_key = self.slots[pos].key;
                self.index.remove(&old_key);
                self.slots[pos] = PoolSlot {
                    key,
                    data,
                    referenced: true,
                };
                self.index.insert(key, pos);
                return;
            }
        }
    }

    fn clear(&mut self) {
        self.slots.clear();
        self.index.clear();
        self.clock_hand = 0;
    }
}

// ---------------------------------------------------------------------------
// PageSource trait (uniform read interface for ReadView and WriteTx)
// ---------------------------------------------------------------------------

/// Read-only view of pages and database header (implemented by both [`ReadView`]
/// and [`WriteTx`], allowing B+Tree readers to run identically inside or outside
/// a write transaction).
pub trait PageReader {
    fn page_size(&self) -> usize;
    fn header(&self) -> &DbHeader;
    fn read_page(&self, page_id: PageId) -> Result<Arc<[u8]>>;
    /// Runs `f` on the bytes of a page without handing out an owned copy.
    /// [`WriteTx`] lends its own dirty copy, which `read_page` would clone.
    fn with_page<T, F: FnOnce(&[u8]) -> Result<T>>(&self, page_id: PageId, f: F) -> Result<T>
    where
        Self: Sized,
    {
        let page = self.read_page(page_id)?;
        f(&page)
    }
}

// ---------------------------------------------------------------------------
// Pager
// ---------------------------------------------------------------------------

/// Core paged storage manager shared across all connections to one database.
pub struct Pager<V: Vfs> {
    vfs: Arc<V>,
    db_path: PathBuf,
    db_file: V::File,
    wal: Arc<Wal<V>>,
    pool: Mutex<BufferPool>,
    cached_header: RwLock<Option<(u64, u32, DbHeader)>>,
    write_busy: Mutex<bool>,
    /// Serializes snapshot acquisition with local WAL and database-file changes.
    snapshot_gate: Mutex<()>,
    write_cv: Condvar,
    options: OpenOptions,
    page_size: usize,
}

impl<V: Vfs> Pager<V> {
    /// Opens an existing database or initializes a new v2 database at `path`.
    pub fn open(vfs: Arc<V>, path: impl AsRef<Path>, options: OpenOptions) -> Result<Arc<Self>> {
        let db_path = path.as_ref().to_path_buf();
        let flags = if options.read_only {
            OpenFlags::READ_ONLY
        } else {
            OpenFlags::READ_WRITE_CREATE
        };
        let db_file = vfs.open(&db_path, flags)?;

        // Serialize initial file creation/header probe across processes so two
        // processes opening a brand-new database at the same time never race.
        let init_locked = if !options.read_only {
            let deadline = Deadline::after(options.busy_timeout);
            loop {
                match db_file.try_lock_exclusive() {
                    Ok(true) => break true,
                    Ok(false) => {
                        if deadline.expired() {
                            return Err(StorageError::Busy);
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Unsupported => break false,
                    Err(err) => return Err(err.into()),
                }
            }
        } else {
            false
        };

        let open_wal = |page_size| {
            Wal::open(
                Arc::clone(&vfs),
                &db_path,
                page_size,
                options.sync_mode,
                options.read_only,
            )
        };
        let mut new_wal = None;
        let init_result = (|| -> Result<usize> {
            let size = db_file.file_size()?;
            if size == 0 {
                if options.read_only {
                    return Err(StorageError::NotADatabase);
                }
                // Brand-new database: initialize Page 0 (header) and Page 1 (empty catalog root).
                let ps = options.page_size as usize;
                let header = DbHeader::new(options.page_size);
                let page0 = header.encode();
                let mut page1 = vec![0u8; ps];
                SlottedPageMut::init(&mut page1, PageKind::TableLeaf);
                stamp_page_checksum(1, &mut page1);

                db_file.write_all_at(0, &page0)?;
                db_file.write_all_at(ps as u64, &page1)?;
                if options.sync_mode != SyncMode::Off {
                    // Create both directory entries before the first sync.
                    // A journaling filesystem can then persist both in the
                    // same journal commit. Keep the explicit directory sync.
                    let wal = open_wal(ps);
                    db_file.sync_all()?;
                    vfs.sync_dir(&db_path)?;
                    let wal = wal?;
                    wal.mark_dir_synced();
                    new_wal = Some(wal);
                }
                Ok(ps)
            } else {
                // Read and validate Page 0 header.
                let mut probe = [0u8; 48];
                if size < 48 {
                    return Err(StorageError::NotADatabase);
                }
                db_file.read_exact_at(0, &mut probe)?;
                let header = DbHeader::decode(&probe)?;
                let ps = header.page_size as usize;
                if size < (ps as u64) * 2 {
                    return Err(StorageError::Corrupt(format!(
                        "database file truncated ({size} bytes, need at least {})",
                        ps * 2
                    )));
                }
                Ok(ps)
            }
        })();

        if init_locked {
            let _ = db_file.unlock();
        }
        let page_size = init_result?;
        let wal = match new_wal {
            Some(wal) => wal,
            None => open_wal(page_size)?,
        };

        let max_frames = (options.cache_bytes / page_size).max(32);
        let pager = Arc::new(Self {
            vfs,
            db_path,
            db_file,
            wal,
            pool: Mutex::new(BufferPool::new(max_frames)),
            cached_header: RwLock::new(None),
            write_busy: Mutex::new(false),
            snapshot_gate: Mutex::new(()),
            write_cv: Condvar::new(),
            options,
            page_size,
        });
        Ok(pager)
    }

    pub fn page_size(&self) -> usize {
        self.page_size
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn is_read_only(&self) -> bool {
        self.options.read_only
    }

    pub fn vfs(&self) -> &Arc<V> {
        &self.vfs
    }

    /// Returns whether there are committed WAL frames not yet truncated.
    pub fn has_uncheckpointed_frames(&self) -> bool {
        self.wal.committed_frames() > 0
    }

    fn clear_caches(&self) {
        self.pool.lock().unwrap().clear();
        *self.cached_header.write().unwrap() = None;
    }

    fn read_header_under_snapshot(&self, snapshot: &ReadSnapshot<V>) -> Result<DbHeader> {
        let key = (snapshot.generation(), snapshot.max_frame());
        if let Some((g, f, ref hdr)) = *self.cached_header.read().unwrap() {
            if (g, f) == key {
                return Ok(hdr.clone());
            }
        }
        let page0 = self.read_page_under_snapshot(snapshot, 0)?;
        let header = DbHeader::decode(&page0)?;
        *self.cached_header.write().unwrap() = Some((key.0, key.1, header.clone()));
        Ok(header)
    }

    fn refresh_wal(&self) -> Result<()> {
        if self.wal.refresh_if_changed()? {
            self.clear_caches();
        }
        Ok(())
    }

    fn read_snapshot(&self) -> Result<ReadSnapshot<V>> {
        let _gate = self.snapshot_gate.lock().unwrap();
        self.refresh_wal()?;
        Ok(self.wal.begin_read())
    }

    /// Acquires a point-in-time read snapshot. Multiple readers run concurrently.
    pub fn begin_read(self: &Arc<Self>) -> Result<ReadView<V>> {
        let snapshot = self.read_snapshot()?;
        let header = self.read_header_under_snapshot(&snapshot)?;
        Ok(ReadView {
            pager: Arc::clone(self),
            snapshot,
            header,
        })
    }

    fn acquire_write_slot(&self, deadline: Deadline) -> Result<()> {
        let mut busy = self.write_busy.lock().unwrap();
        while *busy {
            if deadline.expired() {
                return Err(StorageError::Busy);
            }
            let (guard, _) = self
                .write_cv
                .wait_timeout(busy, deadline.remaining())
                .unwrap();
            busy = guard;
        }
        *busy = true;
        Ok(())
    }

    fn release_write_slot(&self) {
        let mut busy = self.write_busy.lock().unwrap();
        *busy = false;
        self.write_cv.notify_one();
    }

    fn lock_db_exclusive(&self, deadline: Deadline) -> Result<()> {
        loop {
            match self.db_file.try_lock_exclusive() {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    if deadline.expired() {
                        return Err(StorageError::Busy);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(err) if err.kind() == std::io::ErrorKind::Unsupported => return Ok(()),
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// Starts an exclusive write transaction (waits up to `busy_timeout`).
    pub fn begin_write(self: &Arc<Self>) -> Result<WriteTx<V>> {
        if self.options.read_only {
            return Err(StorageError::ReadOnly);
        }
        let deadline = Deadline::after(self.options.busy_timeout);
        self.acquire_write_slot(deadline)?;

        // Acquire inter-process exclusive lock on the database file with busy timeout.
        loop {
            match self.db_file.try_lock_exclusive() {
                Ok(true) => break,
                Ok(false) => {
                    if deadline.expired() {
                        self.release_write_slot();
                        return Err(StorageError::Busy);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(err) => {
                    self.release_write_slot();
                    return Err(err.into());
                }
            }
        }

        let snapshot_and_header = self.read_snapshot().and_then(|snapshot| {
            let header = self.read_header_under_snapshot(&snapshot)?;
            Ok((snapshot, header))
        });
        let (snapshot, header) = match snapshot_and_header {
            Ok(found) => found,
            Err(err) => {
                let _ = self.db_file.unlock();
                self.release_write_slot();
                return Err(err);
            }
        };

        let begin_generation = snapshot.generation();
        let begin_frame = snapshot.max_frame();
        let begin_total_pages = header.total_pages;

        Ok(WriteTx {
            pager: Arc::clone(self),
            snapshot: Some(snapshot),
            header,
            dirty: HashMap::default(),
            savepoints: Vec::new(),
            undo_log: Vec::new(),
            touched_since_sp: PageSet::default(),
            undo_pool: Vec::new(),
            set_pool: Vec::new(),
            concurrent: false,
            holds_write_lock: true,
            begin_generation,
            begin_frame,
            begin_total_pages,
        })
    }

    /// Starts an **optimistic MVCC concurrent write transaction** (`BEGIN CONCURRENT`).
    ///
    /// Unlike [`Pager::begin_write`], this does NOT acquire the writer lock at
    /// `BEGIN`. Multiple transactions can run and modify disjoint pages in
    /// parallel on private write-sets. At [`WriteTx::commit`], the pager
    /// acquires the commit slot atomically, validates that no dirty page
    /// conflicts with commits made since `BEGIN` (First-Committer-Wins), and
    /// either commits cleanly or returns [`StorageError::Conflict`].
    pub fn begin_concurrent_write(self: &Arc<Self>) -> Result<WriteTx<V>> {
        if self.options.read_only {
            return Err(StorageError::ReadOnly);
        }
        let snapshot = self.read_snapshot()?;
        let header = self.read_header_under_snapshot(&snapshot)?;
        let begin_generation = snapshot.generation();
        let begin_frame = snapshot.max_frame();
        let begin_total_pages = header.total_pages;

        Ok(WriteTx {
            pager: Arc::clone(self),
            snapshot: Some(snapshot),
            header,
            dirty: HashMap::default(),
            savepoints: Vec::new(),
            undo_log: Vec::new(),
            touched_since_sp: PageSet::default(),
            undo_pool: Vec::new(),
            set_pool: Vec::new(),
            concurrent: true,
            holds_write_lock: false,
            begin_generation,
            begin_frame,
            begin_total_pages,
        })
    }

    /// Exports all committed WAL frames strictly after `after_frame` for
    /// streaming physical replication.
    pub fn export_wal_frames_since(&self, after_frame: u32) -> Result<Vec<WalFrameRecord>> {
        self.wal.export_frames_since(after_frame)
    }

    /// Applies a stream of committed [`WalFrameRecord`]s (typically exported
    /// from a primary database via [`Pager::export_wal_frames_since`]) into
    /// this replica database, verifying every page checksum and header before
    /// publishing each committed transaction batch atomically.
    ///
    /// Returns the number of committed batches applied.
    pub fn apply_wal_frames(&self, frames: &[WalFrameRecord]) -> Result<u32> {
        if self.options.read_only {
            return Err(StorageError::ReadOnly);
        }
        if frames.is_empty() {
            return Ok(0);
        }
        let deadline = Deadline::after(self.options.busy_timeout);
        self.acquire_write_slot(deadline)?;
        if let Err(err) = self.lock_db_exclusive(deadline) {
            self.release_write_slot();
            return Err(err);
        }
        let result = (|| {
            let _gate = self.snapshot_gate.lock().unwrap();
            self.refresh_wal()?;
            let mut applied_batches = 0u32;
            let mut pending: Vec<(PageId, &[u8])> = Vec::new();
            for frame in frames {
                if frame.page_bytes.len() != self.page_size {
                    return Err(StorageError::Corrupt(format!(
                        "replicated frame page size mismatch ({} != {})",
                        frame.page_bytes.len(),
                        self.page_size
                    )));
                }
                if frame.page_id == 0 {
                    let _ = DbHeader::decode(&frame.page_bytes)?;
                } else {
                    verify_page_checksum(frame.page_id, &frame.page_bytes)?;
                }
                pending.push((frame.page_id, frame.page_bytes.as_slice()));
                if frame.db_size_after_commit > 0 {
                    self.wal
                        .append_commit(&pending, frame.db_size_after_commit)?;
                    pending.clear();
                    applied_batches += 1;
                }
            }
            if applied_batches > 0 {
                self.clear_caches();
            }
            Ok(applied_batches)
        })();
        let _ = self.db_file.unlock();
        self.release_write_slot();
        result
    }

    /// Explicitly checkpoints committed WAL frames back into the main DB file.
    pub fn checkpoint(&self, mode: CheckpointMode) -> Result<CheckpointStats> {
        if self.options.read_only {
            return Err(StorageError::ReadOnly);
        }
        let deadline = Deadline::after(self.options.busy_timeout);
        self.acquire_write_slot(deadline)?;
        if let Err(err) = self.lock_db_exclusive(deadline) {
            self.release_write_slot();
            return Err(err);
        }
        let res = (|| {
            let _gate = self.snapshot_gate.lock().unwrap();
            self.refresh_wal()?;
            let stats = self.wal.checkpoint(&self.db_file, mode)?;
            if stats.truncated {
                self.clear_caches();
            }
            Ok(stats)
        })();
        let _ = self.db_file.unlock();
        self.release_write_slot();
        res
    }

    /// Atomically replaces the entire main database image with a freshly
    /// compacted v2 byte slice (used by `VACUUM`), truncating trailing pages,
    /// resetting the WAL, and clearing the buffer pool.
    pub fn replace_from_bytes(&self, compacted: &[u8]) -> Result<()> {
        if self.options.read_only {
            return Err(StorageError::ReadOnly);
        }
        let header = DbHeader::decode(compacted)?;
        if header.page_size as usize != self.page_size {
            return Err(StorageError::Corrupt(format!(
                "vacuum image page size mismatch ({} != {})",
                header.page_size, self.page_size
            )));
        }
        let expected_len = (header.total_pages as usize) * self.page_size;
        if compacted.len() != expected_len {
            return Err(StorageError::Corrupt(format!(
                "vacuum image length mismatch ({} != {expected_len})",
                compacted.len()
            )));
        }

        let deadline = Deadline::after(self.options.busy_timeout);
        self.acquire_write_slot(deadline)?;
        loop {
            match self.db_file.try_lock_exclusive() {
                Ok(true) => break,
                Ok(false) => {
                    if deadline.expired() {
                        self.release_write_slot();
                        return Err(StorageError::Busy);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(err) => {
                    self.release_write_slot();
                    return Err(err.into());
                }
            }
        }

        let result = (|| {
            let _gate = self.snapshot_gate.lock().unwrap();
            // Ensure no active readers before overwriting the main DB file & resetting WAL.
            self.wal.reset_empty()?;
            self.db_file.write_all_at(0, compacted)?;
            self.db_file.set_len(compacted.len() as u64)?;
            if self.options.sync_mode != SyncMode::Off {
                self.db_file.sync_all()?;
                let _ = self.vfs.sync_dir(&self.db_path);
            }
            self.clear_caches();
            Ok(())
        })();

        let _ = self.db_file.unlock();
        self.release_write_slot();
        result
    }

    /// Copies a consistent database image to `dest`.
    pub fn copy_to(&self, dest: &Path) -> Result<()> {
        if self.options.read_only {
            let snapshot = self.read_snapshot()?;
            let page0 = self.read_page_under_snapshot(&snapshot, 0)?;
            let header = DbHeader::decode(&page0)?;

            let out = self.vfs.open(dest, OpenFlags::READ_WRITE_CREATE)?;
            out.set_len(0)?;
            for pid in 0..header.total_pages {
                let bytes = self.read_page_under_snapshot(&snapshot, pid)?;
                out.write_all_at(u64::from(pid) * self.page_size as u64, &bytes)?;
            }
            out.sync_all()?;
            let _ = self.vfs.sync_dir(dest);
            return Ok(());
        }
        let deadline = Deadline::after(self.options.busy_timeout);
        self.acquire_write_slot(deadline)?;
        if let Err(err) = self.lock_db_exclusive(deadline) {
            self.release_write_slot();
            return Err(err);
        }
        let result = (|| {
            let snapshot = {
                let _gate = self.snapshot_gate.lock().unwrap();
                self.refresh_wal()?;
                self.wal
                    .checkpoint(&self.db_file, CheckpointMode::Passive)?;
                self.wal.begin_read()
            };
            let page0 = self.read_page_under_snapshot(&snapshot, 0)?;
            let header = DbHeader::decode(&page0)?;

            let out = self.vfs.open(dest, OpenFlags::READ_WRITE_CREATE)?;
            out.set_len(0)?;
            let mut image = Vec::with_capacity((header.total_pages as usize) * self.page_size);
            for pid in 0..header.total_pages {
                let bytes = self.read_page_under_snapshot(&snapshot, pid)?;
                image.extend_from_slice(&bytes);
            }
            out.write_all_at(0, &image)?;
            if self.options.sync_mode != SyncMode::Off {
                out.sync_all()?;
                let _ = self.vfs.sync_dir(dest);
            }
            Ok(())
        })();
        let _ = self.db_file.unlock();
        self.release_write_slot();
        result
    }

    /// Reads page `page_id` as visible under `snapshot`, populating the Clock-Sweep
    /// buffer pool and validating page checksums on every disk read.
    fn read_page_under_snapshot(
        &self,
        snapshot: &ReadSnapshot<V>,
        page_id: PageId,
    ) -> Result<Arc<[u8]>> {
        let wal_frame = snapshot.find_frame(page_id).unwrap_or(0);
        let key = CacheKey {
            wal_generation: snapshot.generation(),
            page_id,
            wal_frame,
        };
        if let Some(hit) = self.pool.lock().unwrap().get(key) {
            return Ok(hit);
        }

        // Read into the cache allocation itself. The page remains private
        // until the header or the page-bound checksum has been verified.
        let mut arc = zero_page(self.page_size);
        let buf = Arc::get_mut(&mut arc).expect("fresh page");
        if wal_frame > 0 {
            snapshot.read_frame(wal_frame, buf)?;
        } else {
            let offset = u64::from(page_id) * (self.page_size as u64);
            self.db_file.read_exact_at(offset, buf)?;
        }

        if page_id == 0 {
            let _ = DbHeader::decode(buf)?;
        } else {
            verify_page_checksum(page_id, buf)?;
        }

        self.pool.lock().unwrap().insert(key, Arc::clone(&arc));
        Ok(arc)
    }

    /// Returns the number of cached pages currently in the buffer pool (metrics/testing).
    pub fn cached_pages(&self) -> usize {
        self.pool.lock().unwrap().slots.len()
    }
}

// ---------------------------------------------------------------------------
// ReadView
// ---------------------------------------------------------------------------

/// Consistent read-only snapshot view over a database.
pub struct ReadView<V: Vfs> {
    pager: Arc<Pager<V>>,
    snapshot: ReadSnapshot<V>,
    header: DbHeader,
}

impl<V: Vfs> PageReader for ReadView<V> {
    fn page_size(&self) -> usize {
        self.pager.page_size
    }

    fn header(&self) -> &DbHeader {
        &self.header
    }

    fn read_page(&self, page_id: PageId) -> Result<Arc<[u8]>> {
        if page_id >= self.header.total_pages {
            return Err(StorageError::PageOutOfRange(page_id));
        }
        self.pager.read_page_under_snapshot(&self.snapshot, page_id)
    }
}

// ---------------------------------------------------------------------------
// WriteTx (with O(dirty) Savepoints)
// ---------------------------------------------------------------------------

struct SavepointEntry {
    name: Cow<'static, str>,
    header: DbHeader,
    undo_pos: usize,
    prev_touched: PageSet,
}

struct PageUndo {
    page_id: PageId,
    /// `None` if page was not yet in `dirty` before this modification.
    prior: Option<Vec<u8>>,
}

/// Exclusive write transaction over the pager.
///
/// Dropping a `WriteTx` without calling [`WriteTx::commit`] automatically rolls
/// back all uncommitted changes.
pub struct WriteTx<V: Vfs> {
    pager: Arc<Pager<V>>,
    snapshot: Option<ReadSnapshot<V>>,
    header: DbHeader,
    /// The pages this transaction changed. They are shared with what reads
    /// them, so a read copies nothing, and are copied only when one is changed
    /// while a reader still holds it.
    dirty: HashMap<PageId, Arc<[u8]>, PageBuildHasher>,
    savepoints: Vec<SavepointEntry>,
    undo_log: Vec<PageUndo>,
    touched_since_sp: PageSet,
    undo_pool: Vec<Vec<u8>>,
    set_pool: Vec<PageSet>,
    concurrent: bool,
    holds_write_lock: bool,
    begin_generation: u64,
    begin_frame: u32,
    begin_total_pages: u32,
}

impl<V: Vfs> PageReader for WriteTx<V> {
    fn page_size(&self) -> usize {
        self.pager.page_size
    }

    fn header(&self) -> &DbHeader {
        &self.header
    }

    fn read_page(&self, page_id: PageId) -> Result<Arc<[u8]>> {
        if page_id >= self.header.total_pages {
            return Err(StorageError::PageOutOfRange(page_id));
        }
        if let Some(local) = self.dirty.get(&page_id) {
            return Ok(Arc::clone(local));
        }
        let snap = self.snapshot.as_ref().expect("snapshot active");
        self.pager.read_page_under_snapshot(snap, page_id)
    }

    fn with_page<T, F: FnOnce(&[u8]) -> Result<T>>(&self, page_id: PageId, f: F) -> Result<T>
    where
        Self: Sized,
    {
        if page_id >= self.header.total_pages {
            return Err(StorageError::PageOutOfRange(page_id));
        }
        if let Some(local) = self.dirty.get(&page_id) {
            return f(local);
        }
        let snap = self.snapshot.as_ref().expect("snapshot active");
        let page = self.pager.read_page_under_snapshot(snap, page_id)?;
        f(&page)
    }
}

impl<V: Vfs> WriteTx<V> {
    pub fn header_mut(&mut self) -> &mut DbHeader {
        &mut self.header
    }

    /// Records the pre-image of `page_id` into the active savepoint's undo log
    /// (at most once per savepoint level).
    fn record_undo(&mut self, page_id: PageId) {
        if !self.savepoints.is_empty() && self.touched_since_sp.insert(page_id) {
            let prior = self.dirty.get(&page_id).map(|src| {
                let mut buf = self
                    .undo_pool
                    .pop()
                    .unwrap_or_else(|| Vec::with_capacity(src.len()));
                buf.clear();
                buf.extend_from_slice(src);
                buf
            });
            self.undo_log.push(PageUndo { page_id, prior });
        }
    }

    /// Returns a mutable reference to `page_id` inside the transaction write-set,
    /// loading it from the snapshot if not yet dirty.
    pub fn page_mut(&mut self, page_id: PageId) -> Result<&mut [u8]> {
        if page_id == 0 || page_id >= self.header.total_pages {
            return Err(StorageError::PageOutOfRange(page_id));
        }
        self.record_undo(page_id);
        let page = match self.dirty.entry(page_id) {
            Entry::Occupied(found) => found.into_mut(),
            Entry::Vacant(place) => {
                let snap = self.snapshot.as_ref().expect("snapshot active");
                let clean = self.pager.read_page_under_snapshot(snap, page_id)?;
                place.insert(Arc::from(&clean[..]))
            }
        };
        Ok(unshared(page))
    }

    /// Allocates a new page (reusing from the freelist if available, otherwise
    /// extending the database file) and initializes it with zeros.
    pub fn allocate_page(&mut self) -> Result<PageId> {
        if self.header.freelist_head != NO_PAGE {
            let trunk_id = self.header.freelist_head;
            // Pop a leaf from the trunk, or reuse the trunk itself if empty.
            let popped = {
                let trunk = self.page_mut(trunk_id)?;
                FreelistTrunk::pop(trunk)?
            };
            if let Some(leaf_id) = popped {
                self.record_undo(leaf_id);
                self.dirty.insert(leaf_id, zero_page(self.pager.page_size));
                return Ok(leaf_id);
            }
            // Trunk is empty: advance freelist_head and reuse trunk_id itself!
            let next_trunk = {
                let trunk = self.read_page(trunk_id)?;
                FreelistTrunk::next_trunk(&trunk)?
            };
            self.header.freelist_head = next_trunk;
            self.record_undo(trunk_id);
            self.dirty.insert(trunk_id, zero_page(self.pager.page_size));
            return Ok(trunk_id);
        }

        let new_id = self.header.total_pages;
        self.header.total_pages = new_id
            .checked_add(1)
            .ok_or_else(|| StorageError::Corrupt("database page limit reached".into()))?;
        self.record_undo(new_id);
        self.dirty.insert(new_id, zero_page(self.pager.page_size));
        Ok(new_id)
    }

    /// Returns `page_id` to the freelist for future reuse.
    pub fn free_page(&mut self, page_id: PageId) -> Result<()> {
        if page_id <= 1 || page_id >= self.header.total_pages {
            return Err(StorageError::PageOutOfRange(page_id));
        }
        let head = self.header.freelist_head;
        if head != NO_PAGE {
            let pushed = {
                let trunk = self.page_mut(head)?;
                FreelistTrunk::push(trunk, page_id)?
            };
            if pushed {
                return Ok(());
            }
        }
        // Become the new freelist trunk pointing to the previous head.
        let buf = self.page_mut(page_id)?;
        FreelistTrunk::init(buf, head);
        self.header.freelist_head = page_id;
        Ok(())
    }

    /// Creates a named savepoint in $O(1)$ time (no full DB clone).
    pub fn savepoint(&mut self, name: impl Into<String>) {
        self.savepoint_cow(Cow::Owned(name.into()));
    }

    /// Zero-allocation internal savepoint using a static name.
    pub fn savepoint_static(&mut self, name: &'static str) {
        self.savepoint_cow(Cow::Borrowed(name));
    }

    fn savepoint_cow(&mut self, name: Cow<'static, str>) {
        let mut next_set = self.set_pool.pop().unwrap_or_default();
        next_set.clear();
        let prev_touched = std::mem::replace(&mut self.touched_since_sp, next_set);
        self.savepoints.push(SavepointEntry {
            name,
            header: self.header.clone(),
            undo_pos: self.undo_log.len(),
            prev_touched,
        });
    }

    /// Rolls back all page and header changes made after the most recent
    /// savepoint matching `name` (case-insensitive), keeping the savepoint alive.
    pub fn rollback_to(&mut self, name: &str) -> Result<()> {
        let pos = self
            .savepoints
            .iter()
            .rposition(|sp| sp.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| StorageError::SavepointNotFound(name.to_string()))?;

        // Discard inner savepoints created after `pos`.
        while self.savepoints.len() > pos + 1 {
            if let Some(mut sp) = self.savepoints.pop() {
                sp.prev_touched.clear();
                if self.set_pool.len() < 8 {
                    self.set_pool.push(sp.prev_touched);
                }
            }
        }
        let target_undo_pos = self.savepoints[pos].undo_pos;
        let target_header = self.savepoints[pos].header.clone();

        // Replay undo log in reverse back to `target_undo_pos`.
        while self.undo_log.len() > target_undo_pos {
            let entry = self.undo_log.pop().unwrap();
            match entry.prior {
                Some(bytes) => {
                    match self.dirty.get_mut(&entry.page_id) {
                        Some(page) if page.len() == bytes.len() => {
                            unshared(page).copy_from_slice(&bytes);
                        }
                        _ => {
                            self.dirty.insert(entry.page_id, Arc::from(&bytes[..]));
                        }
                    }
                    if self.undo_pool.len() < 64 {
                        self.undo_pool.push(bytes);
                    }
                }
                None => {
                    self.dirty.remove(&entry.page_id);
                }
            }
        }
        self.header = target_header;
        self.touched_since_sp.clear();
        Ok(())
    }

    /// Releases the most recent savepoint matching `name` (and any inner ones),
    /// merging their undo entries into the enclosing savepoint (if any).
    pub fn release(&mut self, name: &str) -> Result<()> {
        let pos = self
            .savepoints
            .iter()
            .rposition(|sp| sp.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| StorageError::SavepointNotFound(name.to_string()))?;

        if pos == 0 {
            while let Some(mut popped) = self.savepoints.pop() {
                popped.prev_touched.clear();
                if self.set_pool.len() < 8 {
                    self.set_pool.push(popped.prev_touched);
                }
            }
            for entry in self.undo_log.drain(..) {
                if let Some(buf) = entry.prior {
                    if self.undo_pool.len() < 64 {
                        self.undo_pool.push(buf);
                    }
                }
            }
            self.touched_since_sp.clear();
            return Ok(());
        }

        while self.savepoints.len() > pos {
            let mut popped = self.savepoints.pop().unwrap();
            self.touched_since_sp.extend(popped.prev_touched.drain());
            if self.set_pool.len() < 8 {
                self.set_pool.push(popped.prev_touched);
            }
        }
        Ok(())
    }

    /// Returns whether any page has been modified in this transaction.
    pub fn has_changes(&self) -> bool {
        !self.dirty.is_empty()
    }

    /// Acquires the exclusive commit slot for an optimistic concurrent
    /// transaction ([`Pager::begin_concurrent_write`]), validates page-level
    /// and allocation-level First-Committer-Wins conflicts, and advances the
    /// underlying snapshot to the latest committed WAL state so non-conflicting
    /// catalog entries can be merged onto the latest Page 1 before [`WriteTx::commit`].
    pub fn prepare_concurrent_commit(&mut self) -> Result<()> {
        if !self.concurrent || self.holds_write_lock {
            return Ok(());
        }
        let deadline = Deadline::after(self.pager.options.busy_timeout);
        self.pager.acquire_write_slot(deadline)?;
        loop {
            match self.pager.db_file.try_lock_exclusive() {
                Ok(true) => break,
                Ok(false) => {
                    if deadline.expired() {
                        self.pager.release_write_slot();
                        return Err(StorageError::Busy);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(err) => {
                    self.pager.release_write_slot();
                    return Err(err.into());
                }
            }
        }
        self.holds_write_lock = true;
        let latest_snap = self.pager.read_snapshot()?;

        // Validate First-Committer-Wins page conflict detection!
        let Some(modified) = self
            .pager
            .wal
            .pages_modified_since(self.begin_generation, self.begin_frame)
        else {
            return Err(StorageError::Conflict(
                "WAL was checkpointed/reset during concurrent transaction".into(),
            ));
        };
        if !modified.is_empty() {
            let latest_p0 = self.pager.read_page_under_snapshot(&latest_snap, 0)?;
            let latest_hdr = DbHeader::decode(&latest_p0)?;

            // Check direct page overlap (excluding Page 0 header which we merge).
            for &pid in self.dirty.keys() {
                if pid != 0 && modified.contains(&pid) {
                    return Err(StorageError::Conflict(format!(
                        "page {pid} was modified by a concurrent transaction"
                    )));
                }
            }
            // Check conflicting page allocations or freelist/schema mutations.
            let i_allocated = self.header.total_pages > self.begin_total_pages;
            let they_allocated = latest_hdr.total_pages > self.begin_total_pages;
            if i_allocated && they_allocated {
                return Err(StorageError::Conflict(
                    "concurrent page allocation conflict".into(),
                ));
            }
            if self.header.freelist_head != latest_hdr.freelist_head
                && self.header.freelist_head != self.snapshot_header()?.freelist_head
            {
                return Err(StorageError::Conflict(
                    "concurrent freelist modification conflict".into(),
                ));
            }
            // Carry forward latest header counters and advance snapshot so
            // subsequent catalog flush merges cleanly onto the latest Page 1.
            self.header.total_pages = self.header.total_pages.max(latest_hdr.total_pages);
            self.header.change_counter = latest_hdr.change_counter;
            self.header.next_object_id = self.header.next_object_id.max(latest_hdr.next_object_id);
            self.header.schema_cookie = self.header.schema_cookie.max(latest_hdr.schema_cookie);
            self.header.catalog_root = latest_hdr.catalog_root;
            self.snapshot = Some(latest_snap);
        }
        Ok(())
    }

    /// Commits all dirty pages and the updated Page 0 header atomically to the
    /// WAL and triggers passive auto-checkpoint if the threshold is reached.
    ///
    /// For optimistic concurrent transactions ([`Pager::begin_concurrent_write`]),
    /// acquires the commit slot, validates that no dirty page conflicts with
    /// concurrent commits (First-Committer-Wins), and returns
    /// [`StorageError::Conflict`] if an overlap is detected.
    pub fn commit(mut self) -> Result<()> {
        if self.dirty.is_empty() && self.header == self.snapshot_header()? {
            return Ok(());
        }

        if self.concurrent && !self.holds_write_lock {
            self.prepare_concurrent_commit()?;
        }

        self.header.change_counter = self.header.change_counter.wrapping_add(1);
        let page0 = self.header.encode();

        // Stamp CRC-32C checksums on every modified data page.
        let mut sorted_ids: Vec<PageId> = self.dirty.keys().copied().collect();
        sorted_ids.sort_unstable();
        for &pid in &sorted_ids {
            if let Some(buf) = self.dirty.get_mut(&pid) {
                stamp_page_checksum(pid, unshared(buf));
            }
        }

        let mut batch: Vec<(PageId, &[u8])> = Vec::with_capacity(sorted_ids.len() + 1);
        for &pid in &sorted_ids {
            batch.push((pid, &self.dirty[&pid][..]));
        }
        // Write Page 0 header as the final commit frame.
        batch.push((0, page0.as_slice()));

        let total_pages = self.header.total_pages;
        let _gate = self.pager.snapshot_gate.lock().unwrap();
        let frames = self.pager.wal.append_commit(&batch, total_pages)?;
        let committed_hdr = self.header.clone();

        // Drop our own read snapshot before attempting auto-checkpoint so we
        // don't block WAL truncation ourselves (writer lock remains held).
        self.snapshot.take();
        let threshold = self.pager.options.wal_autocheckpoint;
        let mut was_truncated = false;
        if threshold > 0 && frames >= threshold {
            let stats = self
                .pager
                .wal
                .checkpoint(&self.pager.db_file, CheckpointMode::Truncate)?;
            if stats.truncated {
                self.pager.clear_caches();
                was_truncated = true;
            }
        }
        let gen = self.pager.wal.generation();
        let cur_frames = if was_truncated { 0 } else { frames };
        *self.pager.cached_header.write().unwrap() = Some((gen, cur_frames, committed_hdr));
        Ok(())
    }

    /// Explicitly aborts the transaction (equivalent to dropping without commit).
    pub fn rollback(self) {
        // Drop handles cleanup & unlocking.
    }

    fn snapshot_header(&self) -> Result<DbHeader> {
        let snap = self.snapshot.as_ref().expect("snapshot active");
        self.pager.read_header_under_snapshot(snap)
    }
}

impl<V: Vfs> Drop for WriteTx<V> {
    fn drop(&mut self) {
        self.snapshot.take();
        if self.holds_write_lock {
            let _ = self.pager.db_file.unlock();
            self.pager.release_write_slot();
            self.holds_write_lock = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        page::{SlottedPageMut, SlottedPageRef},
        vfs::{FaultInjectVfs, MemoryVfs},
    };

    #[test]
    fn pager_open_write_savepoint_rollback_and_commit() {
        let vfs = Arc::new(MemoryVfs::new());
        let pager = Pager::open(vfs, "test.ferrous", OpenOptions::default()).unwrap();

        let mut tx = pager.begin_write().unwrap();
        let p = tx.allocate_page().unwrap();
        assert_eq!(p, 2);
        {
            let buf = tx.page_mut(p).unwrap();
            let mut sp = SlottedPageMut::init(buf, PageKind::TableLeaf);
            sp.insert_cell(0, b"initial").unwrap();
        }

        // Savepoint s1 -> modify -> Savepoint s2 -> modify -> rollback s2 -> check s1 state!
        tx.savepoint("s1");
        {
            let buf = tx.page_mut(p).unwrap();
            let mut sp = SlottedPageMut::from_existing(buf).unwrap();
            sp.insert_cell(1, b"after_s1").unwrap();
        }
        tx.savepoint("s2");
        {
            let buf = tx.page_mut(p).unwrap();
            let mut sp = SlottedPageMut::from_existing(buf).unwrap();
            sp.insert_cell(2, b"after_s2").unwrap();
        }

        tx.rollback_to("s2").unwrap();
        {
            let bytes = tx.read_page(p).unwrap();
            let sp = SlottedPageRef::new(&bytes).unwrap();
            assert_eq!(sp.cell_count(), 2);
            assert_eq!(sp.cell(1).unwrap(), b"after_s1");
        }

        tx.rollback_to("s1").unwrap();
        {
            let bytes = tx.read_page(p).unwrap();
            let sp = SlottedPageRef::new(&bytes).unwrap();
            assert_eq!(sp.cell_count(), 1);
            assert_eq!(sp.cell(0).unwrap(), b"initial");
        }

        tx.release("s1").unwrap();
        tx.commit().unwrap();

        let view = pager.begin_read().unwrap();
        let bytes = view.read_page(p).unwrap();
        let sp = SlottedPageRef::new(&bytes).unwrap();
        assert_eq!(sp.cell_count(), 1);
        assert_eq!(sp.cell(0).unwrap(), b"initial");
    }

    #[test]
    fn pager_freelist_recycles_pages_and_survives_crash() {
        let vfs = Arc::new(FaultInjectVfs::new());
        let path = Path::new("recycle.ferrous");
        let pager = Pager::open(Arc::clone(&vfs), path, OpenOptions::default()).unwrap();

        let mut tx = pager.begin_write().unwrap();
        let p2 = tx.allocate_page().unwrap();
        let p3 = tx.allocate_page().unwrap();
        let p4 = tx.allocate_page().unwrap();
        assert_eq!((p2, p3, p4), (2, 3, 4));
        tx.free_page(p3).unwrap();
        tx.free_page(p4).unwrap();
        tx.commit().unwrap();

        // Next allocations must recycle p4 and p3 without growing total_pages beyond 5!
        let mut tx = pager.begin_write().unwrap();
        let r1 = tx.allocate_page().unwrap();
        let r2 = tx.allocate_page().unwrap();
        assert_eq!(tx.header().total_pages, 5);
        assert!(r1 == 4 || r1 == 3);
        assert!(r2 == 4 || r2 == 3);
        assert_ne!(r1, r2);
        tx.commit().unwrap();

        // Uncommitted transaction dropped on simulated crash leaves committed state intact.
        {
            let mut tx = pager.begin_write().unwrap();
            let _ = tx.allocate_page().unwrap();
            // Do NOT commit -> simulate abrupt crash!
            vfs.power_loss();
            drop(tx);
        }
        drop(pager);

        let reopened = Pager::open(Arc::clone(&vfs), path, OpenOptions::default()).unwrap();
        let view = reopened.begin_read().unwrap();
        assert_eq!(view.header().total_pages, 5);
    }

    /// On Windows a lock also stops reads and writes, and every write to a database
    /// in a file failed with os error 33. `MemoryVfs::with_mandatory_locks` has the
    /// same rules, so this fails here as it did there.
    #[test]
    fn a_database_is_written_where_locks_are_mandatory() {
        let vfs = Arc::new(MemoryVfs::with_mandatory_locks());
        let path = "windows.ferrous";
        let pager = Pager::open(Arc::clone(&vfs), path, OpenOptions::default()).unwrap();
        for cell in [&b"first"[..], b"second"] {
            let mut tx = pager.begin_write().unwrap();
            let page = tx.allocate_page().unwrap();
            let mut sp = SlottedPageMut::init(tx.page_mut(page).unwrap(), PageKind::TableLeaf);
            sp.insert_cell(0, cell).unwrap();
            tx.commit().unwrap();
        }
        let read = |pager: &Arc<Pager<MemoryVfs>>, page| {
            let bytes = pager.begin_read().unwrap().read_page(page).unwrap();
            SlottedPageRef::new(&bytes)
                .unwrap()
                .cell(0)
                .unwrap()
                .to_vec()
        };
        assert_eq!(read(&pager, 3), b"second");

        // The frames go back into the file, and the WAL is emptied.
        let stats = pager.checkpoint(CheckpointMode::Truncate).unwrap();
        assert!(stats.truncated, "{stats:?}");
        assert_eq!(read(&pager, 2), b"first");
        drop(pager);

        // What was committed is there when the file is opened again.
        let reopened = Pager::open(Arc::clone(&vfs), path, OpenOptions::default()).unwrap();
        assert_eq!(read(&reopened, 2), b"first");
        assert_eq!(read(&reopened, 3), b"second");
        let mut tx = reopened.begin_write().unwrap();
        tx.allocate_page().unwrap();
        tx.commit().unwrap();
    }

    #[test]
    fn buffer_pool_respects_cache_budget_with_clock_eviction() {
        let vfs = Arc::new(MemoryVfs::new());
        let opts = OpenOptions {
            cache_bytes: 32 * DEFAULT_PAGE_SIZE, // 32 slots max
            ..Default::default()
        };
        let pager = Pager::open(vfs, "budget.ferrous", opts).unwrap();

        let mut tx = pager.begin_write().unwrap();
        for _ in 0..80 {
            let p = tx.allocate_page().unwrap();
            let buf = tx.page_mut(p).unwrap();
            SlottedPageMut::init(buf, PageKind::TableLeaf);
        }
        tx.commit().unwrap();

        let view = pager.begin_read().unwrap();
        for p in 2..82 {
            let _ = view.read_page(p).unwrap();
        }
        assert!(pager.cached_pages() <= 32);
    }

    #[test]
    fn external_wal_commit_is_observed_by_other_pager_readers() {
        let vfs = Arc::new(MemoryVfs::new());
        let p1 = Pager::open(Arc::clone(&vfs), "shared.ferrous", OpenOptions::default()).unwrap();
        let p2 = Pager::open(Arc::clone(&vfs), "shared.ferrous", OpenOptions::default()).unwrap();

        let old = p2.begin_read().unwrap();
        assert_eq!(old.header().total_pages, 2);

        // Writer on p1 allocates a new page and commits to WAL.
        {
            let mut tx = p1.begin_write().unwrap();
            let pid = tx.allocate_page().unwrap();
            let buf = tx.page_mut(pid).unwrap();
            SlottedPageMut::init(buf, PageKind::TableLeaf);
            tx.commit().unwrap();
        }

        // Independent pager handle p2 refreshes WAL automatically on begin_read().
        let view2 = p2.begin_read().unwrap();
        assert_eq!(view2.header().total_pages, 3);
        assert_eq!(old.header().total_pages, 2);

        let mut tx = p1.begin_write().unwrap();
        let buf = tx.page_mut(2).unwrap();
        buf[100] = 42;
        tx.commit().unwrap();

        assert_eq!(p2.begin_read().unwrap().read_page(2).unwrap()[100], 42);
        assert_eq!(view2.read_page(2).unwrap()[100], 0);
    }
}
