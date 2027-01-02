//! Bridge between `ferrous_db` SQL types/catalog and the `ferrous_storage`
//! paged B+Tree + WAL engine.
//!
//! Every persisted table, user index, derived PK/UNIQUE key index, view, and
//! trigger is stored in `ferrous_storage::SystemCatalog` (Page 1), and every
//! row / index entry lives in its own on-disk `TableBTree` / `IndexBTree`.

use std::{
    collections::{HashMap, HashSet},
    ops::Bound,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use ferrous_storage::{
    decode_index_entry_rowid, decode_record, encode_index_entry, encode_index_prefix_high,
    encode_index_prefix_low, encode_record,
    record::{get_uvarint, put_record_value, put_uvarint, zigzag_decode, zigzag_encode, ValueRef},
    verify_physical_integrity, verify_physical_integrity_of, CatalogEntry, CatalogKind,
    CheckpointMode, CheckpointStats, DbHeader, DynVfs, DynVfsBackend, EncryptedVfs, FaultInjectVfs,
    IndexBTree, IndexScan, MemoryVfs, OpenFlags, OpenOptions, OsVfs, PageId, PageReader, Pager,
    PhysicalIntegrityReport, ReadView, RowId, StackKeyBuf, StorageError, StorageValue,
    SystemCatalog, TableBTree, TableLoad, TableScan, Vfs, VfsFile, WriteTx, NO_PAGE,
};

use crate::core::{
    condition::Quick,
    db::FerrousDB,
    defaults::Defaults,
    engine::places::Places,
    error_handling::FerrousDBError,
    generated::Generated,
    index::{Field, Index, IndexKey, IndexType, IndexedValue, Place, Reader as IndexReader},
    row::{DataType, Real, Row},
    stats::{decode_stats_entry, encode_stats_entry, TableStats},
    stop,
    table::{
        canonical_type, Action, ColumnSchema, Constraint, Reference, Table, TableConstraint,
        TableRule,
    },
    trigger::{Trigger, TriggerEvent},
    view::View,
};

// ===========================================================================
// Backend Type Erasure (OsVfs | MemoryVfs | FaultInjectVfs)
// ===========================================================================

#[derive(Clone)]
pub(crate) enum PagedBackend {
    Os(Arc<Pager<OsVfs>>),
    OsEncrypted(Arc<Pager<EncryptedVfs<OsVfs>>>),
    Memory {
        vfs: Arc<MemoryVfs>,
        pager: Arc<Pager<MemoryVfs>>,
    },
    Fault {
        vfs: Arc<FaultInjectVfs>,
        pager: Arc<Pager<FaultInjectVfs>>,
    },
    FaultEncrypted {
        vfs: Arc<FaultInjectVfs>,
        pager: Arc<Pager<EncryptedVfs<FaultInjectVfs>>>,
    },
    Custom(Arc<Pager<DynVfs>>),
}

impl PagedBackend {
    pub(crate) fn open_os(path: &Path, options: OpenOptions) -> Result<Self, FerrousDBError> {
        if let Some(key) = options.encryption_key {
            let enc = Arc::new(EncryptedVfs::new(Arc::new(OsVfs), key));
            let pager = Pager::open(enc, path, options)
                .map_err(|e| FerrousDBError::from_storage(e, path.display()))?;
            return Ok(Self::OsEncrypted(pager));
        }
        let pager = Pager::open(Arc::new(OsVfs), path, options)
            .map_err(|e| FerrousDBError::from_storage(e, path.display()))?;
        Ok(Self::Os(pager))
    }

    pub(crate) fn open_memory(options: OpenOptions) -> Result<Self, FerrousDBError> {
        let vfs = Arc::new(MemoryVfs::new());
        let pager = Pager::open(Arc::clone(&vfs), ":memory:", options)
            .map_err(|e| FerrousDBError::from_storage(e, ":memory:"))?;
        Ok(Self::Memory { vfs, pager })
    }

    pub(crate) fn open_memory_bytes(
        bytes: Vec<u8>,
        options: OpenOptions,
    ) -> Result<Self, FerrousDBError> {
        let vfs = Arc::new(MemoryVfs::new());
        vfs.seed_bytes(":memory:", bytes);
        let pager = Pager::open(Arc::clone(&vfs), ":memory:", options)
            .map_err(|e| FerrousDBError::from_storage(e, "<bytes>"))?;
        Ok(Self::Memory { vfs, pager })
    }

    pub(crate) fn open_fault(
        vfs: Arc<FaultInjectVfs>,
        path: &Path,
        options: OpenOptions,
    ) -> Result<Self, FerrousDBError> {
        if let Some(key) = options.encryption_key {
            let enc = Arc::new(EncryptedVfs::new(Arc::clone(&vfs), key));
            let pager = Pager::open(enc, path, options)
                .map_err(|e| FerrousDBError::from_storage(e, path.display()))?;
            return Ok(Self::FaultEncrypted { vfs, pager });
        }
        let pager = Pager::open(Arc::clone(&vfs), path, options)
            .map_err(|e| FerrousDBError::from_storage(e, path.display()))?;
        Ok(Self::Fault { vfs, pager })
    }

    pub(crate) fn open_custom(
        backend: Arc<dyn DynVfsBackend>,
        path: &Path,
        options: OpenOptions,
    ) -> Result<Self, FerrousDBError> {
        let vfs = Arc::new(DynVfs::new(backend));
        let pager = Pager::open(vfs, path, options)
            .map_err(|e| FerrousDBError::from_storage(e, path.display()))?;
        Ok(Self::Custom(pager))
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Self::Os(p) => Some(p.db_path()),
            Self::OsEncrypted(p) => Some(p.db_path()),
            Self::Fault { pager, .. } => Some(pager.db_path()),
            Self::FaultEncrypted { pager, .. } => Some(pager.db_path()),
            Self::Custom(p) => Some(p.db_path()),
            Self::Memory { .. } => None,
        }
    }

    pub(crate) fn is_read_only(&self) -> bool {
        match self {
            Self::Os(p) => p.is_read_only(),
            Self::OsEncrypted(p) => p.is_read_only(),
            Self::Memory { pager, .. } => pager.is_read_only(),
            Self::Fault { pager, .. } => pager.is_read_only(),
            Self::FaultEncrypted { pager, .. } => pager.is_read_only(),
            Self::Custom(p) => p.is_read_only(),
        }
    }

    pub(crate) fn display_name(&self) -> PathBuf {
        match self {
            Self::Os(p) => p.db_path().to_path_buf(),
            Self::OsEncrypted(p) => p.db_path().to_path_buf(),
            Self::Fault { pager, .. } => pager.db_path().to_path_buf(),
            Self::FaultEncrypted { pager, .. } => pager.db_path().to_path_buf(),
            Self::Custom(p) => p.db_path().to_path_buf(),
            Self::Memory { .. } => PathBuf::from(":memory:"),
        }
    }

    pub(crate) fn begin_read(&self) -> Result<PagedReadView, FerrousDBError> {
        // It is a copy, which is of use only to say what went wrong.
        let name = || self.display_name();
        match self {
            Self::Os(p) => p
                .begin_read()
                .map(PagedReadView::Os)
                .map_err(|e| FerrousDBError::from_storage(e, name().display())),
            Self::OsEncrypted(p) => p
                .begin_read()
                .map(PagedReadView::OsEncrypted)
                .map_err(|e| FerrousDBError::from_storage(e, name().display())),
            Self::Memory { pager, .. } => pager
                .begin_read()
                .map(PagedReadView::Memory)
                .map_err(|e| FerrousDBError::from_storage(e, name().display())),
            Self::Fault { pager, .. } => pager
                .begin_read()
                .map(PagedReadView::Fault)
                .map_err(|e| FerrousDBError::from_storage(e, name().display())),
            Self::FaultEncrypted { pager, .. } => pager
                .begin_read()
                .map(PagedReadView::FaultEncrypted)
                .map_err(|e| FerrousDBError::from_storage(e, name().display())),
            Self::Custom(p) => p
                .begin_read()
                .map(PagedReadView::Custom)
                .map_err(|e| FerrousDBError::from_storage(e, name().display())),
        }
    }

    pub(crate) fn begin_write(&self) -> Result<PagedWriteTx, FerrousDBError> {
        let name = self.display_name();
        let has_to_stop = || stop::check().is_err();
        match self {
            Self::Os(p) => p
                .begin_write_unless(&has_to_stop)
                .map(PagedWriteTx::Os)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::OsEncrypted(p) => p
                .begin_write_unless(&has_to_stop)
                .map(PagedWriteTx::OsEncrypted)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Memory { pager, .. } => pager
                .begin_write_unless(&has_to_stop)
                .map(PagedWriteTx::Memory)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Fault { pager, .. } => pager
                .begin_write_unless(&has_to_stop)
                .map(PagedWriteTx::Fault)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::FaultEncrypted { pager, .. } => pager
                .begin_write_unless(&has_to_stop)
                .map(PagedWriteTx::FaultEncrypted)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Custom(p) => p
                .begin_write_unless(&has_to_stop)
                .map(PagedWriteTx::Custom)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
        }
    }

    pub(crate) fn begin_concurrent_write(&self) -> Result<PagedWriteTx, FerrousDBError> {
        let name = self.display_name();
        match self {
            Self::Os(p) => p
                .begin_concurrent_write()
                .map(PagedWriteTx::Os)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::OsEncrypted(p) => p
                .begin_concurrent_write()
                .map(PagedWriteTx::OsEncrypted)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Memory { pager, .. } => pager
                .begin_concurrent_write()
                .map(PagedWriteTx::Memory)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Fault { pager, .. } => pager
                .begin_concurrent_write()
                .map(PagedWriteTx::Fault)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::FaultEncrypted { pager, .. } => pager
                .begin_concurrent_write()
                .map(PagedWriteTx::FaultEncrypted)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Custom(p) => p
                .begin_concurrent_write()
                .map(PagedWriteTx::Custom)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
        }
    }

    pub(crate) fn replace_from_bytes(&self, compacted: &[u8]) -> Result<(), FerrousDBError> {
        let name = self.display_name();
        match self {
            Self::Os(p) => p
                .replace_from_bytes(compacted)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::OsEncrypted(p) => p
                .replace_from_bytes(compacted)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Memory { pager, .. } => pager
                .replace_from_bytes(compacted)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Fault { pager, .. } => pager
                .replace_from_bytes(compacted)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::FaultEncrypted { pager, .. } => pager
                .replace_from_bytes(compacted)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Custom(p) => p
                .replace_from_bytes(compacted)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
        }
    }

    pub(crate) fn checkpoint(
        &self,
        mode: CheckpointMode,
    ) -> Result<CheckpointStats, FerrousDBError> {
        let name = self.display_name();
        match self {
            Self::Os(p) => p
                .checkpoint(mode)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::OsEncrypted(p) => p
                .checkpoint(mode)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Memory { pager, .. } => pager
                .checkpoint(mode)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Fault { pager, .. } => pager
                .checkpoint(mode)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::FaultEncrypted { pager, .. } => pager
                .checkpoint(mode)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Custom(p) => p
                .checkpoint(mode)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
        }
    }

    pub(crate) fn copy_to(&self, dest: &Path) -> Result<(), FerrousDBError> {
        let name = self.display_name();
        let has_to_stop = || stop::check().is_err();
        match self {
            Self::Os(p) => p
                .copy_to_unless(dest, &has_to_stop)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::OsEncrypted(p) => p
                .copy_to_unless(dest, &has_to_stop)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Memory { pager, .. } => {
                let view = pager
                    .begin_read()
                    .map_err(|e| FerrousDBError::from_storage(e, name.display()))?;
                let bytes = dump_view_bytes(&view)?;
                std::fs::write(dest, &bytes)?;
                Ok(())
            }
            Self::Custom(p) => {
                let view = p
                    .begin_read()
                    .map_err(|e| FerrousDBError::from_storage(e, name.display()))?;
                let bytes = dump_view_bytes(&view)?;
                std::fs::write(dest, &bytes)?;
                Ok(())
            }
            Self::Fault { pager, .. } => pager
                .copy_to_unless(dest, &has_to_stop)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::FaultEncrypted { pager, .. } => pager
                .copy_to_unless(dest, &has_to_stop)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
        }
    }

    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>, FerrousDBError> {
        let view = self.begin_read()?;
        dump_view_bytes(&view)
    }

    // -----------------------------------------------------------------------
    // Files beside the database
    // -----------------------------------------------------------------------
    //
    // A database keeps files of its own beside it: restore points, branches
    // and the audit log. They are read and written as the database is, through
    // its VFS, so that those of an encrypted database are encrypted with its
    // key and can be read back with it. (`copy_to` already writes them so.)

    /// Whether the database is encrypted at rest.
    pub(crate) fn is_encrypted(&self) -> bool {
        matches!(self, Self::OsEncrypted(_) | Self::FaultEncrypted { .. })
    }

    /// The whole of a file beside the database, as the database reads its
    /// own file: decrypted when it is encrypted.
    pub(crate) fn read_beside(&self, path: &Path) -> Result<Vec<u8>, FerrousDBError> {
        let read = match self {
            Self::OsEncrypted(p) => read_through(&**p.vfs(), path),
            Self::Fault { pager, .. } => read_through(&**pager.vfs(), path),
            Self::FaultEncrypted { pager, .. } => read_through(&**pager.vfs(), path),
            Self::Os(_) | Self::Memory { .. } | Self::Custom(_) => std::fs::read(path),
        };
        read.map_err(|err| beside_error(err, path))
    }

    /// Writes `bytes` as the whole of a file beside the database, encrypted
    /// when the database is.
    pub(crate) fn write_beside(&self, path: &Path, bytes: &[u8]) -> Result<(), FerrousDBError> {
        let written = match self {
            Self::OsEncrypted(p) => write_through(&**p.vfs(), path, bytes),
            Self::Fault { pager, .. } => write_through(&**pager.vfs(), path, bytes),
            Self::FaultEncrypted { pager, .. } => write_through(&**pager.vfs(), path, bytes),
            Self::Os(_) | Self::Memory { .. } | Self::Custom(_) => std::fs::write(path, bytes),
        };
        written.map_err(|err| beside_error(err, path))
    }

    /// Adds `bytes` at the end of a file beside the database, which is made
    /// if there is none, encrypted when the database is.
    pub(crate) fn append_beside(&self, path: &Path, bytes: &[u8]) -> Result<(), FerrousDBError> {
        let appended = match self {
            Self::OsEncrypted(p) => append_through(&**p.vfs(), path, bytes),
            Self::Fault { pager, .. } => append_through(&**pager.vfs(), path, bytes),
            Self::FaultEncrypted { pager, .. } => append_through(&**pager.vfs(), path, bytes),
            Self::Os(_) | Self::Memory { .. } | Self::Custom(_) => {
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .and_then(|mut file| file.write_all(bytes))
            }
        };
        appended.map_err(|err| beside_error(err, path))
    }

    /// Opens another database file beside this one, such as a branch, through
    /// the same VFS: with the same key when this one is encrypted.
    pub(crate) fn open_beside(
        &self,
        path: &Path,
        options: OpenOptions,
    ) -> Result<Self, FerrousDBError> {
        let failed = |e| FerrousDBError::from_storage(e, path.display());
        match self {
            Self::OsEncrypted(p) => Pager::open(Arc::clone(p.vfs()), path, options)
                .map(Self::OsEncrypted)
                .map_err(failed),
            Self::Fault { vfs, .. } => Pager::open(Arc::clone(vfs), path, options)
                .map(|pager| Self::Fault {
                    vfs: Arc::clone(vfs),
                    pager,
                })
                .map_err(failed),
            Self::FaultEncrypted { vfs, pager } => {
                Pager::open(Arc::clone(pager.vfs()), path, options)
                    .map(|pager| Self::FaultEncrypted {
                        vfs: Arc::clone(vfs),
                        pager,
                    })
                    .map_err(failed)
            }
            Self::Os(_) | Self::Memory { .. } | Self::Custom(_) => Self::open_os(path, options),
        }
    }

    pub(crate) fn cached_pages(&self) -> usize {
        match self {
            Self::Os(p) => p.cached_pages(),
            Self::OsEncrypted(p) => p.cached_pages(),
            Self::Memory { pager, .. } => pager.cached_pages(),
            Self::Fault { pager, .. } => pager.cached_pages(),
            Self::FaultEncrypted { pager, .. } => pager.cached_pages(),
            Self::Custom(p) => p.cached_pages(),
        }
    }

    pub(crate) fn export_wal_frames_since(
        &self,
        after_frame: u32,
    ) -> Result<Vec<ferrous_storage::WalFrameRecord>, FerrousDBError> {
        let name = self.display_name();
        match self {
            Self::Os(p) => p
                .export_wal_frames_since(after_frame)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::OsEncrypted(p) => p
                .export_wal_frames_since(after_frame)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Memory { pager, .. } => pager
                .export_wal_frames_since(after_frame)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Fault { pager, .. } => pager
                .export_wal_frames_since(after_frame)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::FaultEncrypted { pager, .. } => pager
                .export_wal_frames_since(after_frame)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Custom(p) => p
                .export_wal_frames_since(after_frame)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
        }
    }

    pub(crate) fn apply_wal_frames(
        &self,
        frames: &[ferrous_storage::WalFrameRecord],
    ) -> Result<u32, FerrousDBError> {
        let name = self.display_name();
        match self {
            Self::Os(p) => p
                .apply_wal_frames(frames)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::OsEncrypted(p) => p
                .apply_wal_frames(frames)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Memory { pager, .. } => pager
                .apply_wal_frames(frames)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Fault { pager, .. } => pager
                .apply_wal_frames(frames)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::FaultEncrypted { pager, .. } => pager
                .apply_wal_frames(frames)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
            Self::Custom(p) => p
                .apply_wal_frames(frames)
                .map_err(|e| FerrousDBError::from_storage(e, name.display())),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn memory_vfs(&self) -> Option<&Arc<MemoryVfs>> {
        match self {
            Self::Memory { vfs, .. } => Some(vfs),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn fault_vfs(&self) -> Option<&Arc<FaultInjectVfs>> {
        match self {
            Self::Fault { vfs, .. } | Self::FaultEncrypted { vfs, .. } => Some(vfs),
            _ => None,
        }
    }
}

/// The whole of the file at `path`, as `vfs` presents it.
fn read_through<V: Vfs>(vfs: &V, path: &Path) -> std::io::Result<Vec<u8>> {
    let file = vfs.open(path, OpenFlags::READ_ONLY)?;
    let len = usize::try_from(file.file_size()?).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "the file is too large")
    })?;
    let mut bytes = vec![0u8; len];
    file.read_exact_at(0, &mut bytes)?;
    Ok(bytes)
}

/// Writes `bytes` as the whole of the file at `path` through `vfs`.
fn write_through<V: Vfs>(vfs: &V, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let file = vfs.open(path, OpenFlags::READ_WRITE_CREATE)?;
    file.set_len(0)?;
    file.write_all_at(0, bytes)?;
    file.sync_all()
}

/// Adds `bytes` at the end of the file at `path` through `vfs`.
fn append_through<V: Vfs>(vfs: &V, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let file = vfs.open(path, OpenFlags::READ_WRITE_CREATE)?;
    let end = file.file_size()?;
    file.write_all_at(end, bytes)
}

/// An error reading or writing a file beside the database, which names it.
fn beside_error(err: std::io::Error, path: &Path) -> FerrousDBError {
    match err.kind() {
        std::io::ErrorKind::InvalidData => FerrousDBError::CorruptDatabase {
            path: path.display().to_string(),
            reason: err.to_string(),
        },
        _ => FerrousDBError::IoError(err),
    }
}

fn dump_view_bytes<R: PageReader>(view: &R) -> Result<Vec<u8>, FerrousDBError> {
    let total = view.header().total_pages as usize;
    let ps = view.page_size();
    let mut out = Vec::with_capacity(total * ps);
    for pid in 0..total as u32 {
        let page = view.read_page(pid)?;
        out.extend_from_slice(&page);
    }
    Ok(out)
}

pub(crate) enum PagedReadView {
    Os(ReadView<OsVfs>),
    OsEncrypted(ReadView<EncryptedVfs<OsVfs>>),
    Memory(ReadView<MemoryVfs>),
    Fault(ReadView<FaultInjectVfs>),
    FaultEncrypted(ReadView<EncryptedVfs<FaultInjectVfs>>),
    Custom(ReadView<DynVfs>),
}

impl PagedReadView {
    /// What its pages are as of: see [`ReadView::version`].
    pub(crate) fn version(&self) -> (u64, u32) {
        match self {
            Self::Os(v) => v.version(),
            Self::OsEncrypted(v) => v.version(),
            Self::Memory(v) => v.version(),
            Self::Fault(v) => v.version(),
            Self::FaultEncrypted(v) => v.version(),
            Self::Custom(v) => v.version(),
        }
    }
}

impl PageReader for PagedReadView {
    fn page_size(&self) -> usize {
        match self {
            Self::Os(v) => v.page_size(),
            Self::OsEncrypted(v) => v.page_size(),
            Self::Memory(v) => v.page_size(),
            Self::Fault(v) => v.page_size(),
            Self::FaultEncrypted(v) => v.page_size(),
            Self::Custom(v) => v.page_size(),
        }
    }

    fn header(&self) -> &DbHeader {
        match self {
            Self::Os(v) => v.header(),
            Self::OsEncrypted(v) => v.header(),
            Self::Memory(v) => v.header(),
            Self::Fault(v) => v.header(),
            Self::FaultEncrypted(v) => v.header(),
            Self::Custom(v) => v.header(),
        }
    }

    fn read_page(&self, page_id: PageId) -> ferrous_storage::Result<Arc<[u8]>> {
        stop::tick()?;
        match self {
            Self::Os(v) => v.read_page(page_id),
            Self::OsEncrypted(v) => v.read_page(page_id),
            Self::Memory(v) => v.read_page(page_id),
            Self::Fault(v) => v.read_page(page_id),
            Self::FaultEncrypted(v) => v.read_page(page_id),
            Self::Custom(v) => v.read_page(page_id),
        }
    }
}

pub(crate) enum PagedWriteTx {
    Os(WriteTx<OsVfs>),
    OsEncrypted(WriteTx<EncryptedVfs<OsVfs>>),
    Memory(WriteTx<MemoryVfs>),
    Fault(WriteTx<FaultInjectVfs>),
    FaultEncrypted(WriteTx<EncryptedVfs<FaultInjectVfs>>),
    Custom(WriteTx<DynVfs>),
}

impl PageReader for PagedWriteTx {
    fn page_size(&self) -> usize {
        match self {
            Self::Os(tx) => tx.page_size(),
            Self::OsEncrypted(tx) => tx.page_size(),
            Self::Memory(tx) => tx.page_size(),
            Self::Fault(tx) => tx.page_size(),
            Self::FaultEncrypted(tx) => tx.page_size(),
            Self::Custom(tx) => tx.page_size(),
        }
    }

    fn header(&self) -> &DbHeader {
        match self {
            Self::Os(tx) => tx.header(),
            Self::OsEncrypted(tx) => tx.header(),
            Self::Memory(tx) => tx.header(),
            Self::Fault(tx) => tx.header(),
            Self::FaultEncrypted(tx) => tx.header(),
            Self::Custom(tx) => tx.header(),
        }
    }

    fn read_page(&self, page_id: PageId) -> ferrous_storage::Result<Arc<[u8]>> {
        stop::tick()?;
        match self {
            Self::Os(tx) => tx.read_page(page_id),
            Self::OsEncrypted(tx) => tx.read_page(page_id),
            Self::Memory(tx) => tx.read_page(page_id),
            Self::Fault(tx) => tx.read_page(page_id),
            Self::FaultEncrypted(tx) => tx.read_page(page_id),
            Self::Custom(tx) => tx.read_page(page_id),
        }
    }
}

macro_rules! dispatch_tx {
    ($tx:expr, $var:ident => $body:expr) => {
        match $tx {
            PagedWriteTx::Os($var) => $body,
            PagedWriteTx::OsEncrypted($var) => $body,
            PagedWriteTx::Memory($var) => $body,
            PagedWriteTx::Fault($var) => $body,
            PagedWriteTx::FaultEncrypted($var) => $body,
            PagedWriteTx::Custom($var) => $body,
        }
    };
}

pub(crate) use dispatch_tx;

impl PagedWriteTx {
    pub(crate) fn savepoint(&mut self, name: impl Into<String>) {
        let name = name.into();
        dispatch_tx!(self, tx => tx.savepoint(name));
    }

    /// A savepoint of a name that is written in the engine, which is not
    /// copied.
    pub(crate) fn savepoint_static(&mut self, name: &'static str) {
        dispatch_tx!(self, tx => tx.savepoint_static(name));
    }

    pub(crate) fn rollback_to(&mut self, name: &str) -> Result<(), FerrousDBError> {
        dispatch_tx!(self, tx => tx.rollback_to(name)).map_err(Into::into)
    }

    pub(crate) fn release(&mut self, name: &str) -> Result<(), FerrousDBError> {
        dispatch_tx!(self, tx => tx.release(name)).map_err(Into::into)
    }

    pub(crate) fn has_changes(&self) -> bool {
        dispatch_tx!(self, tx => tx.has_changes())
    }

    pub(crate) fn prepare_concurrent_commit(&mut self) -> Result<(), FerrousDBError> {
        dispatch_tx!(self, tx => tx.prepare_concurrent_commit())
            .map_err(|e| FerrousDBError::from_storage(e, "<db>"))
    }

    pub(crate) fn commit(self) -> Result<(), FerrousDBError> {
        dispatch_tx!(self, tx => tx.commit()).map_err(Into::into)
    }

    pub(crate) fn change_counter_after_commit(&self) -> Result<u32, FerrousDBError> {
        dispatch_tx!(self, tx => Ok(tx.change_counter_after_commit()?))
    }

    pub(crate) fn rollback(self) {
        dispatch_tx!(self, tx => tx.rollback());
    }

    pub(crate) fn next_object_id(&mut self) -> u64 {
        dispatch_tx!(self, tx => SystemCatalog::next_object_id(tx))
    }

    pub(crate) fn catalog_put(&mut self, entry: &CatalogEntry) -> Result<(), FerrousDBError> {
        dispatch_tx!(self, tx => SystemCatalog::put(tx, entry)).map_err(Into::into)
    }

    pub(crate) fn catalog_delete(&mut self, object_id: u64) -> Result<bool, FerrousDBError> {
        dispatch_tx!(self, tx => SystemCatalog::delete(tx, object_id)).map_err(Into::into)
    }

    pub(crate) fn create_table_tree(&mut self) -> Result<PageId, FerrousDBError> {
        dispatch_tx!(self, tx => TableBTree::create(tx)).map_err(Into::into)
    }

    /// Gives `rows` to the tree that starts at `root`, which has none, and says
    /// where it starts then.
    pub(crate) fn load_table_tree(
        &mut self,
        root: PageId,
        rows: TableLoad,
    ) -> Result<PageId, FerrousDBError> {
        dispatch_tx!(self, tx => rows.finish(tx, root)).map_err(Into::into)
    }

    pub(crate) fn drop_table_tree(&mut self, root: PageId) -> Result<(), FerrousDBError> {
        dispatch_tx!(self, tx => TableBTree::drop_tree(tx, root)).map_err(Into::into)
    }

    pub(crate) fn table_put(
        &mut self,
        root: &mut PageId,
        row_id: RowId,
        payload: &[u8],
    ) -> Result<bool, FerrousDBError> {
        stop::tick()?;
        dispatch_tx!(self, tx => TableBTree::put(tx, root, row_id, payload)).map_err(Into::into)
    }

    pub(crate) fn table_delete(
        &mut self,
        root: &mut PageId,
        row_id: RowId,
    ) -> Result<bool, FerrousDBError> {
        stop::tick()?;
        dispatch_tx!(self, tx => TableBTree::delete(tx, root, row_id)).map_err(Into::into)
    }

    /// Deletes rows whose ids are in order, and says how many there were.
    pub(crate) fn table_delete_in_order(
        &mut self,
        root: &mut PageId,
        row_ids: &[RowId],
    ) -> Result<usize, FerrousDBError> {
        let mut deleted = 0;
        for row_ids in stop::parts(row_ids) {
            stop::tick()?;
            deleted += dispatch_tx!(self, tx => TableBTree::delete_in_order(tx, root, row_ids))?;
        }
        Ok(deleted)
    }

    pub(crate) fn create_index_tree(&mut self) -> Result<PageId, FerrousDBError> {
        dispatch_tx!(self, tx => IndexBTree::create(tx)).map_err(Into::into)
    }

    pub(crate) fn drop_index_tree(&mut self, root: PageId) -> Result<(), FerrousDBError> {
        dispatch_tx!(self, tx => IndexBTree::drop_tree(tx, root)).map_err(Into::into)
    }

    pub(crate) fn index_insert(
        &mut self,
        root: &mut PageId,
        key: &[u8],
    ) -> Result<bool, FerrousDBError> {
        stop::tick()?;
        dispatch_tx!(self, tx => IndexBTree::insert(tx, root, key)).map_err(Into::into)
    }

    pub(crate) fn index_delete(
        &mut self,
        root: &mut PageId,
        key: &[u8],
    ) -> Result<bool, FerrousDBError> {
        stop::tick()?;
        dispatch_tx!(self, tx => IndexBTree::delete(tx, root, key)).map_err(Into::into)
    }

    /// Deletes keys that are in order, and says how many there were.
    pub(crate) fn index_delete_in_order(
        &mut self,
        root: &mut PageId,
        keys: &[&[u8]],
    ) -> Result<usize, FerrousDBError> {
        let mut deleted = 0;
        for keys in stop::parts(keys) {
            stop::tick()?;
            deleted += dispatch_tx!(self, tx => IndexBTree::delete_in_order(tx, root, keys))?;
        }
        Ok(deleted)
    }
}

// ===========================================================================
// Public Schema Snapshot Types (replacing direct access to db.tables/indexes)
// ===========================================================================

/// Immutable snapshot of a table's definition and row count (no rows loaded).
#[derive(Debug, Clone, PartialEq)]
pub struct TableSchema {
    pub name: String,
    pub columns: Vec<ColumnSchema>,
    pub constraints: Vec<TableConstraint>,
    pub row_count: u64,
    pub next_id: i64,
}

impl TableSchema {
    pub fn to_sql(&self) -> String {
        let mut table = Table::new(self.name.clone(), self.columns.clone());
        table.constraints.clone_from(&self.constraints);
        table.to_sql()
    }

    pub fn foreign_keys(&self) -> Vec<(String, Reference)> {
        let mut fks = Vec::new();
        for col in &self.columns {
            for c in &col.constraints {
                if let Constraint::ForeignKey(r) = c {
                    fks.push((col.name.clone(), r.clone()));
                }
            }
        }
        for tc in &self.constraints {
            if let TableRule::ForeignKey(col, r) = &tc.rule {
                fks.push((col.clone(), r.clone()));
            }
        }
        fks
    }

    pub fn is_key(&self, column: &str) -> bool {
        self.columns.iter().any(|c| {
            c.name == column
                && c.constraints
                    .iter()
                    .any(|rule| matches!(rule, Constraint::PrimaryKey | Constraint::Unique))
        }) || self.constraints.iter().any(|tc| match &tc.rule {
            TableRule::Unique(cols) | TableRule::PrimaryKey(cols) => {
                cols.len() == 1 && cols[0] == column
            }
            _ => false,
        })
    }
}

/// Immutable snapshot of an index definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSchema {
    pub name: String,
    pub table: String,
    pub keys: Vec<IndexKey>,
    pub condition: Option<String>,
    pub index_type: IndexType,
    /// Whether no two rows may have the same in it (`CREATE UNIQUE INDEX`).
    pub unique: bool,
    pub entry_count: u64,
}

impl IndexSchema {
    pub fn column_name(&self) -> Option<&str> {
        if self.condition.is_some() {
            return None;
        }
        match self.keys.as_slice() {
            [IndexKey {
                on: IndexedValue::Column(name),
                descending: false,
            }] => Some(name.as_str()),
            _ => None,
        }
    }

    /// The statement that creates it, with all that it is: `UNIQUE`,
    /// `USING HASH`, its keys and its `WHERE`.
    pub fn to_sql(&self) -> String {
        self.empty_index().to_sql(&self.name)
    }

    /// Its keys and its `WHERE` alone, as they are written after the name of
    /// the table: not whether it is unique, nor of which type.
    pub fn on_sql(&self) -> String {
        self.empty_index().on_sql()
    }

    /// The index, without any rows.
    pub(crate) fn empty_index(&self) -> Index {
        let index = Index::on(
            self.table.clone(),
            self.keys.clone(),
            self.condition.clone(),
            self.index_type,
        );
        match self.unique {
            true => index.unique(),
            false => index,
        }
    }
}

/// Immutable snapshot of all schema objects in the database.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SchemaSnapshot {
    pub tables: HashMap<String, TableSchema>,
    pub indexes: HashMap<String, IndexSchema>,
    pub views: HashMap<String, View>,
    pub triggers: HashMap<String, Trigger>,
}

// ===========================================================================
// Internal Catalog State (persisted on Page 1 via SystemCatalog)
// ===========================================================================

/// What the catalog has of a table. Who copies it to change its rows shares
/// what only a change of the schema changes, which is in the [`TableDef`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TableMeta {
    pub(crate) def: Arc<TableDef>,
    pub(crate) root_page: PageId,
    pub(crate) next_id: i64,
    pub(crate) row_count: u64,
    /// Whether what the catalog has of it changed.
    pub(crate) dirty: bool,
    /// Whether rows of it were changed where they are, which the catalog does
    /// not tell.
    pub(crate) rows_changed: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) struct TableDef {
    pub(crate) object_id: u64,
    pub(crate) name: String,
    pub(crate) schema: Vec<ColumnSchema>,
    pub(crate) constraints: Vec<TableConstraint>,
    /// See [`TableMeta::shell`].
    pub(crate) shell: Made<Arc<Table>>,
    /// The columns and the constraints as the catalog stores them.
    pub(crate) stored: Made<Vec<u8>>,
    /// See [`TableMeta::defaults`].
    pub(crate) defaults: Made<Arc<Defaults>>,
    /// See [`TableMeta::generated`].
    pub(crate) generated: Made<Arc<Generated>>,
    /// See [`TableMeta::has_other_ids`].
    pub(crate) other_ids: Made<()>,
}

impl std::ops::Deref for TableMeta {
    type Target = TableDef;

    fn deref(&self) -> &TableDef {
        &self.def
    }
}

/// What is made of the rest of what it is in, when it is first asked for. It
/// says nothing that the rest does not say.
pub(crate) struct Made<T>(OnceLock<T>);

impl<T> Made<Arc<T>> {
    /// What was made, or what `make` makes now. An error is not kept.
    fn or_make(
        &self,
        make: impl FnOnce() -> Result<T, FerrousDBError>,
    ) -> Result<Arc<T>, FerrousDBError> {
        if let Some(made) = self.0.get() {
            return Ok(Arc::clone(made));
        }
        let made = Arc::new(make()?);
        Ok(Arc::clone(self.0.get_or_init(|| made)))
    }
}

impl<T> Default for Made<T> {
    fn default() -> Self {
        Made(OnceLock::new())
    }
}

impl<T> PartialEq for Made<T> {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl<T> std::fmt::Debug for Made<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Made")
    }
}

impl TableMeta {
    pub(crate) fn to_schema(&self) -> TableSchema {
        TableSchema {
            name: self.name.clone(),
            columns: self.schema.to_vec(),
            constraints: self.constraints.to_vec(),
            row_count: self.row_count,
            next_id: self.next_id,
        }
    }

    /// Creates an empty `Table` shell (schema + constraints, zero rows) for
    /// reusing existing schema/binding/expression helpers.
    pub(crate) fn empty_table(&self) -> Table {
        let mut t = Table::new(self.name.clone(), self.schema.to_vec());
        t.constraints = self.constraints.to_vec();
        t.next_id = self.next_id;
        t
    }

    /// The table without its rows, to find its columns and read what is
    /// written of them. It is made once and shared after, where
    /// [`TableMeta::empty_table`] copies the schema each time, so its
    /// `next_id` is not kept up: nothing that takes it reads that.
    pub(crate) fn shell(&self) -> &Arc<Table> {
        self.shell.0.get_or_init(|| Arc::new(self.empty_table()))
    }

    /// What the columns get that a row is not given, read once.
    pub(crate) fn defaults(&self) -> Result<Arc<Defaults>, FerrousDBError> {
        self.defaults.or_make(|| Defaults::of(self.shell()))
    }

    /// Whether a row was found that does not have its key for id, so that
    /// looking there first for another is not worth it.
    pub(crate) fn has_other_ids(&self) -> bool {
        self.other_ids.0.get().is_some()
    }

    pub(crate) fn found_other_ids(&self) {
        let _ = self.other_ids.0.set(());
    }

    /// The columns that are computed from the others, read once.
    pub(crate) fn generated(&self) -> Result<Arc<Generated>, FerrousDBError> {
        self.generated.or_make(|| Generated::of(self.shell()))
    }

    pub(crate) fn position(&self, column: &str) -> Option<usize> {
        self.schema.iter().position(|c| c.name == column)
    }

    pub(crate) fn has_virtual(&self) -> bool {
        self.schema.iter().any(ColumnSchema::is_virtual)
    }

    /// Whether no row can have a NULL in the column at `position`: it is
    /// `NOT NULL`, or of the primary key.
    pub(crate) fn is_never_null(&self, position: usize) -> bool {
        let Some(column) = self.schema.get(position) else {
            return false;
        };
        let told = |constraint: &Constraint| {
            matches!(constraint, Constraint::NotNull | Constraint::PrimaryKey)
        };
        column.constraints.iter().any(told)
            || self
                .constraints
                .iter()
                .any(|constraint| match &constraint.rule {
                    TableRule::PrimaryKey(names) => names
                        .iter()
                        .any(|name| self.position(name) == Some(position)),
                    _ => false,
                })
    }
}

/// What the catalog has of an index, shared as a [`TableMeta`] is.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IndexMeta {
    pub(crate) def: Arc<IndexDef>,
    pub(crate) root_page: PageId,
    pub(crate) entry_count: u64,
    pub(crate) dirty: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) struct IndexDef {
    pub(crate) object_id: u64,
    pub(crate) name: String,
    pub(crate) table_name: String,
    pub(crate) keys: Vec<IndexKey>,
    pub(crate) condition: Option<String>,
    pub(crate) index_type: IndexType,
    pub(crate) is_internal_key: bool,
    pub(crate) unique: bool,
    pub(crate) key_columns: Vec<usize>,
    /// See [`IndexMeta::reader`].
    pub(crate) reader: Made<(Arc<Table>, Arc<IndexReader>)>,
}

impl std::ops::Deref for IndexMeta {
    type Target = IndexDef;

    fn deref(&self) -> &IndexDef {
        &self.def
    }
}

impl IndexMeta {
    pub(crate) fn to_schema(&self) -> IndexSchema {
        IndexSchema {
            name: self.name.clone(),
            table: self.table_name.clone(),
            keys: self.keys.clone(),
            condition: self.condition.clone(),
            index_type: self.index_type,
            unique: self.unique,
            entry_count: self.entry_count,
        }
    }

    /// Plain single-column ascending index covering all rows (eligible for
    /// equality, range, and ordered scan).
    pub(crate) fn plain_column(&self) -> Option<&str> {
        if self.condition.is_some() {
            return None;
        }
        match self.keys.as_slice() {
            [IndexKey {
                on: IndexedValue::Column(name),
                descending: false,
            }] => Some(name.as_str()),
            _ => None,
        }
    }

    /// Plain column names and descending flags for non-partial single-column
    /// or composite column indexes. Returns `None` for partial or expression indexes.
    pub(crate) fn plain_columns(&self) -> Option<Vec<(&str, bool)>> {
        if self.condition.is_some() || self.keys.is_empty() {
            return None;
        }
        // The entries of an index of one key are in ascending order whatever
        // the key says (`Place::One`), and are read as they are written.
        let several = self.keys.len() > 1;
        let mut cols = Vec::with_capacity(self.keys.len());
        for k in &self.keys {
            match &k.on {
                IndexedValue::Column(name) => cols.push((name.as_str(), k.descending && several)),
                _ => return None,
            }
        }
        Some(cols)
    }

    /// Whether it has an entry for every row of `table` that has a value in
    /// each of its first `given` columns. One that was made for a key has none
    /// for a row with a NULL in any of its columns, so it stands for the rows
    /// only where the columns that are left can have no NULL.
    pub(crate) fn has_the_rows_with(&self, table: &TableMeta, given: usize) -> bool {
        let mut left = self.key_columns.iter().skip(given);
        !self.is_internal_key || left.all(|&column| table.is_never_null(column))
    }

    /// What tells where the rows of `table`, which the index is on, go in it.
    /// It is made once for a table that stays the same.
    pub(crate) fn reader(&self, table: &Arc<Table>) -> Result<Arc<IndexReader>, FerrousDBError> {
        if let Some((of, reader)) = self.reader.0.get() {
            if Arc::ptr_eq(of, table) {
                return Ok(Arc::clone(reader));
            }
        }
        let reader = IndexReader::of_keys(&self.keys, self.condition.as_deref(), table)?;
        let reader = Arc::new(reader);
        let made = (Arc::clone(table), Arc::clone(&reader));
        let _ = self.reader.0.set(made);
        Ok(reader)
    }

    pub(crate) fn empty_index(&self) -> Index {
        let index = Index::on(
            self.table_name.clone(),
            self.keys.clone(),
            self.condition.clone(),
            self.index_type,
        );
        match self.unique {
            true => index.unique(),
            false => index,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ViewMeta {
    pub(crate) object_id: u64,
    pub(crate) view: View,
    pub(crate) dirty: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TriggerMeta {
    pub(crate) object_id: u64,
    pub(crate) trigger: Trigger,
    pub(crate) dirty: bool,
}

/// Complete lightweight in-memory schema catalog (zero table rows!).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CatalogState {
    pub(crate) tables: Places<String, TableMeta>,
    /// User-created named indexes (`CREATE INDEX`).
    pub(crate) indexes: Places<String, IndexMeta>,
    /// Derived internal key indexes (`PRIMARY KEY` and `UNIQUE`) keyed by `object_id`.
    pub(crate) key_indexes: Places<u64, IndexMeta>,
    pub(crate) views: Places<String, ViewMeta>,
    pub(crate) triggers: Places<String, TriggerMeta>,
    /// Persisted column/table statistics populated by `ANALYZE`.
    pub(crate) stats: Places<String, TableStats>,
    /// Persisted full-text inverted indexes (`CREATE FULLTEXT INDEX`).
    pub(crate) fts_indexes: HashMap<String, crate::core::fts::FullTextIndexMeta>,
    /// Persisted HNSW vector indexes (`CREATE VECTOR INDEX`).
    pub(crate) vector_indexes: HashMap<String, crate::core::vector::VectorIndexMeta>,
    /// Persisted `PRAGMA user_version` integer (defaults to 0).
    pub(crate) user_version: i64,
    pub(crate) user_version_oid: Option<u64>,
    pub(crate) user_version_dirty: bool,
    /// Object IDs deleted in the current transaction (to be removed from Page 1 on flush).
    pub(crate) deleted_objects: HashSet<u64>,
}

/// What a statement that only changes rows can change in a [`CatalogState`]:
/// where the trees of its tables and indexes start and how much they hold.
/// Taking it and putting it back copies no schema.
pub(crate) struct CatalogMarks {
    tables: Vec<(u64, PageId, i64, u64, bool, bool)>,
    indexes: Vec<(u64, PageId, u64, bool)>,
    key_indexes: Vec<(u64, PageId, u64, bool)>,
}

impl CatalogState {
    /// The named or internal key index whose entries start at `root`.
    pub(crate) fn index_at(&self, root: PageId) -> Option<&IndexMeta> {
        self.indexes
            .values()
            .chain(self.key_indexes.values())
            .find(|index| index.root_page == root)
    }

    /// What a statement that only changes rows can change, to put back with
    /// [`CatalogState::put_back`] if it fails. `None` where it can change
    /// more than that: a full-text or a vector index keeps counts of its own.
    pub(crate) fn marks(&self) -> Option<CatalogMarks> {
        if !self.fts_indexes.is_empty() || !self.vector_indexes.is_empty() {
            return None;
        }
        let of_index = |index: &IndexMeta| {
            (
                index.object_id,
                index.root_page,
                index.entry_count,
                index.dirty,
            )
        };
        Some(CatalogMarks {
            tables: self
                .tables
                .values()
                .map(|table| {
                    (
                        table.object_id,
                        table.root_page,
                        table.next_id,
                        table.row_count,
                        table.dirty,
                        table.rows_changed,
                    )
                })
                .collect(),
            indexes: self.indexes.values().map(of_index).collect(),
            key_indexes: self.key_indexes.values().map(of_index).collect(),
        })
    }

    /// Puts back what [`CatalogState::marks`] took, after a statement that
    /// added and dropped no table and no index.
    pub(crate) fn put_back(&mut self, marks: &CatalogMarks) {
        // A map that nothing was added to or taken from gives its values in
        // the same order; the ids tell if that ever stops being so.
        let in_order = self.tables.len() == marks.tables.len()
            && self
                .tables
                .values()
                .zip(&marks.tables)
                .all(|(table, mark)| table.object_id == mark.0);
        for (at, table) in self.tables.those_mut(|_| true).enumerate() {
            let mark = match in_order {
                true => marks.tables.get(at),
                false => marks.tables.iter().find(|mark| mark.0 == table.object_id),
            };
            if let Some(&(_, root_page, next_id, row_count, dirty, rows_changed)) = mark {
                table.root_page = root_page;
                table.next_id = next_id;
                table.row_count = row_count;
                table.dirty = dirty;
                table.rows_changed = rows_changed;
            }
        }
        let put_back = |indexes: &mut dyn Iterator<Item = &mut IndexMeta>,
                        marks: &[(u64, PageId, u64, bool)]| {
            for (at, index) in indexes.enumerate() {
                let mark = match marks.get(at) {
                    Some(mark) if mark.0 == index.object_id => Some(mark),
                    _ => marks.iter().find(|mark| mark.0 == index.object_id),
                };
                if let Some(&(_, root_page, entry_count, dirty)) = mark {
                    index.root_page = root_page;
                    index.entry_count = entry_count;
                    index.dirty = dirty;
                }
            }
        };
        put_back(&mut self.indexes.those_mut(|_| true), &marks.indexes);
        put_back(
            &mut self.key_indexes.those_mut(|_| true),
            &marks.key_indexes,
        );
    }

    pub(crate) fn load<R: PageReader>(reader: &R) -> Result<Self, FerrousDBError> {
        let entries = SystemCatalog::load_all(reader)?;
        let mut state = Self::default();
        for entry in entries {
            match entry.kind {
                CatalogKind::Table => {
                    let meta = decode_table_meta(entry)?;
                    state.tables.insert(meta.name.clone(), meta);
                }
                CatalogKind::Index => {
                    let meta = decode_index_meta(entry)?;
                    if meta.is_internal_key {
                        state.key_indexes.insert(meta.object_id, meta);
                    } else {
                        state.indexes.insert(meta.name.clone(), meta);
                    }
                }
                CatalogKind::View => {
                    let meta = decode_view_meta(entry)?;
                    state.views.insert(meta.view.name.clone(), meta);
                }
                CatalogKind::Trigger => {
                    let meta = decode_trigger_meta(entry)?;
                    state.triggers.insert(meta.trigger.name.clone(), meta);
                }
                CatalogKind::Stats => {
                    let st = decode_stats_entry(entry)?;
                    state.stats.insert(st.table_name.clone(), st);
                }
                CatalogKind::FullTextIndex => {
                    let meta = crate::core::fts::FullTextIndexMeta::decode_catalog_entry(entry)?;
                    state.fts_indexes.insert(meta.name.clone(), meta);
                }
                CatalogKind::VectorIndex => {
                    let meta = crate::core::vector::VectorIndexMeta::decode_catalog_entry(entry)?;
                    state.vector_indexes.insert(meta.name.clone(), meta);
                }
                CatalogKind::Metadata => {
                    if entry.name == "user_version" && entry.meta_blob.len() == 8 {
                        state.user_version =
                            i64::from_le_bytes(entry.meta_blob.try_into().unwrap());
                        state.user_version_oid = Some(entry.object_id);
                    }
                }
            }
        }
        Ok(state)
    }

    pub(crate) fn flush(&mut self, tx: &mut PagedWriteTx) -> Result<(), FerrousDBError> {
        let mut deleted: Vec<u64> = self.deleted_objects.drain().collect();
        deleted.sort_unstable();
        for oid in deleted {
            tx.catalog_delete(oid)?;
        }
        let mut entries: Vec<CatalogEntry> = Vec::new();
        for table in (self.tables).those_mut(|table| table.dirty || table.rows_changed) {
            if table.dirty {
                entries.push(encode_table_meta(table));
            }
            table.dirty = false;
            table.rows_changed = false;
        }
        for idx in self.indexes.those_mut(|idx| idx.dirty) {
            entries.push(encode_index_meta(idx));
            idx.dirty = false;
        }
        for kidx in self.key_indexes.those_mut(|kidx| kidx.dirty) {
            entries.push(encode_index_meta(kidx));
            kidx.dirty = false;
        }
        for view in self.views.those_mut(|view| view.dirty) {
            entries.push(encode_view_meta(view));
            view.dirty = false;
        }
        for trig in self.triggers.those_mut(|trig| trig.dirty) {
            entries.push(encode_trigger_meta(trig));
            trig.dirty = false;
        }
        for st in self.stats.those_mut(|st| st.dirty) {
            entries.push(encode_stats_entry(st));
            st.dirty = false;
        }
        for fts in self.fts_indexes.values_mut() {
            if fts.dirty {
                entries.push(CatalogEntry {
                    object_id: fts.object_id,
                    kind: CatalogKind::FullTextIndex,
                    name: fts.name.clone(),
                    root_page: fts.root_page,
                    meta_blob: fts.encode_meta_blob(),
                });
                fts.dirty = false;
            }
        }
        for vec_idx in self.vector_indexes.values_mut() {
            if vec_idx.dirty {
                entries.push(CatalogEntry {
                    object_id: vec_idx.object_id,
                    kind: CatalogKind::VectorIndex,
                    name: vec_idx.name.clone(),
                    root_page: vec_idx.root_page,
                    meta_blob: vec_idx.encode_meta_blob(),
                });
                vec_idx.dirty = false;
            }
        }
        if self.user_version_dirty {
            let oid = self.user_version_oid.unwrap_or_else(|| tx.next_object_id());
            self.user_version_oid = Some(oid);
            entries.push(CatalogEntry {
                object_id: oid,
                kind: CatalogKind::Metadata,
                name: "user_version".to_string(),
                root_page: NO_PAGE,
                meta_blob: self.user_version.to_le_bytes().to_vec(),
            });
            self.user_version_dirty = false;
        }
        entries.sort_unstable_by_key(|e| e.object_id);
        for entry in &entries {
            tx.catalog_put(entry)?;
        }
        Ok(())
    }

    /// Every object as [`CatalogState::flush`] would leave it on Page 1: its
    /// kind, its name, and the root of its tree (`NO_PAGE` if it has none).
    pub(crate) fn objects(&self) -> impl Iterator<Item = (CatalogKind, &str, PageId)> {
        fn of_index(index: &IndexMeta) -> (CatalogKind, &str, PageId) {
            (CatalogKind::Index, index.name.as_str(), index.root_page)
        }
        let tables = self
            .tables
            .values()
            .map(|table| (CatalogKind::Table, table.name.as_str(), table.root_page));
        let indexes = self.indexes.values().map(of_index);
        let key_indexes = self.key_indexes.values().map(of_index);
        let full_text = self.fts_indexes.values().map(|index| {
            (
                CatalogKind::FullTextIndex,
                index.name.as_str(),
                index.root_page,
            )
        });
        let vectors = self.vector_indexes.values().map(|index| {
            (
                CatalogKind::VectorIndex,
                index.name.as_str(),
                index.root_page,
            )
        });
        let views = self
            .views
            .keys()
            .map(|name| (CatalogKind::View, name.as_str(), NO_PAGE));
        let triggers = self
            .triggers
            .keys()
            .map(|name| (CatalogKind::Trigger, name.as_str(), NO_PAGE));
        let stats = self
            .stats
            .keys()
            .map(|table| (CatalogKind::Stats, table.as_str(), NO_PAGE));
        let user_version = (self.user_version_oid.is_some() || self.user_version_dirty)
            .then_some((CatalogKind::Metadata, "user_version", NO_PAGE));
        tables
            .chain(indexes)
            .chain(key_indexes)
            .chain(full_text)
            .chain(vectors)
            .chain(views)
            .chain(triggers)
            .chain(stats)
            .chain(user_version)
    }

    pub(crate) fn snapshot(&self) -> SchemaSnapshot {
        SchemaSnapshot {
            tables: self
                .tables
                .iter()
                .map(|(k, v)| (k.clone(), v.to_schema()))
                .collect(),
            indexes: self
                .indexes
                .iter()
                .map(|(k, v)| (k.clone(), v.to_schema()))
                .collect(),
            views: self
                .views
                .iter()
                .map(|(k, v)| (k.clone(), v.view.clone()))
                .collect(),
            triggers: self
                .triggers
                .iter()
                .map(|(k, v)| (k.clone(), v.trigger.clone()))
                .collect(),
        }
    }

    /// Returns all single-column plain indexes (derived PK/UNIQUE keys + named
    /// indexes) belonging to `table_name`.
    pub(crate) fn single_column_indexes_of(&self, table_name: &str) -> Vec<&IndexMeta> {
        let mut out: Vec<&IndexMeta> = self
            .key_indexes
            .values()
            .filter(|i| i.table_name == table_name && i.key_columns.len() == 1)
            .collect();
        out.sort_by_key(|i| i.object_id);
        let mut named: Vec<&IndexMeta> = self
            .indexes
            .values()
            .filter(|i| i.table_name == table_name && i.plain_column().is_some())
            .collect();
        named.sort_by(|a, b| a.name.cmp(&b.name));
        out.extend(named);
        out
    }

    /// Finds the internal key index on `table_name` covering exact `columns`.
    pub(crate) fn key_index_on(&self, table_name: &str, columns: &[usize]) -> Option<&IndexMeta> {
        self.key_indexes
            .values()
            .find(|i| i.table_name == table_name && i.key_columns == columns)
    }

    /// All internal key index IDs for `table_name`.
    pub(crate) fn key_index_ids_of(&self, table_name: &str) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .key_indexes
            .values()
            .filter(|i| i.table_name == table_name)
            .map(|i| i.object_id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Where the key indexes of `table_name` are in `key_indexes`, in the order
    /// of their object ids.
    pub(crate) fn key_index_places_of(&self, table_name: &str) -> Vec<usize> {
        let all = self.key_indexes.values().enumerate();
        let of_table = all.filter(|(_, index)| index.table_name == table_name);
        let mut found: Vec<usize> = of_table.map(|(at, _)| at).collect();
        found.sort_unstable_by_key(|&at| self.key_indexes.at(at).map(|index| index.object_id));
        found
    }

    /// Where each named index of a table is in `indexes`, with what tells where
    /// a row goes in it, in the order of their names. `shell` is
    /// [`TableMeta::shell`].
    pub(crate) fn named_readers_of(
        &self,
        table_name: &str,
        shell: &Arc<Table>,
    ) -> Vec<(usize, Arc<IndexReader>)> {
        let all = self.indexes.values().enumerate();
        let of_table = all.filter(|(_, index)| index.table_name == table_name);
        let mut found: Vec<(usize, Arc<IndexReader>)> = of_table
            .filter_map(|(at, index)| Some((at, index.reader(shell).ok()?)))
            .collect();
        let name = |at: usize| self.indexes.at(at).map(|index| index.name.as_str());
        found.sort_unstable_by(|(left, _), (right, _)| name(*left).cmp(&name(*right)));
        found
    }

    /// All named index names for `table_name`.
    pub(crate) fn named_index_names_of(&self, table_name: &str) -> Vec<String> {
        let mut names: Vec<String> = self
            .indexes
            .values()
            .filter(|i| i.table_name == table_name)
            .map(|i| i.name.clone())
            .collect();
        names.sort();
        names
    }
}

// ===========================================================================
// Row & StorageValue Conversions + Direct B+Tree Operations
// ===========================================================================

pub(crate) fn to_storage_value(value: Option<&DataType>) -> StorageValue {
    match value {
        None => StorageValue::Null,
        Some(DataType::Text(s)) => StorageValue::Text(s.clone()),
        Some(DataType::Integer(n)) => StorageValue::Integer(*n),
        Some(DataType::Boolean(b)) => StorageValue::Boolean(*b),
        Some(DataType::Real(r)) => StorageValue::Real(r.get()),
        Some(DataType::Blob(b)) => StorageValue::Blob(b.clone()),
    }
}

pub(crate) fn from_storage_value(value: StorageValue) -> Result<Option<DataType>, FerrousDBError> {
    match value {
        StorageValue::Null => Ok(None),
        StorageValue::Text(s) => Ok(Some(DataType::Text(s))),
        StorageValue::Integer(n) => Ok(Some(DataType::Integer(n))),
        StorageValue::Boolean(b) => Ok(Some(DataType::Boolean(b))),
        StorageValue::Real(r) => {
            let real = Real::new(r).ok_or_else(|| FerrousDBError::CorruptDatabase {
                path: "<database>".into(),
                reason: "non-finite real stored in page".into(),
            })?;
            Ok(Some(DataType::Real(real)))
        }
        StorageValue::Blob(b) => Ok(Some(DataType::Blob(b))),
    }
}

/// A value as it is given to the storage, without a copy of it.
#[inline]
pub(crate) fn lent_value(value: Option<&DataType>) -> ValueRef<'_> {
    match value {
        None => ValueRef::Null,
        Some(DataType::Text(s)) => ValueRef::Text(s),
        Some(DataType::Integer(n)) => ValueRef::Integer(*n),
        Some(DataType::Boolean(b)) => ValueRef::Boolean(*b),
        Some(DataType::Real(r)) => ValueRef::Real(r.get()),
        Some(DataType::Blob(b)) => ValueRef::Blob(b),
    }
}

/// Encodes a row for storage in `TableBTree` (omitting `VIRTUAL` columns).
pub(crate) fn encode_table_row(schema: &[ColumnSchema], row: &Row) -> Vec<u8> {
    let stored = || {
        let columns = schema.iter().enumerate();
        let stored = columns.filter(|(_, column)| !column.is_virtual());
        stored.map(|(i, _)| row.get(i))
    };
    let count = stored().count();
    let mut out = Vec::with_capacity(count * 8 + 4);
    encode_values_into(&mut out, count, stored());
    out
}

/// Encodes the `count` values that are stored of a row, in a buffer that is
/// used again.
#[inline]
pub(crate) fn encode_values_into<'a>(
    out: &mut Vec<u8>,
    count: usize,
    values: impl Iterator<Item = Option<&'a DataType>>,
) {
    out.clear();
    put_uvarint(out, count as u64);
    for value in values {
        put_record_value(out, lent_value(value));
    }
}

/// Decodes a stored record from `TableBTree` into a full `Row`, recomputing
/// any `VIRTUAL` generated columns.
pub(crate) fn decode_table_row(
    meta: &TableMeta,
    row_id: RowId,
    bytes: &[u8],
) -> Result<Row, FerrousDBError> {
    let virtual_gen = match meta.has_virtual() {
        true => Some(Generated::virtual_of(meta.shell())?),
        false => None,
    };
    decode_table_row_with_gen(meta, row_id, bytes, virtual_gen.as_ref())
}

/// Fetches a single row by `RowId` in $O(\log N)$ page reads.
pub(crate) fn table_get_row<R: PageReader>(
    reader: &R,
    meta: &TableMeta,
    row_id: RowId,
) -> Result<Option<Row>, FerrousDBError> {
    let read = TableBTree::get_with(reader, meta.root_page, row_id, |bytes| {
        decode_table_row(meta, row_id, bytes)
    })?;
    read.transpose()
}

/// Streams a window (`offset..offset+limit`) of rows from `TableBTree`.
pub(crate) fn table_scan_window<R: PageReader>(
    reader: &R,
    meta: &TableMeta,
    offset: u64,
    limit: usize,
) -> Result<Vec<Row>, FerrousDBError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut cursor = TableBTree::cursor_first(reader, meta.root_page)?;
    let mut skipped = 0u64;
    while skipped < offset && cursor.is_valid() {
        cursor.next(reader)?;
        skipped += 1;
    }
    let mut out = Vec::with_capacity(limit.min(1024));
    let virtual_gen = if meta.has_virtual() {
        Some(Generated::virtual_of(&meta.empty_table())?)
    } else {
        None
    };
    while out.len() < limit {
        let Some((row_id, bytes)) = cursor.current(reader)? else {
            break;
        };
        let row = decode_table_row_with_gen(meta, row_id, &bytes, virtual_gen.as_ref())?;
        out.push(row);
        cursor.next(reader)?;
    }
    Ok(out)
}

/// Reads all rows of a table into a `Vec<Row>` (used when an unindexed full
/// scan or multi-table join requires the table).
pub(crate) fn table_scan_all<R: PageReader>(
    reader: &R,
    meta: &TableMeta,
) -> Result<Vec<Row>, FerrousDBError> {
    let mut cursor = TableBTree::cursor_first(reader, meta.root_page)?;
    let mut out = Vec::with_capacity((meta.row_count as usize).min(65536));
    let virtual_gen = if meta.has_virtual() {
        Some(Generated::virtual_of(&meta.empty_table())?)
    } else {
        None
    };
    while let Some((row_id, bytes)) = cursor.current(reader)? {
        out.push(decode_table_row_with_gen(
            meta,
            row_id,
            &bytes,
            virtual_gen.as_ref(),
        )?);
        cursor.next(reader)?;
    }
    Ok(out)
}

pub(crate) fn decode_table_row_with_gen(
    meta: &TableMeta,
    row_id: RowId,
    bytes: &[u8],
    virtual_gen: Option<&Generated>,
) -> Result<Row, FerrousDBError> {
    let mut row = Row {
        id: row_id,
        values: Vec::with_capacity(meta.schema.len()),
    };
    if virtual_gen.is_none() {
        // The stored columns alone: those that are computed are left NULL.
        decode_stored_into(meta, row_id, bytes, None, meta.has_virtual(), &mut row)?;
        return Ok(row);
    }
    decode_table_row_into(meta, row_id, bytes, None, virtual_gen, &mut row)?;
    Ok(row)
}

/// Decodes a stored record into `row`, whose buffers are used again. When
/// `wanted` is given, only the columns it says are read: the others, and
/// those after the ones it tells of, are left NULL and what is stored of them
/// is not looked at. A table with `VIRTUAL` columns is given `virtual_gen`,
/// and then all its columns are read, as those may need any.
pub(crate) fn decode_table_row_into(
    meta: &TableMeta,
    row_id: RowId,
    bytes: &[u8],
    wanted: Option<&[bool]>,
    virtual_gen: Option<&Generated>,
    row: &mut Row,
) -> Result<(), FerrousDBError> {
    debug_assert!(virtual_gen.is_some() || !meta.has_virtual());
    let Some(gen) = virtual_gen else {
        return decode_stored_into(meta, row_id, bytes, wanted, false, row);
    };
    decode_stored_into(meta, row_id, bytes, None, true, row)?;
    gen.fill(&mut row.values)
        .map_err(|err| FerrousDBError::CorruptDatabase {
            path: String::new(),
            reason: format!("a row of '{}' cannot be computed: {err}", meta.name),
        })
}

/// Decodes what is stored of a row into `row`, as [`decode_table_row_into`]
/// does, and leaves NULL the columns that are computed. `computed` says
/// whether the table has any.
fn decode_stored_into(
    meta: &TableMeta,
    row_id: RowId,
    bytes: &[u8],
    wanted: Option<&[bool]>,
    computed: bool,
    row: &mut Row,
) -> Result<(), FerrousDBError> {
    use ferrous_storage::record::{
        skip_record_value, REC_BLOB, REC_FALSE, REC_INT, REC_NULL, REC_REAL, REC_TEXT, REC_TRUE,
    };
    let corrupt = |reason: &str| FerrousDBError::from(StorageError::Corrupt(reason.into()));
    let mut cur = 0usize;
    let count = get_uvarint(bytes, &mut cur)? as usize;
    if count > bytes.len() {
        return Err(corrupt("record column count exceeds its length"));
    }
    row.id = row_id;
    if row.values.len() != meta.schema.len() {
        row.values.resize(meta.schema.len(), None);
    }
    let mut stored = 0usize;
    // Past these nothing is wanted.
    let read = wanted.map_or(meta.schema.len(), |wanted| {
        wanted.len().min(meta.schema.len())
    });
    let (values, others) = row.values.split_at_mut(read);
    for other in others {
        if other.is_some() {
            *other = None;
        }
    }
    for (at, (col, slot)) in meta.schema.iter().zip(values).enumerate() {
        if computed && col.is_virtual() {
            *slot = None;
            continue;
        }
        if stored == count {
            return Err(StorageError::Corrupt(format!(
                "row {row_id} in table '{}' has fewer columns than schema",
                meta.name
            ))
            .into());
        }
        stored += 1;
        let Some(&tag) = bytes.get(cur) else {
            return Err(corrupt("truncated record column"));
        };
        cur += 1;
        if wanted.is_some_and(|wanted| !wanted[at]) {
            skip_record_value(tag, bytes, &mut cur)?;
            *slot = None;
            continue;
        }
        match tag {
            REC_NULL => *slot = None,
            REC_INT => {
                let number = zigzag_decode(get_uvarint(bytes, &mut cur)?);
                *slot = Some(DataType::Integer(number));
            }
            REC_FALSE => *slot = Some(DataType::Boolean(false)),
            REC_TRUE => *slot = Some(DataType::Boolean(true)),
            REC_REAL => {
                let Some(raw) = bytes.get(cur..cur + 8) else {
                    return Err(corrupt("truncated real value"));
                };
                cur += 8;
                let mut real = [0u8; 8];
                real.copy_from_slice(raw);
                let real = Real::new(f64::from_le_bytes(real))
                    .ok_or_else(|| corrupt("non-finite real value"))?;
                *slot = Some(DataType::Real(real));
            }
            REC_TEXT | REC_BLOB => {
                let len = get_uvarint(bytes, &mut cur)? as usize;
                let end = cur.checked_add(len).filter(|end| *end <= bytes.len());
                let Some(end) = end else {
                    return Err(corrupt("truncated variable value"));
                };
                let raw = &bytes[cur..end];
                cur = end;
                if tag == REC_BLOB {
                    *slot = Some(DataType::Blob(raw.into()));
                    continue;
                }
                let text =
                    std::str::from_utf8(raw).map_err(|_| corrupt("invalid UTF-8 in text value"))?;
                match slot {
                    // The text that was there gives its place to this one.
                    Some(DataType::Text(held)) => {
                        held.clear();
                        held.push_str(text);
                    }
                    _ => *slot = Some(DataType::Text(text.to_string())),
                }
            }
            other => {
                return Err(
                    StorageError::Corrupt(format!("unknown record value tag {other}")).into(),
                )
            }
        }
    }
    if wanted.is_none() {
        // What is stored after the columns that the schema has.
        for _ in stored..count {
            let Some(&tag) = bytes.get(cur) else {
                return Err(corrupt("truncated record column"));
            };
            cur += 1;
            skip_record_value(tag, bytes, &mut cur)?;
        }
        if cur != bytes.len() {
            return Err(corrupt("trailing bytes in record"));
        }
    }
    Ok(())
}

/// Gives `each` the rows of a table in the order of their ids, until it says
/// that it has enough. A row is only lent: it is the same one each time, with
/// the columns that `wanted` says when it is given. The rows that `quick`
/// says a condition is not true of are left out without being read.
pub(crate) fn table_scan_lent<R: PageReader>(
    reader: &R,
    meta: &TableMeta,
    wanted: Option<&[bool]>,
    quick: Option<&Quick>,
    each: &mut dyn FnMut(&Row) -> Result<bool, FerrousDBError>,
) -> Result<(), FerrousDBError> {
    let virtual_gen = if meta.has_virtual() {
        Some(Generated::virtual_of(meta.shell())?)
    } else {
        None
    };
    let mut scan = TableScan::new(reader, meta.root_page)?;
    let mut row = Row {
        id: 0,
        values: Vec::with_capacity(meta.schema.len()),
    };
    // What is stored of a row tells that only where its columns are all there.
    let quick = quick.filter(|_| virtual_gen.is_none());
    while let Some((row_id, bytes)) = scan.next()? {
        if quick.is_some_and(|quick| !quick.may_hold(bytes)) {
            continue;
        }
        decode_table_row_into(meta, row_id, bytes, wanted, virtual_gen.as_ref(), &mut row)?;
        if !each(&row)? {
            break;
        }
    }
    Ok(())
}

/// Encodes a [`Place`] (produced by [`IndexReader::place`]) + `RowId` into the
/// exact order-preserving key stored in `IndexBTree`.
pub(crate) fn encode_place_key(place: &Place, row_id: RowId) -> Vec<u8> {
    match place {
        Place::One(val) => {
            let sv = to_storage_value(Some(val));
            encode_index_entry(&[(&sv, false)], row_id)
        }
        Place::Several(fields) => {
            let parts: Vec<(StorageValue, bool)> = fields
                .iter()
                .map(|f| match f {
                    Field::Ascending(opt) => (to_storage_value(opt.as_ref()), false),
                    Field::Descending(rev) => (to_storage_value(rev.0.as_ref()), true),
                })
                .collect();
            let refs: Vec<(&StorageValue, bool)> = parts.iter().map(|(v, d)| (v, *d)).collect();
            encode_index_entry(&refs, row_id)
        }
    }
}

/// Encodes the prefix bounds `(low, high)` for an exact key [`Place`] match
/// (used for `PRIMARY KEY`/`UNIQUE` duplicate checks and `WHERE col = ?`).
pub(crate) fn encode_place_bounds(place: &Place) -> (Vec<u8>, Vec<u8>) {
    match place {
        Place::One(val) => {
            let sv = to_storage_value(Some(val));
            (
                encode_index_prefix_low(&[(&sv, false)]),
                encode_index_prefix_high(&[(&sv, false)]),
            )
        }
        Place::Several(fields) => {
            let parts: Vec<(StorageValue, bool)> = fields
                .iter()
                .map(|f| match f {
                    Field::Ascending(opt) => (to_storage_value(opt.as_ref()), false),
                    Field::Descending(rev) => (to_storage_value(rev.0.as_ref()), true),
                })
                .collect();
            let refs: Vec<(&StorageValue, bool)> = parts.iter().map(|(v, d)| (v, *d)).collect();
            (
                encode_index_prefix_low(&refs),
                encode_index_prefix_high(&refs),
            )
        }
    }
}

/// Computes the internal key [`Place`] for a derived `PRIMARY KEY` / `UNIQUE`
/// index on `columns`. Returns `None` if any key column is `NULL`.
pub(crate) fn key_place_for_row(columns: &[usize], row: &Row) -> Option<Place> {
    match columns {
        [col] => row.get(*col).cloned().map(Place::One),
        cols => {
            let mut fields = Vec::with_capacity(cols.len());
            for &c in cols {
                let val = row.get(c)?;
                fields.push(Field::Ascending(Some(val.clone())));
            }
            Some(Place::Several(fields))
        }
    }
}

/// Returns all `RowId`s matching exact value `value` in a single-column `IndexBTree`.
pub(crate) fn index_find_eq<R: PageReader>(
    reader: &R,
    root: PageId,
    value: &DataType,
) -> Result<Vec<RowId>, FerrousDBError> {
    index_find_eq_up_to(reader, root, value, usize::MAX)
}

/// [`index_find_eq`], of at most `limit` rows.
pub(crate) fn index_find_eq_up_to<R: PageReader>(
    reader: &R,
    root: PageId,
    value: &DataType,
    limit: usize,
) -> Result<Vec<RowId>, FerrousDBError> {
    let sv = to_storage_value(Some(value));
    // The two ends of what one short value has are made without a place of
    // their own.
    let low = StackKeyBuf::try_encode_single_entry(&sv, false, i64::MIN);
    let high = StackKeyBuf::try_encode_single_entry(&sv, false, i64::MAX);
    if let (Some(low), Some(high)) = (low, high) {
        let (low, high) = (Some(low.as_slice()), Some(high.as_slice()));
        return index_scan_raw_range(reader, root, low, high, false, limit);
    }
    let low = encode_index_prefix_low(&[(&sv, false)]);
    let high = encode_index_prefix_high(&[(&sv, false)]);
    index_scan_raw_range(reader, root, Some(&low), Some(&high), false, limit)
}

/// Returns whether any row (optionally excluding `except_row_id`) matches `place`
/// in the `IndexBTree` at `root`. Runs in $O(\log N)$!
pub(crate) fn index_place_exists<R: PageReader>(
    reader: &R,
    root: PageId,
    place: &Place,
    except_row_id: Option<RowId>,
) -> Result<bool, FerrousDBError> {
    // The two ends of what one short value has are made without a place of
    // their own.
    if let Place::One(value) = place {
        let value = to_storage_value(Some(value));
        let low = StackKeyBuf::try_encode_single_entry(&value, false, i64::MIN);
        let high = StackKeyBuf::try_encode_single_entry(&value, false, i64::MAX);
        if let (Some(low), Some(high)) = (low, high) {
            return index_has_between(reader, root, low.as_slice(), high.as_slice(), except_row_id);
        }
    }
    let (low, high) = encode_place_bounds(place);
    index_has_between(reader, root, &low, &high, except_row_id)
}

/// Whether an index has a key from `low` to `high` that is not of the row
/// `except_row_id`.
fn index_has_between<R: PageReader>(
    reader: &R,
    root: PageId,
    low: &[u8],
    high: &[u8],
    except_row_id: Option<RowId>,
) -> Result<bool, FerrousDBError> {
    let mut found = false;
    IndexBTree::for_each_from(reader, root, low, |key| {
        if key > high {
            return Ok::<_, FerrousDBError>(false);
        }
        found = Some(decode_index_entry_rowid(key)?) != except_row_id;
        Ok(!found)
    })?;
    Ok(found)
}

/// Returns `RowId`s matching `(low, high)` bounds in a single-column ascending `IndexBTree`.
pub(crate) fn index_find_range<R: PageReader>(
    reader: &R,
    root: PageId,
    bounds: &(Bound<DataType>, Bound<DataType>),
    descending: bool,
    limit: usize,
) -> Result<Vec<RowId>, FerrousDBError> {
    let low_key = match &bounds.0 {
        Bound::Unbounded => None,
        Bound::Included(v) => {
            let sv = to_storage_value(Some(v));
            Some(encode_index_prefix_low(&[(&sv, false)]))
        }
        Bound::Excluded(v) => {
            let sv = to_storage_value(Some(v));
            // Strictly greater than (v, i64::MAX): start after high and check > high.
            let mut k = encode_index_prefix_high(&[(&sv, false)]);
            // Append 0x00 to guarantee strict > high!
            k.push(0x00);
            Some(k)
        }
    };
    let high_key = match &bounds.1 {
        Bound::Unbounded => None,
        Bound::Included(v) => {
            let sv = to_storage_value(Some(v));
            Some(encode_index_prefix_high(&[(&sv, false)]))
        }
        Bound::Excluded(v) => {
            let sv = to_storage_value(Some(v));
            // Strictly less than (v, i64::MIN).
            let mut k = encode_index_prefix_low(&[(&sv, false)]);
            // Decrement big-endian key by 1 if possible; simplest exact bound:
            // check `< low` cleanly inside scan. Let's decrement byte-wise!
            if decrement_bytes(&mut k) {
                Some(k)
            } else {
                return Ok(Vec::new());
            }
        }
    };

    if let (Some(lo), Some(hi)) = (&low_key, &high_key) {
        if lo.as_slice() > hi.as_slice() {
            return Ok(Vec::new());
        }
    }

    index_scan_raw_range(
        reader,
        root,
        low_key.as_deref(),
        high_key.as_deref(),
        descending,
        limit,
    )
}

fn decrement_bytes(bytes: &mut [u8]) -> bool {
    for b in bytes.iter_mut().rev() {
        if *b > 0 {
            *b -= 1;
            return true;
        }
        *b = 0xFF;
    }
    false
}

pub(crate) fn index_scan_raw_range<R: PageReader>(
    reader: &R,
    root: PageId,
    low: Option<&[u8]>,
    high: Option<&[u8]>,
    descending: bool,
    limit: usize,
) -> Result<Vec<RowId>, FerrousDBError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    if !descending {
        let mut keys = IndexScan::new(reader, root, low)?;
        while out.len() < limit {
            let Some(key) = keys.next()? else {
                break;
            };
            if high.is_some_and(|high| key > high) {
                break;
            }
            out.push(decode_index_entry_rowid(key)?);
        }
    } else {
        let mut cur = match high {
            Some(hi) => IndexBTree::cursor_seek_le(reader, root, hi)?,
            None => IndexBTree::cursor_last(reader, root)?,
        };
        while out.len() < limit {
            let Some(k) = cur.current(reader)? else {
                break;
            };
            if let Some(lo) = low {
                if k.as_slice() < lo {
                    break;
                }
            }
            out.push(decode_index_entry_rowid(&k)?);
            cur.prev(reader)?;
        }
    }
    Ok(out)
}

pub(crate) fn place_has_no_nulls(place: &Place) -> bool {
    !place.has_null()
}

/// Rebuilds an `IndexBTree` from scratch by streaming all rows of `table`.
pub(crate) fn populate_named_index(
    tx: &mut PagedWriteTx,
    table: &TableMeta,
    index: &mut IndexMeta,
) -> Result<(), FerrousDBError> {
    let empty_table = table.empty_table();
    let empty_index = index.empty_index();
    let reader = IndexReader::of(&empty_index, &empty_table)?;
    let rows = table_scan_all(tx, table)?;
    let mut count = 0u64;
    let mut seen_unique: HashSet<Vec<u8>> = HashSet::new();
    for row in &rows {
        if let Some(place) = reader.place(row)? {
            if index.unique && place_has_no_nulls(&place) {
                let (lo, _) = encode_place_bounds(&place);
                if !seen_unique.insert(lo) {
                    return Err(FerrousDBError::ConstraintViolation(format!(
                        "UNIQUE constraint failed: {}",
                        index.name
                    )));
                }
            }
            let k = encode_place_key(&place, row.id);
            if tx.index_insert(&mut index.root_page, &k)? {
                count += 1;
            }
        }
    }
    index.entry_count = count;
    index.dirty = true;
    Ok(())
}

/// Rebuilds a derived PK/UNIQUE `IndexBTree` from scratch by streaming `table`.
pub(crate) fn populate_key_index(
    tx: &mut PagedWriteTx,
    table: &TableMeta,
    kidx: &mut IndexMeta,
) -> Result<(), FerrousDBError> {
    let rows = table_scan_all(tx, table)?;
    let mut count = 0u64;
    for row in &rows {
        if let Some(place) = key_place_for_row(&kidx.key_columns, row) {
            let k = encode_place_key(&place, row.id);
            if tx.index_insert(&mut kidx.root_page, &k)? {
                count += 1;
            }
        }
    }
    kidx.entry_count = count;
    kidx.dirty = true;
    Ok(())
}

/// Creates derived `IndexMeta` entries (and empty `IndexBTree`s) for every
/// `PRIMARY KEY` and `UNIQUE` constraint on `table`.
pub(crate) fn create_key_indexes_for_table(
    tx: &mut PagedWriteTx,
    table: &TableMeta,
) -> Result<Vec<IndexMeta>, FerrousDBError> {
    let mut key_cols_list: Vec<Vec<usize>> = Vec::new();
    let mut add = |cols: Vec<usize>| {
        if !cols.is_empty() && !key_cols_list.contains(&cols) {
            key_cols_list.push(cols);
        }
    };
    for (at, col) in table.schema.iter().enumerate() {
        if col
            .constraints
            .iter()
            .any(|c| matches!(c, Constraint::PrimaryKey | Constraint::Unique))
        {
            add(vec![at]);
        }
    }
    for tc in table.constraints.iter() {
        if let TableRule::Unique(names) | TableRule::PrimaryKey(names) = &tc.rule {
            if let Some(cols) = names
                .iter()
                .map(|n| table.position(n))
                .collect::<Option<Vec<usize>>>()
            {
                add(cols);
            }
        }
    }

    let mut out = Vec::with_capacity(key_cols_list.len());
    for cols in key_cols_list {
        let oid = tx.next_object_id();
        let root_page = tx.create_index_tree()?;
        let keys: Vec<IndexKey> = cols
            .iter()
            .map(|&c| IndexKey::column(&table.schema[c].name))
            .collect();
        let col_names: Vec<&str> = cols
            .iter()
            .map(|&c| table.schema[c].name.as_str())
            .collect();
        out.push(IndexMeta {
            def: Arc::new(IndexDef {
                object_id: oid,
                name: format!("__key_{}_{}", table.name, col_names.join("_")),
                table_name: table.name.clone(),
                keys,
                condition: None,
                index_type: IndexType::BTree,
                is_internal_key: true,
                unique: true,
                key_columns: cols,
                reader: Made::default(),
            }),
            root_page,
            entry_count: 0,
            dirty: true,
        });
    }
    Ok(out)
}

/// Runs physical verification over the entire paged database snapshot.
pub(crate) fn check_physical<R: PageReader>(
    reader: &R,
) -> Result<PhysicalIntegrityReport, FerrousDBError> {
    verify_physical_integrity(reader).map_err(Into::into)
}

/// [`check_physical`] inside a write transaction. Its `catalog` is written on
/// Page 1 only by [`CatalogState::flush`], at COMMIT: until then the trees it
/// made, dropped or moved are known to `catalog` alone, so the pages are
/// counted from it and not from what Page 1 still says.
pub(crate) fn check_physical_of<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
) -> Result<PhysicalIntegrityReport, FerrousDBError> {
    verify_physical_integrity_of(reader, catalog.objects()).map_err(Into::into)
}

// ===========================================================================
// Binary Catalog Meta Codecs (compact, versioned, zero JSON overhead)
// ===========================================================================

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_uvarint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

fn get_str(buf: &[u8], cur: &mut usize) -> Result<String, FerrousDBError> {
    let len = get_uvarint(buf, cur)? as usize;
    let end = cur
        .checked_add(len)
        .ok_or_else(|| StorageError::Corrupt("catalog string length overflow".into()))?;
    if end > buf.len() {
        return Err(StorageError::Corrupt("truncated catalog string".into()).into());
    }
    let s = std::str::from_utf8(&buf[*cur..end])
        .map_err(|_| StorageError::Corrupt("invalid UTF-8 in catalog string".into()))?
        .to_string();
    *cur = end;
    Ok(s)
}

fn get_byte(buf: &[u8], cur: &mut usize) -> Result<u8, FerrousDBError> {
    if *cur >= buf.len() {
        return Err(StorageError::Corrupt("truncated catalog byte".into()).into());
    }
    let b = buf[*cur];
    *cur += 1;
    Ok(b)
}

/// How many of something follow in a catalog entry. Each takes a byte or more, so a
/// count larger than what is left of the entry is not one that was written, and is
/// refused before room is made for that many: the count is whatever the file says.
fn get_count(buf: &[u8], cur: &mut usize) -> Result<usize, FerrousDBError> {
    let count = get_uvarint(buf, cur)?;
    let left = buf.len().saturating_sub(*cur);
    // Compared as it was read: it may not fit a `usize`.
    if count > left as u64 {
        return Err(StorageError::Corrupt(format!(
            "catalog count {count} is more than the {left} bytes left of its entry"
        ))
        .into());
    }
    Ok(count as usize)
}

fn put_action(out: &mut Vec<u8>, a: Action) {
    out.push(match a {
        Action::Refuse => 0,
        Action::Cascade => 1,
        Action::SetNull => 2,
    });
}

fn get_action(buf: &[u8], cur: &mut usize) -> Result<Action, FerrousDBError> {
    match get_byte(buf, cur)? {
        0 => Ok(Action::Refuse),
        1 => Ok(Action::Cascade),
        2 => Ok(Action::SetNull),
        other => Err(StorageError::Corrupt(format!("unknown FK action {other}")).into()),
    }
}

fn put_reference(out: &mut Vec<u8>, r: &Reference) {
    put_str(out, &r.table);
    put_str(out, &r.column);
    put_action(out, r.on_delete);
    put_action(out, r.on_update);
}

fn get_reference(buf: &[u8], cur: &mut usize) -> Result<Reference, FerrousDBError> {
    let table = get_str(buf, cur)?;
    let column = get_str(buf, cur)?;
    let on_delete = get_action(buf, cur)?;
    let on_update = get_action(buf, cur)?;
    Ok(Reference {
        table,
        column,
        on_delete,
        on_update,
    })
}

fn encode_table_meta(meta: &TableMeta) -> CatalogEntry {
    let stored = meta.stored.0.get_or_init(|| encode_table_def(&meta.def));
    let mut out = Vec::with_capacity(20 + stored.len());
    put_uvarint(&mut out, zigzag_encode(meta.next_id));
    put_uvarint(&mut out, meta.row_count);
    out.extend_from_slice(stored);
    CatalogEntry {
        object_id: meta.object_id,
        kind: CatalogKind::Table,
        name: meta.name.clone(),
        root_page: meta.root_page,
        meta_blob: out,
    }
}

/// The columns and the constraints of a table, as its entry of the catalog
/// ends.
fn encode_table_def(meta: &TableDef) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    put_uvarint(&mut out, meta.schema.len() as u64);
    for col in meta.schema.iter() {
        put_str(&mut out, &col.name);
        put_str(
            &mut out,
            canonical_type(&col.data_type).unwrap_or(&col.data_type),
        );
        put_uvarint(&mut out, col.constraints.len() as u64);
        for c in &col.constraints {
            match c {
                Constraint::NotNull => out.push(1),
                Constraint::Unique => out.push(2),
                Constraint::PrimaryKey => out.push(3),
                Constraint::ForeignKey(r) => {
                    out.push(4);
                    put_reference(&mut out, r);
                }
                Constraint::Check(expr) => {
                    out.push(5);
                    put_str(&mut out, expr);
                }
                Constraint::Default(val) => {
                    out.push(6);
                    let enc = encode_record(&[to_storage_value(Some(val))]);
                    put_uvarint(&mut out, enc.len() as u64);
                    out.extend_from_slice(&enc);
                }
                Constraint::DefaultExpression(expr) => {
                    out.push(7);
                    put_str(&mut out, expr);
                }
                Constraint::Generated(expr) => {
                    out.push(8);
                    put_str(&mut out, expr);
                }
                Constraint::Virtual(expr) => {
                    out.push(9);
                    put_str(&mut out, expr);
                }
                Constraint::AutoIncrement => out.push(10),
            }
        }
    }
    put_uvarint(&mut out, meta.constraints.len() as u64);
    for tc in meta.constraints.iter() {
        put_str(&mut out, tc.name.as_deref().unwrap_or_default());
        match &tc.rule {
            TableRule::Unique(cols) => {
                out.push(1);
                put_uvarint(&mut out, cols.len() as u64);
                for c in cols {
                    put_str(&mut out, c);
                }
            }
            TableRule::Check(cond) => {
                out.push(2);
                put_str(&mut out, cond);
            }
            TableRule::ForeignKey(col, r) => {
                out.push(3);
                put_str(&mut out, col);
                put_reference(&mut out, r);
            }
            TableRule::PrimaryKey(cols) => {
                out.push(4);
                put_uvarint(&mut out, cols.len() as u64);
                for c in cols {
                    put_str(&mut out, c);
                }
            }
        }
    }
    out
}

fn decode_table_meta(entry: CatalogEntry) -> Result<TableMeta, FerrousDBError> {
    let b = &entry.meta_blob;
    let mut cur = 0usize;
    let next_id = zigzag_decode(get_uvarint(b, &mut cur)?);
    let row_count = get_uvarint(b, &mut cur)?;
    let col_count = get_count(b, &mut cur)?;
    let mut schema = Vec::with_capacity(col_count);
    for _ in 0..col_count {
        let name = get_str(b, &mut cur)?;
        let data_type = get_str(b, &mut cur)?;
        let c_count = get_count(b, &mut cur)?;
        let mut constraints = Vec::with_capacity(c_count);
        for _ in 0..c_count {
            let tag = get_byte(b, &mut cur)?;
            let c = match tag {
                1 => Constraint::NotNull,
                2 => Constraint::Unique,
                3 => Constraint::PrimaryKey,
                4 => Constraint::ForeignKey(get_reference(b, &mut cur)?),
                5 => Constraint::Check(get_str(b, &mut cur)?),
                6 => {
                    let len = get_uvarint(b, &mut cur)?;
                    let end = usize::try_from(len)
                        .ok()
                        .and_then(|len| cur.checked_add(len))
                        .filter(|&end| end <= b.len())
                        .ok_or_else(|| StorageError::Corrupt("truncated default value".into()))?;
                    let mut vals = decode_record(&b[cur..end])?;
                    cur = end;
                    let sv = vals
                        .pop()
                        .ok_or_else(|| StorageError::Corrupt("empty default value".into()))?;
                    let dt = from_storage_value(sv)?
                        .ok_or_else(|| StorageError::Corrupt("null default value".into()))?;
                    Constraint::Default(dt)
                }
                7 => Constraint::DefaultExpression(get_str(b, &mut cur)?),
                8 => Constraint::Generated(get_str(b, &mut cur)?),
                9 => Constraint::Virtual(get_str(b, &mut cur)?),
                10 => Constraint::AutoIncrement,
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unknown column constraint tag {other}"
                    ))
                    .into());
                }
            };
            constraints.push(c);
        }
        schema.push(ColumnSchema {
            name,
            data_type,
            constraints,
        });
    }
    let tc_count = get_count(b, &mut cur)?;
    let mut constraints = Vec::with_capacity(tc_count);
    for _ in 0..tc_count {
        let name = get_str(b, &mut cur)?;
        let name = (!name.is_empty()).then_some(name);
        let tag = get_byte(b, &mut cur)?;
        let rule = match tag {
            1 => {
                let n = get_count(b, &mut cur)?;
                let mut cols = Vec::with_capacity(n);
                for _ in 0..n {
                    cols.push(get_str(b, &mut cur)?);
                }
                TableRule::Unique(cols)
            }
            2 => TableRule::Check(get_str(b, &mut cur)?),
            3 => {
                let col = get_str(b, &mut cur)?;
                let r = get_reference(b, &mut cur)?;
                TableRule::ForeignKey(col, r)
            }
            4 => {
                let n = get_count(b, &mut cur)?;
                let mut cols = Vec::with_capacity(n);
                for _ in 0..n {
                    cols.push(get_str(b, &mut cur)?);
                }
                TableRule::PrimaryKey(cols)
            }
            other => {
                return Err(
                    StorageError::Corrupt(format!("unknown table constraint tag {other}")).into(),
                );
            }
        };
        constraints.push(TableConstraint { name, rule });
    }
    Ok(TableMeta {
        def: Arc::new(TableDef {
            object_id: entry.object_id,
            name: entry.name,
            schema,
            constraints,
            shell: Made::default(),
            stored: Made::default(),
            defaults: Made::default(),
            generated: Made::default(),
            other_ids: Made::default(),
        }),
        root_page: entry.root_page,
        next_id,
        row_count,
        dirty: false,
        rows_changed: false,
    })
}

fn encode_index_meta(meta: &IndexMeta) -> CatalogEntry {
    let mut out = Vec::with_capacity(64);
    put_str(&mut out, &meta.table_name);
    out.push(match meta.index_type {
        IndexType::BTree => 1,
        IndexType::Hash => 2,
    });
    let flags = u8::from(meta.is_internal_key) | (u8::from(meta.unique) << 1);
    out.push(flags);
    put_uvarint(&mut out, meta.entry_count);
    put_uvarint(&mut out, meta.key_columns.len() as u64);
    for &c in &meta.key_columns {
        put_uvarint(&mut out, c as u64);
    }
    put_uvarint(&mut out, meta.keys.len() as u64);
    for k in &meta.keys {
        let (tag, text) = match &k.on {
            IndexedValue::Column(s) => (0u8, s.as_str()),
            IndexedValue::Expression(s) => (2u8, s.as_str()),
        };
        out.push(tag + u8::from(k.descending));
        put_str(&mut out, text);
    }
    put_str(&mut out, meta.condition.as_deref().unwrap_or_default());
    CatalogEntry {
        object_id: meta.object_id,
        kind: CatalogKind::Index,
        name: meta.name.clone(),
        root_page: meta.root_page,
        meta_blob: out,
    }
}

fn decode_index_meta(entry: CatalogEntry) -> Result<IndexMeta, FerrousDBError> {
    let b = &entry.meta_blob;
    let mut cur = 0usize;
    let table_name = get_str(b, &mut cur)?;
    let index_type = match get_byte(b, &mut cur)? {
        1 => IndexType::BTree,
        2 => IndexType::Hash,
        other => {
            return Err(StorageError::Corrupt(format!("unknown index type {other}")).into());
        }
    };
    let flags = get_byte(b, &mut cur)?;
    let is_internal_key = (flags & 1) != 0;
    let unique = (flags & 2) != 0 || is_internal_key;
    let entry_count = get_uvarint(b, &mut cur)?;
    let kc_len = get_count(b, &mut cur)?;
    let mut key_columns = Vec::with_capacity(kc_len);
    for _ in 0..kc_len {
        key_columns.push(get_uvarint(b, &mut cur)? as usize);
    }
    let k_len = get_count(b, &mut cur)?;
    let mut keys = Vec::with_capacity(k_len);
    for _ in 0..k_len {
        let tag = get_byte(b, &mut cur)?;
        let text = get_str(b, &mut cur)?;
        let descending = (tag & 1) != 0;
        let on = match tag >> 1 {
            0 => IndexedValue::Column(text),
            1 => IndexedValue::Expression(text),
            _ => {
                return Err(StorageError::Corrupt(format!("unknown index key tag {tag}")).into());
            }
        };
        keys.push(IndexKey { on, descending });
    }
    let cond = get_str(b, &mut cur)?;
    let condition = (!cond.is_empty()).then_some(cond);
    Ok(IndexMeta {
        def: Arc::new(IndexDef {
            object_id: entry.object_id,
            name: entry.name,
            table_name,
            keys,
            condition,
            index_type,
            is_internal_key,
            unique,
            key_columns,
            reader: Made::default(),
        }),
        root_page: entry.root_page,
        entry_count,
        dirty: false,
    })
}

fn encode_view_meta(meta: &ViewMeta) -> CatalogEntry {
    let mut out = Vec::with_capacity(64);
    put_uvarint(&mut out, meta.view.columns.len() as u64);
    for col in &meta.view.columns {
        put_str(&mut out, col);
    }
    put_str(&mut out, &meta.view.query);
    CatalogEntry {
        object_id: meta.object_id,
        kind: CatalogKind::View,
        name: meta.view.name.clone(),
        root_page: NO_PAGE,
        meta_blob: out,
    }
}

fn decode_view_meta(entry: CatalogEntry) -> Result<ViewMeta, FerrousDBError> {
    let b = &entry.meta_blob;
    let mut cur = 0usize;
    let n = get_count(b, &mut cur)?;
    let mut columns = Vec::with_capacity(n);
    for _ in 0..n {
        columns.push(get_str(b, &mut cur)?);
    }
    let query = get_str(b, &mut cur)?;
    Ok(ViewMeta {
        object_id: entry.object_id,
        view: View {
            name: entry.name,
            columns,
            query,
        },
        dirty: false,
    })
}

fn encode_trigger_meta(meta: &TriggerMeta) -> CatalogEntry {
    let mut out = Vec::with_capacity(64);
    put_str(&mut out, &meta.trigger.table);
    match &meta.trigger.event {
        TriggerEvent::Insert => {
            out.push(1);
            put_uvarint(&mut out, 0);
        }
        TriggerEvent::Update(cols) => {
            out.push(2);
            put_uvarint(&mut out, cols.len() as u64);
            for c in cols {
                put_str(&mut out, c);
            }
        }
        TriggerEvent::Delete => {
            out.push(3);
            put_uvarint(&mut out, 0);
        }
    }
    put_uvarint(&mut out, meta.trigger.body.len() as u64);
    for stmt in &meta.trigger.body {
        put_str(&mut out, stmt);
    }
    put_str(
        &mut out,
        meta.trigger.condition.as_deref().unwrap_or_default(),
    );
    CatalogEntry {
        object_id: meta.object_id,
        kind: CatalogKind::Trigger,
        name: meta.trigger.name.clone(),
        root_page: NO_PAGE,
        meta_blob: out,
    }
}

fn decode_trigger_meta(entry: CatalogEntry) -> Result<TriggerMeta, FerrousDBError> {
    let b = &entry.meta_blob;
    let mut cur = 0usize;
    let table = get_str(b, &mut cur)?;
    let kind = get_byte(b, &mut cur)?;
    let col_n = get_count(b, &mut cur)?;
    let mut cols = Vec::with_capacity(col_n);
    for _ in 0..col_n {
        cols.push(get_str(b, &mut cur)?);
    }
    let event = match kind {
        1 => TriggerEvent::Insert,
        2 => TriggerEvent::Update(cols),
        3 => TriggerEvent::Delete,
        other => {
            return Err(StorageError::Corrupt(format!("unknown trigger event {other}")).into());
        }
    };
    let stmt_n = get_count(b, &mut cur)?;
    let mut body = Vec::with_capacity(stmt_n);
    for _ in 0..stmt_n {
        body.push(get_str(b, &mut cur)?);
    }
    let cond = get_str(b, &mut cur)?;
    let condition = (!cond.is_empty()).then_some(cond);
    Ok(TriggerMeta {
        object_id: entry.object_id,
        trigger: Trigger {
            name: entry.name,
            table,
            event,
            condition,
            body,
        },
        dirty: false,
    })
}

// ===========================================================================
// Deterministic FerrousDB <-> Format v2 Paged Conversion
// ===========================================================================

/// Serializes an in-memory [`FerrousDB`] deterministically into Format v2
/// paged bytes. Equal databases always produce byte-for-byte identical output.
pub(crate) fn encode_ferrous_db_v2(db: &FerrousDB) -> Result<Vec<u8>, FerrousDBError> {
    let mut table_names: Vec<&str> = db.tables.keys().map(String::as_str).collect();
    table_names.sort_unstable();

    for &name in &table_names {
        let table = &db.tables[name];
        let mut prev_id = 0i64;
        for row in &table.rows {
            if row.id <= prev_id || row.id >= table.next_id {
                return Err(FerrousDBError::CorruptDatabase {
                    path: name.to_string(),
                    reason: format!(
                        "table '{name}' has out-of-order or invalid row id {}",
                        row.id
                    ),
                });
            }
            if row.values.len() != table.schema.len() {
                return Err(FerrousDBError::CorruptDatabase {
                    path: name.to_string(),
                    reason: format!(
                        "table '{name}' row {} has {} values, expected {}",
                        row.id,
                        row.values.len(),
                        table.schema.len()
                    ),
                });
            }
            prev_id = row.id;
        }
    }

    let backend = PagedBackend::open_memory(OpenOptions::default())?;
    let mut tx = backend.begin_write()?;
    let mut cat = CatalogState::load(&tx)?;

    for &name in &table_names {
        let table = &db.tables[name];
        let oid = tx.next_object_id();
        let mut root_page = tx.create_table_tree()?;
        for row in &table.rows {
            let encoded = encode_table_row(&table.schema, row);
            tx.table_put(&mut root_page, row.id, &encoded)?;
        }
        let meta = TableMeta {
            def: Arc::new(TableDef {
                object_id: oid,
                name: name.to_string(),
                schema: table.schema.clone(),
                constraints: table.constraints.clone(),
                shell: Made::default(),
                stored: Made::default(),
                defaults: Made::default(),
                generated: Made::default(),
                other_ids: Made::default(),
            }),
            root_page,
            next_id: table.next_id,
            row_count: table.rows.len() as u64,
            dirty: true,
            rows_changed: false,
        };
        let mut kidxs = create_key_indexes_for_table(&mut tx, &meta)?;
        for kidx in &mut kidxs {
            for row in &table.rows {
                if let Some(place) = key_place_for_row(&kidx.key_columns, row) {
                    let key = encode_place_key(&place, row.id);
                    tx.index_insert(&mut kidx.root_page, &key)?;
                    kidx.entry_count += 1;
                }
            }
        }
        for kidx in kidxs {
            cat.key_indexes.insert(kidx.object_id, kidx);
        }
        cat.tables.insert(name.to_string(), meta);
    }

    let mut index_names: Vec<&str> = db.indexes.keys().map(String::as_str).collect();
    index_names.sort_unstable();
    for &name in &index_names {
        let idx = &db.indexes[name];
        let oid = tx.next_object_id();
        let mut root_page = tx.create_index_tree()?;
        let mut entry_count = 0u64;
        if let Some(table) = db.tables.get(idx.table_name()) {
            if let Ok(reader) = IndexReader::of(idx, table) {
                for row in &table.rows {
                    if let Ok(Some(place)) = reader.place(row) {
                        let key = encode_place_key(&place, row.id);
                        tx.index_insert(&mut root_page, &key)?;
                        entry_count += 1;
                    }
                }
            }
        }
        let meta = IndexMeta {
            def: Arc::new(IndexDef {
                object_id: oid,
                name: name.to_string(),
                table_name: idx.table_name().to_string(),
                index_type: *idx.index_type(),
                keys: idx.keys().to_vec(),
                condition: idx.condition().map(ToString::to_string),
                is_internal_key: false,
                unique: idx.is_unique(),
                key_columns: Vec::new(),
                reader: Made::default(),
            }),
            root_page,
            entry_count,
            dirty: true,
        };
        cat.indexes.insert(name.to_string(), meta);
    }

    let mut view_names: Vec<&str> = db.views.keys().map(String::as_str).collect();
    view_names.sort_unstable();
    for &name in &view_names {
        let oid = tx.next_object_id();
        cat.views.insert(
            name.to_string(),
            ViewMeta {
                object_id: oid,
                view: db.views[name].clone(),
                dirty: true,
            },
        );
    }

    let mut trigger_names: Vec<&str> = db.triggers.keys().map(String::as_str).collect();
    trigger_names.sort_unstable();
    for &name in &trigger_names {
        let oid = tx.next_object_id();
        let mut trig = db.triggers[name].clone();
        trig.name = name.to_string();
        cat.triggers.insert(
            name.to_string(),
            TriggerMeta {
                object_id: oid,
                trigger: trig,
                dirty: true,
            },
        );
    }

    cat.flush(&mut tx)?;
    tx.commit()?;
    backend.to_bytes()
}

/// Materializes a complete [`FerrousDB`] snapshot from any validated
/// [`PageReader`] (used by both [`decode_ferrous_db_v2`] and WAL replay).
pub(crate) fn materialize_all_from_reader<R: PageReader>(
    reader: &R,
    path: &str,
) -> Result<FerrousDB, FerrousDBError> {
    let map_err = |err: FerrousDBError| match err {
        FerrousDBError::CorruptDatabase { reason, .. } => FerrousDBError::CorruptDatabase {
            path: path.to_string(),
            reason,
        },
        other => FerrousDBError::CorruptDatabase {
            path: path.to_string(),
            reason: other.to_string(),
        },
    };
    let cat = CatalogState::load(reader).map_err(map_err)?;
    let mut db = FerrousDB::in_memory();

    for (name, meta) in cat.tables.iter() {
        let mut table = meta.empty_table();
        let rows = table_scan_all(reader, meta).map_err(map_err)?;
        table.rows = rows;
        table.next_id = meta.next_id;
        table.rebuild_keys();
        db.tables.insert(name.clone(), table);
    }

    for (name, meta) in cat.indexes.iter() {
        let mut idx = meta.empty_index();
        if let Some(table) = db.tables.get(&meta.table_name) {
            idx.rebuild(table);
        }
        db.indexes.insert(name.clone(), idx);
    }

    for (name, meta) in &cat.views {
        db.views.insert(name.clone(), meta.view.clone());
    }

    for (name, meta) in &cat.triggers {
        db.triggers.insert(name.clone(), meta.trigger.clone());
    }

    Ok(db)
}

/// Decodes Format v2 paged bytes into an in-memory [`FerrousDB`], validating
/// header version, exact byte length, every page CRC-32C, and B+Tree structure.
pub(crate) fn decode_ferrous_db_v2(
    bytes: &[u8],
    path: impl ToString,
) -> Result<FerrousDB, FerrousDBError> {
    let path_str = path.to_string();
    let corrupt = |reason: String| FerrousDBError::CorruptDatabase {
        path: path_str.clone(),
        reason,
    };

    let header = DbHeader::decode(bytes).map_err(|err| match err {
        StorageError::UnsupportedVersion { found, supported } if found > supported => {
            FerrousDBError::NewerDatabase {
                path: path_str.clone(),
                version: found,
            }
        }
        other => corrupt(other.to_string()),
    })?;

    let expected_len = (header.total_pages as usize).checked_mul(header.page_size as usize);
    if expected_len != Some(bytes.len()) {
        return Err(corrupt(format!(
            "file length {} does not match header page count {} (page size {})",
            bytes.len(),
            header.total_pages,
            header.page_size
        )));
    }

    let opts = OpenOptions {
        read_only: true,
        ..OpenOptions::default()
    };
    let backend = PagedBackend::open_memory_bytes(bytes.to_vec(), opts)
        .map_err(|e| corrupt(e.to_string()))?;
    let view = backend.begin_read().map_err(|e| corrupt(e.to_string()))?;
    check_physical(&view).map_err(|e| corrupt(e.to_string()))?;
    materialize_all_from_reader(&view, &path_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paged_catalog_rows_and_indexes_roundtrip() {
        let backend = PagedBackend::open_memory(OpenOptions::default()).unwrap();
        let mut tx = backend.begin_write().unwrap();
        let mut cat = CatalogState::load(&tx).unwrap();

        let t_oid = tx.next_object_id();
        let t_root = tx.create_table_tree().unwrap();
        let mut table = TableMeta {
            def: Arc::new(TableDef {
                object_id: t_oid,
                name: "items".into(),
                schema: vec![
                    ColumnSchema::with_constraints(
                        "id".into(),
                        "INTEGER".into(),
                        vec![Constraint::PrimaryKey],
                    ),
                    ColumnSchema::new("name".into(), "TEXT".into()),
                ],
                constraints: Vec::new(),
                shell: Made::default(),
                stored: Made::default(),
                defaults: Made::default(),
                generated: Made::default(),
                other_ids: Made::default(),
            }),
            root_page: t_root,
            next_id: 1,
            row_count: 0,
            dirty: true,
            rows_changed: false,
        };
        let mut kidxs = create_key_indexes_for_table(&mut tx, &table).unwrap();
        let mut pk_idx = kidxs.pop().unwrap();

        for i in 1..=50i64 {
            let row = Row {
                id: i,
                values: vec![
                    Some(DataType::Integer(i * 10)),
                    Some(DataType::Text(format!("item-{i}"))),
                ],
            };
            let bytes = encode_table_row(&table.schema, &row);
            tx.table_put(&mut table.root_page, row.id, &bytes).unwrap();
            let place = key_place_for_row(&pk_idx.key_columns, &row).unwrap();
            let key = encode_place_key(&place, row.id);
            tx.index_insert(&mut pk_idx.root_page, &key).unwrap();
            table.next_id = i + 1;
            table.row_count += 1;
            pk_idx.entry_count += 1;
        }
        cat.tables.insert(table.name.clone(), table);
        cat.key_indexes.insert(pk_idx.object_id, pk_idx);
        cat.flush(&mut tx).unwrap();
        tx.commit().unwrap();

        // Read back through a fresh ReadView and verify physical integrity!
        let view = backend.begin_read().unwrap();
        let report = check_physical(&view).unwrap();
        assert_eq!(report.catalog_entries, 2);
        let loaded = CatalogState::load(&view).unwrap();
        let t = &loaded.tables["items"];
        assert_eq!(t.row_count, 50);
        let pk = loaded.key_index_on("items", &[0]).unwrap();
        let found = index_find_eq(&view, pk.root_page, &DataType::Integer(250)).unwrap();
        assert_eq!(found, vec![25]);
        let row = table_get_row(&view, t, 25).unwrap().unwrap();
        assert_eq!(row.get(1), Some(&DataType::Text("item-25".into())));
    }

    /// Reads a catalog entry of `kind` whose bytes are `blob`, as a file gives them.
    fn read_entry(kind: CatalogKind, blob: Vec<u8>) -> Result<(), FerrousDBError> {
        let entry = CatalogEntry {
            object_id: 1,
            kind,
            name: "x".into(),
            root_page: NO_PAGE,
            meta_blob: blob,
        };
        match kind {
            CatalogKind::Table => decode_table_meta(entry).map(drop),
            CatalogKind::Index => decode_index_meta(entry).map(drop),
            CatalogKind::View => decode_view_meta(entry).map(drop),
            CatalogKind::Trigger => decode_trigger_meta(entry).map(drop),
            other => unreachable!("an entry of kind {other:?} is not read here"),
        }
    }

    /// Each place where a catalog entry says how many of something follow, or how
    /// many bytes: what it is, the kind of the entry, and the bytes before it.
    fn before_each_count() -> Vec<(&'static str, CatalogKind, Vec<u8>)> {
        /// A number, a text or a byte of an entry.
        enum Piece {
            N(u64),
            S(&'static str),
            B(u8),
        }
        use Piece::{B, N, S};
        fn bytes(pieces: &[Piece]) -> Vec<u8> {
            let mut out = Vec::new();
            for piece in pieces {
                match piece {
                    N(v) => put_uvarint(&mut out, *v),
                    S(v) => put_str(&mut out, v),
                    B(v) => out.push(*v),
                }
            }
            out
        }
        use CatalogKind::{Index, Table, Trigger, View};
        // A table starts with its next id and its count of rows, an index with its
        // table, its type, its flags and its count of entries, and a trigger with its
        // table and its event.
        vec![
            ("the columns of a table", Table, bytes(&[N(0), N(0)])),
            (
                "the constraints of a column",
                Table,
                bytes(&[N(0), N(0), N(1), S("a"), S("INTEGER")]),
            ),
            (
                "the bytes of a default value",
                Table,
                bytes(&[N(0), N(0), N(1), S("a"), S("INTEGER"), N(1), B(6)]),
            ),
            (
                "the constraints of a table",
                Table,
                bytes(&[N(0), N(0), N(0)]),
            ),
            (
                "the columns of a UNIQUE",
                Table,
                bytes(&[N(0), N(0), N(0), N(1), S(""), B(1)]),
            ),
            (
                "the columns of a PRIMARY KEY",
                Table,
                bytes(&[N(0), N(0), N(0), N(1), S(""), B(4)]),
            ),
            (
                "the key columns of an index",
                Index,
                bytes(&[S("t"), B(1), B(0), N(0)]),
            ),
            (
                "the keys of an index",
                Index,
                bytes(&[S("t"), B(1), B(0), N(0), N(0)]),
            ),
            ("the columns of a view", View, Vec::new()),
            ("the columns of a trigger", Trigger, bytes(&[S("t"), B(2)])),
            (
                "the statements of a trigger",
                Trigger,
                bytes(&[S("t"), B(1), N(0)]),
            ),
        ]
    }

    #[test]
    fn a_count_that_its_catalog_entry_cannot_hold_is_refused() {
        // The largest first: room for that many cannot even be asked for, so before
        // the count was looked at this was a panic and not the end of the process.
        for count in [u64::MAX, 1 << 40, 1 << 20, 3] {
            for (what, kind, mut blob) in before_each_count() {
                put_uvarint(&mut blob, count);
                // Fewer bytes follow than the count says, whatever it counts.
                blob.extend_from_slice(&[0, 0]);
                let err = read_entry(kind, blob)
                    .expect_err(&format!("{count} for {what} was read from two bytes"));
                assert!(
                    matches!(err, FerrousDBError::CorruptDatabase { .. }),
                    "{count} for {what}: {err}"
                );
            }
        }
    }

    #[test]
    fn a_count_that_its_catalog_entry_holds_is_read() {
        // Three columns of a view with the shortest names there are, then its query.
        let entry = CatalogEntry {
            object_id: 1,
            kind: CatalogKind::View,
            name: "v".into(),
            root_page: NO_PAGE,
            meta_blob: vec![3, 0, 0, 0, 0],
        };
        let view = decode_view_meta(entry).unwrap().view;
        assert_eq!(view.columns, vec![String::new(); 3]);

        // Each of these is as short as what it counts can be, and is all that is left.
        let table = [0, 0, 0, 1, 0, 1, 2, 0, 0];
        let entry = CatalogEntry {
            object_id: 1,
            kind: CatalogKind::Table,
            name: "t".into(),
            root_page: NO_PAGE,
            meta_blob: table.to_vec(),
        };
        let table = decode_table_meta(entry).unwrap();
        assert_eq!(
            table.constraints[0].rule,
            TableRule::Unique(vec![String::new(); 2])
        );
    }
}
