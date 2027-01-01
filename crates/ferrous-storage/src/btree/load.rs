//! A table made at once, of rows that come in the order of their numbers.
//!
//! Putting them one by one goes down the tree for each, and changes pages of
//! the transaction, which is then not to be read meanwhile. Here the leaves are
//! filled apart, one after the other, as what the rows are made of is read, and
//! the transaction gets them when all are there, with the pages above them.

use super::*;

/// The rows of a table that has none yet.
pub struct TableLoad {
    short: bool,
    /// The leaves that are full, with the number of the last row of each.
    full: Vec<(Arc<[u8]>, RowId)>,
    /// The leaf that is being filled, whose last row has the number `last`.
    leaf: Vec<u8>,
    last: Option<RowId>,
    rows: u64,
    spilled: Vec<Spilled>,
}

/// What does not go in the cell of a row, for overflow pages.
struct Spilled {
    /// The leaf that has the cell, by its place among them.
    leaf: usize,
    /// Where the leaf has the number of the first overflow page.
    at: usize,
    rest: Vec<u8>,
}

impl TableLoad {
    /// For a table of the database that `reader` reads.
    pub fn new<R: PageReader>(reader: &R) -> Self {
        let mut load = Self {
            short: reader.header().flags & SHORT_CELLS != 0,
            full: Vec::new(),
            leaf: vec![0; reader.page_size()],
            last: None,
            rows: 0,
            spilled: Vec::new(),
        };
        load.start_leaf();
        load
    }

    fn start_leaf(&mut self) {
        SlottedPageMut::init(&mut self.leaf, PageKind::TableLeaf).set_short_cells(self.short);
    }

    /// How many rows there are.
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// Adds a row, whose number comes after that of the one before.
    #[inline]
    pub fn push(&mut self, row_id: RowId, payload: &[u8]) -> Result<()> {
        if self.last.is_some_and(|last| last >= row_id) {
            return Err(StorageError::Corrupt(format!(
                "row {row_id} comes too late to be loaded in order"
            )));
        }
        // Where the rest of a row goes is known when it has been written.
        let most = max_inline_payload(self.leaf.len());
        let (inline, rest, overflow) = match payload.len() <= most {
            true => (payload, &[][..], NO_PAGE),
            false => (&payload[..most], &payload[most..], PageId::MAX),
        };
        let header = Header::of_row(self.short, row_id, payload.len(), overflow);
        let header = header.as_slice();
        if !SlottedPageRef::known(&self.leaf).fits(header.len() + inline.len()) {
            self.end_leaf();
        }
        let mut leaf = SlottedPageMut::known(&mut self.leaf);
        let count = leaf.cell_count();
        leaf.insert_fitting(count, [header, inline]);
        if overflow != NO_PAGE {
            // The number is the end of the header, which is after the length
            // of the cell.
            let cell = SlottedPageRef::known(&self.leaf).content_start() + size_of::<u16>();
            self.spilled.push(Spilled {
                leaf: self.full.len(),
                at: cell + header.len() - size_of::<PageId>(),
                rest: rest.to_vec(),
            });
        }
        self.last = Some(row_id);
        self.rows += 1;
        Ok(())
    }

    fn end_leaf(&mut self) {
        if let Some(last) = self.last {
            self.full.push((Arc::from(&self.leaf[..]), last));
            self.start_leaf();
        }
    }

    /// Gives the rows to the table whose tree, which has none, starts at
    /// `root`, and says where the tree starts now.
    pub fn finish<V: Vfs>(mut self, tx: &mut WriteTx<V>, root: PageId) -> Result<PageId> {
        let is_empty = tx.with_page(root, |page| {
            let page = SlottedPageRef::new(page)?;
            Ok(page.kind()? == PageKind::TableLeaf && page.cell_count() == 0)
        })?;
        if !is_empty {
            return Err(StorageError::Corrupt(
                "rows are loaded in a table that has some".into(),
            ));
        }
        self.end_leaf();
        if self.full.is_empty() {
            return Ok(root);
        }

        let mut level: Vec<(PageId, RowId)> = Vec::with_capacity(self.full.len());
        for (leaf, last) in self.full {
            let page_id = match level.last() {
                None => root,
                Some(_) => tx.allocate_page()?,
            };
            tx.put_page(page_id, leaf)?;
            if let Some(&(before, _)) = level.last() {
                SlottedPageMut::known(tx.page_mut(before)?).set_right_or_next(page_id);
            }
            level.push((page_id, last));
        }
        for Spilled { leaf, at, rest } in self.spilled {
            let first = write_overflow_chain(tx, &rest)?;
            let leaf = tx.page_mut(level[leaf].0)?;
            leaf[at..at + size_of::<PageId>()].copy_from_slice(&first.to_le_bytes());
        }

        let entry = SlottedPageMut::len_with(&[&[0; TABLE_INTERIOR_CELL]]) - PAGE_HEADER_SIZE;
        let most = (tx.page_size() - PAGE_HEADER_SIZE) / entry + 1;
        while level.len() > 1 {
            let mut above = Vec::with_capacity(level.len() / most + 1);
            let mut left = &level[..];
            while !left.is_empty() {
                let mut count = left.len().min(most);
                // One that is left alone would be under a page with no cells.
                if left.len() - count == 1 {
                    count -= 1;
                }
                let (children, others) = left.split_at(count);
                left = others;
                let page_id = tx.allocate_page()?;
                let page = tx.page_mut(page_id)?;
                let mut page = SlottedPageMut::init(page, PageKind::TableInterior);
                let (&(right, last), children) = children.split_last().expect("there are some");
                for (at, &(child, last)) in children.iter().enumerate() {
                    page.insert_cell(at, &encode_table_interior_cell(child, last))?;
                }
                page.set_right_or_next(right);
                above.push((page_id, last));
            }
            level = above;
        }
        Ok(level[0].0)
    }
}

#[cfg(test)]
mod tests {
    use super::{super::tests::pagers, *};
    use crate::pager::{OpenOptions, Pager};
    use crate::vfs::MemoryVfs;

    /// Checks that a table has `rows`, as a tree that is whole.
    fn check(tx: &WriteTx<MemoryVfs>, root: PageId, rows: &[(RowId, Vec<u8>)]) {
        let count = TableBTree::verify(tx, root, &mut HashSet::new()).unwrap();
        assert_eq!(count, rows.len() as u64);
        let mut scan = TableScan::new(tx, root).unwrap();
        for (id, row) in rows {
            assert_eq!(scan.next().unwrap(), Some((*id, &row[..])));
        }
        assert_eq!(scan.next().unwrap(), None);
        for (id, row) in rows.iter().step_by(rows.len() / 50 + 1) {
            assert_eq!(TableBTree::get(tx, root, *id).unwrap().as_ref(), Some(row));
        }
    }

    fn load(tx: &mut WriteTx<MemoryVfs>, rows: &[(RowId, Vec<u8>)]) -> PageId {
        let root = TableBTree::create(tx).unwrap();
        let mut load = TableLoad::new(tx);
        for (id, row) in rows {
            load.push(*id, row).unwrap();
        }
        assert_eq!(load.rows(), rows.len() as u64);
        load.finish(tx, root).unwrap()
    }

    fn small() -> Arc<Pager<MemoryVfs>> {
        let options = OpenOptions {
            page_size: 512,
            ..Default::default()
        };
        Pager::open(Arc::new(MemoryVfs::new()), "small.ferrous", options).unwrap()
    }

    #[test]
    fn a_table_that_is_loaded_is_one_whose_rows_are_put_after() {
        let [new, old] = pagers();
        for pager in [new, old, small()] {
            let mut tx = pager.begin_write().unwrap();
            // Of every length, and with numbers around those from which the
            // cell of a row is longer.
            let first = [-3i64, (1 << 15) - 700, (1 << 22) - 700, (1 << 29) - 700];
            let ids = first.iter().flat_map(|&id| (id..id + 1500).step_by(2));
            let mut rows: Vec<_> = ids
                .map(|id| match id % 97 {
                    0 => (id, vec![id as u8; 9_000 + id as usize % 90]),
                    n => (id, vec![id as u8; n.unsigned_abs() as usize * 12 % 1_100]),
                })
                .collect();
            let mut root = load(&mut tx, &rows);
            check(&tx, root, &rows);

            // It goes on as any other.
            for id in (1 << 29) + 2000..(1 << 29) + 2600 {
                let row = vec![7; id as usize % 300];
                assert!(TableBTree::put(&mut tx, &mut root, id, &row).unwrap());
                rows.push((id, row));
            }
            for (id, row) in rows.iter_mut().step_by(3) {
                *row = vec![9; row.len() / 2 + 20];
                assert!(!TableBTree::put(&mut tx, &mut root, *id, row).unwrap());
            }
            check(&tx, root, &rows);
            let gone: Vec<_> = rows.iter().step_by(2).map(|(id, _)| *id).collect();
            for id in gone {
                assert!(TableBTree::delete(&mut tx, &mut root, id).unwrap());
            }
            let left: Vec<_> = rows.into_iter().skip(1).step_by(2).collect();
            check(&tx, root, &left);
        }
    }

    #[test]
    fn a_tree_of_any_number_of_leaves_has_no_page_without_a_row_under_it() {
        // A page of 512 bytes has three of these rows, and 32 pages under it.
        let row = vec![1; 90];
        let pager = small();
        for leaves in (0..70).chain(1020..1060) {
            let mut tx = pager.begin_write().unwrap();
            let rows: Vec<_> = (0..leaves * 3).map(|id| (id, row.clone())).collect();
            let root = load(&mut tx, &rows);
            check(&tx, root, &rows);
            let mut pages = vec![root];
            while let Some(page) = pages.pop() {
                let page = tx.read_page(page).unwrap();
                let page = SlottedPageRef::new(&page).unwrap();
                assert!(page.cell_count() > 0 || leaves == 0);
                if page.kind().unwrap() == PageKind::TableInterior {
                    pages.extend(
                        (0..=page.cell_count())
                            .map(|slot| table_interior_child(&page, slot).unwrap()),
                    );
                }
            }
        }
    }

    #[test]
    fn leaves_are_filled_to_the_last_byte_and_no_further() {
        let pager = small();
        let mut exact = 0;
        for length in 0..700 {
            let mut tx = pager.begin_write().unwrap();
            let rows: Vec<_> = (1..=60).map(|id| (id, vec![3; length])).collect();
            let root = load(&mut tx, &rows);
            check(&tx, root, &rows);
            let mut pages = vec![root];
            while let Some(page) = pages.pop() {
                let page = tx.read_page(page).unwrap();
                let page = SlottedPageRef::new(&page).unwrap();
                if page.kind().unwrap() == PageKind::TableLeaf {
                    exact += usize::from(page.contiguous_free() == 0);
                    continue;
                }
                pages.extend(
                    (0..=page.cell_count()).map(|slot| table_interior_child(&page, slot).unwrap()),
                );
            }
        }
        assert!(exact > 0);
    }

    #[test]
    fn rows_that_do_not_come_in_order_and_tables_that_have_rows_are_refused() {
        let pager = small();
        let mut tx = pager.begin_write().unwrap();
        let mut root = TableBTree::create(&mut tx).unwrap();
        let mut load = TableLoad::new(&tx);
        load.push(5, b"five").unwrap();
        for late in [5, 4, -1] {
            assert!(load.push(late, b"late").is_err());
        }
        TableBTree::put(&mut tx, &mut root, 1, b"one").unwrap();
        assert!(load.finish(&mut tx, root).is_err());
        check(&tx, root, &[(1, b"one".to_vec())]);
    }

    #[test]
    fn what_was_loaded_after_a_savepoint_is_undone() {
        let pager = small();
        let mut tx = pager.begin_write().unwrap();
        let kept = load(&mut tx, &[(1, vec![1; 2_000])]);
        let pages = tx.header().total_pages;
        tx.savepoint("s");
        let rows: Vec<_> = (0..900).map(|id| (id, vec![2; id as usize])).collect();
        let root = load(&mut tx, &rows);
        check(&tx, root, &rows);
        tx.rollback_to("s").unwrap();
        assert_eq!(tx.header().total_pages, pages);
        check(&tx, kept, &[(1, vec![1; 2_000])]);
        // The pages are taken again.
        let root = load(&mut tx, &rows);
        check(&tx, root, &rows);
        tx.commit().unwrap();
        let tx = pager.begin_write().unwrap();
        check(&tx, root, &rows);
    }
}
