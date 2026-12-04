//! Paged B+Tree and WAL storage engine for FerrousDB (format v2).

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
pub use btree::{IndexBTree, IndexCursor, IndexScan, TableBTree, TableCursor, TableScan};
pub use catalog::{
    verify_physical_integrity, verify_physical_integrity_of, CatalogEntry, CatalogKind,
    PhysicalIntegrityReport, SystemCatalog,
};
pub use cow::CowOverlayVfs;
pub use crypto::{
    chacha20_poly1305_decrypt, chacha20_poly1305_encrypt, xchacha20_poly1305_decrypt,
    xchacha20_poly1305_encrypt, EncryptedVfs,
};
pub use error::{Result, StorageError};
pub use page::{DbHeader, PageId, PageKind, DEFAULT_PAGE_SIZE, FORMAT_VERSION, MAGIC, NO_PAGE};
pub use pager::{OpenOptions, PageReader, Pager, ReadView, WriteTx};
pub use record::{
    decode_index_entry_rowid, decode_record, encode_index_entry, encode_index_prefix_high,
    encode_index_prefix_low, encode_index_prefix_raw, encode_record, encode_record_into,
    skip_record_value, RowId, StackKeyBuf, StorageValue,
};
pub use vfs::{
    DynVfs, DynVfsBackend, DynVfsFile, FaultInjectVfs, MemoryVfs, OpenFlags, OsVfs, Vfs, VfsFile,
};
pub use wal::{CheckpointMode, CheckpointStats, ReadSnapshot, SyncMode, Wal, WalFrameRecord};
