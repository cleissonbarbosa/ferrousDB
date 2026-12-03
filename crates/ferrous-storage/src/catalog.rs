//! Persistent system catalog stored inside the database's root TableBTree
//! (`header.catalog_root`, initialized at Page 1) and full physical integrity
//! verifier across all B+Trees, overflow chains, and the freelist.

use std::collections::HashSet;

use crate::{
    btree::{IndexBTree, TableBTree},
    error::{Result, StorageError},
    page::{FreelistTrunk, PageId, NO_PAGE},
    pager::{PageReader, WriteTx},
    record::{get_uvarint, put_uvarint},
    vfs::Vfs,
};

/// Logical kind of an object registered in the system catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CatalogKind {
    Table = 1,
    Index = 2,
    View = 3,
    Trigger = 4,
    Stats = 5,
    FullTextIndex = 6,
    VectorIndex = 7,
    Metadata = 8,
}

impl CatalogKind {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Table),
            2 => Ok(Self::Index),
            3 => Ok(Self::View),
            4 => Ok(Self::Trigger),
            5 => Ok(Self::Stats),
            6 => Ok(Self::FullTextIndex),
            7 => Ok(Self::VectorIndex),
            8 => Ok(Self::Metadata),
            other => Err(StorageError::Corrupt(format!(
                "unknown catalog kind {other}"
            ))),
        }
    }
}

/// One persisted catalog entry (row in the Page 1 system B+Tree).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    pub object_id: u64,
    pub kind: CatalogKind,
    pub name: String,
    /// Root `PageId` of the object's B+Tree (`TableBTree` for `Table`,
    /// `IndexBTree` for `Index`, `NO_PAGE` for `View`/`Trigger`).
    pub root_page: PageId,
    /// Engine-defined schema/metadata payload (columns, constraints, counters, SQL).
    pub meta_blob: Vec<u8>,
}

impl CatalogEntry {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + self.name.len() + self.meta_blob.len());
        out.push(self.kind as u8);
        out.extend_from_slice(&self.root_page.to_le_bytes());
        put_uvarint(&mut out, self.name.len() as u64);
        out.extend_from_slice(self.name.as_bytes());
        put_uvarint(&mut out, self.meta_blob.len() as u64);
        out.extend_from_slice(&self.meta_blob);
        out
    }

    pub fn decode(object_id: u64, bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 5 {
            return Err(StorageError::Corrupt("truncated catalog entry".into()));
        }
        let kind = CatalogKind::from_u8(bytes[0])?;
        let root_page = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
        let mut cur = 5usize;
        let name_len = get_uvarint(bytes, &mut cur)? as usize;
        let name_end = cur
            .checked_add(name_len)
            .ok_or_else(|| StorageError::Corrupt("catalog name length overflow".into()))?;
        if name_end > bytes.len() {
            return Err(StorageError::Corrupt("truncated catalog name".into()));
        }
        let name = std::str::from_utf8(&bytes[cur..name_end])
            .map_err(|_| StorageError::Corrupt("invalid UTF-8 in catalog name".into()))?
            .to_string();
        cur = name_end;

        let blob_len = get_uvarint(bytes, &mut cur)? as usize;
        let blob_end = cur
            .checked_add(blob_len)
            .ok_or_else(|| StorageError::Corrupt("catalog blob length overflow".into()))?;
        if blob_end != bytes.len() {
            return Err(StorageError::Corrupt("catalog blob length mismatch".into()));
        }
        let meta_blob = bytes[cur..blob_end].to_vec();
        Ok(Self {
            object_id,
            kind,
            name,
            root_page,
            meta_blob,
        })
    }
}

/// Operations over the persistent system catalog B+Tree.
pub struct SystemCatalog;

impl SystemCatalog {
    /// Reads all entries from the system catalog B+Tree.
    pub fn load_all<R: PageReader>(reader: &R) -> Result<Vec<CatalogEntry>> {
        let root = reader.header().catalog_root;
        let mut cursor = TableBTree::cursor_first(reader, root)?;
        let mut out = Vec::new();
        while let Some((row_id, payload)) = cursor.current(reader)? {
            out.push(CatalogEntry::decode(row_id as u64, &payload)?);
            cursor.next(reader)?;
        }
        Ok(out)
    }

    /// Allocates a new unique `object_id` from the database header.
    pub fn next_object_id<V: Vfs>(tx: &mut WriteTx<V>) -> u64 {
        let h = tx.header_mut();
        let id = h.next_object_id;
        h.next_object_id = id + 1;
        id
    }

    /// Inserts or updates a catalog entry and bumps `schema_cookie`.
    pub fn put<V: Vfs>(tx: &mut WriteTx<V>, entry: &CatalogEntry) -> Result<()> {
        let mut root = tx.header().catalog_root;
        let payload = entry.encode();
        TableBTree::put(tx, &mut root, entry.object_id as i64, &payload)?;
        let h = tx.header_mut();
        h.catalog_root = root;
        h.schema_cookie = h.schema_cookie.wrapping_add(1);
        Ok(())
    }

    /// Removes a catalog entry by `object_id` and bumps `schema_cookie`.
    pub fn delete<V: Vfs>(tx: &mut WriteTx<V>, object_id: u64) -> Result<bool> {
        let mut root = tx.header().catalog_root;
        let removed = TableBTree::delete(tx, &mut root, object_id as i64)?;
        let h = tx.header_mut();
        h.catalog_root = root;
        h.schema_cookie = h.schema_cookie.wrapping_add(1);
        Ok(removed)
    }
}

/// Result of verifying the physical integrity of an entire database snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalIntegrityReport {
    pub total_pages: u32,
    pub live_pages: usize,
    pub freelist_pages: usize,
    pub catalog_entries: usize,
}

/// Exhaustively verifies the physical structure of the database:
/// - Page 0 header checksum & bounds
/// - System catalog B+Tree
/// - Every `Table` B+Tree and `Index` B+Tree registered in the catalog
/// - Freelist trunk chain and leaf entries (no cycles, no overlap with live pages)
/// - Every page `1..total_pages` is accounted for exactly once (no leaked pages)
pub fn verify_physical_integrity<R: PageReader>(reader: &R) -> Result<PhysicalIntegrityReport> {
    let header = reader.header();
    let total_pages = header.total_pages;
    let mut visited: HashSet<PageId> = HashSet::new();
    visited.insert(0);

    // 1. Verify system catalog B+Tree.
    let _ = TableBTree::verify(reader, header.catalog_root, &mut visited)?;
    let entries = SystemCatalog::load_all(reader)?;

    // 2. Verify every registered TableBTree and IndexBTree.
    for entry in &entries {
        match entry.kind {
            CatalogKind::Table => {
                if entry.root_page == NO_PAGE || entry.root_page >= total_pages {
                    return Err(StorageError::Corrupt(format!(
                        "table '{}' has invalid root page {}",
                        entry.name, entry.root_page
                    )));
                }
                let _ = TableBTree::verify(reader, entry.root_page, &mut visited)?;
            }
            CatalogKind::Index | CatalogKind::FullTextIndex => {
                if entry.root_page == NO_PAGE || entry.root_page >= total_pages {
                    return Err(StorageError::Corrupt(format!(
                        "index '{}' has invalid root page {}",
                        entry.name, entry.root_page
                    )));
                }
                let _ = IndexBTree::verify(reader, entry.root_page, &mut visited)?;
            }
            CatalogKind::VectorIndex => {
                if entry.root_page != NO_PAGE {
                    if entry.root_page >= total_pages {
                        return Err(StorageError::Corrupt(format!(
                            "vector index '{}' has invalid root page {}",
                            entry.name, entry.root_page
                        )));
                    }
                    let _ = TableBTree::verify(reader, entry.root_page, &mut visited)?;
                }
            }
            CatalogKind::View
            | CatalogKind::Trigger
            | CatalogKind::Stats
            | CatalogKind::Metadata => {}
        }
    }
    let live_pages = visited.len();

    // 3. Walk the freelist chain and verify no cycle or overlap with live pages.
    let mut free_count = 0usize;
    let mut trunk = header.freelist_head;
    while trunk != NO_PAGE {
        if trunk >= total_pages {
            return Err(StorageError::Corrupt(format!(
                "freelist trunk page {trunk} out of range"
            )));
        }
        if !visited.insert(trunk) {
            return Err(StorageError::Corrupt(format!(
                "freelist trunk page {trunk} referenced twice or still live"
            )));
        }
        free_count += 1;
        let bytes = reader.read_page(trunk)?;
        let next = FreelistTrunk::next_trunk(&bytes)?;
        for leaf in FreelistTrunk::entries(&bytes)? {
            if leaf <= 1 || leaf >= total_pages {
                return Err(StorageError::Corrupt(format!(
                    "freelist leaf page {leaf} out of range"
                )));
            }
            if !visited.insert(leaf) {
                return Err(StorageError::Corrupt(format!(
                    "freelist leaf page {leaf} referenced twice or still live"
                )));
            }
            free_count += 1;
        }
        trunk = next;
    }

    // 4. Verify zero leaked/unaccounted pages in `0..total_pages`.
    if visited.len() != total_pages as usize {
        return Err(StorageError::Corrupt(format!(
            "page accounting mismatch: accounted for {} pages out of {total_pages}",
            visited.len()
        )));
    }

    Ok(PhysicalIntegrityReport {
        total_pages,
        live_pages,
        freelist_pages: free_count,
        catalog_entries: entries.len(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        pager::{OpenOptions, Pager},
        vfs::MemoryVfs,
    };

    #[test]
    fn catalog_roundtrip_and_full_physical_verification() {
        let vfs = Arc::new(MemoryVfs::new());
        let pager = Pager::open(vfs, "cat.ferrous", OpenOptions::default()).unwrap();

        let (t_id, i_id) = {
            let mut tx = pager.begin_write().unwrap();
            let t_root = TableBTree::create(&mut tx).unwrap();
            let i_root = IndexBTree::create(&mut tx).unwrap();
            let t_id = SystemCatalog::next_object_id(&mut tx);
            let i_id = SystemCatalog::next_object_id(&mut tx);

            SystemCatalog::put(
                &mut tx,
                &CatalogEntry {
                    object_id: t_id,
                    kind: CatalogKind::Table,
                    name: "users".into(),
                    root_page: t_root,
                    meta_blob: b"table-meta".to_vec(),
                },
            )
            .unwrap();
            SystemCatalog::put(
                &mut tx,
                &CatalogEntry {
                    object_id: i_id,
                    kind: CatalogKind::Index,
                    name: "users_pk".into(),
                    root_page: i_root,
                    meta_blob: b"index-meta".to_vec(),
                },
            )
            .unwrap();
            tx.commit().unwrap();
            (t_id, i_id)
        };

        {
            let view = pager.begin_read().unwrap();
            let report = verify_physical_integrity(&view).unwrap();
            assert_eq!(report.catalog_entries, 2);
            assert_eq!(report.freelist_pages, 0);
            assert_eq!(report.live_pages, report.total_pages as usize);
        }

        // Drop the index and verify its pages are cleanly moved to freelist with zero leaks.
        {
            let mut tx = pager.begin_write().unwrap();
            let entries = SystemCatalog::load_all(&tx).unwrap();
            let idx = entries.iter().find(|e| e.object_id == i_id).unwrap();
            IndexBTree::drop_tree(&mut tx, idx.root_page).unwrap();
            SystemCatalog::delete(&mut tx, i_id).unwrap();
            tx.commit().unwrap();
        }

        {
            let view = pager.begin_read().unwrap();
            let report = verify_physical_integrity(&view).unwrap();
            assert_eq!(report.catalog_entries, 1);
            assert_eq!(report.freelist_pages, 1);
            let entries = SystemCatalog::load_all(&view).unwrap();
            assert_eq!(entries[0].object_id, t_id);
        }
    }
}
