//! Page-level Copy-on-Write (CoW) overlay VFS for $O(\text{dirty pages})$
//! database branching.
//!
//! [`CowOverlayVfs`] presents a writable database backed by an immutable base
//! database file (`base_path`) and a sparse per-branch delta file (`delta_path`).
//! Reads check the delta page table first and fall back to the base file; writes
//! touch only modified 4 KiB pages in the delta file, keeping creation and
//! branching $O(1)$ regardless of base database size.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use crate::{
    checksum::crc32c,
    page::DEFAULT_PAGE_SIZE,
    vfs::{DynVfsBackend, OpenFlags, OsVfs, Vfs, VfsFile},
};

const DELTA_MAGIC: &[u8; 8] = b"FDBDELTA";
const DELTA_HEADER_LEN: u64 = 32;
const DELTA_ENTRY_HDR_LEN: u64 = 16;

/// Persistent page-level CoW overlay implementing [`DynVfsBackend`].
///
/// The logical database path (`logical_path`) is backed by `base_path` (read-only)
/// plus `delta_path` (sparse modified 4 KiB pages). Sidecar files such as WAL
/// (`<logical>.wal`) are redirected beside `delta_path` so concurrent CoW branches
/// sharing the same base file never collide.
pub struct CowOverlayVfs {
    logical_path: PathBuf,
    base_path: PathBuf,
    delta_path: PathBuf,
    wal_dir: PathBuf,
    wal_stem: String,
    page_size: usize,
    state: Arc<RwLock<OverlayState>>,
    base_file: Arc<<OsVfs as Vfs>::File>,
    delta_file: Arc<<OsVfs as Vfs>::File>,
}

struct OverlayState {
    logical_size: u64,
    /// Maps logical `page_index` (0-based) -> byte offset of the 4 KiB page
    /// data inside `delta_path`.
    pages: HashMap<u64, u64>,
    next_write_offset: u64,
}

impl CowOverlayVfs {
    /// Opens or creates a page-level CoW overlay backed by immutable `base_path`
    /// and sparse `delta_path`.
    ///
    /// `logical_path` is the path passed to `Database::open_with_vfs(...)`.
    pub fn open(
        logical_path: impl AsRef<Path>,
        base_path: impl AsRef<Path>,
        delta_path: impl AsRef<Path>,
    ) -> io::Result<Arc<Self>> {
        let logical_path = logical_path.as_ref().to_path_buf();
        let base_path = base_path.as_ref().to_path_buf();
        let delta_path = delta_path.as_ref().to_path_buf();

        if let Some(parent) = delta_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let base_file = OsVfs.open(&base_path, OpenFlags::READ_ONLY)?;
        let base_size = base_file.file_size()?;
        let delta_file = OsVfs.open(&delta_path, OpenFlags::READ_WRITE_CREATE)?;
        let delta_size = delta_file.file_size()?;

        let page_size = DEFAULT_PAGE_SIZE;
        let state = if delta_size < DELTA_HEADER_LEN {
            // Initialize fresh delta file header.
            let mut hdr = [0u8; DELTA_HEADER_LEN as usize];
            hdr[0..8].copy_from_slice(DELTA_MAGIC);
            hdr[8..12].copy_from_slice(&1u32.to_le_bytes());
            hdr[12..16].copy_from_slice(&(page_size as u32).to_le_bytes());
            hdr[16..24].copy_from_slice(&base_size.to_le_bytes());
            delta_file.write_all_at(0, &hdr)?;
            delta_file.sync_all()?;
            OverlayState {
                logical_size: base_size,
                pages: HashMap::new(),
                next_write_offset: DELTA_HEADER_LEN,
            }
        } else {
            // Load existing delta header + page index.
            let mut hdr = [0u8; DELTA_HEADER_LEN as usize];
            delta_file.read_exact_at(0, &mut hdr)?;
            if &hdr[0..8] != DELTA_MAGIC {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid CoW delta file magic",
                ));
            }
            let logical_size = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
            let mut pages = HashMap::new();
            let stride = DELTA_ENTRY_HDR_LEN + page_size as u64;
            let mut off = DELTA_HEADER_LEN;
            let mut entry_hdr = [0u8; DELTA_ENTRY_HDR_LEN as usize];
            let mut page_buf = vec![0u8; page_size];
            while off + stride <= delta_size {
                delta_file.read_exact_at(off, &mut entry_hdr)?;
                if &entry_hdr[0..4] != b"PG4K" {
                    break;
                }
                let page_idx = u64::from_le_bytes(entry_hdr[4..12].try_into().unwrap());
                let expected_crc = u32::from_le_bytes(entry_hdr[12..16].try_into().unwrap());
                let data_off = off + DELTA_ENTRY_HDR_LEN;
                delta_file.read_exact_at(data_off, &mut page_buf)?;
                if crc32c(&page_buf) != expected_crc {
                    // Ignore torn tail entry cleanly.
                    break;
                }
                pages.insert(page_idx, data_off);
                off += stride;
            }
            OverlayState {
                logical_size,
                pages,
                next_write_offset: off,
            }
        };

        let wal_dir = delta_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let wal_stem = delta_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("branch")
            .to_string();

        Ok(Arc::new(Self {
            logical_path,
            base_path,
            delta_path,
            wal_dir,
            wal_stem,
            page_size,
            state: Arc::new(RwLock::new(state)),
            base_file: Arc::new(base_file),
            delta_file: Arc::new(delta_file),
        }))
    }

    /// Number of 4 KiB pages currently overridden in the delta file.
    pub fn dirty_page_count(&self) -> usize {
        self.state.read().unwrap().pages.len()
    }

    /// Size of the sparse delta file in bytes.
    pub fn delta_bytes(&self) -> io::Result<u64> {
        self.delta_file.file_size()
    }

    /// Size of the immutable base file in bytes.
    pub fn base_bytes(&self) -> io::Result<u64> {
        self.base_file.file_size()
    }

    /// Path to the sparse delta file.
    pub fn delta_path(&self) -> &Path {
        &self.delta_path
    }

    /// Path to the immutable base file.
    pub fn base_path(&self) -> &Path {
        &self.base_path
    }

    fn redirect_sidecar(&self, path: &Path) -> PathBuf {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("sidecar");
        self.wal_dir.join(format!("{}.{name}", self.wal_stem))
    }

    fn is_main_db(&self, path: &Path) -> bool {
        path == self.logical_path
    }
}

impl DynVfsBackend for CowOverlayVfs {
    fn open(&self, path: &Path, flags: OpenFlags) -> io::Result<Box<dyn VfsFile>> {
        if self.is_main_db(path) {
            return Ok(Box::new(CowOverlayFile {
                page_size: self.page_size,
                state: Arc::clone(&self.state),
                base_file: Arc::clone(&self.base_file),
                delta_file: Arc::clone(&self.delta_file),
                read_only: !flags.write,
            }));
        }
        let target = self.redirect_sidecar(path);
        let f = OsVfs.open(&target, flags)?;
        Ok(Box::new(f))
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        if self.is_main_db(path) {
            let mut st = self.state.write().unwrap();
            st.pages.clear();
            st.logical_size = 0;
            st.next_write_offset = DELTA_HEADER_LEN;
            return Ok(());
        }
        let target = self.redirect_sidecar(path);
        OsVfs.delete(&target)
    }

    fn exists(&self, path: &Path) -> bool {
        if self.is_main_db(path) {
            return true;
        }
        self.redirect_sidecar(path).exists()
    }

    fn sync_dir(&self, _path: &Path) -> io::Result<()> {
        OsVfs.sync_dir(&self.wal_dir)
    }
}

struct CowOverlayFile {
    page_size: usize,
    state: Arc<RwLock<OverlayState>>,
    base_file: Arc<<OsVfs as Vfs>::File>,
    delta_file: Arc<<OsVfs as Vfs>::File>,
    read_only: bool,
}

impl CowOverlayFile {
    fn read_logical_page(
        &self,
        st: &OverlayState,
        page_idx: u64,
        out: &mut [u8],
    ) -> io::Result<()> {
        debug_assert_eq!(out.len(), self.page_size);
        if let Some(&delta_off) = st.pages.get(&page_idx) {
            return self.delta_file.read_exact_at(delta_off, out);
        }
        let base_off = page_idx * self.page_size as u64;
        let base_size = self.base_file.file_size()?;
        if base_off >= base_size {
            out.fill(0);
            return Ok(());
        }
        let avail = (base_size - base_off).min(self.page_size as u64) as usize;
        if avail < self.page_size {
            out.fill(0);
        }
        self.base_file.read_exact_at(base_off, &mut out[..avail])
    }

    fn write_header_size(&self, logical_size: u64) -> io::Result<()> {
        self.delta_file
            .write_all_at(16, &logical_size.to_le_bytes())
    }
}

impl VfsFile for CowOverlayFile {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let st = self.state.read().unwrap();
        let end = offset.saturating_add(buf.len() as u64);
        if end > st.logical_size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past end of CoW overlay file",
            ));
        }
        let ps = self.page_size as u64;
        let mut page_buf = vec![0u8; self.page_size];
        let mut pos = 0usize;
        let mut cur_off = offset;
        while pos < buf.len() {
            let page_idx = cur_off / ps;
            let in_page = (cur_off % ps) as usize;
            let take = (self.page_size - in_page).min(buf.len() - pos);
            self.read_logical_page(&st, page_idx, &mut page_buf)?;
            buf[pos..pos + take].copy_from_slice(&page_buf[in_page..in_page + take]);
            pos += take;
            cur_off += take as u64;
        }
        Ok(())
    }

    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "CoW overlay opened read-only",
            ));
        }
        let mut st = self.state.write().unwrap();
        let ps = self.page_size as u64;
        let mut page_buf = vec![0u8; self.page_size];
        let mut pos = 0usize;
        let mut cur_off = offset;
        while pos < buf.len() {
            let page_idx = cur_off / ps;
            let in_page = (cur_off % ps) as usize;
            let take = (self.page_size - in_page).min(buf.len() - pos);
            if in_page != 0 || take != self.page_size {
                self.read_logical_page(&st, page_idx, &mut page_buf)?;
            }
            page_buf[in_page..in_page + take].copy_from_slice(&buf[pos..pos + take]);

            let checksum = crc32c(&page_buf);
            if let Some(&existing_data_off) = st.pages.get(&page_idx) {
                let hdr_off = existing_data_off - DELTA_ENTRY_HDR_LEN;
                let mut entry_hdr = [0u8; DELTA_ENTRY_HDR_LEN as usize];
                entry_hdr[0..4].copy_from_slice(b"PG4K");
                entry_hdr[4..12].copy_from_slice(&page_idx.to_le_bytes());
                entry_hdr[12..16].copy_from_slice(&checksum.to_le_bytes());
                self.delta_file.write_all_at(hdr_off, &entry_hdr)?;
                self.delta_file.write_all_at(existing_data_off, &page_buf)?;
            } else {
                let hdr_off = st.next_write_offset;
                let data_off = hdr_off + DELTA_ENTRY_HDR_LEN;
                let mut entry_hdr = [0u8; DELTA_ENTRY_HDR_LEN as usize];
                entry_hdr[0..4].copy_from_slice(b"PG4K");
                entry_hdr[4..12].copy_from_slice(&page_idx.to_le_bytes());
                entry_hdr[12..16].copy_from_slice(&checksum.to_le_bytes());
                self.delta_file.write_all_at(hdr_off, &entry_hdr)?;
                self.delta_file.write_all_at(data_off, &page_buf)?;
                st.pages.insert(page_idx, data_off);
                st.next_write_offset = data_off + ps;
            }

            pos += take;
            cur_off += take as u64;
        }
        let new_end = offset.saturating_add(buf.len() as u64);
        if new_end > st.logical_size {
            st.logical_size = new_end;
            self.write_header_size(new_end)?;
        }
        Ok(())
    }

    fn sync_all(&self) -> io::Result<()> {
        self.delta_file.sync_all()
    }

    fn file_size(&self) -> io::Result<u64> {
        Ok(self.state.read().unwrap().logical_size)
    }

    fn set_len(&self, size: u64) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "CoW overlay opened read-only",
            ));
        }
        let mut st = self.state.write().unwrap();
        let ps = self.page_size as u64;
        let max_pages = size.div_ceil(ps);
        st.pages.retain(|&idx, _| idx < max_pages);
        st.logical_size = size;
        self.write_header_size(size)
    }

    fn lock_shared(&self) -> io::Result<()> {
        self.delta_file.lock_shared()
    }

    fn lock_exclusive(&self) -> io::Result<()> {
        self.delta_file.lock_exclusive()
    }

    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.delta_file.try_lock_exclusive()
    }

    fn unlock(&self) -> io::Result<()> {
        self.delta_file.unlock()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pager::{OpenOptions, Pager};
    use crate::vfs::DynVfs;

    #[test]
    fn cow_overlay_isolates_writes_in_o_dirty_pages_and_reopens_cleanly() {
        let dir = std::env::temp_dir().join(format!("ferrous_cow_vfs_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let base_path = dir.join("base.ferrous");
        let delta_path = dir.join("branch_exp.delta");
        let logical = dir.join("logical_exp.ferrous");

        // Create a 200-page (~800 KiB) base database.
        {
            let pager = Pager::open(Arc::new(OsVfs), &base_path, OpenOptions::default()).unwrap();
            let mut tx = pager.begin_write().unwrap();
            for _ in 0..200 {
                let pid = tx.allocate_page().unwrap();
                let page = tx.page_mut(pid).unwrap();
                page[0] = 0x42;
            }
            tx.commit().unwrap();
            pager.checkpoint(crate::CheckpointMode::Truncate).unwrap();
        }
        let base_bytes = fs::metadata(&base_path).unwrap().len();
        assert!(base_bytes >= 200 * DEFAULT_PAGE_SIZE as u64);

        // Open a CoW branch overlay and modify only 1 page.
        let overlay = CowOverlayVfs::open(&logical, &base_path, &delta_path).unwrap();
        assert_eq!(overlay.dirty_page_count(), 0);
        assert_eq!(overlay.delta_bytes().unwrap(), DELTA_HEADER_LEN);

        {
            let pager = Pager::open(
                Arc::new(DynVfs::new(overlay.clone())),
                &logical,
                OpenOptions::default(),
            )
            .unwrap();
            let mut tx = pager.begin_write().unwrap();
            let page = tx.page_mut(5).unwrap();
            page[0] = 0x99;
            tx.commit().unwrap();
            pager.checkpoint(crate::CheckpointMode::Truncate).unwrap();
        }

        // Delta contains only a tiny handful of dirty pages (header + page 5), far smaller than base!
        assert!(overlay.dirty_page_count() <= 3);
        assert!(overlay.delta_bytes().unwrap() < base_bytes / 10);

        // Base file is completely untouched on page 5.
        {
            let base_pager =
                Pager::open(Arc::new(OsVfs), &base_path, OpenOptions::default()).unwrap();
            let view = base_pager.begin_read().unwrap();
            use crate::PageReader;
            let buf = view.read_page(5).unwrap();
            assert_eq!(buf[0], 0x42);
        }

        // Reopen delta from disk and verify page 5 still has 0x99.
        let overlay2 = CowOverlayVfs::open(&logical, &base_path, &delta_path).unwrap();
        let pager2 = Pager::open(
            Arc::new(DynVfs::new(overlay2)),
            &logical,
            OpenOptions::default(),
        )
        .unwrap();
        let view2 = pager2.begin_read().unwrap();
        use crate::PageReader;
        let buf2 = view2.read_page(5).unwrap();
        assert_eq!(buf2[0], 0x99);

        let _ = fs::remove_dir_all(&dir);
    }
}
