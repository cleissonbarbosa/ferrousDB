//! Iterative on-disk B+Trees (`TableBTree` and `IndexBTree`).
//!
//! Both trees run over [`PageReader`] (for concurrent reads) and [`WriteTx`]
//! (for mutations) with zero recursion per tree level:
//!
//! - [`TableBTree`]: maps `RowId (i64) -> Vec<u8>`. Payloads larger than the
//!   inline threshold (~`page_size / 4`) automatically spill into linked
//!   [`OverflowPage`] chains.
//! - [`IndexBTree`]: stores unique byte-encoded keys (`EncodedKey`) ordered by
//!   `[u8]::cmp`. Keys larger than the inline threshold also spill to overflow
//!   pages seamlessly, so arbitrarily long indexed `TEXT`/`BLOB` values work.
//!
//! Both trees expose bidirectional stack-based cursors (`next` / `prev`) and
//! full physical integrity verification.

use std::{collections::HashSet, sync::Arc};

use crate::{
    error::{Result, StorageError},
    page::{
        OverflowPage, PageId, PageKind, SlottedPageMut, SlottedPageRef, NO_PAGE, PAGE_HEADER_SIZE,
        SHORT_CELLS,
    },
    pager::{PageReader, WriteTx},
    record::RowId,
    vfs::Vfs,
};

mod cell;
mod load;
mod spot;

use cell::{key_at, key_of, keys_before, row_at, row_of, rows_before, Entry, Header, KeyCell};

pub use load::TableLoad;
pub use spot::{Room, Spot, Tail, Trail};

/// Maximum inline payload bytes inside a leaf cell (guarantees >= 3 cells fit
/// per 4 KiB page so splits always make progress).
#[inline]
fn max_inline_payload(page_size: usize) -> usize {
    (page_size / 4).saturating_sub(32).max(64)
}

// ===========================================================================
// Overflow helpers
// ===========================================================================

/// The steps from the root of a tree down to a leaf: each page with the slot
/// that was taken in it. Those of a tree of the usual height are kept without
/// a place of their own.
struct Path {
    near: [(PageId, usize); 6],
    len: usize,
    far: Vec<(PageId, usize)>,
}

impl Path {
    fn new() -> Self {
        Path {
            near: [(NO_PAGE, 0); 6],
            len: 0,
            far: Vec::new(),
        }
    }

    fn push(&mut self, step: (PageId, usize)) {
        match self.near.get_mut(self.len) {
            Some(place) => *place = step,
            None => self.far.push(step),
        }
        self.len += 1;
    }

    fn into_vec(self) -> Vec<(PageId, usize)> {
        let near = self.len.min(self.near.len());
        let mut steps = self.near[..near].to_vec();
        steps.extend(self.far);
        steps
    }
}

/// A cell that is about to be written, made of the parts it is given. A small
/// one is kept without a place of its own.
struct CellBuf {
    near: [u8; 192],
    len: usize,
    far: Vec<u8>,
}

impl CellBuf {
    fn of(parts: &[&[u8]]) -> Self {
        let len = parts.iter().map(|part| part.len()).sum();
        let mut cell = CellBuf {
            near: [0u8; 192],
            len,
            far: Vec::new(),
        };
        if len > cell.near.len() {
            cell.far.reserve_exact(len);
            for part in parts {
                cell.far.extend_from_slice(part);
            }
            return cell;
        }
        let mut at = 0;
        for part in parts {
            cell.near[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
        cell
    }

    fn as_slice(&self) -> &[u8] {
        match self.len > self.near.len() {
            true => &self.far,
            false => &self.near[..self.len],
        }
    }

    fn into_vec(self) -> Vec<u8> {
        match self.len > self.near.len() {
            true => self.far,
            false => self.near[..self.len].to_vec(),
        }
    }
}

fn write_overflow_chain<V: Vfs>(tx: &mut WriteTx<V>, mut rest: &[u8]) -> Result<PageId> {
    let chunk_max = OverflowPage::max_payload(tx.page_size());
    let mut chunks: Vec<&[u8]> = Vec::new();
    while !rest.is_empty() {
        let take = rest.len().min(chunk_max);
        chunks.push(&rest[..take]);
        rest = &rest[take..];
    }
    let mut next_id = NO_PAGE;
    for chunk in chunks.into_iter().rev() {
        let pid = tx.allocate_page()?;
        let buf = tx.page_mut(pid)?;
        OverflowPage::write(buf, next_id, chunk);
        next_id = pid;
    }
    Ok(next_id)
}

fn read_overflow_chain<R: PageReader>(
    reader: &R,
    mut head: PageId,
    expected_bytes: usize,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut visited = 0usize;
    let max_hops = reader.header().total_pages as usize;
    while head != NO_PAGE {
        visited += 1;
        if visited > max_hops {
            return Err(StorageError::Corrupt(
                "cycle detected in overflow chain".into(),
            ));
        }
        let page = reader.read_page(head)?;
        let (next, chunk) = OverflowPage::read(&page)?;
        out.extend_from_slice(chunk);
        head = next;
    }
    if out.len() != expected_bytes {
        return Err(StorageError::Corrupt(format!(
            "overflow payload length mismatch (expected {expected_bytes}, got {})",
            out.len()
        )));
    }
    Ok(())
}

fn free_overflow_chain<V: Vfs>(tx: &mut WriteTx<V>, mut head: PageId) -> Result<()> {
    let max_hops = tx.header().total_pages as usize;
    let mut visited = 0usize;
    while head != NO_PAGE {
        visited += 1;
        if visited > max_hops {
            return Err(StorageError::Corrupt(
                "cycle detected freeing overflow chain".into(),
            ));
        }
        let next = {
            let page = tx.read_page(head)?;
            let (next, _) = OverflowPage::read(&page)?;
            next
        };
        tx.free_page(head)?;
        head = next;
    }
    Ok(())
}

// ===========================================================================
// TableBTree (`RowId -> Vec<u8>`)
// ===========================================================================
//
// The cells of its leaves, and of those of an index, are in `cell.rs`.
//
// TableInterior cell layout (12 bytes):
//   [0..4]   left_child: PageId (LE)
//   [4..12]  separator_row_id: i64 (LE)  (left_child contains keys <= separator)

const TABLE_INTERIOR_CELL: usize = 12;

/// Makes `page_id` a leaf with no cells, which will be as those of the database
/// are.
fn new_leaf<V: Vfs>(
    tx: &mut WriteTx<V>,
    page_id: PageId,
    kind: PageKind,
) -> Result<SlottedPageMut<'_>> {
    let short = tx.header().flags & SHORT_CELLS != 0;
    let mut page = SlottedPageMut::init(tx.page_mut(page_id)?, kind);
    page.set_short_cells(short);
    Ok(page)
}

#[inline]
fn table_interior_cell(cell: &[u8]) -> Result<(PageId, RowId)> {
    if cell.len() != TABLE_INTERIOR_CELL {
        return Err(StorageError::Corrupt(
            "invalid table interior cell size".into(),
        ));
    }
    let left = u32::from_le_bytes(cell[0..4].try_into().unwrap());
    let sep = i64::from_le_bytes(cell[4..12].try_into().unwrap());
    Ok((left, sep))
}

#[inline]
fn encode_table_interior_cell(left_child: PageId, separator: RowId) -> [u8; TABLE_INTERIOR_CELL] {
    let mut out = [0u8; TABLE_INTERIOR_CELL];
    out[0..4].copy_from_slice(&left_child.to_le_bytes());
    out[4..12].copy_from_slice(&separator.to_le_bytes());
    out
}

/// How many cells of a page come before what is looked for, which `before`
/// says of the cell at each slot. `None` as soon as `before` gives none.
///
/// Which half of the cells is left is a toss of a coin, and a branch on it is
/// mispredicted half of the time, which costs more than the comparison. So it
/// is chosen without one.
#[inline(always)]
fn count_before(
    page: &SlottedPageRef<'_>,
    before: impl Fn(&[u8; 2]) -> Option<bool>,
) -> Option<usize> {
    let slots = page.slots()?;
    let mut from = 0;
    let mut left = slots.len();
    if left == 0 {
        return Some(0);
    }
    while left > 1 {
        let half = left / 2;
        let skip = before(slots.get(from + half - 1)?)?;
        from = std::hint::select_unpredictable(skip, from + half, from);
        left -= half;
    }
    Some(from + usize::from(before(slots.get(from)?)?))
}

/// How many cells of a page of a table have a row below `key`, where a cell
/// has at least `least` bytes and its row is at `at`. `None` if some cell is
/// not as it should be, for who reads them one by one to say what is wrong.
#[inline]
fn row_ids_before(page: &SlottedPageRef<'_>, least: usize, at: usize, key: RowId) -> Option<usize> {
    count_before(page, |slot| {
        let (len, cell) = page.cell_at(slot)?;
        let id = cell.get(at..)?.first_chunk()?;
        (len >= least && cell.len() >= len).then(|| RowId::from_le_bytes(*id) < key)
    })
}

/// The cell of the row `key`, if no number is missing from the first row of
/// the page to it, as is usual: it is looked for nowhere else.
#[inline]
fn counted_to(page: &SlottedPageRef<'_>, key: RowId) -> Option<usize> {
    let first = row_at(page, 0).ok()?.0;
    let at = usize::try_from(key.checked_sub(first)?).ok()?;
    (at < page.cell_count() && row_at(page, at).ok()?.0 == key).then_some(at)
}

/// Binary search inside a `TableLeaf` page. Returns `Ok(idx)` if exact match,
/// `Err(insert_idx)` otherwise.
fn search_table_leaf(
    page: &SlottedPageRef<'_>,
    key: RowId,
) -> Result<std::result::Result<usize, usize>> {
    if let Some(found) = counted_to(page, key) {
        return Ok(Ok(found));
    }
    if let Some(found) = rows_before(page, key) {
        let there = found < page.cell_count() && row_at(page, found)?.0 == key;
        return Ok(if there { Ok(found) } else { Err(found) });
    }
    let mut lo = 0usize;
    let mut hi = page.cell_count();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let k = row_at(page, mid)?.0;
        match k.cmp(&key) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Ok(Ok(mid)),
        }
    }
    Ok(Err(lo))
}

/// Binary search inside a `TableInterior` page to find which child slot (`0..=cell_count`)
/// contains `key`. Slot `cell_count` means `right_or_next`.
fn search_table_interior(page: &SlottedPageRef<'_>, key: RowId) -> Result<usize> {
    if let Some(found) = row_ids_before(page, TABLE_INTERIOR_CELL, 4, key) {
        return Ok(found);
    }
    let mut lo = 0usize;
    let mut hi = page.cell_count();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (_, sep) = table_interior_cell(page.cell(mid)?)?;
        if key <= sep {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Ok(lo)
}

fn table_interior_child(page: &SlottedPageRef<'_>, slot: usize) -> Result<PageId> {
    if slot < page.cell_count() {
        Ok(table_interior_cell(page.cell(slot)?)?.0)
    } else {
        Ok(page.right_or_next())
    }
}

/// How many cells after the last one that was found are looked at one by one.
const NEAR: usize = 8;

/// Calls `found` with where each of `wanted` is among the `count` cells of a
/// leaf, for those that are there. Both are in order: `compare` says how the
/// cell at a place is to one, and `search` looks for one among them all.
fn each_in_leaf<T>(
    count: usize,
    wanted: &[T],
    compare: impl Fn(usize, &T) -> Result<std::cmp::Ordering>,
    search: impl Fn(&T) -> Result<std::result::Result<usize, usize>>,
    mut found: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    // Every cell before it is below the next one.
    let mut at = 0;
    for (nth, one) in wanted.iter().enumerate() {
        // Where many are taken out, the next is one of the first after.
        let near = if nth == 0 { 0 } else { count.min(at + NEAR) };
        let mut is_there = None;
        while at < near && is_there.is_none() {
            match compare(at, one)? {
                std::cmp::Ordering::Less => at += 1,
                other => is_there = Some(other.is_eq()),
            }
        }
        if is_there.is_none() && at < count {
            let place = search(one)?;
            is_there = Some(place.is_ok());
            at = place.unwrap_or_else(|place| place);
        }
        if is_there == Some(true) {
            found(at)?;
            at += 1;
        }
    }
    Ok(())
}

/// Takes `cells` out of a leaf, and frees `chains`, the pages where they go on.
/// Leaves both empty, and returns how many cells and how many free bytes the
/// leaf has then.
fn take_cells<V: Vfs>(
    tx: &mut WriteTx<V>,
    leaf: PageId,
    cells: &mut Vec<usize>,
    chains: &mut Vec<PageId>,
) -> Result<(usize, usize)> {
    for chain in chains.drain(..) {
        free_overflow_chain(tx, chain)?;
    }
    let mut page = SlottedPageMut::from_existing(tx.page_mut(leaf)?)?;
    page.delete_cells(cells)?;
    cells.clear();
    Ok((page.cell_count(), page.as_ref().total_free()))
}

/// Where the last row that [`TableBTree::get_near`] gave is.
#[derive(Default)]
pub struct Near {
    leaf: Option<Arc<[u8]>>,
    /// The cell after it.
    next: usize,
    /// How many in a row were not in the leaf of the one before.
    far: u8,
}

impl Near {
    /// After so many that were far from each other the next ones are not looked
    /// for in the leaf of the last one.
    const FAR: u8 = 8;
}

/// Operations on a `TableBTree` (`RowId -> RecordBytes`).
pub struct TableBTree;

/// What putting a row did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Put {
    Added,
    Replaced,
    Left,
}

impl TableBTree {
    /// Allocates and initializes a new empty `TableBTree` root page.
    pub fn create<V: Vfs>(tx: &mut WriteTx<V>) -> Result<PageId> {
        let root = tx.allocate_page()?;
        new_leaf(tx, root, PageKind::TableLeaf)?;
        Ok(root)
    }

    /// Looks up `row_id` in the tree rooted at `root`.
    pub fn get<R: PageReader>(reader: &R, root: PageId, row_id: RowId) -> Result<Option<Vec<u8>>> {
        let mut cur = root;
        loop {
            let bytes = reader.read_page(cur)?;
            let sp = SlottedPageRef::new(&bytes)?;
            match sp.kind()? {
                PageKind::TableLeaf => {
                    return match search_table_leaf(&sp, row_id)? {
                        Ok(idx) => Ok(Some(row_at(&sp, idx)?.1.read(reader)?)),
                        Err(_) => Ok(None),
                    };
                }
                PageKind::TableInterior => {
                    let slot = search_table_interior(&sp, row_id)?;
                    cur = table_interior_child(&sp, slot)?;
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in TableBTree"
                    )));
                }
            }
        }
    }

    /// Looks up `row_id` and gives its payload to `read` where it is, without
    /// copying it unless it spills into overflow pages.
    pub fn get_with<R: PageReader, T>(
        reader: &R,
        root: PageId,
        row_id: RowId,
        read: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<T>> {
        let bytes = reader.read_page(root)?;
        Self::get_from(reader, &bytes, row_id, read)
    }

    /// The same for rows that are looked for one after the other in a tree that
    /// stays as it is. `near` is where the last one was found, where the next
    /// one is looked for first.
    pub fn get_near<R: PageReader, T>(
        reader: &R,
        root: PageId,
        row_id: RowId,
        near: &mut Near,
        read: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<T>> {
        if let Some(leaf) = near.leaf.as_ref().filter(|_| near.far < Near::FAR) {
            let sp = SlottedPageRef::known(leaf);
            let count = sp.cell_count();
            if near.next < count {
                let (id, payload) = row_at(&sp, near.next)?;
                if id == row_id {
                    (near.next, near.far) = (near.next + 1, 0);
                    return payload.lend(reader, read).map(Some);
                }
            }
            // What is between its first and its last row is nowhere else.
            let last = count.saturating_sub(1);
            if row_at(&sp, last)?.0 >= row_id && row_at(&sp, 0)?.0 <= row_id {
                let Ok(at) = search_table_leaf(&sp, row_id)? else {
                    return Ok(None);
                };
                (near.next, near.far) = (at + 1, 0);
                return row_at(&sp, at)?.1.lend(reader, read).map(Some);
            }
            near.far += 1;
        }
        let mut page = reader.read_page(root)?;
        loop {
            let sp = SlottedPageRef::new(&page)?;
            let child = match sp.kind()? {
                PageKind::TableLeaf => break,
                PageKind::TableInterior => {
                    table_interior_child(&sp, search_table_interior(&sp, row_id)?)?
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in TableBTree"
                    )));
                }
            };
            page = reader.read_page(child)?;
        }
        let sp = SlottedPageRef::known(&page);
        let Ok(at) = search_table_leaf(&sp, row_id)? else {
            return Ok(None);
        };
        let found = row_at(&sp, at)?.1.lend(reader, read)?;
        if near.far < Near::FAR {
            (near.leaf, near.next) = (Some(page), at + 1);
        }
        Ok(Some(found))
    }

    /// Fetches rows in the order supplied, keeping the table root pinned
    /// across all the seeks. Missing ids are skipped.
    pub fn for_each_id<R: PageReader, E: From<StorageError>>(
        reader: &R,
        root: PageId,
        ids: &[RowId],
        mut read: impl FnMut(RowId, &[u8]) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        if ids.is_empty() {
            return Ok(());
        }
        let bytes = reader.read_page(root)?;
        for &id in ids {
            if let Some(result) = Self::get_from(reader, &bytes, id, |data| read(id, data))? {
                result?;
            }
        }
        Ok(())
    }

    fn get_from<R: PageReader, T>(
        reader: &R,
        root: &[u8],
        row_id: RowId,
        read: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<T>> {
        let mut child;
        let mut sp = SlottedPageRef::new(root)?;
        loop {
            match sp.kind()? {
                PageKind::TableLeaf => {
                    let Ok(idx) = search_table_leaf(&sp, row_id)? else {
                        return Ok(None);
                    };
                    let (_, payload) = row_at(&sp, idx)?;
                    return Ok(Some(match payload.whole()? {
                        Some(payload) => read(payload),
                        None => read(&payload.read(reader)?),
                    }));
                }
                PageKind::TableInterior => {
                    let slot = search_table_interior(&sp, row_id)?;
                    child = reader.read_page(table_interior_child(&sp, slot)?)?;
                    sp = SlottedPageRef::new(&child)?;
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in TableBTree"
                    )));
                }
            }
        }
    }

    /// Inserts or replaces `(row_id, payload)`. Returns `true` if a new row was
    /// inserted, `false` if an existing row was overwritten. May update `*root`.
    pub fn put<V: Vfs>(
        tx: &mut WriteTx<V>,
        root: &mut PageId,
        row_id: RowId,
        payload: &[u8],
    ) -> Result<bool> {
        let put = Self::put_unless(tx, root, row_id, payload, |_| false)?;
        Ok(put == Put::Added)
    }

    /// [`TableBTree::put`], that leaves the row alone, and its page, when it is
    /// as `payload` has it. Returns whether it was not.
    pub(crate) fn put_changed<V: Vfs>(
        tx: &mut WriteTx<V>,
        root: &mut PageId,
        row_id: RowId,
        payload: &[u8],
    ) -> Result<bool> {
        // One with overflow pages is looked at apart.
        if payload.len() > max_inline_payload(tx.page_size())
            && Self::get_with(tx, *root, row_id, |stored| stored == payload)? == Some(true)
        {
            return Ok(false);
        }
        let put = Self::put_unless(tx, root, row_id, payload, |inline| inline == payload)?;
        Ok(put != Put::Left)
    }

    /// [`TableBTree::put`], unless `left` says so of the payload that the row
    /// has, when it has no overflow pages.
    fn put_unless<V: Vfs>(
        tx: &mut WriteTx<V>,
        root: &mut PageId,
        row_id: RowId,
        payload: &[u8],
        left: impl Fn(&[u8]) -> bool,
    ) -> Result<Put> {
        // Descend to the leaf, recording the path, and look for the key in
        // the leaf while it is at hand.
        let mut path = Path::new();
        let mut cur = *root;
        let (short, found) = loop {
            let bytes = tx.read_page(cur)?;
            let sp = SlottedPageRef::new(&bytes)?;
            match sp.kind()? {
                PageKind::TableLeaf => {
                    let n = sp.cell_count();
                    let short = sp.short_cells();
                    if n > 0 && row_at(&sp, n - 1)?.0 < row_id {
                        break (short, Err(n));
                    }
                    let found = match search_table_leaf(&sp, row_id)? {
                        Ok(idx) => {
                            let row = row_at(&sp, idx)?.1;
                            if row.overflow == NO_PAGE && left(row.inline) {
                                return Ok(Put::Left);
                            }
                            Ok((idx, row.overflow))
                        }
                        Err(idx) => Err(idx),
                    };
                    break (short, found);
                }
                PageKind::TableInterior => {
                    // Appends take the rightmost child at every level.
                    let n = sp.cell_count();
                    let slot = if n > 0 && table_interior_cell(sp.cell(n - 1)?)?.1 < row_id {
                        n
                    } else {
                        search_table_interior(&sp, row_id)?
                    };
                    let next = table_interior_child(&sp, slot)?;
                    path.push((cur, slot));
                    cur = next;
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in TableBTree"
                    )));
                }
            }
        };

        let max_inline = max_inline_payload(tx.page_size());
        let (inline, overflow) = if payload.len() <= max_inline {
            (payload, NO_PAGE)
        } else {
            let head = write_overflow_chain(tx, &payload[max_inline..])?;
            (&payload[..max_inline], head)
        };
        let header = Header::of_row(short, row_id, payload.len(), overflow);
        let new_cell = CellBuf::of(&[header.as_slice(), inline]);

        let insert_idx = match found {
            // The key is there: its row is replaced, and what it had in
            // overflow pages is freed.
            Ok((idx, old_overflow)) => {
                if old_overflow != NO_PAGE {
                    free_overflow_chain(tx, old_overflow)?;
                }
                let replaced = {
                    let buf = tx.page_mut(cur)?;
                    let mut sp = SlottedPageMut::from_existing(buf)?;
                    sp.replace_cell(idx, new_cell.as_slice())
                };
                return match replaced {
                    Ok(()) => Ok(Put::Replaced),
                    Err(StorageError::PageFull) => {
                        // Delete old cell and split leaf with new_cell inserted at idx.
                        let new_cell = new_cell.into_vec();
                        let (sep, right_page) =
                            split_table_leaf(tx, cur, Some(idx), idx, new_cell)?;
                        propagate_table_split(tx, root, path.into_vec(), cur, sep, right_page)?;
                        Ok(Put::Replaced)
                    }
                    Err(err) => Err(err),
                };
            }
            Err(insert_idx) => insert_idx,
        };

        // New key insertion.
        let inserted = {
            let buf = tx.page_mut(cur)?;
            let mut sp = SlottedPageMut::from_existing(buf)?;
            sp.insert_cell(insert_idx, new_cell.as_slice())
        };
        match inserted {
            Ok(()) => Ok(Put::Added),
            Err(StorageError::PageFull) => {
                let new_cell = new_cell.into_vec();
                let (sep, right_page) = split_table_leaf(tx, cur, None, insert_idx, new_cell)?;
                propagate_table_split(tx, root, path.into_vec(), cur, sep, right_page)?;
                Ok(Put::Added)
            }
            Err(err) => Err(err),
        }
    }

    /// Deletes `row_id`. Returns `true` if found and deleted.
    /// Frees overflow pages and reclaims empty leaves/roots to the freelist.
    pub fn delete<V: Vfs>(tx: &mut WriteTx<V>, root: &mut PageId, row_id: RowId) -> Result<bool> {
        Ok(Self::delete_in_order(tx, root, &[row_id])? > 0)
    }

    /// Deletes rows as [`TableBTree::delete`] does, whose ids are given in
    /// ascending order. Returns how many were found.
    ///
    /// Those of one leaf are taken out of it together: it is looked for once,
    /// and its cells are moved once.
    pub fn delete_in_order<V: Vfs>(
        tx: &mut WriteTx<V>,
        root: &mut PageId,
        row_ids: &[RowId],
    ) -> Result<usize> {
        debug_assert!(row_ids.is_sorted());
        let mut deleted = 0;
        let mut left = row_ids;
        let (mut cells, mut chains) = (Vec::new(), Vec::new());
        while let Some(&first) = left.first() {
            let mut path: Vec<(PageId, usize)> = Vec::new();
            // The highest row that the page may have, where one after is in
            // another.
            let mut most = None;
            let mut cur = *root;
            let here = loop {
                let bytes = tx.read_page(cur)?;
                let page = SlottedPageRef::new(&bytes)?;
                match page.kind()? {
                    PageKind::TableLeaf => {
                        let here = match most {
                            Some(most) => left.partition_point(|&row| row <= most).max(1),
                            None => left.len(),
                        };
                        each_in_leaf(
                            page.cell_count(),
                            &left[..here],
                            |at, row_id| Ok(row_at(&page, at)?.0.cmp(row_id)),
                            |row_id| search_table_leaf(&page, *row_id),
                            |at| {
                                cells.push(at);
                                let overflow = row_at(&page, at)?.1.overflow;
                                chains.extend((overflow != NO_PAGE).then_some(overflow));
                                Ok(())
                            },
                        )?;
                        break here;
                    }
                    PageKind::TableInterior => {
                        let slot = search_table_interior(&page, first)?;
                        if slot < page.cell_count() {
                            most = Some(table_interior_cell(page.cell(slot)?)?.1);
                        }
                        path.push((cur, slot));
                        cur = table_interior_child(&page, slot)?;
                    }
                    other => {
                        return Err(StorageError::Corrupt(format!(
                            "unexpected page kind {other:?} in TableBTree"
                        )));
                    }
                }
            };
            left = &left[here..];
            if cells.is_empty() {
                continue;
            }
            deleted += cells.len();
            let (remaining, total_free) = take_cells(tx, cur, &mut cells, &mut chains)?;

            // Reclaim empty non-root leaves or coalesce underfull leaves with their
            // right sibling to prevent long-term page fragmentation on sparse deletes.
            if !path.is_empty() {
                if remaining == 0 {
                    reclaim_empty_child(tx, root, path, cur, PageKind::TableInterior)?;
                } else if total_free > (tx.page_size() * 3) / 4 {
                    try_coalesce_table_leaf(tx, root, path, cur)?;
                }
            }
        }
        Ok(deleted)
    }

    /// Frees every page belonging to the `TableBTree` (interior, leaves, overflows).
    pub fn drop_tree<V: Vfs>(tx: &mut WriteTx<V>, root: PageId) -> Result<()> {
        let mut stack = vec![root];
        while let Some(pid) = stack.pop() {
            let (kind, children, overflows) = {
                let bytes = tx.read_page(pid)?;
                let sp = SlottedPageRef::new(&bytes)?;
                let kind = sp.kind()?;
                let mut children = Vec::new();
                let mut overflows = Vec::new();
                match kind {
                    PageKind::TableInterior => {
                        for i in 0..sp.cell_count() {
                            children.push(table_interior_cell(sp.cell(i)?)?.0);
                        }
                        if sp.right_or_next() != NO_PAGE {
                            children.push(sp.right_or_next());
                        }
                    }
                    PageKind::TableLeaf => {
                        for i in 0..sp.cell_count() {
                            let ov = row_at(&sp, i)?.1.overflow;
                            if ov != NO_PAGE {
                                overflows.push(ov);
                            }
                        }
                    }
                    other => {
                        return Err(StorageError::Corrupt(format!(
                            "unexpected page kind {other:?} dropping TableBTree"
                        )));
                    }
                }
                (kind, children, overflows)
            };
            let _ = kind;
            for ov in overflows {
                free_overflow_chain(tx, ov)?;
            }
            stack.extend(children);
            tx.free_page(pid)?;
        }
        Ok(())
    }

    /// Opens a bidirectional cursor positioned at the first (lowest `RowId`) entry.
    pub fn cursor_first<R: PageReader>(reader: &R, root: PageId) -> Result<TableCursor> {
        let mut stack = Vec::new();
        let mut cur = root;
        loop {
            let bytes = reader.read_page(cur)?;
            let sp = SlottedPageRef::new(&bytes)?;
            match sp.kind()? {
                PageKind::TableLeaf => {
                    let valid = sp.cell_count() > 0;
                    stack.push((cur, 0));
                    return Ok(TableCursor { stack, valid });
                }
                PageKind::TableInterior => {
                    let next = table_interior_child(&sp, 0)?;
                    stack.push((cur, 0));
                    cur = next;
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in TableBTree"
                    )));
                }
            }
        }
    }

    /// Opens a cursor positioned at the first entry with `row_id >= target`.
    pub fn cursor_seek_ge<R: PageReader>(
        reader: &R,
        root: PageId,
        target: RowId,
    ) -> Result<TableCursor> {
        let mut stack = Vec::new();
        let mut cur = root;
        loop {
            let bytes = reader.read_page(cur)?;
            let sp = SlottedPageRef::new(&bytes)?;
            match sp.kind()? {
                PageKind::TableLeaf => {
                    let idx = match search_table_leaf(&sp, target)? {
                        Ok(i) | Err(i) => i,
                    };
                    if idx < sp.cell_count() {
                        stack.push((cur, idx));
                        return Ok(TableCursor { stack, valid: true });
                    }
                    stack.push((cur, sp.cell_count()));
                    let mut cursor = TableCursor { stack, valid: true };
                    cursor.advance_to_next_leaf(reader)?;
                    return Ok(cursor);
                }
                PageKind::TableInterior => {
                    let slot = search_table_interior(&sp, target)?;
                    let next = table_interior_child(&sp, slot)?;
                    stack.push((cur, slot));
                    cur = next;
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in TableBTree"
                    )));
                }
            }
        }
    }

    /// Verifies physical invariants of the TableBTree and collects all visited `PageId`s.
    pub fn verify<R: PageReader>(
        reader: &R,
        root: PageId,
        visited: &mut HashSet<PageId>,
    ) -> Result<u64> {
        let mut count = 0u64;
        let mut prev_key: Option<RowId> = None;
        let mut stack: Vec<(PageId, Option<RowId>, Option<RowId>)> = vec![(root, None, None)];
        // Traverse in-order (push right-to-left) so prev_key strictly increases!
        while let Some((pid, min_exclusive, max_inclusive)) = stack.pop() {
            if !visited.insert(pid) {
                return Err(StorageError::Corrupt(format!(
                    "page {pid} referenced twice in TableBTree"
                )));
            }
            let bytes = reader.read_page(pid)?;
            let sp = SlottedPageRef::new(&bytes)?;
            match sp.kind()? {
                PageKind::TableLeaf => {
                    for i in 0..sp.cell_count() {
                        let (k, payload) = row_at(&sp, i)?;
                        let ov = payload.overflow;
                        if let Some(prev) = prev_key {
                            if k <= prev {
                                return Err(StorageError::Corrupt(format!(
                                    "TableBTree keys out of order: {k} <= {prev}"
                                )));
                            }
                        }
                        if let Some(min) = min_exclusive {
                            if k <= min {
                                return Err(StorageError::Corrupt(format!(
                                    "TableBTree key {k} violates lower separator {min}"
                                )));
                            }
                        }
                        if let Some(max) = max_inclusive {
                            if k > max {
                                return Err(StorageError::Corrupt(format!(
                                    "TableBTree key {k} violates upper separator {max}"
                                )));
                            }
                        }
                        if ov != NO_PAGE {
                            let mut h = ov;
                            let mut acc = payload.inline.len();
                            while h != NO_PAGE {
                                if !visited.insert(h) {
                                    return Err(StorageError::Corrupt(format!(
                                        "overflow page {h} referenced twice"
                                    )));
                                }
                                let op = reader.read_page(h)?;
                                let (next, chunk) = OverflowPage::read(&op)?;
                                acc += chunk.len();
                                h = next;
                            }
                            if acc != payload.total_len {
                                return Err(StorageError::Corrupt(
                                    "overflow length mismatch during verify".into(),
                                ));
                            }
                        } else if payload.inline.len() != payload.total_len {
                            return Err(StorageError::Corrupt(
                                "inline length mismatch during verify".into(),
                            ));
                        }
                        prev_key = Some(k);
                        count += 1;
                    }
                }
                PageKind::TableInterior => {
                    let n = sp.cell_count();
                    let mut children = Vec::with_capacity(n + 1);
                    let mut prev_sep = min_exclusive;
                    for i in 0..n {
                        let (left, sep) = table_interior_cell(sp.cell(i)?)?;
                        if let Some(p) = prev_sep {
                            if sep < p {
                                return Err(StorageError::Corrupt(
                                    "TableInterior separators out of order".into(),
                                ));
                            }
                        }
                        children.push((left, prev_sep, Some(sep)));
                        prev_sep = Some(sep);
                    }
                    children.push((sp.right_or_next(), prev_sep, max_inclusive));
                    for c in children.into_iter().rev() {
                        stack.push(c);
                    }
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in TableBTree verify"
                    )));
                }
            }
        }
        Ok(count)
    }
}

/// Bidirectional cursor over a [`TableBTree`].
pub struct TableCursor {
    stack: Vec<(PageId, usize)>,
    valid: bool,
}

impl TableCursor {
    pub fn is_valid(&self) -> bool {
        self.valid
    }

    /// Reads the `(RowId, payload)` at the current cursor position.
    pub fn current<R: PageReader>(&self, reader: &R) -> Result<Option<(RowId, Vec<u8>)>> {
        if !self.valid {
            return Ok(None);
        }
        let &(pid, idx) = self.stack.last().unwrap();
        let bytes = reader.read_page(pid)?;
        let sp = SlottedPageRef::new(&bytes)?;
        if idx >= sp.cell_count() {
            return Ok(None);
        }
        let (key, payload) = row_at(&sp, idx)?;
        Ok(Some((key, payload.read(reader)?)))
    }

    /// Advances to the next entry in ascending `RowId` order.
    pub fn next<R: PageReader>(&mut self, reader: &R) -> Result<bool> {
        if !self.valid {
            return Ok(false);
        }
        let (pid, idx) = self.stack.last_mut().unwrap();
        let bytes = reader.read_page(*pid)?;
        let sp = SlottedPageRef::new(&bytes)?;
        if *idx + 1 < sp.cell_count() {
            *idx += 1;
            return Ok(true);
        }
        self.advance_to_next_leaf(reader)
    }

    fn advance_to_next_leaf<R: PageReader>(&mut self, reader: &R) -> Result<bool> {
        self.stack.pop(); // pop exhausted leaf
        while let Some((parent_pid, slot)) = self.stack.pop() {
            let bytes = reader.read_page(parent_pid)?;
            let sp = SlottedPageRef::new(&bytes)?;
            let next_slot = slot + 1;
            if next_slot <= sp.cell_count() {
                let mut cur = table_interior_child(&sp, next_slot)?;
                self.stack.push((parent_pid, next_slot));
                loop {
                    let cbytes = reader.read_page(cur)?;
                    let csp = SlottedPageRef::new(&cbytes)?;
                    match csp.kind()? {
                        PageKind::TableLeaf => {
                            if csp.cell_count() > 0 {
                                self.stack.push((cur, 0));
                                self.valid = true;
                                return Ok(true);
                            }
                            // Empty leaf (rare): keep climbing.
                            break;
                        }
                        PageKind::TableInterior => {
                            let child = table_interior_child(&csp, 0)?;
                            self.stack.push((cur, 0));
                            cur = child;
                        }
                        other => {
                            return Err(StorageError::Corrupt(format!(
                                "unexpected page kind {other:?} in TableCursor"
                            )));
                        }
                    }
                }
            }
        }
        self.valid = false;
        Ok(false)
    }
}

/// Reads the rows of a [`TableBTree`] in ascending `RowId` order, lending each
/// payload from the page that has it instead of copying it.
pub struct TableScan<'a, R: PageReader> {
    reader: &'a R,
    /// Where the leaf that is being read is in the tree.
    cursor: TableCursor,
    /// The leaf that is being read, which is read once.
    leaf: Option<Arc<[u8]>>,
    /// The cell of the leaf that is next, and how many it has.
    next: usize,
    count: usize,
    /// The payload of a row that spills into overflow pages.
    spilled: Vec<u8>,
}

impl<'a, R: PageReader> TableScan<'a, R> {
    pub fn new(reader: &'a R, root: PageId) -> Result<Self> {
        let mut scan = Self {
            reader,
            cursor: TableBTree::cursor_first(reader, root)?,
            leaf: None,
            next: 0,
            count: 0,
            spilled: Vec::new(),
        };
        scan.load()?;
        Ok(scan)
    }

    /// Reads the leaf that the cursor is on, if it is on one.
    fn load(&mut self) -> Result<()> {
        self.leaf = None;
        self.count = 0;
        if !self.cursor.valid {
            return Ok(());
        }
        let Some(&(pid, idx)) = self.cursor.stack.last() else {
            return Ok(());
        };
        let page = self.reader.read_page(pid)?;
        let sp = SlottedPageRef::new(&page)?;
        if sp.kind()? != PageKind::TableLeaf {
            return Err(StorageError::Corrupt(
                "a table cursor is not on a leaf".into(),
            ));
        }
        self.next = idx;
        self.count = sp.cell_count();
        self.leaf = Some(page);
        Ok(())
    }

    /// The next row, whose payload is lent until the call after this one.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<(RowId, &[u8])>> {
        while self.next >= self.count {
            if self.leaf.is_none() || !self.cursor.advance_to_next_leaf(self.reader)? {
                self.leaf = None;
                return Ok(None);
            }
            self.load()?;
        }
        let Some(page) = &self.leaf else {
            return Ok(None);
        };
        let (key, payload) = row_at(&SlottedPageRef::known(page), self.next)?;
        self.next += 1;
        if let Some(payload) = payload.whole()? {
            return Ok(Some((key, payload)));
        }
        payload.read_into(self.reader, &mut self.spilled)?;
        Ok(Some((key, &self.spilled)))
    }
}

fn split_table_leaf<V: Vfs>(
    tx: &mut WriteTx<V>,
    left_id: PageId,
    replace_idx: Option<usize>,
    insert_idx: usize,
    new_cell: Vec<u8>,
) -> Result<(RowId, PageId)> {
    // A row that goes after the last one of the last leaf, as when keys come
    // in order: the leaf stays as it is, full, and the new one starts with
    // the row alone, instead of each having half.
    let (short, last) = {
        let bytes = tx.read_page(left_id)?;
        let sp = SlottedPageRef::new(&bytes)?;
        let count = sp.cell_count();
        let after_all = insert_idx == count && count > 0 && sp.right_or_next() == NO_PAGE;
        let last = match after_all && replace_idx.is_none() {
            true => Some(row_at(&sp, count - 1)?.0),
            false => None,
        };
        (sp.short_cells(), last)
    };
    if let Some(separator) = last {
        let right_id = tx.allocate_page()?;
        let mut right = new_leaf(tx, right_id, PageKind::TableLeaf)?;
        right.set_right_or_next(NO_PAGE);
        right.insert_cell(0, &new_cell)?;
        let left = tx.page_mut(left_id)?;
        SlottedPageMut::from_existing(left)?.set_right_or_next(right_id);
        return Ok((separator, right_id));
    }

    let (last, right_id) = split_leaf(tx, left_id, replace_idx, insert_idx, &new_cell)?;
    Ok((row_of(short, &last)?.0, right_id))
}

/// Splits a leaf of either tree in two of about the same weight, with
/// `new_cell` among its cells, in the place of `replace_idx` if there is one.
/// Returns the last cell of the one on the left, and the page on the right.
fn split_leaf<V: Vfs>(
    tx: &mut WriteTx<V>,
    left_id: PageId,
    replace_idx: Option<usize>,
    insert_idx: usize,
    new_cell: &[u8],
) -> Result<(Vec<u8>, PageId)> {
    // The cells are read from the page as it was while both are written.
    let before = tx.copy_of(left_id)?;
    let page = SlottedPageRef::new(&before)?;
    let mut cells: Vec<&[u8]> = Vec::with_capacity(page.cell_count() + 1);
    for i in 0..page.cell_count() {
        if Some(i) != replace_idx {
            cells.push(page.cell(i)?);
        }
    }
    cells.insert(insert_idx, new_cell);

    // Split roughly by byte weight so both halves fit comfortably.
    let total_bytes: usize = cells.iter().map(|c| c.len() + 4).sum();
    let mut acc = 0usize;
    let mut split_at = cells.len() / 2;
    for (i, c) in cells.iter().enumerate() {
        acc += c.len() + 4;
        if acc >= total_bytes / 2 && i + 1 < cells.len() {
            split_at = i + 1;
            break;
        }
    }
    split_at = split_at.clamp(1, cells.len() - 1);

    let (left, right) = cells.split_at(split_at);
    let right_id = tx.allocate_page()?;
    let next = page.right_or_next();
    SlottedPageMut::write(tx.page_mut(left_id)?, page.form(), right_id, left)?;
    SlottedPageMut::write(tx.page_mut(right_id)?, page.form(), next, right)?;
    let last = left[split_at - 1].to_vec();
    tx.give_back(before);
    Ok((last, right_id))
}

fn propagate_table_split<V: Vfs>(
    tx: &mut WriteTx<V>,
    root: &mut PageId,
    mut path: Vec<(PageId, usize)>,
    mut left_child: PageId,
    mut separator: RowId,
    mut right_child: PageId,
) -> Result<()> {
    while let Some((parent_id, slot)) = path.pop() {
        let new_entry = encode_table_interior_cell(left_child, separator);
        let fits = {
            let buf = tx.page_mut(parent_id)?;
            let mut sp = SlottedPageMut::from_existing(buf)?;
            // Slot `slot` previously pointed to `left_child`. Now `left_child`
            // becomes the left pointer of `new_entry` inserted at `slot`, and
            // whatever was at `slot` (either next cell's left_child or right_or_next)
            // must point to `right_child`!
            if slot < sp.cell_count() {
                // Temporarily update existing cell's left_child to right_child after insert.
                match sp.insert_cell(slot, &new_entry) {
                    Ok(()) => {
                        let (_, next_sep) = table_interior_cell(sp.as_ref().cell(slot + 1)?)?;
                        let updated = encode_table_interior_cell(right_child, next_sep);
                        sp.replace_cell(slot + 1, &updated)?;
                        true
                    }
                    Err(StorageError::PageFull) => false,
                    Err(err) => return Err(err),
                }
            } else {
                match sp.insert_cell(slot, &new_entry) {
                    Ok(()) => {
                        sp.set_right_or_next(right_child);
                        true
                    }
                    Err(StorageError::PageFull) => false,
                    Err(err) => return Err(err),
                }
            }
        };
        if fits {
            return Ok(());
        }

        // Split interior node.
        let (promoted_sep, new_right_parent) =
            split_table_interior(tx, parent_id, slot, left_child, separator, right_child)?;
        left_child = parent_id;
        separator = promoted_sep;
        right_child = new_right_parent;
    }

    // Root split: allocate new root interior page.
    let new_root = tx.allocate_page()?;
    let buf = tx.page_mut(new_root)?;
    let mut sp = SlottedPageMut::init(buf, PageKind::TableInterior);
    sp.insert_cell(0, &encode_table_interior_cell(left_child, separator))?;
    sp.set_right_or_next(right_child);
    *root = new_root;
    Ok(())
}

fn split_table_interior<V: Vfs>(
    tx: &mut WriteTx<V>,
    parent_id: PageId,
    slot: usize,
    left_child: PageId,
    separator: RowId,
    right_child: PageId,
) -> Result<(RowId, PageId)> {
    let mut entries: Vec<(PageId, RowId)> = Vec::new();
    let mut rightmost: PageId;
    {
        let bytes = tx.read_page(parent_id)?;
        let sp = SlottedPageRef::new(&bytes)?;
        for i in 0..sp.cell_count() {
            entries.push(table_interior_cell(sp.cell(i)?)?);
        }
        rightmost = sp.right_or_next();
    }
    entries.insert(slot, (left_child, separator));
    if slot + 1 < entries.len() {
        entries[slot + 1].0 = right_child;
    } else {
        rightmost = right_child;
    }

    let mid = entries.len() / 2;
    let right_entries = entries.split_off(mid + 1);
    let (mid_left, promoted_sep) = entries.pop().unwrap();

    let right_id = tx.allocate_page()?;
    {
        let buf = tx.page_mut(parent_id)?;
        let mut sp = SlottedPageMut::init(buf, PageKind::TableInterior);
        for (i, &(child, sep)) in entries.iter().enumerate() {
            sp.insert_cell(i, &encode_table_interior_cell(child, sep))?;
        }
        sp.set_right_or_next(mid_left);
    }
    {
        let buf = tx.page_mut(right_id)?;
        let mut sp = SlottedPageMut::init(buf, PageKind::TableInterior);
        for (i, &(child, sep)) in right_entries.iter().enumerate() {
            sp.insert_cell(i, &encode_table_interior_cell(child, sep))?;
        }
        sp.set_right_or_next(rightmost);
    }
    Ok((promoted_sep, right_id))
}

// ===========================================================================
// Underflow Leaf Coalescing (merge into right sibling under same parent)
// ===========================================================================

/// Attempts to merge an underfull `TableLeaf` (`cur`) into its right sibling
/// under the same parent. Because `cur`'s keys are strictly `<= separator(slot)`
/// and `right_sib`'s keys are strictly `> separator(slot)`, prepending `cur`'s
/// cells into `right_sib` and deleting separator `slot` preserves every B+Tree
/// invariant without rewriting parent separator keys.
fn try_coalesce_table_leaf<V: Vfs>(
    tx: &mut WriteTx<V>,
    root: &mut PageId,
    path: Vec<(PageId, usize)>,
    cur: PageId,
) -> Result<()> {
    let &(parent_id, slot) = path.last().unwrap();
    let (right_sib, left_sib) = {
        let pbytes = tx.read_page(parent_id)?;
        let psp = SlottedPageRef::new(&pbytes)?;
        if slot >= psp.cell_count() {
            return Ok(());
        }
        let right = table_interior_child(&psp, slot + 1)?;
        let left = if slot > 0 {
            Some(table_interior_child(&psp, slot - 1)?)
        } else {
            None
        };
        (right, left)
    };

    if !merge_leaves(tx, cur, right_sib, left_sib)? {
        return Ok(());
    }
    reclaim_empty_child(tx, root, path, cur, PageKind::TableInterior)
}

/// Puts the cells of the leaf `left` before those of `right`, the one after it,
/// and makes `before`, if it is a leaf, go on there. `false`, and nothing
/// changed, if they do not all fit, or if the two are not of the same form.
fn merge_leaves<V: Vfs>(
    tx: &mut WriteTx<V>,
    left: PageId,
    right: PageId,
    before: Option<PageId>,
) -> Result<bool> {
    let (left, right_id) = (tx.read_page(left)?, right);
    let right = tx.read_page(right_id)?;
    let (left, page) = (SlottedPageRef::new(&left)?, SlottedPageRef::new(&right)?);
    if left.form() != page.form() {
        return Ok(false);
    }
    // Each is asked to take the other after every row that is deleted from it,
    // and most times there is no room.
    if left.total_free() + page.total_free() < tx.page_size() - PAGE_HEADER_SIZE {
        return Ok(false);
    }
    let cells: Result<Vec<&[u8]>> = [&left, &page]
        .into_iter()
        .flat_map(|page| (0..page.cell_count()).map(|i| page.cell(i)))
        .collect();
    let (cells, next) = (cells?, page.right_or_next());
    if SlottedPageMut::len_with(&cells) > tx.page_size() {
        return Ok(false);
    }
    SlottedPageMut::write(tx.page_mut(right_id)?, page.form(), next, &cells)?;
    if let Some(before) = before {
        // The page beside a leaf is not always one: where a page was left with
        // a single child, the child took its place, a level above. In an
        // interior page this is its last child, with all that is under it.
        let kind = tx.with_page(before, |bytes| SlottedPageRef::new(bytes)?.kind())?;
        if kind == page.kind()? {
            SlottedPageMut::known(tx.page_mut(before)?).set_right_or_next(right_id);
        }
    }
    Ok(true)
}

/// Attempts to merge an underfull `IndexLeaf` (`cur`) into its right sibling
/// under the same parent.
fn try_coalesce_index_leaf<V: Vfs>(
    tx: &mut WriteTx<V>,
    root: &mut PageId,
    path: Vec<(PageId, usize)>,
    cur: PageId,
) -> Result<()> {
    let &(parent_id, slot) = path.last().unwrap();
    let (right_sib, left_sib) = {
        let pbytes = tx.read_page(parent_id)?;
        let psp = SlottedPageRef::new(&pbytes)?;
        if slot >= psp.cell_count() {
            return Ok(());
        }
        let right = index_interior_child(&psp, slot + 1)?;
        let left = if slot > 0 {
            Some(index_interior_child(&psp, slot - 1)?)
        } else {
            None
        };
        (right, left)
    };

    if !merge_leaves(tx, cur, right_sib, left_sib)? {
        return Ok(());
    }
    reclaim_empty_index_child(tx, root, path, cur)
}

// ===========================================================================
// Shared empty-child reclamation (for both TableBTree and IndexBTree)
// ===========================================================================

fn reclaim_empty_child<V: Vfs>(
    tx: &mut WriteTx<V>,
    root: &mut PageId,
    mut path: Vec<(PageId, usize)>,
    mut empty_pid: PageId,
    interior_kind: PageKind,
) -> Result<()> {
    while let Some((parent_id, slot)) = path.pop() {
        tx.free_page(empty_pid)?;

        let (remaining_cells, sole_child) = {
            let buf = tx.page_mut(parent_id)?;
            let mut sp = SlottedPageMut::from_existing(buf)?;
            let count = sp.cell_count();
            if count == 0 {
                // Parent had only `right_or_next` (shouldn't happen in valid tree,
                // but handle gracefully).
                (0, NO_PAGE)
            } else if slot < count {
                // Removing child at `slot`: simply delete cell `slot` (its right
                // neighbor now covers the key range).
                sp.delete_cell(slot)?;
                let rem = sp.cell_count();
                let sole = if rem == 0 {
                    sp.right_or_next()
                } else {
                    NO_PAGE
                };
                (rem, sole)
            } else {
                // Removing `right_or_next`: promote last cell's left_child into `right_or_next`
                // and delete the last cell.
                let last_idx = count - 1;
                let last_left =
                    u32::from_le_bytes(sp.as_ref().cell(last_idx)?[0..4].try_into().unwrap());
                sp.delete_cell(last_idx)?;
                sp.set_right_or_next(last_left);
                let rem = sp.cell_count();
                let sole = if rem == 0 { last_left } else { NO_PAGE };
                (rem, sole)
            }
        };

        if remaining_cells > 0 {
            return Ok(());
        }

        // Parent interior node now has 0 separator cells and 1 remaining child (`sole_child`).
        if parent_id == *root {
            if sole_child != NO_PAGE {
                tx.free_page(parent_id)?;
                *root = sole_child;
            }
            return Ok(());
        }

        if sole_child != NO_PAGE {
            // Collapse this redundant interior level by pointing grandparent directly to `sole_child`.
            let (gp_id, gp_slot) = *path.last().unwrap();
            let buf = tx.page_mut(gp_id)?;
            let mut sp = SlottedPageMut::from_existing(buf)?;
            if gp_slot < sp.cell_count() {
                let mut cell = sp.as_ref().cell(gp_slot)?.to_vec();
                cell[0..4].copy_from_slice(&sole_child.to_le_bytes());
                sp.replace_cell(gp_slot, &cell)?;
            } else {
                sp.set_right_or_next(sole_child);
            }
            tx.free_page(parent_id)?;
            return Ok(());
        }

        // Otherwise parent itself became completely empty; climb up and reclaim it.
        let _ = interior_kind;
        empty_pid = parent_id;
    }
    Ok(())
}

// ===========================================================================
// IndexBTree (`EncodedKey -> ()`, variable-length byte keys with overflow)
// ===========================================================================
//
// IndexInterior cell layout:
//   [0..4]   left_child: PageId (LE)
//   [4..8]   total_len: u32 (LE)
//   [8..12]  overflow_head: PageId (LE, 0 = none)
//   [12..]   inline separator key bytes (left_child contains keys <= separator)

const INDEX_INTERIOR_HDR: usize = 12;

fn encode_index_interior_cell<V: Vfs>(
    tx: &mut WriteTx<V>,
    left_child: PageId,
    sep_key: &[u8],
) -> Result<Vec<u8>> {
    let max_inline = max_inline_payload(tx.page_size());
    let (inline, overflow) = if sep_key.len() <= max_inline {
        (sep_key, NO_PAGE)
    } else {
        let head = write_overflow_chain(tx, &sep_key[max_inline..])?;
        (&sep_key[..max_inline], head)
    };
    let mut cell = Vec::with_capacity(INDEX_INTERIOR_HDR + inline.len());
    cell.extend_from_slice(&left_child.to_le_bytes());
    cell.extend_from_slice(&(sep_key.len() as u32).to_le_bytes());
    cell.extend_from_slice(&overflow.to_le_bytes());
    cell.extend_from_slice(inline);
    Ok(cell)
}

fn index_interior_left(cell: &[u8]) -> Result<PageId> {
    if cell.len() < INDEX_INTERIOR_HDR {
        return Err(StorageError::Corrupt(
            "truncated index interior cell".into(),
        ));
    }
    Ok(u32::from_le_bytes(cell[0..4].try_into().unwrap()))
}

fn index_interior_overflow(cell: &[u8]) -> Result<PageId> {
    if cell.len() < INDEX_INTERIOR_HDR {
        return Err(StorageError::Corrupt(
            "truncated index interior cell".into(),
        ));
    }
    Ok(u32::from_le_bytes(cell[8..12].try_into().unwrap()))
}

fn read_index_interior_key<R: PageReader>(reader: &R, cell: &[u8]) -> Result<Vec<u8>> {
    if cell.len() < INDEX_INTERIOR_HDR {
        return Err(StorageError::Corrupt(
            "truncated index interior cell".into(),
        ));
    }
    let total_len = u32::from_le_bytes(cell[4..8].try_into().unwrap()) as usize;
    let overflow = u32::from_le_bytes(cell[8..12].try_into().unwrap());
    let inline = &cell[INDEX_INTERIOR_HDR..];
    if overflow == NO_PAGE {
        return Ok(inline.to_vec());
    }
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(inline);
    read_overflow_chain(reader, overflow, total_len, &mut out)?;
    Ok(out)
}

/// Single numeric keys consist of a tag and two big-endian words.
/// This is the same byte ordering even for other keys of that length.
///
/// What entries are looked for by has only the first word, whatever more the
/// entries have: of those that start with it, all come after it.
#[inline]
fn cmp_inline(left: &[u8], right: &[u8]) -> std::cmp::Ordering {
    if left.len() == 17 && right.len() == 17 && left[0] == right[0] {
        let words = |bytes: &[u8]| u128::from_be_bytes(bytes[1..17].try_into().unwrap());
        return words(left).cmp(&words(right));
    }
    if let (Some(of), Ok(wanted)) = (left.first_chunk(), right.try_into()) {
        let number = |bytes: &[u8; NUMBER]| {
            let (tag, number) = bytes.split_first().unwrap();
            (*tag, u64::from_be_bytes(number.try_into().unwrap()))
        };
        let order = number(of).cmp(&number(wanted));
        return order.then(left.len().cmp(&right.len()));
    }
    left.cmp(right)
}

#[inline]
fn cmp_index_leaf_key<R: PageReader>(
    reader: &R,
    entry: Entry<'_>,
    target: &[u8],
) -> Result<std::cmp::Ordering> {
    if let Some(entry) = entry.whole()? {
        return Ok(cmp_inline(entry, target));
    }
    // Fast-path compare on inline prefix before touching overflow pages.
    let inline = entry.inline();
    let prefix_cmp = inline.cmp(&target[..target.len().min(inline.len())]);
    if prefix_cmp != std::cmp::Ordering::Equal {
        return Ok(prefix_cmp);
    }
    Ok(entry.read(reader)?.as_slice().cmp(target))
}

#[inline]
fn cmp_index_interior_cell<R: PageReader>(
    reader: &R,
    cell: &[u8],
    target: &[u8],
) -> Result<std::cmp::Ordering> {
    if cell.len() < INDEX_INTERIOR_HDR {
        return Err(StorageError::Corrupt(
            "truncated index interior cell".into(),
        ));
    }
    let overflow = u32::from_le_bytes(cell[8..12].try_into().unwrap());
    let inline = &cell[INDEX_INTERIOR_HDR..];
    if overflow == NO_PAGE {
        return Ok(cmp_inline(inline, target));
    }
    let prefix_cmp = inline.cmp(&target[..target.len().min(inline.len())]);
    if prefix_cmp != std::cmp::Ordering::Equal {
        return Ok(prefix_cmp);
    }
    let full = read_index_interior_key(reader, cell)?;
    Ok(full.as_slice().cmp(target))
}

/// The length of a number in a key: a tag and the number.
const NUMBER: usize = 9;

/// The length of an entry of a single number, which has the row after it.
const NUMBER_KEY: usize = NUMBER + 8;

/// How many cells of a page of an index come before `key`, when it and they
/// are of a single number: a cell of `N` bytes, which ends in the entry, after
/// a header that has to be `whole`, as where nothing of the entry is in other
/// pages. `None` if one of those looked at is of something else, which has to
/// be compared byte by byte.
#[inline]
fn numbers_before<const N: usize>(
    page: &SlottedPageRef<'_>,
    key: &[u8],
    whole: impl Fn(&[u8]) -> bool,
) -> Option<usize> {
    let (tag, wanted) = first_of(key)?;
    count_before(page, |slot| {
        let (len, cell) = page.cell_at(slot)?;
        let cell: &[u8; N] = cell.first_chunk()?;
        let (rest, entry) = cell.split_last_chunk::<NUMBER_KEY>()?;
        let (of, numbers) = numbers_of(entry)?;
        (len == N && whole(rest) && of == tag).then_some(numbers < wanted)
    })
}

/// The type of an entry of a number, and what puts it in order among those of
/// the same type: the number, and that of its row.
#[inline]
fn numbers_of(key: &[u8]) -> Option<(u8, u128)> {
    let (&[tag], numbers) = key.split_first_chunk()?;
    Some((tag, u128::from_be_bytes(numbers.try_into().ok()?)))
}

/// The same of what entries are looked for by, which may be a number without a
/// row: it comes before the entries of all the rows, as the lowest of them does.
#[inline]
fn first_of(key: &[u8]) -> Option<(u8, u128)> {
    let Ok(number) = <&[u8; NUMBER]>::try_from(key) else {
        return numbers_of(key);
    };
    let mut lowest = [0; NUMBER_KEY];
    lowest[..NUMBER].copy_from_slice(number);
    numbers_of(&lowest)
}

/// Whether a wide header, which ends in the page where the rest is, has none.
#[inline]
fn goes_on_nowhere(header: &[u8]) -> bool {
    header.last_chunk() == Some(&NO_PAGE.to_le_bytes())
}

fn search_index_leaf<R: PageReader>(
    reader: &R,
    page: &SlottedPageRef<'_>,
    key: &[u8],
) -> Result<std::result::Result<usize, usize>> {
    let mut lo = 0usize;
    let mut hi = page.cell_count();
    // Ascending inserts and their uniqueness probes land past the last
    // entry. Avoid reading an overflow chain just for this shortcut.
    if hi > 0 && page.right_or_next() == NO_PAGE {
        if let Some(last) = key_at(page, hi - 1)?.whole()? {
            if cmp_inline(last, key).is_lt() {
                return Ok(Err(hi));
            }
        }
    }
    if let Some(found) = keys_before(page, key) {
        let there = found < hi && key_at(page, found)?.inline() == key;
        return Ok(if there { Ok(found) } else { Err(found) });
    }
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match cmp_index_leaf_key(reader, key_at(page, mid)?, key)? {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Ok(Ok(mid)),
        }
    }
    Ok(Err(lo))
}

fn search_index_interior<R: PageReader>(
    reader: &R,
    page: &SlottedPageRef<'_>,
    key: &[u8],
) -> Result<usize> {
    let mut lo = 0usize;
    let mut hi = page.cell_count();
    if hi > 0 {
        let last = page.cell(hi - 1)?;
        if index_interior_overflow(last)? == NO_PAGE
            && cmp_inline(&last[INDEX_INTERIOR_HDR..], key).is_lt()
        {
            return Ok(hi);
        }
    }
    if let Some(found) =
        numbers_before::<{ INDEX_INTERIOR_HDR + NUMBER_KEY }>(page, key, goes_on_nowhere)
    {
        return Ok(found);
    }
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if cmp_index_interior_cell(reader, page.cell(mid)?, key)? != std::cmp::Ordering::Less {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Ok(lo)
}

fn index_interior_child(page: &SlottedPageRef<'_>, slot: usize) -> Result<PageId> {
    if slot < page.cell_count() {
        index_interior_left(page.cell(slot)?)
    } else {
        Ok(page.right_or_next())
    }
}

/// Operations on an `IndexBTree` (`EncodedKey -> ()`).
pub struct IndexBTree;

impl IndexBTree {
    pub fn create<V: Vfs>(tx: &mut WriteTx<V>) -> Result<PageId> {
        let root = tx.allocate_page()?;
        new_leaf(tx, root, PageKind::IndexLeaf)?;
        Ok(root)
    }

    pub fn contains<R: PageReader>(reader: &R, root: PageId, key: &[u8]) -> Result<bool> {
        let mut cur = root;
        loop {
            let bytes = reader.read_page(cur)?;
            let sp = SlottedPageRef::new(&bytes)?;
            match sp.kind()? {
                PageKind::IndexLeaf => return Ok(search_index_leaf(reader, &sp, key)?.is_ok()),
                PageKind::IndexInterior => {
                    let slot = search_index_interior(reader, &sp, key)?;
                    cur = index_interior_child(&sp, slot)?;
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in IndexBTree"
                    )));
                }
            }
        }
    }

    /// Inserts `key` into the index tree. Returns `true` if inserted, `false` if already present.
    pub fn insert<V: Vfs>(tx: &mut WriteTx<V>, root: &mut PageId, key: &[u8]) -> Result<bool> {
        // Descend to the leaf, recording the path, and look for the key in
        // the leaf while it is at hand.
        let mut path = Path::new();
        let mut cur = *root;
        let (short, insert_idx) = loop {
            let bytes = tx.read_page(cur)?;
            let sp = SlottedPageRef::new(&bytes)?;
            match sp.kind()? {
                PageKind::IndexLeaf => match search_index_leaf(tx, &sp, key)? {
                    Ok(_) => return Ok(false),
                    Err(idx) => break (sp.short_cells(), idx),
                },
                PageKind::IndexInterior => {
                    let slot = search_index_interior(tx, &sp, key)?;
                    let next = index_interior_child(&sp, slot)?;
                    path.push((cur, slot));
                    cur = next;
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in IndexBTree"
                    )));
                }
            }
        };

        let max_inline = max_inline_payload(tx.page_size());
        let new_cell = if key.len() <= max_inline {
            KeyCell::whole(short, key)
        } else {
            let head = write_overflow_chain(tx, &key[max_inline..])?;
            KeyCell::cut(short, &key[..max_inline], key.len(), head)
        };
        let new_cell = CellBuf::of(&new_cell.parts());
        let inserted = {
            let buf = tx.page_mut(cur)?;
            let mut sp = SlottedPageMut::from_existing(buf)?;
            sp.insert_cell(insert_idx, new_cell.as_slice())
        };
        match inserted {
            Ok(()) => Ok(true),
            Err(StorageError::PageFull) => {
                let new_cell = new_cell.into_vec();
                let (sep_key, right_id) = split_index_leaf(tx, cur, insert_idx, new_cell)?;
                propagate_index_split(tx, root, path.into_vec(), cur, sep_key, right_id)?;
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    /// Calls `each` with the keys from the smallest that is not less than
    /// `target` on, in order, while it says to go on. Each key is lent from
    /// where it is stored.
    pub fn for_each_from<R: PageReader, E: From<StorageError>>(
        reader: &R,
        root: PageId,
        target: &[u8],
        mut each: impl FnMut(&[u8]) -> std::result::Result<bool, E>,
    ) -> std::result::Result<(), E> {
        let mut cur = root;
        // Whether there are leaves after the one the key would be in.
        let mut more_after = false;
        let mut given = 0usize;
        loop {
            let bytes = reader.read_page(cur)?;
            let sp = SlottedPageRef::new(&bytes)?;
            match sp.kind()? {
                PageKind::IndexLeaf => {
                    let first = match search_index_leaf(reader, &sp, target)? {
                        Ok(idx) | Err(idx) => idx,
                    };
                    for idx in first..sp.cell_count() {
                        let entry = key_at(&sp, idx)?;
                        let goes_on = match entry.whole()? {
                            Some(entry) => each(entry)?,
                            None => each(&entry.read(reader)?)?,
                        };
                        if !goes_on {
                            return Ok(());
                        }
                        given += 1;
                    }
                    if !more_after {
                        return Ok(());
                    }
                    break;
                }
                PageKind::IndexInterior => {
                    let slot = search_index_interior(reader, &sp, target)?;
                    more_after |= slot < sp.cell_count();
                    cur = index_interior_child(&sp, slot)?;
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in IndexBTree"
                    ))
                    .into());
                }
            }
        }
        // The others are in the leaves further on.
        let mut keys = IndexScan::new(reader, root, Some(target))?;
        let mut skipped = 0usize;
        while let Some(key) = keys.next()? {
            if skipped < given {
                skipped += 1;
                continue;
            }
            if !each(key)? {
                break;
            }
        }
        Ok(())
    }

    /// Removes `key` from the index tree. Returns `true` if it existed.
    pub fn delete<V: Vfs>(tx: &mut WriteTx<V>, root: &mut PageId, key: &[u8]) -> Result<bool> {
        Ok(Self::delete_in_order(tx, root, &[key])? > 0)
    }

    /// Removes keys as [`IndexBTree::delete`] does, which are given in
    /// ascending order. Returns how many existed.
    ///
    /// Those of one leaf are taken out of it together: it is looked for once,
    /// and its cells are moved once.
    pub fn delete_in_order<V: Vfs, K: AsRef<[u8]>>(
        tx: &mut WriteTx<V>,
        root: &mut PageId,
        keys: &[K],
    ) -> Result<usize> {
        debug_assert!(keys
            .windows(2)
            .all(|two| two[0].as_ref() <= two[1].as_ref()));
        tx.entry_taken();
        let mut deleted = 0;
        let mut left = keys;
        let (mut cells, mut chains) = (Vec::new(), Vec::new());
        while let Some(first) = left.first() {
            let first = first.as_ref();
            let mut path: Vec<(PageId, usize)> = Vec::new();
            // The highest key that the page may have, where one after is in
            // another.
            let mut most: Option<Vec<u8>> = None;
            let mut cur = *root;
            let here = loop {
                let bytes = tx.read_page(cur)?;
                let page = SlottedPageRef::new(&bytes)?;
                match page.kind()? {
                    PageKind::IndexLeaf => {
                        let is_here = |key: &K, most: &[u8]| cmp_inline(key.as_ref(), most).is_le();
                        let here = match &most {
                            Some(most) => left.partition_point(|key| is_here(key, most)).max(1),
                            None => left.len(),
                        };
                        each_in_leaf(
                            page.cell_count(),
                            &left[..here],
                            |at, key| cmp_index_leaf_key(tx, key_at(&page, at)?, key.as_ref()),
                            |key| search_index_leaf(tx, &page, key.as_ref()),
                            |at| {
                                cells.push(at);
                                let overflow = key_at(&page, at)?.overflow();
                                chains.extend((overflow != NO_PAGE).then_some(overflow));
                                Ok(())
                            },
                        )?;
                        break here;
                    }
                    PageKind::IndexInterior => {
                        let slot = search_index_interior(tx, &page, first)?;
                        // It is not looked at for a single key.
                        if slot < page.cell_count() && left.len() > 1 {
                            most = Some(read_index_interior_key(tx, page.cell(slot)?)?);
                        }
                        path.push((cur, slot));
                        cur = index_interior_child(&page, slot)?;
                    }
                    other => {
                        return Err(StorageError::Corrupt(format!(
                            "unexpected page kind {other:?} in IndexBTree"
                        )));
                    }
                }
            };
            left = &left[here..];
            if cells.is_empty() {
                continue;
            }
            deleted += cells.len();
            let (remaining, total_free) = take_cells(tx, cur, &mut cells, &mut chains)?;

            if !path.is_empty() {
                if remaining == 0 {
                    // Note: if an interior separator had overflow pages, free them before deleting the cell.
                    reclaim_empty_index_child(tx, root, path, cur)?;
                } else if total_free > (tx.page_size() * 3) / 4 {
                    try_coalesce_index_leaf(tx, root, path, cur)?;
                }
            }
        }
        Ok(deleted)
    }

    /// Frees every page (interior, leaf, and overflow) of this index tree.
    pub fn drop_tree<V: Vfs>(tx: &mut WriteTx<V>, root: PageId) -> Result<()> {
        let mut stack = vec![root];
        while let Some(pid) = stack.pop() {
            let (children, overflows) = {
                let bytes = tx.read_page(pid)?;
                let sp = SlottedPageRef::new(&bytes)?;
                let mut children = Vec::new();
                let mut overflows = Vec::new();
                match sp.kind()? {
                    PageKind::IndexInterior => {
                        for i in 0..sp.cell_count() {
                            let c = sp.cell(i)?;
                            children.push(index_interior_left(c)?);
                            let ov = index_interior_overflow(c)?;
                            if ov != NO_PAGE {
                                overflows.push(ov);
                            }
                        }
                        if sp.right_or_next() != NO_PAGE {
                            children.push(sp.right_or_next());
                        }
                    }
                    PageKind::IndexLeaf => {
                        for i in 0..sp.cell_count() {
                            let ov = key_at(&sp, i)?.overflow();
                            if ov != NO_PAGE {
                                overflows.push(ov);
                            }
                        }
                    }
                    other => {
                        return Err(StorageError::Corrupt(format!(
                            "unexpected page kind {other:?} dropping IndexBTree"
                        )));
                    }
                }
                (children, overflows)
            };
            for ov in overflows {
                free_overflow_chain(tx, ov)?;
            }
            stack.extend(children);
            tx.free_page(pid)?;
        }
        Ok(())
    }

    pub fn cursor_first<R: PageReader>(reader: &R, root: PageId) -> Result<IndexCursor> {
        let mut stack = Vec::new();
        let mut cur = root;
        loop {
            let bytes = reader.read_page(cur)?;
            let sp = SlottedPageRef::new(&bytes)?;
            match sp.kind()? {
                PageKind::IndexLeaf => {
                    let valid = sp.cell_count() > 0;
                    stack.push((cur, 0));
                    return Ok(IndexCursor { stack, valid });
                }
                PageKind::IndexInterior => {
                    let next = index_interior_child(&sp, 0)?;
                    stack.push((cur, 0));
                    cur = next;
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in IndexBTree"
                    )));
                }
            }
        }
    }

    pub fn cursor_last<R: PageReader>(reader: &R, root: PageId) -> Result<IndexCursor> {
        let mut stack = Vec::new();
        let mut cur = root;
        loop {
            let bytes = reader.read_page(cur)?;
            let sp = SlottedPageRef::new(&bytes)?;
            match sp.kind()? {
                PageKind::IndexLeaf => {
                    let count = sp.cell_count();
                    if count > 0 {
                        stack.push((cur, count - 1));
                        return Ok(IndexCursor { stack, valid: true });
                    }
                    stack.push((cur, 0));
                    return Ok(IndexCursor {
                        stack,
                        valid: false,
                    });
                }
                PageKind::IndexInterior => {
                    let slot = sp.cell_count();
                    let next = index_interior_child(&sp, slot)?;
                    stack.push((cur, slot));
                    cur = next;
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in IndexBTree"
                    )));
                }
            }
        }
    }

    /// Positions cursor at the first key `>= target`.
    pub fn cursor_seek_ge<R: PageReader>(
        reader: &R,
        root: PageId,
        target: &[u8],
    ) -> Result<IndexCursor> {
        let mut stack = Vec::new();
        let mut cur = root;
        loop {
            let bytes = reader.read_page(cur)?;
            let sp = SlottedPageRef::new(&bytes)?;
            match sp.kind()? {
                PageKind::IndexLeaf => {
                    let idx = match search_index_leaf(reader, &sp, target)? {
                        Ok(i) | Err(i) => i,
                    };
                    if idx < sp.cell_count() {
                        stack.push((cur, idx));
                        return Ok(IndexCursor { stack, valid: true });
                    }
                    stack.push((cur, sp.cell_count()));
                    let mut cursor = IndexCursor { stack, valid: true };
                    cursor.advance_to_next_leaf(reader)?;
                    return Ok(cursor);
                }
                PageKind::IndexInterior => {
                    let slot = search_index_interior(reader, &sp, target)?;
                    let next = index_interior_child(&sp, slot)?;
                    stack.push((cur, slot));
                    cur = next;
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in IndexBTree"
                    )));
                }
            }
        }
    }

    /// Positions cursor at the largest key `<= target` (for reverse scans).
    pub fn cursor_seek_le<R: PageReader>(
        reader: &R,
        root: PageId,
        target: &[u8],
    ) -> Result<IndexCursor> {
        let mut cursor = Self::cursor_seek_ge(reader, root, target)?;
        if !cursor.is_valid() {
            return Self::cursor_last(reader, root);
        }
        if let Some(cur_key) = cursor.current(reader)? {
            if cur_key.as_slice() > target {
                cursor.prev(reader)?;
            }
        }
        Ok(cursor)
    }

    /// Counts entries whose keys fall within `[low, high]` directly at leaf-page
    /// granularity (zero `Vec<u8>` allocations and $O(1)$ per interior leaf).
    pub fn count_range<R: PageReader>(
        reader: &R,
        root: PageId,
        low: Option<&[u8]>,
        high: Option<&[u8]>,
    ) -> Result<u64> {
        if let (Some(lo), Some(hi)) = (low, high) {
            if lo > hi {
                return Ok(0);
            }
        }
        let mut cur = match low {
            Some(lo) => Self::cursor_seek_ge(reader, root, lo)?,
            None => Self::cursor_first(reader, root)?,
        };
        let mut count = 0u64;
        while cur.valid {
            let Some(&(leaf_pid, start_slot)) = cur.stack.last() else {
                break;
            };
            let bytes = reader.read_page(leaf_pid)?;
            let sp = SlottedPageRef::new(&bytes)?;
            let n = sp.cell_count();
            if start_slot < n {
                match high {
                    None => {
                        count += (n - start_slot) as u64;
                    }
                    Some(hi) => {
                        if cmp_index_leaf_key(reader, key_at(&sp, n - 1)?, hi)?
                            != std::cmp::Ordering::Greater
                        {
                            count += (n - start_slot) as u64;
                        } else {
                            let mut lo_i = start_slot;
                            let mut hi_i = n;
                            while lo_i < hi_i {
                                let mid = lo_i + (hi_i - lo_i) / 2;
                                if cmp_index_leaf_key(reader, key_at(&sp, mid)?, hi)?
                                    != std::cmp::Ordering::Greater
                                {
                                    lo_i = mid + 1;
                                } else {
                                    hi_i = mid;
                                }
                            }
                            count += (lo_i - start_slot) as u64;
                            break;
                        }
                    }
                }
            }
            if !cur.advance_to_next_leaf(reader)? {
                break;
            }
        }
        Ok(count)
    }

    /// Verifies physical invariants of the IndexBTree and records visited `PageId`s.
    pub fn verify<R: PageReader>(
        reader: &R,
        root: PageId,
        visited: &mut HashSet<PageId>,
    ) -> Result<u64> {
        let mut count = 0u64;
        let mut prev_key: Option<Vec<u8>> = None;
        let mut stack = vec![root];
        while let Some(pid) = stack.pop() {
            if !visited.insert(pid) {
                return Err(StorageError::Corrupt(format!(
                    "page {pid} referenced twice in IndexBTree"
                )));
            }
            let bytes = reader.read_page(pid)?;
            let sp = SlottedPageRef::new(&bytes)?;
            match sp.kind()? {
                PageKind::IndexLeaf => {
                    for i in 0..sp.cell_count() {
                        let entry = key_at(&sp, i)?;
                        let ov = entry.overflow();
                        if ov != NO_PAGE {
                            let mut h = ov;
                            while h != NO_PAGE {
                                if !visited.insert(h) {
                                    return Err(StorageError::Corrupt(
                                        "index overflow page referenced twice".into(),
                                    ));
                                }
                                let op = reader.read_page(h)?;
                                let (next, _) = OverflowPage::read(&op)?;
                                h = next;
                            }
                        }
                        let k = entry.read(reader)?;
                        if let Some(prev) = &prev_key {
                            if k <= *prev {
                                return Err(StorageError::Corrupt(
                                    "IndexBTree keys out of order".into(),
                                ));
                            }
                        }
                        prev_key = Some(k);
                        count += 1;
                    }
                }
                PageKind::IndexInterior => {
                    let mut children = Vec::with_capacity(sp.cell_count() + 1);
                    for i in 0..sp.cell_count() {
                        let c = sp.cell(i)?;
                        let ov = index_interior_overflow(c)?;
                        if ov != NO_PAGE {
                            let mut h = ov;
                            while h != NO_PAGE {
                                if !visited.insert(h) {
                                    return Err(StorageError::Corrupt(
                                        "index interior overflow page referenced twice".into(),
                                    ));
                                }
                                let op = reader.read_page(h)?;
                                let (next, _) = OverflowPage::read(&op)?;
                                h = next;
                            }
                        }
                        children.push(index_interior_left(c)?);
                    }
                    children.push(sp.right_or_next());
                    for ch in children.into_iter().rev() {
                        stack.push(ch);
                    }
                }
                other => {
                    return Err(StorageError::Corrupt(format!(
                        "unexpected page kind {other:?} in IndexBTree verify"
                    )));
                }
            }
        }
        Ok(count)
    }
}

/// Bidirectional cursor over an [`IndexBTree`].
pub struct IndexCursor {
    stack: Vec<(PageId, usize)>,
    valid: bool,
}

impl IndexCursor {
    pub fn is_valid(&self) -> bool {
        self.valid
    }

    pub fn current<R: PageReader>(&self, reader: &R) -> Result<Option<Vec<u8>>> {
        if !self.valid {
            return Ok(None);
        }
        let &(pid, idx) = self.stack.last().unwrap();
        let bytes = reader.read_page(pid)?;
        let sp = SlottedPageRef::new(&bytes)?;
        if idx >= sp.cell_count() {
            return Ok(None);
        }
        Ok(Some(key_at(&sp, idx)?.read(reader)?))
    }

    pub fn next<R: PageReader>(&mut self, reader: &R) -> Result<bool> {
        if !self.valid {
            return Ok(false);
        }
        let (pid, idx) = self.stack.last_mut().unwrap();
        let bytes = reader.read_page(*pid)?;
        let sp = SlottedPageRef::new(&bytes)?;
        if *idx + 1 < sp.cell_count() {
            *idx += 1;
            return Ok(true);
        }
        self.advance_to_next_leaf(reader)
    }

    pub fn prev<R: PageReader>(&mut self, reader: &R) -> Result<bool> {
        if !self.valid {
            return Ok(false);
        }
        let (_, idx) = self.stack.last_mut().unwrap();
        if *idx > 0 {
            *idx -= 1;
            return Ok(true);
        }
        self.retreat_to_prev_leaf(reader)
    }

    fn advance_to_next_leaf<R: PageReader>(&mut self, reader: &R) -> Result<bool> {
        self.stack.pop();
        while let Some((parent_pid, slot)) = self.stack.pop() {
            let bytes = reader.read_page(parent_pid)?;
            let sp = SlottedPageRef::new(&bytes)?;
            let next_slot = slot + 1;
            if next_slot <= sp.cell_count() {
                let mut cur = index_interior_child(&sp, next_slot)?;
                self.stack.push((parent_pid, next_slot));
                loop {
                    let cbytes = reader.read_page(cur)?;
                    let csp = SlottedPageRef::new(&cbytes)?;
                    match csp.kind()? {
                        PageKind::IndexLeaf => {
                            if csp.cell_count() > 0 {
                                self.stack.push((cur, 0));
                                self.valid = true;
                                return Ok(true);
                            }
                            break;
                        }
                        PageKind::IndexInterior => {
                            let child = index_interior_child(&csp, 0)?;
                            self.stack.push((cur, 0));
                            cur = child;
                        }
                        other => {
                            return Err(StorageError::Corrupt(format!(
                                "unexpected page kind {other:?} in IndexCursor"
                            )));
                        }
                    }
                }
            }
        }
        self.valid = false;
        Ok(false)
    }

    fn retreat_to_prev_leaf<R: PageReader>(&mut self, reader: &R) -> Result<bool> {
        self.stack.pop();
        while let Some((parent_pid, slot)) = self.stack.pop() {
            if slot > 0 {
                let bytes = reader.read_page(parent_pid)?;
                let sp = SlottedPageRef::new(&bytes)?;
                let prev_slot = slot - 1;
                let mut cur = index_interior_child(&sp, prev_slot)?;
                self.stack.push((parent_pid, prev_slot));
                loop {
                    let cbytes = reader.read_page(cur)?;
                    let csp = SlottedPageRef::new(&cbytes)?;
                    match csp.kind()? {
                        PageKind::IndexLeaf => {
                            if csp.cell_count() > 0 {
                                self.stack.push((cur, csp.cell_count() - 1));
                                self.valid = true;
                                return Ok(true);
                            }
                            break;
                        }
                        PageKind::IndexInterior => {
                            let last_slot = csp.cell_count();
                            let child = index_interior_child(&csp, last_slot)?;
                            self.stack.push((cur, last_slot));
                            cur = child;
                        }
                        other => {
                            return Err(StorageError::Corrupt(format!(
                                "unexpected page kind {other:?} in IndexCursor"
                            )));
                        }
                    }
                }
            }
        }
        self.valid = false;
        Ok(false)
    }
}

/// Reads the keys of an [`IndexBTree`] in ascending order from a given key,
/// lending each from the page that has it instead of copying it.
pub struct IndexScan<'a, R: PageReader> {
    reader: &'a R,
    cursor: IndexCursor,
    /// The leaf the cursor was last on, so that it is read once.
    leaf: Option<(PageId, Arc<[u8]>)>,
    /// A key that spills into overflow pages.
    spilled: Vec<u8>,
}

impl<'a, R: PageReader> IndexScan<'a, R> {
    /// Starts at the smallest key that is not less than `low`, or at the
    /// first one when there is none.
    pub fn new(reader: &'a R, root: PageId, low: Option<&[u8]>) -> Result<Self> {
        let cursor = match low {
            Some(low) => IndexBTree::cursor_seek_ge(reader, root, low)?,
            None => IndexBTree::cursor_first(reader, root)?,
        };
        Ok(Self {
            reader,
            cursor,
            leaf: None,
            spilled: Vec::new(),
        })
    }

    /// Calls `each` with the keys that are left, in order, while it says to go
    /// on: what [`IndexScan::next`] gives one by one, with less work for each.
    pub fn for_each<E: From<StorageError>>(
        mut self,
        mut each: impl FnMut(&[u8]) -> std::result::Result<bool, E>,
    ) -> std::result::Result<(), E> {
        while self.cursor.valid {
            let Some(&(pid, first)) = self.cursor.stack.last() else {
                break;
            };
            let page = self.reader.read_page(pid)?;
            let sp = SlottedPageRef::new(&page)?;
            for idx in first..sp.cell_count() {
                let entry = key_at(&sp, idx)?;
                let goes_on = match entry.whole()? {
                    Some(entry) => each(entry)?,
                    None => each(&entry.read(self.reader)?)?,
                };
                if !goes_on {
                    return Ok(());
                }
            }
            self.cursor.advance_to_next_leaf(self.reader)?;
        }
        Ok(())
    }

    /// The next key, lent until the call after this one.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<&[u8]>> {
        if !self.cursor.valid {
            return Ok(None);
        }
        let Some(&(pid, idx)) = self.cursor.stack.last() else {
            return Ok(None);
        };
        if !matches!(&self.leaf, Some((held, _)) if *held == pid) {
            self.leaf = Some((pid, self.reader.read_page(pid)?));
        }
        let Some((_, page)) = &self.leaf else {
            return Ok(None);
        };
        let sp = SlottedPageRef::new(page)?;
        let count = sp.cell_count();
        if idx >= count {
            return Ok(None);
        }
        let entry = key_at(&sp, idx)?;
        if idx + 1 < count {
            if let Some(last) = self.cursor.stack.last_mut() {
                last.1 = idx + 1;
            }
        } else {
            self.cursor.advance_to_next_leaf(self.reader)?;
        }
        entry.lend(self.reader, &mut self.spilled).map(Some)
    }
}

fn split_index_leaf<V: Vfs>(
    tx: &mut WriteTx<V>,
    left_id: PageId,
    insert_idx: usize,
    new_cell: Vec<u8>,
) -> Result<(Vec<u8>, PageId)> {
    // A key that goes after the last one of the last leaf, as when keys come
    // in order: the leaf stays as it is, full, and the new one starts with
    // the key alone, instead of each having half.
    let (short, last) = {
        let bytes = tx.read_page(left_id)?;
        let sp = SlottedPageRef::new(&bytes)?;
        let count = sp.cell_count();
        let last = match insert_idx == count && count > 0 && sp.right_or_next() == NO_PAGE {
            true => Some(key_at(&sp, count - 1)?.read(tx)?),
            false => None,
        };
        (sp.short_cells(), last)
    };
    if let Some(sep_key) = last {
        let right_id = tx.allocate_page()?;
        let mut right = new_leaf(tx, right_id, PageKind::IndexLeaf)?;
        right.set_right_or_next(NO_PAGE);
        right.insert_cell(0, &new_cell)?;
        let left = tx.page_mut(left_id)?;
        SlottedPageMut::from_existing(left)?.set_right_or_next(right_id);
        return Ok((sep_key, right_id));
    }

    let (last, right_id) = split_leaf(tx, left_id, None, insert_idx, &new_cell)?;
    Ok((key_of(short, &last)?.read(tx)?, right_id))
}

fn propagate_index_split<V: Vfs>(
    tx: &mut WriteTx<V>,
    root: &mut PageId,
    mut path: Vec<(PageId, usize)>,
    mut left_child: PageId,
    mut sep_key: Vec<u8>,
    mut right_child: PageId,
) -> Result<()> {
    while let Some((parent_id, slot)) = path.pop() {
        let new_entry = encode_index_interior_cell(tx, left_child, &sep_key)?;
        let fits = {
            let buf = tx.page_mut(parent_id)?;
            let mut sp = SlottedPageMut::from_existing(buf)?;
            if slot < sp.cell_count() {
                match sp.insert_cell(slot, &new_entry) {
                    Ok(()) => {
                        let mut next = sp.as_ref().cell(slot + 1)?.to_vec();
                        next[0..4].copy_from_slice(&right_child.to_le_bytes());
                        sp.replace_cell(slot + 1, &next)?;
                        true
                    }
                    Err(StorageError::PageFull) => false,
                    Err(err) => return Err(err),
                }
            } else {
                match sp.insert_cell(slot, &new_entry) {
                    Ok(()) => {
                        sp.set_right_or_next(right_child);
                        true
                    }
                    Err(StorageError::PageFull) => false,
                    Err(err) => return Err(err),
                }
            }
        };
        if fits {
            return Ok(());
        }

        // Split interior page (new_entry is already encoded; pass it directly to avoid leaking overflow).
        let (promoted_sep, new_right_parent) =
            split_index_interior(tx, parent_id, slot, new_entry, right_child)?;
        left_child = parent_id;
        sep_key = promoted_sep;
        right_child = new_right_parent;
    }

    let new_root = tx.allocate_page()?;
    let entry = encode_index_interior_cell(tx, left_child, &sep_key)?;
    let buf = tx.page_mut(new_root)?;
    let mut sp = SlottedPageMut::init(buf, PageKind::IndexInterior);
    sp.insert_cell(0, &entry)?;
    sp.set_right_or_next(right_child);
    *root = new_root;
    Ok(())
}

/// Finds a split index `1..cells.len()` balancing byte weight across both halves.
/// When `drop_mid` is true (for interior nodes where the middle entry is promoted),
/// guarantees both `..mid` and `mid+1..` fit well within a single page.
fn byte_balanced_split(cells: &[Vec<u8>], drop_mid: bool) -> usize {
    let weights: Vec<usize> = cells.iter().map(|c| c.len() + 4).collect();
    let total: usize = weights.iter().sum();
    let half = total / 2;
    let mut acc = 0usize;
    if drop_mid {
        for (i, &w) in weights.iter().enumerate() {
            if i >= 1 && i + 1 < cells.len() && acc + w >= half {
                return i;
            }
            acc += w;
        }
        return (cells.len() / 2).clamp(1, cells.len() - 2);
    }
    for (i, &w) in weights.iter().enumerate() {
        acc += w;
        if acc >= half && i + 1 < cells.len() {
            return (i + 1).clamp(1, cells.len() - 1);
        }
    }
    (cells.len() / 2).clamp(1, cells.len() - 1)
}

fn split_index_interior<V: Vfs>(
    tx: &mut WriteTx<V>,
    parent_id: PageId,
    slot: usize,
    new_entry: Vec<u8>,
    right_child: PageId,
) -> Result<(Vec<u8>, PageId)> {
    let mut entries: Vec<Vec<u8>> = Vec::new();
    let mut rightmost: PageId;
    {
        let bytes = tx.read_page(parent_id)?;
        let sp = SlottedPageRef::new(&bytes)?;
        for i in 0..sp.cell_count() {
            entries.push(sp.cell(i)?.to_vec());
        }
        rightmost = sp.right_or_next();
    }
    entries.insert(slot, new_entry);
    if slot + 1 < entries.len() {
        entries[slot + 1][0..4].copy_from_slice(&right_child.to_le_bytes());
    } else {
        rightmost = right_child;
    }

    let mid = byte_balanced_split(&entries, true);
    let right_entries = entries.split_off(mid + 1);
    let mid_cell = entries.pop().unwrap();
    let mid_left = index_interior_left(&mid_cell)?;
    let promoted_sep = read_index_interior_key(tx, &mid_cell)?;
    let mid_ov = index_interior_overflow(&mid_cell)?;
    if mid_ov != NO_PAGE {
        free_overflow_chain(tx, mid_ov)?;
    }

    let right_id = tx.allocate_page()?;
    {
        let buf = tx.page_mut(parent_id)?;
        let mut sp = SlottedPageMut::init(buf, PageKind::IndexInterior);
        for (i, c) in entries.iter().enumerate() {
            sp.insert_cell(i, c)?;
        }
        sp.set_right_or_next(mid_left);
    }
    {
        let buf = tx.page_mut(right_id)?;
        let mut sp = SlottedPageMut::init(buf, PageKind::IndexInterior);
        for (i, c) in right_entries.iter().enumerate() {
            sp.insert_cell(i, c)?;
        }
        sp.set_right_or_next(rightmost);
    }
    Ok((promoted_sep, right_id))
}

fn reclaim_empty_index_child<V: Vfs>(
    tx: &mut WriteTx<V>,
    root: &mut PageId,
    path: Vec<(PageId, usize)>,
    empty_pid: PageId,
) -> Result<()> {
    // Free any overflow chain attached to the interior separator cell that will be deleted.
    if let Some(&(parent_id, slot)) = path.last() {
        let ov_to_free = {
            let bytes = tx.read_page(parent_id)?;
            let sp = SlottedPageRef::new(&bytes)?;
            if sp.cell_count() > 0 {
                let idx = if slot < sp.cell_count() {
                    slot
                } else {
                    sp.cell_count() - 1
                };
                index_interior_overflow(sp.cell(idx)?)?
            } else {
                NO_PAGE
            }
        };
        if ov_to_free != NO_PAGE {
            free_overflow_chain(tx, ov_to_free)?;
        }
    }
    reclaim_empty_child(tx, root, path, empty_pid, PageKind::IndexInterior)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::Arc,
    };

    use super::*;
    use crate::{
        page::FreelistTrunk,
        pager::{OpenOptions, Pager},
        record::{encode_index_entry, StorageValue},
        vfs::MemoryVfs,
    };

    /// A new database, and one as they were made before there were short cells.
    pub(super) fn pagers() -> [Arc<Pager<MemoryVfs>>; 2] {
        let open = || {
            let vfs = Arc::new(MemoryVfs::new());
            Pager::open(vfs, "tree.ferrous", OpenOptions::default()).unwrap()
        };
        let (new, old) = (open(), open());
        let mut tx = old.begin_write().unwrap();
        tx.header_mut().flags = 0;
        let page = tx.allocate_page().unwrap();
        tx.free_page(page).unwrap();
        tx.commit().unwrap();
        for (pager, short) in [(&new, true), (&old, false)] {
            let mut tx = pager.begin_write().unwrap();
            let root = TableBTree::create(&mut tx).unwrap();
            let page = tx.read_page(root).unwrap();
            assert_eq!(SlottedPageRef::new(&page).unwrap().short_cells(), short);
        }
        [new, old]
    }

    #[test]
    fn rows_are_found_with_numbers_missing_before_them_and_at_both_ends() {
        let ids = [i64::MIN, i64::MIN + 1, -3, -1, 0, 1, 2, 4, 5, i64::MAX];
        for pager in pagers() {
            let mut tx = pager.begin_write().unwrap();
            let mut table = TableBTree::create(&mut tx).unwrap();
            for id in ids {
                let row = id.to_le_bytes();
                assert!(TableBTree::put(&mut tx, &mut table, id, &row).unwrap());
            }
            let around = ids
                .iter()
                .flat_map(|id| [id.wrapping_sub(1), *id, id.wrapping_add(1)]);
            for id in around {
                let row = ids.contains(&id).then(|| id.to_le_bytes().to_vec());
                assert_eq!(TableBTree::get(&tx, table, id).unwrap(), row, "{id}");
            }
        }
    }

    #[test]
    fn the_trees_have_what_was_put_in_them_whatever_the_order() {
        // Around the numbers from which the cell of a row is longer, and rows
        // and keys of every length up to more than a page.
        let ids = [-200, 1 << 15, 1 << 22, 1 << 29].map(|id| id - 200);
        for pager in pagers() {
            let mut seed = 7u64;
            let mut random = move |below: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed % below
            };
            let mut tx = pager.begin_write().unwrap();
            let mut table = TableBTree::create(&mut tx).unwrap();
            let mut index = IndexBTree::create(&mut tx).unwrap();
            let mut rows: BTreeMap<i64, Vec<u8>> = BTreeMap::new();
            let mut keys: BTreeSet<Vec<u8>> = BTreeSet::new();
            let no_deletes = 0;
            for (round, deletes) in [no_deletes, 3, 9, 1].into_iter().enumerate() {
                for _ in 0..4_000 {
                    let id = ids[random(4) as usize] + random(400) as i64;
                    let len = match random(30) {
                        0 => random(9_000),
                        1..4 => random(1_100),
                        _ => random(40),
                    };
                    let value = match random(3) {
                        0 => StorageValue::Integer(random(50) as i64),
                        _ => StorageValue::Text("k".repeat(len as usize)),
                    };
                    let key = encode_index_entry(&[(&value, false)], id);
                    if random(10) < deletes {
                        let there = rows.remove(&id).is_some();
                        assert_eq!(TableBTree::delete(&mut tx, &mut table, id).unwrap(), there);
                        let near = keys.range(key.clone()..).next().unwrap_or(&key).clone();
                        let there = keys.remove(&near);
                        assert_eq!(
                            IndexBTree::delete(&mut tx, &mut index, &near).unwrap(),
                            there
                        );
                        continue;
                    }
                    let row = vec![round as u8; len as usize];
                    let new = TableBTree::put(&mut tx, &mut table, id, &row).unwrap();
                    assert_eq!(rows.insert(id, row).is_none(), new);
                    let new = IndexBTree::insert(&mut tx, &mut index, &key).unwrap();
                    assert_eq!(keys.insert(key), new);
                }

                let mut seen = HashSet::new();
                let count = TableBTree::verify(&tx, table, &mut seen).unwrap();
                assert_eq!(count, rows.len() as u64);
                let count = IndexBTree::verify(&tx, index, &mut seen).unwrap();
                assert_eq!(count, keys.len() as u64);

                let mut scan = TableScan::new(&tx, table).unwrap();
                for (id, row) in &rows {
                    assert_eq!(scan.next().unwrap(), Some((*id, &row[..])));
                    let found = TableBTree::get(&tx, table, *id).unwrap();
                    assert_eq!(found.as_ref(), Some(row));
                }
                assert_eq!(scan.next().unwrap(), None);
                let mut scan = IndexScan::new(&tx, index, None).unwrap();
                for key in &keys {
                    assert_eq!(scan.next().unwrap(), Some(&key[..]));
                    assert!(IndexBTree::contains(&tx, index, key).unwrap());
                }
                assert_eq!(scan.next().unwrap(), None);
                for id in ids.iter().flat_map(|id| (0..400).map(move |n| id + n)) {
                    let found = TableBTree::get(&tx, table, id).unwrap();
                    assert_eq!(found.as_ref(), rows.get(&id));
                }
            }
        }
    }

    #[test]
    fn what_is_deleted_together_is_what_would_be_one_by_one() {
        for (pager, start) in pagers().into_iter().zip([3u64, 17]) {
            let mut seed = start;
            let mut random = move |below: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed % below) as i64
            };
            const ROWS: i64 = 4_000;
            const HEADER_AND_CATALOG: usize = 2;
            // Some are longer than a page, and some keys are the same but for
            // their row.
            let key = |id: i64| {
                let value = match id % 9 {
                    0 => StorageValue::Integer(id % 40),
                    1 => StorageValue::Text(format!("{:05}{}", id * 7 % ROWS, "k".repeat(5_000))),
                    _ => StorageValue::Text(format!("{:05}{}", id * 7 % ROWS, "k".repeat(60))),
                };
                encode_index_entry(&[(&value, false)], id)
            };
            let row = |id: i64| vec![id as u8; if id % 50 == 0 { 9_000 } else { 200 }];
            let mut tx = pager.begin_write().unwrap();
            let mut table = TableBTree::create(&mut tx).unwrap();
            let mut index = IndexBTree::create(&mut tx).unwrap();
            let mut there = BTreeSet::new();
            for step in 0..30 {
                if step % 6 == 0 {
                    for id in (0..ROWS).filter(|id| step == 0 || id % 3 != 0) {
                        if there.insert(id) {
                            TableBTree::put(&mut tx, &mut table, id, &row(id)).unwrap();
                            IndexBTree::insert(&mut tx, &mut index, &key(id)).unwrap();
                        }
                    }
                }
                // All of a range, some of all of them, or a few: also some that
                // are not there, and some that are asked for twice.
                let gone: Vec<i64> = match step % 5 {
                    0 => {
                        let from = random(ROWS as u64);
                        (from..from + random(3_000)).collect()
                    }
                    1 => (-20..ROWS + 20).filter(|_| random(2) == 0).collect(),
                    2 => (0..ROWS).filter(|_| random(10) != 0).collect(),
                    3 => (0..random(6)).map(|_| random(ROWS as u64)).collect(),
                    _ => (0..ROWS).collect(),
                };
                let mut ids = gone.clone();
                ids.extend(gone.first());
                ids.sort_unstable();
                let mut keys: Vec<Vec<u8>> = ids.iter().map(|id| key(*id)).collect();
                keys.sort_unstable();
                let deleted = gone.iter().filter(|id| there.remove(id)).count();
                let rows = TableBTree::delete_in_order(&mut tx, &mut table, &ids).unwrap();
                let entries = IndexBTree::delete_in_order(&mut tx, &mut index, &keys).unwrap();
                assert_eq!((rows, entries), (deleted, deleted), "step {step}");

                let mut seen = HashSet::new();
                let rows = TableBTree::verify(&tx, table, &mut seen).unwrap();
                let keys = IndexBTree::verify(&tx, index, &mut seen).unwrap();
                assert_eq!((rows, keys), (there.len() as u64, there.len() as u64));
                // The pages of what is gone are free: none is lost.
                let mut free = 0;
                let mut trunk = tx.header().freelist_head;
                while trunk != NO_PAGE {
                    let page = tx.read_page(trunk).unwrap();
                    free += 1 + FreelistTrunk::count(&page).unwrap();
                    trunk = FreelistTrunk::next_trunk(&page).unwrap();
                }
                let (all, own) = (tx.header().total_pages as usize, seen.len());
                assert_eq!(all, HEADER_AND_CATALOG + own + free, "step {step}");

                let mut rows = TableScan::new(&tx, table).unwrap();
                for &id in &there {
                    assert_eq!(rows.next().unwrap(), Some((id, &row(id)[..])));
                    assert!(IndexBTree::contains(&tx, index, &key(id)).unwrap());
                }
                assert_eq!(rows.next().unwrap(), None);
            }
        }
    }

    #[test]
    fn ranges_that_are_nearly_emptied_take_nothing_else_with_them() {
        // Where a page is left with a single child, the child goes a level
        // up, and then there are leaves beside pages that are not.
        for (pager, start) in pagers().into_iter().zip([5u64, 11]) {
            let mut seed = start;
            let mut random = move |below: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed % below) as i64
            };
            const ROWS: i64 = 8_000;
            let key = |id: i64| {
                let text = format!("{id:06}{}", "k".repeat(90));
                encode_index_entry(&[(&StorageValue::Text(text), false)], id)
            };
            let mut tx = pager.begin_write().unwrap();
            let mut table = TableBTree::create(&mut tx).unwrap();
            let mut index = IndexBTree::create(&mut tx).unwrap();
            let mut there = BTreeSet::new();
            for step in 0..24 {
                let (from, every) = (
                    random(ROWS as u64),
                    [7, 400, 1_300, 2_500][random(4) as usize],
                );
                let range = from..(from + 500 + random(5_000)).min(ROWS);
                for id in if step % 8 == 0 { 0..ROWS } else { range } {
                    if step % 8 == 0 {
                        if there.insert(id) {
                            TableBTree::put(&mut tx, &mut table, id, &[7; 900]).unwrap();
                            IndexBTree::insert(&mut tx, &mut index, &key(id)).unwrap();
                        }
                    } else if id % every > 3 - step % 4 && there.remove(&id) {
                        assert!(TableBTree::delete(&mut tx, &mut table, id).unwrap());
                        assert!(IndexBTree::delete(&mut tx, &mut index, &key(id)).unwrap());
                    }
                }
                let mut seen = HashSet::new();
                let rows = TableBTree::verify(&tx, table, &mut seen).unwrap();
                let keys = IndexBTree::verify(&tx, index, &mut seen).unwrap();
                assert_eq!((rows, keys), (there.len() as u64, there.len() as u64));
                let mut rows = TableScan::new(&tx, table).unwrap();
                let mut keys = IndexScan::new(&tx, index, None).unwrap();
                for &id in &there {
                    assert_eq!(rows.next().unwrap().map(|(id, _)| id), Some(id));
                    assert_eq!(keys.next().unwrap(), Some(&key(id)[..]));
                }
                // All at once, and as many as are asked for.
                let expected: Vec<Vec<u8>> = there.iter().map(|&id| key(id)).collect();
                for most in [expected.len(), expected.len() / 2] {
                    let mut all = Vec::new();
                    let keys = IndexScan::new(&tx, index, None).unwrap();
                    keys.for_each(|key| {
                        all.push(key.to_vec());
                        Ok::<bool, StorageError>(all.len() < most)
                    })
                    .unwrap();
                    assert_eq!(all, expected[..most.max(1).min(expected.len())]);
                }
            }
        }
    }

    #[test]
    fn table_btree_insert_update_delete_overflow_and_cursor() {
        for pager in pagers() {
            let mut root = {
                let mut tx = pager.begin_write().unwrap();
                let r = TableBTree::create(&mut tx).unwrap();
                tx.commit().unwrap();
                r
            };

            // Insert 1,500 rows (forcing multi-level splits), including huge overflow rows.
            {
                let mut tx = pager.begin_write().unwrap();
                for i in 1..=1500i64 {
                    let payload = if i % 100 == 0 {
                        vec![(i % 251) as u8; 10_000] // triggers multi-page overflow chain!
                    } else {
                        format!("row-payload-{i:06}").into_bytes()
                    };
                    assert!(TableBTree::put(&mut tx, &mut root, i, &payload).unwrap());
                }
                tx.commit().unwrap();
            }

            // Verify all 1,500 rows via point lookup and cursor scan.
            {
                let view = pager.begin_read().unwrap();
                let mut visited = HashSet::new();
                assert_eq!(TableBTree::verify(&view, root, &mut visited).unwrap(), 1500);

                let mut matches = Vec::new();
                TableBTree::for_each_id(&view, root, &[300, 0, 42, 300, 1501], |id, data| {
                    matches.push((id, data.len()));
                    Ok::<_, StorageError>(())
                })
                .unwrap();
                assert_eq!(matches, [(300, 10_000), (42, 18), (300, 10_000)]);

                assert_eq!(
                    TableBTree::get(&view, root, 300).unwrap().unwrap(),
                    vec![(300 % 251) as u8; 10_000]
                );
                assert_eq!(
                    TableBTree::get(&view, root, 42).unwrap().unwrap(),
                    b"row-payload-000042"
                );

                let mut cur = TableBTree::cursor_first(&view, root).unwrap();
                let mut seen = 0i64;
                while let Some((k, _)) = cur.current(&view).unwrap() {
                    seen += 1;
                    assert_eq!(k, seen);
                    cur.next(&view).unwrap();
                }
                assert_eq!(seen, 1500);
            }

            // Update overflow -> small and small -> overflow, then delete 1,400 rows.
            {
                let mut tx = pager.begin_write().unwrap();
                assert!(!TableBTree::put(&mut tx, &mut root, 100, b"shrunk").unwrap());
                assert!(!TableBTree::put(&mut tx, &mut root, 1, &vec![7u8; 9000]).unwrap());
                for i in 101..=1500i64 {
                    assert!(TableBTree::delete(&mut tx, &mut root, i).unwrap());
                }
                tx.commit().unwrap();
            }

            {
                let view = pager.begin_read().unwrap();
                let mut visited = HashSet::new();
                assert_eq!(TableBTree::verify(&view, root, &mut visited).unwrap(), 100);
                assert_eq!(
                    TableBTree::get(&view, root, 100).unwrap().unwrap(),
                    b"shrunk"
                );
                assert_eq!(
                    TableBTree::get(&view, root, 1).unwrap().unwrap(),
                    vec![7u8; 9000]
                );
                assert_eq!(TableBTree::get(&view, root, 101).unwrap(), None);
            }
        }
    }

    #[test]
    fn index_btree_insert_delete_and_bidirectional_range_scan() {
        for pager in pagers() {
            let mut root = {
                let mut tx = pager.begin_write().unwrap();
                let r = IndexBTree::create(&mut tx).unwrap();
                tx.commit().unwrap();
                r
            };

            let mut expected: Vec<Vec<u8>> = Vec::new();
            {
                let mut tx = pager.begin_write().unwrap();
                for i in (0..800i64).rev() {
                    let val = if i % 97 == 0 {
                        // Long key triggering index overflow!
                        StorageValue::Text(format!("{i:04}-{}", "x".repeat(1500)))
                    } else {
                        StorageValue::Integer(i * 3 - 500)
                    };
                    let k = encode_index_entry(&[(&val, false)], i);
                    assert!(IndexBTree::insert(&mut tx, &mut root, &k).unwrap());
                    expected.push(k);
                }
                tx.commit().unwrap();
            }
            expected.sort();

            // Forward and reverse full scans match `expected`.
            {
                let view = pager.begin_read().unwrap();
                let mut visited = HashSet::new();
                assert_eq!(IndexBTree::verify(&view, root, &mut visited).unwrap(), 800);

                let mut fwd = Vec::new();
                let mut cur = IndexBTree::cursor_first(&view, root).unwrap();
                while let Some(k) = cur.current(&view).unwrap() {
                    fwd.push(k);
                    cur.next(&view).unwrap();
                }
                assert_eq!(fwd, expected);

                let mut rev = Vec::new();
                let mut cur = IndexBTree::cursor_last(&view, root).unwrap();
                while let Some(k) = cur.current(&view).unwrap() {
                    rev.push(k);
                    cur.prev(&view).unwrap();
                }
                rev.reverse();
                assert_eq!(rev, expected);
            }

            // Delete half the keys and re-verify.
            {
                let mut tx = pager.begin_write().unwrap();
                for (idx, k) in expected.iter().enumerate() {
                    if idx % 2 == 0 {
                        assert!(IndexBTree::delete(&mut tx, &mut root, k).unwrap());
                    }
                }
                tx.commit().unwrap();
            }

            {
                let view = pager.begin_read().unwrap();
                let mut visited = HashSet::new();
                assert_eq!(IndexBTree::verify(&view, root, &mut visited).unwrap(), 400);
            }
        }
    }

    /// A number without a row is before the entries of all its rows, those of
    /// the lowest and the highest row too, and after those of the number before.
    #[test]
    fn rows_looked_for_one_after_the_other_are_those_that_there_are() {
        // Some numbers are missing, alone and in a row, and some rows go on in
        // other pages.
        let is_there =
            |id: RowId| (1..900).contains(&id) && id % 7 != 3 && !(200..260).contains(&id);
        let payload = |id: RowId| vec![id as u8; if id % 50 == 0 { 9000 } else { 40 }];
        let all = -2..905;
        let orders: [Vec<RowId>; 4] = [
            all.clone().collect(),
            all.clone().rev().collect(),
            all.clone().map(|id| id * 37 % 905).collect(),
            all.clone().map(|id| id / 2).collect(),
        ];
        for pager in pagers() {
            let mut tx = pager.begin_write().unwrap();
            let mut root = TableBTree::create(&mut tx).unwrap();
            for id in all.clone().filter(|&id| is_there(id)) {
                TableBTree::put(&mut tx, &mut root, id, &payload(id)).unwrap();
            }
            for ids in &orders {
                let mut near = Near::default();
                for &id in ids {
                    let found = TableBTree::get_near(&tx, root, id, &mut near, <[u8]>::to_vec);
                    let expected = is_there(id).then(|| payload(id));
                    assert!(found.unwrap() == expected, "row {id}");
                }
            }
        }
    }

    #[test]
    fn entries_are_found_by_their_first_value() {
        let value = |n: i64| match n % 11 {
            0 => StorageValue::Null,
            1 => StorageValue::Real(n as f64 / 4.0),
            2 => StorageValue::Text(format!("{n}")),
            3 => StorageValue::Integer(i64::MIN + n),
            4 => StorageValue::Integer(i64::MAX - n),
            _ => StorageValue::Integer(n / 40 - 30),
        };
        let only_numbers = |n: i64| StorageValue::Integer(n / 40 - 30);
        let two = |n: i64| {
            let second = StorageValue::Integer(n % 3);
            encode_index_entry(&[(&only_numbers(n), false), (&second, false)], n)
        };
        let row = |n: i64| match n % 40 {
            7 => i64::MIN,
            8 => i64::MAX,
            _ => n - 1500,
        };
        let kinds: [&dyn Fn(i64) -> Vec<u8>; 3] = [
            &|n| encode_index_entry(&[(&value(n), false)], row(n)),
            &|n| encode_index_entry(&[(&only_numbers(n), false)], row(n)),
            &two,
        ];
        for pager in pagers() {
            for entry_of in kinds {
                let entries: BTreeSet<Vec<u8>> = (0..3000).map(entry_of).collect();
                let mut tx = pager.begin_write().unwrap();
                let mut root = IndexBTree::create(&mut tx).unwrap();
                for entry in &entries {
                    IndexBTree::insert(&mut tx, &mut root, entry).unwrap();
                }
                let wanted = (-60..90).map(StorageValue::Integer);
                let wanted = wanted.chain((0..3000).step_by(7).map(value));
                for value in wanted {
                    let mut key = encode_index_entry(&[(&value, false)], 0);
                    key.truncate(key.len() - 8);
                    let mut found = Vec::new();
                    IndexBTree::for_each_from(&tx, root, &key, |entry| {
                        found.push(entry.to_vec());
                        Ok::<bool, StorageError>(found.len() < 90)
                    })
                    .unwrap();
                    let from = entries.range(key.clone()..).take(90);
                    assert!(from.eq(&found), "{value:?}");
                }
            }
        }
    }

    #[test]
    fn table_btree_coalesces_underfull_leaves_on_sparse_deletes() {
        for pager in pagers() {
            let mut root = {
                let mut tx = pager.begin_write().unwrap();
                let r = TableBTree::create(&mut tx).unwrap();
                tx.commit().unwrap();
                r
            };

            // Insert 600 rows with 120-byte payloads -> spans many leaf pages.
            {
                let mut tx = pager.begin_write().unwrap();
                let payload = vec![b'X'; 120];
                for id in 1..=600i64 {
                    TableBTree::put(&mut tx, &mut root, id, &payload).unwrap();
                }
                tx.commit().unwrap();
            }
            let pages_before = {
                let view = pager.begin_read().unwrap();
                let mut visited = HashSet::new();
                assert_eq!(TableBTree::verify(&view, root, &mut visited).unwrap(), 600);
                visited.len()
            };

            // Sparsely delete 4 out of every 5 rows so every leaf drops below 25% occupancy
            // WITHOUT becoming completely empty (tests leaf coalescing, not empty reclamation!).
            {
                let mut tx = pager.begin_write().unwrap();
                for id in 1..=600i64 {
                    if id % 5 != 0 {
                        assert!(TableBTree::delete(&mut tx, &mut root, id).unwrap());
                    }
                }
                tx.commit().unwrap();
            }

            let pages_after = {
                let view = pager.begin_read().unwrap();
                let mut visited = HashSet::new();
                assert_eq!(TableBTree::verify(&view, root, &mut visited).unwrap(), 120);
                for id in 1..=600i64 {
                    let got = TableBTree::get(&view, root, id).unwrap();
                    assert_eq!(got.is_some(), id % 5 == 0);
                }
                visited.len()
            };

            assert!(
                pages_after < pages_before,
                "expected leaf coalescing to shrink tree pages ({pages_after} vs {pages_before})"
            );
        }
    }
}
