//! Cells that fit where they go.
//!
//! [`TableBTree::put`] and [`IndexBTree::insert`] change a tree as they go
//! down and back up it, so an error can leave a change half made, and whoever
//! changes several trees with them needs a savepoint to undo it. Most of the
//! time nothing of that is needed: the leaf a cell goes in has room for it, and
//! no other page changes.
//!
//! Here the two halves are apart. A [`Spot`] says where a cell goes, and is
//! found without changing anything: there is none where the tree would have to
//! split, or where what is there already matters ([`Room`]). Once there is a
//! spot in each tree, and [`WriteTx::hold`] has their pages in the write set,
//! writing the cells cannot fail.

use super::*;

/// Where a cell goes in a leaf that has room for it. It is right until the
/// tree is changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spot {
    page: PageId,
    index: usize,
    /// Whether the page was in the write set when the spot was found.
    held: bool,
}

/// What is found of where a cell goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Room {
    Here(Spot),
    /// Its leaf has no room, and nothing else is in the way.
    Full,
    /// It is not that simple: what is there already matters, or may.
    Unsure,
}

/// The last leaf of a tree, kept from one insertion to the next: where keys
/// that come in order go, without going down the tree for each.
///
/// It is of one transaction, and is looked for again after any change to what
/// pages there are ([`WriteTx::shape`]), which is what a leaf needs to stop
/// being the last, or to become a page of something else.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tail {
    root: PageId,
    leaf: PageId,
    shape: u64,
    /// Whether the last key went after all the others, so that the next one
    /// is looked for there first.
    in_order: bool,
}

impl Tail {
    fn known<V: Vfs>(&self, tx: &WriteTx<V>, root: PageId) -> Option<PageId> {
        (self.shape == tx.shape() && self.root == root).then_some(self.leaf)
    }

    fn found<V: Vfs>(&mut self, tx: &WriteTx<V>, root: PageId, leaf: PageId) {
        self.root = root;
        self.leaf = leaf;
        self.shape = tx.shape();
    }
}

impl<V: Vfs> WriteTx<V> {
    /// Puts the page of `spot` in the write set, as it is. With it there,
    /// writing the cell of the spot cannot fail.
    pub fn hold(&mut self, spot: &Spot) -> Result<()> {
        match spot.held {
            true => Ok(()),
            false => self.page_mut(spot.page).map(|_| ()),
        }
    }

    fn held(&mut self, spot: Spot) -> SlottedPageMut<'_> {
        let page = self.page_mut(spot.page);
        SlottedPageMut::known(page.expect("the page of a spot is held"))
    }
}

impl TableBTree {
    /// Where a row of `len` bytes goes that comes after all the others, if
    /// `row_id` does.
    pub fn spot_after_last<V: Vfs>(
        tx: &WriteTx<V>,
        root: PageId,
        tail: &mut Tail,
        row_id: RowId,
        len: usize,
    ) -> Result<Room> {
        if len > max_inline_payload(tx.page_size()) {
            return Ok(Room::Unsure);
        }
        let leaf = match tail.known(tx, root) {
            Some(leaf) => leaf,
            None => {
                let mut cur = root;
                while let Some(next) = tx.with_page(cur, |bytes| {
                    let page = SlottedPageRef::new(bytes)?;
                    match page.kind()? {
                        PageKind::TableLeaf => Ok(None),
                        PageKind::TableInterior => Ok(Some(page.right_or_next())),
                        other => Err(unexpected(other, "TableBTree")),
                    }
                })? {
                    cur = next;
                }
                tail.found(tx, root, cur);
                cur
            }
        };
        tx.look(leaf, |bytes, held| {
            let page = SlottedPageRef::new(bytes)?;
            let index = page.cell_count();
            let after = match index {
                0 => true,
                _ => row_at(&page, index - 1)?.0 < row_id,
            };
            let header = Header::of_row(page.short_cells(), row_id, len, NO_PAGE);
            Ok(match after {
                true if page.fits(header.as_slice().len() + len) => Room::Here(Spot {
                    page: leaf,
                    index,
                    held,
                }),
                true => Room::Full,
                false => Room::Unsure,
            })
        })
    }

    /// Writes a row at the spot that was found for it, whose page is held.
    pub fn put_at<V: Vfs>(tx: &mut WriteTx<V>, spot: Spot, row_id: RowId, payload: &[u8]) {
        let mut page = tx.held(spot);
        let short = page.as_ref().short_cells();
        let header = Header::of_row(short, row_id, payload.len(), NO_PAGE);
        page.insert_fitting(spot.index, [header.as_slice(), payload]);
    }
}

/// Where the leaves of an index start, of those that entries went in: the one
/// that another entry goes in is found here, and not from the root down.
///
/// It is of one index and one transaction. What it says may be old, as the
/// tree splits, and is never relied on: an entry that goes between two others
/// of a leaf goes in that leaf, whatever led there. That only takes the leaf to
/// be still of the index, which it is until a page is freed or changes are
/// undone ([`WriteTx::taken`]).
///
/// Only entries of numbers are kept, all of the same type.
#[derive(Debug, Clone, Default)]
pub struct Leaves {
    taken: u64,
    tag: u8,
    /// What every entry of each leaf is above, in order.
    above: Vec<u128>,
    leaves: Vec<PageId>,
    /// How many entries were looked for from the root.
    missed: usize,
}

impl Leaves {
    /// Until this many entries, as in a small transaction, nothing is kept.
    const FROM: usize = 16;
    /// With more leaves than these, putting another among them takes longer
    /// than what is gained.
    const MOST: usize = 1 << 13;

    /// The leaf that `key` may go in.
    fn leaf_of(&self, taken: u64, key: &[u8]) -> Option<PageId> {
        if self.taken != taken || self.leaves.is_empty() {
            return None;
        }
        let (tag, number) = number_of(key)?;
        if tag != self.tag {
            return None;
        }
        let after = self.above.partition_point(|&above| above < number);
        self.leaves.get(after.checked_sub(1)?).copied()
    }

    /// Keeps the leaf where `key` goes, whose entries are all above `above`.
    fn found(&mut self, taken: u64, key: &[u8], above: u128, leaf: PageId) {
        self.missed += 1;
        if self.missed < Self::FROM {
            return;
        }
        let Some((tag, _)) = number_of(key) else {
            return;
        };
        if self.taken != taken || self.tag != tag {
            self.above.clear();
            self.leaves.clear();
            self.taken = taken;
            self.tag = tag;
        }
        let at = self.above.partition_point(|&other| other < above);
        if self.above.get(at) == Some(&above) {
            self.leaves[at] = leaf;
        } else if self.leaves.len() < Self::MOST {
            self.above.insert(at, above);
            self.leaves.insert(at, leaf);
        }
    }
}

/// What is known of an index from one insertion to the next.
#[derive(Debug, Clone, Default)]
pub struct Trail {
    tail: Tail,
    leaves: Leaves,
}

/// What is found at each page on the way down to a leaf.
enum Step {
    Down {
        child: PageId,
        rightmost: bool,
        above: Option<u128>,
    },
    Leaf {
        room: Room,
        at_end: bool,
    },
}

impl IndexBTree {
    /// Where the entry `key` goes, which ends in the number of its row. With
    /// `unique`, only if no other row has the same value.
    ///
    /// It is [`Room::Unsure`] if the entry or its value is there, or may be in
    /// the leaf beside.
    pub fn spot<V: Vfs>(
        tx: &WriteTx<V>,
        root: PageId,
        trail: &mut Trail,
        key: &[u8],
        unique: bool,
    ) -> Result<Room> {
        if key.len() > max_inline_payload(tx.page_size()) {
            return Ok(Room::Unsure);
        }
        let Trail { tail, leaves } = trail;
        if tail.in_order {
            if let Some(leaf) = tail.known(tx, root) {
                let spot = tx.look(leaf, |bytes, held| {
                    let page = SlottedPageRef::new(bytes)?;
                    let count = page.cell_count();
                    let Some(last) = count.checked_sub(1) else {
                        return Ok(None);
                    };
                    let Some(last) = key_at(&page, last)?.whole()? else {
                        return Ok(None);
                    };
                    if cmp_inline(last, key).is_ge()
                        || (unique && is_same_value(last, key))
                        || !fits_key(&page, key)
                    {
                        return Ok(None);
                    }
                    Ok(Some(Spot {
                        page: leaf,
                        index: count,
                        held,
                    }))
                })?;
                if let Some(spot) = spot {
                    return Ok(Room::Here(spot));
                }
            }
        } else if let Some(leaf) = leaves.leaf_of(tx.taken(), key) {
            let room = tx.look(leaf, |bytes, held| {
                let page = SlottedPageRef::new(bytes)?;
                if page.kind()? != PageKind::IndexLeaf {
                    return Ok(None);
                }
                match search_index_leaf(tx, &page, key)? {
                    Ok(_) => Ok(Some(Room::Unsure)),
                    Err(index) if index == 0 || index == page.cell_count() => Ok(None),
                    Err(index) => room_at(&page, leaf, held, index, key, unique).map(Some),
                }
            })?;
            if let Some(room) = room {
                return Ok(room);
            }
        }

        let mut cur = root;
        // Whether `cur` is the first page of its level, and the last one.
        let (mut first, mut last) = (true, true);
        // What every entry of `cur` is above, if it is told by a number.
        let mut above = Some(0);
        loop {
            let step = tx.look(cur, |bytes, held| {
                let page = SlottedPageRef::new(bytes)?;
                let count = page.cell_count();
                match page.kind()? {
                    PageKind::IndexInterior => {
                        let slot = search_index_interior(tx, &page, key)?;
                        first &= slot == 0;
                        Ok(Step::Down {
                            child: index_interior_child(&page, slot)?,
                            rightmost: slot == count,
                            above: match slot {
                                0 => above,
                                _ => number_below(page.cell(slot - 1)?, key)?,
                            },
                        })
                    }
                    PageKind::IndexLeaf => {
                        let Err(index) = search_index_leaf(tx, &page, key)? else {
                            return Ok(Step::Leaf {
                                room: Room::Unsure,
                                at_end: false,
                            });
                        };
                        let in_the_leaf_beside =
                            unique && ((index == 0 && !first) || (index == count && !last));
                        Ok(Step::Leaf {
                            room: match in_the_leaf_beside {
                                true => Room::Unsure,
                                false => room_at(&page, cur, held, index, key, unique)?,
                            },
                            at_end: last && index == count,
                        })
                    }
                    other => Err(unexpected(other, "IndexBTree")),
                }
            })?;
            match step {
                Step::Down {
                    child,
                    rightmost,
                    above: found,
                } => {
                    last &= rightmost;
                    above = found;
                    cur = child;
                }
                Step::Leaf { room, at_end } => {
                    tail.in_order = at_end;
                    if at_end {
                        tail.found(tx, root, cur);
                    } else if let Some(above) = above {
                        leaves.found(tx.taken(), key, above, cur);
                    }
                    return Ok(room);
                }
            }
        }
    }

    /// Writes an entry at the spot that was found for it, whose page is held.
    pub fn insert_at<V: Vfs>(tx: &mut WriteTx<V>, spot: Spot, key: &[u8]) {
        let mut page = tx.held(spot);
        let header = Header::of_key(page.as_ref().short_cells(), key.len(), NO_PAGE);
        page.insert_fitting(spot.index, [header.as_slice(), key]);
    }

    /// Whether some row has the value of `lowest`, which is the smallest entry
    /// that the value can have. `None` if the leaf it would be in does not tell.
    pub fn has_value<R: PageReader>(
        reader: &R,
        root: PageId,
        lowest: &[u8],
    ) -> Result<Option<bool>> {
        let mut cur = root;
        let mut last = true;
        loop {
            let step = reader.with_page(cur, |bytes| {
                let page = SlottedPageRef::new(bytes)?;
                let count = page.cell_count();
                match page.kind()? {
                    PageKind::IndexInterior => {
                        let slot = search_index_interior(reader, &page, lowest)?;
                        last &= slot == count;
                        Ok(Err(index_interior_child(&page, slot)?))
                    }
                    PageKind::IndexLeaf => {
                        let (Ok(index) | Err(index)) = search_index_leaf(reader, &page, lowest)?;
                        if index == count {
                            return Ok(Ok(last.then_some(false)));
                        }
                        let entry = key_at(&page, index)?.whole()?;
                        Ok(Ok(entry.map(|entry| is_same_value(entry, lowest))))
                    }
                    other => Err(unexpected(other, "IndexBTree")),
                }
            })?;
            match step {
                Ok(found) => return Ok(found),
                Err(child) => cur = child,
            }
        }
    }
}

/// Whether the entry `key` can be put before the cell `index` of `page`, which
/// is the leaf it goes in, where no entry is the same.
fn room_at(
    page: &SlottedPageRef<'_>,
    leaf: PageId,
    held: bool,
    index: usize,
    key: &[u8],
    unique: bool,
) -> Result<Room> {
    if unique {
        for beside in [index.checked_sub(1), Some(index)].into_iter().flatten() {
            if beside < page.cell_count() {
                // One that goes on in overflow pages may be of the same value,
                // and is not read to find out.
                let entry = key_at(page, beside)?.whole()?;
                if entry.is_none_or(|entry| is_same_value(entry, key)) {
                    return Ok(Room::Unsure);
                }
            }
        }
    }
    Ok(match fits_key(page, key) {
        true => Room::Here(Spot {
            page: leaf,
            index,
            held,
        }),
        false => Room::Full,
    })
}

/// The type of an entry of a number, and what puts it in order among those of
/// the same type: the number, and that of its row.
fn number_of(key: &[u8]) -> Option<(u8, u128)> {
    let (&[tag], number) = key.split_first_chunk()?;
    Some((tag, u128::from_be_bytes(number.try_into().ok()?)))
}

/// What the entries after the cell of an interior page are above, of those of
/// the type of `key`. `None` if the cell does not have its whole entry.
fn number_below(cell: &[u8], key: &[u8]) -> Result<Option<u128>> {
    if index_interior_overflow(cell)? != NO_PAGE {
        return Ok(None);
    }
    let entry = cell.get(INDEX_INTERIOR_HDR..).and_then(number_of);
    Ok(match (entry, number_of(key)) {
        (Some((of, number)), Some((tag, _))) if of == tag => Some(number),
        (Some(_), Some(_)) => Some(0),
        _ => None,
    })
}

/// Whether the page has room for the entry `key`, with none of it elsewhere.
fn fits_key(page: &SlottedPageRef<'_>, key: &[u8]) -> bool {
    let header = Header::of_key(page.short_cells(), key.len(), NO_PAGE);
    page.fits(header.as_slice().len() + key.len())
}

/// Whether an entry is of the same value as `key`: equal but for the number of
/// the row, which both end with.
fn is_same_value(entry: &[u8], key: &[u8]) -> bool {
    let value = key.len().saturating_sub(8);
    entry.len() == key.len() && entry[..value] == key[..value]
}

fn unexpected(kind: PageKind, tree: &str) -> StorageError {
    StorageError::Corrupt(format!("unexpected page kind {kind:?} in {tree}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        btree::tests::pagers,
        record::{encode_index_entry, StorageValue},
        vfs::MemoryVfs,
    };

    fn entry(value: i64, row: RowId) -> Vec<u8> {
        encode_index_entry(&[(&StorageValue::Integer(value), false)], row)
    }

    fn entries<R: PageReader>(reader: &R, root: PageId) -> Vec<Vec<u8>> {
        let mut found = Vec::new();
        IndexBTree::for_each_from(reader, root, &[], |key| {
            found.push(key.to_vec());
            Ok::<_, StorageError>(true)
        })
        .unwrap();
        found
    }

    /// As a statement does: at the spot if there is one, and else as ever.
    fn insert(
        tx: &mut WriteTx<MemoryVfs>,
        root: &mut PageId,
        trail: &mut Trail,
        key: &[u8],
        unique: bool,
    ) -> bool {
        match IndexBTree::spot(tx, *root, trail, key, unique).unwrap() {
            Room::Here(spot) => {
                tx.hold(&spot).unwrap();
                IndexBTree::insert_at(tx, spot, key);
                true
            }
            Room::Full | Room::Unsure => {
                IndexBTree::insert(tx, root, key).unwrap();
                false
            }
        }
    }

    #[test]
    fn a_tree_written_at_its_spots_is_the_tree_that_insert_makes() {
        for pager in pagers() {
            // Multiplied by a number with no factor of 5,000: all of them, mixed.
            for step in [1i64, 4_999, 1_237] {
                let mut tx = pager.begin_write().unwrap();
                let mut at_spots = IndexBTree::create(&mut tx).unwrap();
                let mut inserted = IndexBTree::create(&mut tx).unwrap();
                let mut trail = Trail::default();
                let mut spots = 0;
                for at in 0..5_000i64 {
                    let key = entry(at * step % 5_000, at);
                    spots += u32::from(insert(&mut tx, &mut at_spots, &mut trail, &key, false));
                    IndexBTree::insert(&mut tx, &mut inserted, &key).unwrap();
                }
                assert!(spots > 4_500, "step {step}: only {spots} had a spot");
                assert_eq!(entries(&tx, at_spots), entries(&tx, inserted));
                IndexBTree::verify(&tx, at_spots, &mut HashSet::new()).unwrap();
            }
        }
    }

    #[test]
    fn rows_put_after_the_last_are_those_that_put_makes() {
        for pager in pagers() {
            let mut tx = pager.begin_write().unwrap();
            let mut root = TableBTree::create(&mut tx).unwrap();
            let mut tail = Tail::default();
            let payload = |id: RowId| vec![id as u8; (id % 90) as usize];
            for id in 1..=3_000 {
                let row = payload(id);
                match TableBTree::spot_after_last(&tx, root, &mut tail, id, row.len()).unwrap() {
                    Room::Here(spot) => {
                        tx.hold(&spot).unwrap();
                        TableBTree::put_at(&mut tx, spot, id, &row);
                    }
                    Room::Unsure => panic!("row {id} is after all the others"),
                    Room::Full => assert!(TableBTree::put(&mut tx, &mut root, id, &row).unwrap()),
                }
            }
            // One that is there, or that goes before another, has no spot.
            for id in [1, 2_999, 3_000] {
                let room = TableBTree::spot_after_last(&tx, root, &mut tail, id, 1).unwrap();
                assert_eq!(room, Room::Unsure);
            }
            let long = max_inline_payload(tx.page_size()) + 1;
            let room = TableBTree::spot_after_last(&tx, root, &mut tail, 3_001, long).unwrap();
            assert_eq!(room, Room::Unsure);
            assert_eq!(
                TableBTree::verify(&tx, root, &mut HashSet::new()).unwrap(),
                3_000
            );
            for id in 1..=3_000 {
                assert_eq!(TableBTree::get(&tx, root, id).unwrap(), Some(payload(id)));
            }
        }
    }

    /// Wherever the other row with the value is, before or after the entry, in
    /// the same leaf or in the one beside.
    #[test]
    fn a_value_that_is_there_has_no_spot_where_it_has_to_be_alone() {
        for pager in pagers() {
            let mut tx = pager.begin_write().unwrap();
            let mut root = IndexBTree::create(&mut tx).unwrap();
            let mut trail = Trail::default();
            for value in 0..2_000 {
                insert(&mut tx, &mut root, &mut trail, &entry(value * 2, 10), true);
            }
            for value in 0..2_000 {
                for row in [5, 10, 15] {
                    let key = entry(value * 2, row);
                    let room = IndexBTree::spot(&tx, root, &mut trail, &key, true).unwrap();
                    assert_eq!(room, Room::Unsure, "value {value}, row {row}");
                }
                let lowest = |value| entry(value, RowId::MIN);
                let there = IndexBTree::has_value(&tx, root, &lowest(value * 2)).unwrap();
                assert_ne!(there, Some(false), "value {value}");
                let there = IndexBTree::has_value(&tx, root, &lowest(value * 2 + 1)).unwrap();
                assert_ne!(there, Some(true), "value {value}");
            }
            // A row more for a value is no trouble where it can have several. It
            // is of the last leaf, the only one that keys in order leave with room.
            let more = entry(3_998, 11);
            let alone = IndexBTree::spot(&tx, root, &mut trail, &more, true).unwrap();
            let with_others = IndexBTree::spot(&tx, root, &mut trail, &more, false).unwrap();
            assert_eq!(alone, Room::Unsure);
            assert!(matches!(with_others, Room::Here(_)), "{with_others:?}");
        }
    }

    /// The last leaf is not looked for again until some page is made or freed,
    /// and then it is.
    #[test]
    fn a_tail_is_forgotten_when_the_pages_change() {
        for pager in pagers() {
            let mut tx = pager.begin_write().unwrap();
            let mut root = TableBTree::create(&mut tx).unwrap();
            let mut tail = Tail::default();
            let row = [7u8; 100];
            for id in 1..=500 {
                TableBTree::put(&mut tx, &mut root, id, &row).unwrap();
            }
            assert!(TableBTree::spot_after_last(&tx, root, &mut tail, 501, 100).is_ok());
            assert_eq!(tail.known(&tx, root), Some(tail.leaf));

            tx.savepoint("before");
            for id in 501..=600 {
                TableBTree::put(&mut tx, &mut root.clone(), id, &row).unwrap();
            }
            assert_eq!(tail.known(&tx, root), None);
            assert!(TableBTree::spot_after_last(&tx, root, &mut tail, 601, 100).is_ok());
            tx.rollback_to("before").unwrap();
            assert_eq!(tail.known(&tx, root), None);

            // Empties the last leaves, whose pages are then free.
            for id in 400..=500 {
                TableBTree::delete(&mut tx, &mut root, id).unwrap();
            }
            assert_eq!(tail.known(&tx, root), None);
            let room = TableBTree::spot_after_last(&tx, root, &mut tail, 501, 100).unwrap();
            if let Room::Here(spot) = room {
                tx.hold(&spot).unwrap();
                TableBTree::put_at(&mut tx, spot, 501, &row);
            }
            TableBTree::verify(&tx, root, &mut HashSet::new()).unwrap();
        }
    }

    /// A page of the database is read and not changed until it is held, and
    /// what a savepoint keeps of it is as it was before.
    #[test]
    fn holding_a_spot_is_undone_with_its_savepoint() {
        for pager in pagers() {
            let mut tx = pager.begin_write().unwrap();
            let mut root = IndexBTree::create(&mut tx).unwrap();
            IndexBTree::insert(&mut tx, &mut root, &entry(1, 1)).unwrap();
            tx.commit().unwrap();

            let mut tx = pager.begin_write().unwrap();
            let key = entry(2, 2);
            let room = IndexBTree::spot(&tx, root, &mut Trail::default(), &key, true).unwrap();
            let Room::Here(spot) = room else {
                panic!("there is room in the only page: {room:?}");
            };
            assert!(!tx.has_changes());
            tx.savepoint("s");
            tx.hold(&spot).unwrap();
            IndexBTree::insert_at(&mut tx, spot, &key);
            assert_eq!(entries(&tx, root), [entry(1, 1), key.clone()]);
            tx.rollback_to("s").unwrap();
            assert_eq!(entries(&tx, root), [entry(1, 1)]);
        }
    }

    /// Entries go in and out in any order, with values of other types among
    /// them, and some of it is undone: what is kept of the leaves is old most
    /// of the time, and no entry goes in a wrong one.
    #[test]
    fn what_is_kept_of_the_leaves_never_puts_an_entry_in_another() {
        for pager in pagers() {
            for unique in [false, true] {
                let mut tx = pager.begin_write().unwrap();
                let mut root = IndexBTree::create(&mut tx).unwrap();
                let mut trail = Trail::default();
                let mut there = std::collections::BTreeSet::new();
                let mut state = 7u64;
                let mut below = |n: u64| {
                    // SplitMix64, as in the tests of the engine.
                    state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
                    let mixed = (state ^ (state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                    let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                    (mixed ^ (mixed >> 31)) % n
                };
                let mut led = 0;
                for row in 1..=12_000i64 {
                    let number = below(9_000) as i64 - 4_000;
                    let value = match below(40) {
                        0 => StorageValue::Null,
                        1 => StorageValue::Text(format!("{number:05}")),
                        _ => StorageValue::Integer(number),
                    };
                    let key = encode_index_entry(&[(&value, false)], row);
                    let alike = &key[..key.len() - 8];
                    let next = there.range(alike.to_vec()..).next();
                    let taken = unique
                        && next.is_some_and(|entry: &Vec<u8>| {
                            entry.len() == key.len() && entry.starts_with(alike)
                        });
                    led += usize::from(trail.leaves.leaf_of(tx.taken(), &key).is_some());
                    match IndexBTree::spot(&tx, root, &mut trail, &key, unique).unwrap() {
                        Room::Here(spot) => {
                            assert!(!taken, "row {row}: {value:?} is there");
                            tx.hold(&spot).unwrap();
                            IndexBTree::insert_at(&mut tx, spot, &key);
                            there.insert(key);
                        }
                        room => {
                            assert!(
                                room != Room::Full || !taken,
                                "row {row}: {value:?} is there"
                            );
                            if !taken {
                                IndexBTree::insert(&mut tx, &mut root, &key).unwrap();
                                there.insert(key);
                            }
                        }
                    }
                    // Many together, so that leaves are emptied and their pages
                    // are used again.
                    if row % 3_000 == 0 {
                        let undone = row % 2_000 == 0;
                        let (root_before, all) = (root, there.clone());
                        tx.savepoint("s");
                        for key in all.iter().skip(500).take(1_500) {
                            assert!(IndexBTree::delete(&mut tx, &mut root, key).unwrap());
                            there.remove(key);
                        }
                        if undone {
                            tx.rollback_to("s").unwrap();
                            (root, there) = (root_before, all);
                        }
                        tx.release("s").unwrap();
                    }
                }
                assert!(led > 6_000, "only {led} entries were led to a leaf");
                assert!(entries(&tx, root).into_iter().eq(there));
                IndexBTree::verify(&tx, root, &mut HashSet::new()).unwrap();
            }
        }
    }

    #[test]
    fn the_leaves_of_a_large_index_are_kept_up_to_a_limit() {
        let mut leaves = Leaves::default();
        let key = |value: i64| entry(value, 1);
        let of = |value: i64| number_of(&key(value)).unwrap().1;
        for at in 0..Leaves::MOST as i64 + 100 {
            leaves.found(1, &key(at * 10 + 5), of(at * 10), at as PageId);
        }
        assert_eq!(leaves.leaves.len(), Leaves::MOST);
        assert!(leaves.above.is_sorted());
        // Those of the first entries looked for were not kept.
        let first = Leaves::FROM as i64 - 1;
        assert_eq!(leaves.leaf_of(1, &key(first * 10 - 1)), None);
        assert_eq!(
            leaves.leaf_of(1, &key(first * 10 + 1)),
            Some(first as PageId)
        );
        // After an entry is taken out, all of it is old.
        assert_eq!(leaves.leaf_of(2, &key(first * 10 + 1)), None);
        leaves.found(2, &key(5), of(0), 77);
        assert_eq!(leaves.leaf_of(2, &key(900)), Some(77));
        // A text as long as a number is of another type.
        let text = StorageValue::Text("123456".to_string());
        let text = encode_index_entry(&[(&text, false)], 1);
        assert_eq!(leaves.leaf_of(2, &text), None);
    }
}
