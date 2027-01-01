//! Format v2 paged B+Tree and Write-Ahead Log (WAL) storage engine for FerrousDB.
//!
//! This crate implements the low-level storage primitives backing `ferrous_db`:
//!
//! - **[`page`] & [`checksum`]:** Fixed 4 KiB slotted pages, overflow chains,
//!   freelist trunks, and page-ID-bound CRC-32C checksums (with optional x86
//!   SSE4.2 acceleration).
//! - **[`pager`] & [`wal`]:** Clock-Sweep buffer pool, binary `<db>.wal` with
//!   chained 64-bit CRC-32C frames, multi-reader Snapshot Isolation, crash
//!   recovery ignoring torn tails, optimistic MVCC conflict tracking,
//!   $O(\text{dirty pages})$ savepoints, checkpointing ([`CheckpointMode`]), and
//!   physical WAL frame export/apply ([`WalFrameRecord`]).
//! - **[`btree`], [`record`] & [`catalog`]:** Iterative on-disk [`TableBTree`]
//!   and [`IndexBTree`] with bidirectional cursors, zero-copy lent-row scans
//!   ([`TableScan`], [`IndexScan`]), leaf coalescing on sparse deletes, Page 1
//!   [`SystemCatalog`], and [`verify_physical_integrity`].
//! - **[`vfs`], [`crypto`], [`cow`] & [`async_io`]:** Pluggable [`Vfs`]
//!   abstraction (`OsVfs`, `MemoryVfs`, `FaultInjectVfs` for Deterministic
//!   Simulation Testing, object-safe [`DynVfsBackend`]), transparent RFC 8439
//!   XChaCha20-Poly1305 encryption ([`EncryptedVfs`]), Copy-on-Write branch
//!   overlays ([`CowOverlayVfs`]), and runtime-agnostic [`AsyncVfs`].

pub mod async_io;
pub mod btree;
pub mod catalog;
pub mod checksum;
pub mod cow;
pub mod crypto;
pub mod error;
pub mod page;
pub mod pager;
pub mod record;
pub mod vfs;
pub mod wal;

pub use async_io::{
    block_on, io_worker_count, spawn_blocking_future, AsyncVfs, AsyncVfsFile, BoxFuture,
    ThreadedAsyncVfs,
};
pub use btree::{
    IndexBTree, IndexCursor, IndexScan, Near, Room, Spot, TableBTree, TableCursor, TableLoad,
    TableScan, Tail, Trail,
};
pub use catalog::{
    verify_physical_integrity, verify_physical_integrity_of, CatalogEntry, CatalogKind,
    PhysicalIntegrityReport, SystemCatalog,
};
pub use cow::CowOverlayVfs;
pub use crypto::{
    chacha20_poly1305_decrypt, chacha20_poly1305_encrypt, decrypt_file, encrypt_file,
    is_authentication_failure, is_encrypted, xchacha20_poly1305_decrypt,
    xchacha20_poly1305_encrypt, AuthenticationFailed, EncryptedVfs,
};
pub use error::{Result, StorageError};
pub use page::{DbHeader, PageId, PageKind, DEFAULT_PAGE_SIZE, FORMAT_VERSION, MAGIC, NO_PAGE};
pub use pager::{OpenOptions, PageBuildHasher, PageReader, Pager, ReadView, WriteTx};
pub use record::{
    decode_index_entry_rowid, decode_record, encode_index_entry, encode_index_prefix_high,
    encode_index_prefix_low, encode_index_prefix_raw, encode_record, encode_record_into,
    skip_record_value, RowId, StackKeyBuf, StorageValue,
};
pub use vfs::{
    DynVfs, DynVfsBackend, DynVfsFile, FaultInjectVfs, MemoryVfs, OpenFlags, OsVfs, Vfs, VfsFile,
};
pub use wal::{CheckpointMode, CheckpointStats, ReadSnapshot, SyncMode, Wal, WalFrameRecord};
