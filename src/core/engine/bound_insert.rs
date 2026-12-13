//! A prepared `INSERT` run many times in a transaction, as a load does.
//!
//! What a row has to be to go in its table does not change from one run to the
//! next: it is looked at once, and kept in a [`BoundInsert`]. Then a row is
//! added in two steps. The first finds where each of its cells goes, and that
//! it breaks no constraint, without changing anything. The second writes the
//! cells, which cannot fail. So nothing has to be undone, and there is no
//! savepoint, which would keep a copy of each page that a row changes.
//!
//! Where a page is full and nothing else is in the way, its tree is split to
//! have the cell before the others are written. That may fail, and is the one
//! thing that a savepoint is for.
//!
//! A row for which the first step finds anything out of the ordinary is not
//! added here: a key that is there already, a parent that is not, a row that
//! does not fit in a page. Nothing was changed for it, and
//! [`insert_bound_row`](super::paged_dml::insert_bound_row) adds it, or says
//! what is wrong.

use std::{
    mem::{discriminant, Discriminant},
    sync::Arc,
};

use ferrous_storage::{
    record::encode_entry_into, IndexBTree, Room, RowId, Spot, TableBTree, Tail, Trail, Vfs, WriteTx,
};

use crate::core::{
    paged::{dispatch_tx, encode_values_into, lent_value, CatalogState, IndexMeta, PagedWriteTx},
    paged_dml::takes_bound_rows,
    parser::command::SQLCommand,
    row::{DataType, Real},
    table::{canonical_type, ColumnSchema, Constraint},
};

/// How many statements a transaction keeps. More than these that take turns
/// are looked at again each time, as if there were no place for them.
const KEPT: usize = 16;

/// What is undone if a tree cannot be split.
const SPLIT: &str = "\0split";

/// The prepared `INSERT`s that ran in a transaction. Whatever changes the
/// schema, or puts another catalog in its place, has to empty it.
#[derive(Default)]
pub(crate) struct BoundInserts {
    kept: Vec<(Arc<SQLCommand>, Option<BoundInsert>)>,
}

impl BoundInserts {
    /// What is known of `command`, an `INSERT` of one row with a parameter for
    /// each column. `None` if its rows are not only cells to be written.
    pub(crate) fn of(
        &mut self,
        command: &Arc<SQLCommand>,
        catalog: &CatalogState,
        table: &str,
        columns: Option<&[String]>,
    ) -> Option<&mut BoundInsert> {
        let found = self
            .kept
            .iter()
            .position(|(kept, _)| Arc::ptr_eq(kept, command));
        let at = match found {
            Some(at) => at,
            None => {
                if self.kept.len() == KEPT {
                    self.kept.remove(0);
                }
                let made = BoundInsert::new(catalog, table, columns);
                self.kept.push((Arc::clone(command), made));
                self.kept.len() - 1
            }
        };
        let kept = self.kept[at].1.as_mut();
        debug_assert!(
            match (&kept, BoundInsert::new(catalog, table, columns)) {
                (Some(kept), Some(made)) => kept.says_the_same(&made),
                (None, None) => true,
                _ => false,
            },
            "the schema changed and what was kept of it for '{table}' was not emptied"
        );
        kept
    }

    pub(crate) fn clear(&mut self) {
        self.kept.clear();
    }
}

/// Where the catalog has an index, and its number, to know that it still does.
#[derive(Clone, Copy, PartialEq, Debug)]
enum IndexPlace {
    Key(usize, u64),
    Named(usize, u64),
}

impl IndexPlace {
    fn of(self, catalog: &CatalogState) -> Option<&IndexMeta> {
        let (index, id) = match self {
            IndexPlace::Key(at, id) => (catalog.key_indexes.at(at)?, id),
            IndexPlace::Named(at, id) => (catalog.indexes.at(at)?, id),
        };
        (index.object_id == id).then_some(index)
    }

    fn of_mut(self, catalog: &mut CatalogState) -> Option<&mut IndexMeta> {
        match self {
            IndexPlace::Key(at, _) => catalog.key_indexes.at_mut(at),
            IndexPlace::Named(at, _) => catalog.indexes.at_mut(at),
        }
    }
}

/// An index that has an entry for each row.
struct Tree {
    index: IndexPlace,
    column: usize,
    unique: bool,
    trail: Trail,
    /// The entry of the row that is being added, and where it goes. `None` if
    /// its leaf is full, and once it is written.
    entry: Vec<u8>,
    spot: Option<Spot>,
}

/// A column whose values have to be keys of another table.
struct Parent {
    column: usize,
    /// The key index of the other table.
    key: IndexPlace,
    known: KnownKeys,
}

/// Numbers that were found in an index. Many rows of a load have the same
/// parent, and it is looked for in the tree only the first time.
///
/// A number has one place, where it stays until another takes it: what is kept
/// has a limit, and is asked for with a multiplication. What is written beside
/// it tells when it was found: once any entry is taken out of an index, nothing
/// of this is known any more.
#[derive(Default)]
struct KnownKeys {
    places: Vec<Known>,
    /// How many were looked for before there were places.
    unplaced: usize,
}

impl KnownKeys {
    /// Until this many rows, as in a small transaction, there are no places.
    const FROM: usize = 32;
    const LEAST: usize = 1 << 10;
    const MOST: usize = 1 << 14;

    /// The place where the number of `entry` goes, and what is there when it is
    /// known. `None` for what is not a number, or if there are no places.
    fn place(&mut self, entry: &[u8], taken: u64) -> Option<(&mut Known, Known)> {
        let (&[tag], rest) = entry.split_first_chunk()?;
        let (value, row) = rest.split_first_chunk()?;
        if row.len() != size_of::<RowId>() || self.places.is_empty() {
            return None;
        }
        let value = u64::from_be_bytes(*value);
        let mixed = value.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let at = mixed >> (u64::BITS - self.places.len().ilog2());
        let found = (taken << 8 | u64::from(tag), value);
        Some((&mut self.places[at as usize], found))
    }

    fn has(&mut self, entry: &[u8], taken: u64) -> bool {
        let place = self.place(entry, taken);
        place.is_some_and(|(there, found)| *there == found)
    }

    /// Keeps the number of `entry`, which is in an index of `count` entries.
    fn add(&mut self, entry: &[u8], taken: u64, count: u64) {
        if self.places.is_empty() {
            self.unplaced += 1;
            if self.unplaced < Self::FROM {
                return;
            }
            // With room to spare, so that few numbers have the same place.
            let room = usize::try_from(count.saturating_mul(4)).unwrap_or(Self::MOST);
            let places = room.clamp(Self::LEAST, Self::MOST).next_power_of_two();
            self.places = vec![(0, 0); places];
        }
        if let Some((there, found)) = self.place(entry, taken) {
            *there = found;
        }
    }
}

/// What says when a number was found, with its type, and the number.
type Known = (u64, u64);

pub(crate) struct BoundInsert {
    table: String,
    /// Where the catalog has the table, and its number.
    place: (usize, u64),
    /// The type of the values of each column.
    types: Vec<Discriminant<DataType>>,
    parents: Vec<Parent>,
    trees: Vec<Tree>,
    tail: Tail,
    /// The row that is being added, as it is stored.
    record: Vec<u8>,
    /// What is told of a row that was added, once it was told.
    message: Option<String>,
}

impl BoundInsert {
    fn new(catalog: &CatalogState, name: &str, columns: Option<&[String]>) -> Option<Self> {
        if !takes_bound_rows(catalog, name, columns) {
            return None;
        }
        let table = catalog.tables.get(name)?;
        let types = table.schema.iter().map(type_of).collect::<Option<_>>()?;

        let mut parents = Vec::new();
        for (column, schema) in table.schema.iter().enumerate() {
            for constraint in &schema.constraints {
                let Constraint::ForeignKey(to) = constraint else {
                    continue;
                };
                let referenced = catalog.tables.get(&to.table)?.position(&to.column)?;
                let key = catalog.key_index_on(&to.table, &[referenced])?.object_id;
                let key = IndexPlace::Key(catalog.key_indexes.place(&key)?, key);
                parents.push(Parent {
                    column,
                    key,
                    known: KnownKeys::default(),
                });
            }
        }

        let tree = |index, column, unique| Tree {
            index,
            column,
            unique,
            trail: Trail::default(),
            entry: Vec::new(),
            spot: None,
        };
        let mut trees = Vec::new();
        for (at, index) in catalog.key_indexes.values().enumerate() {
            if index.table_name == name {
                let [column] = index.key_columns[..] else {
                    return None;
                };
                trees.push(tree(IndexPlace::Key(at, index.object_id), column, true));
            }
        }
        for (at, index) in catalog.indexes.values().enumerate() {
            if index.table_name == name {
                let column = table.position(index.plain_column()?)?;
                let place = IndexPlace::Named(at, index.object_id);
                trees.push(tree(place, column, index.unique));
            }
        }
        Some(BoundInsert {
            table: name.to_string(),
            place: (catalog.tables.place(name)?, table.object_id),
            types,
            parents,
            trees,
            tail: Tail::default(),
            record: Vec::new(),
            message: None,
        })
    }

    /// Whether both were made of the same schema.
    fn says_the_same(&self, other: &BoundInsert) -> bool {
        let parents = |insert: &BoundInsert| -> Vec<_> {
            let parents = insert.parents.iter();
            parents.map(|parent| (parent.column, parent.key)).collect()
        };
        let trees = |insert: &BoundInsert| -> Vec<_> {
            let trees = insert.trees.iter();
            trees
                .map(|tree| (tree.index, tree.column, tree.unique))
                .collect()
        };
        (&self.table, self.place, &self.types) == (&other.table, other.place, &other.types)
            && parents(self) == parents(other)
            && trees(self) == trees(other)
    }

    /// Adds the row of `values`, and says whether it did. If not, nothing was
    /// changed, and the row may still be one that can be added.
    pub(crate) fn add(
        &mut self,
        tx: &mut PagedWriteTx,
        catalog: &mut CatalogState,
        values: &[Option<DataType>],
    ) -> bool {
        dispatch_tx!(tx, tx => self.add_to(tx, catalog, values))
    }

    fn add_to<V: Vfs>(
        &mut self,
        tx: &mut WriteTx<V>,
        catalog: &mut CatalogState,
        values: &[Option<DataType>],
    ) -> bool {
        // An error of a page that cannot be read is found again, and told, by
        // what adds the row instead.
        let Ok(Some((row_id, spot))) = self.find(tx, catalog, values) else {
            return false;
        };
        let full = spot.is_none() || self.trees.iter().any(|tree| tree.spot.is_none());
        if full {
            tx.savepoint_static(SPLIT);
            let split = self.split(tx, catalog, row_id, spot.is_none());
            if split.is_err() {
                let _ = tx.rollback_to(SPLIT);
            }
            let _ = tx.release(SPLIT);
            if split.is_err() {
                return false;
            }
        }
        if let Some(spot) = spot {
            TableBTree::put_at(tx, spot, row_id, &self.record);
        }
        for tree in &mut self.trees {
            if let Some(spot) = tree.spot.take() {
                IndexBTree::insert_at(tx, spot, &tree.entry);
            }
            let index = tree.index.of_mut(catalog).expect("its root was just read");
            index.entry_count += 1;
            index.dirty = true;
        }
        let table = catalog.tables.at_mut(self.place.0);
        let table = table.expect("its root was just read");
        table.row_count += 1;
        table.next_id = row_id + 1;
        table.dirty = true;
        true
    }

    /// Puts the row in the table, if `in_table`, and its entry in each index
    /// that has no spot for it, which split to have them. The roots in the
    /// catalog are changed once nothing can fail.
    fn split<V: Vfs>(
        &mut self,
        tx: &mut WriteTx<V>,
        catalog: &mut CatalogState,
        row_id: RowId,
        in_table: bool,
    ) -> ferrous_storage::Result<()> {
        let mut roots = Vec::new();
        for tree in self.trees.iter().filter(|tree| tree.spot.is_none()) {
            let index = tree.index.of(catalog).expect("its root was just read");
            let mut root = index.root_page;
            IndexBTree::insert(tx, &mut root, &tree.entry)?;
            roots.push((tree.index, root));
        }
        let table = catalog.tables.at_mut(self.place.0);
        let table = table.expect("its root was just read");
        if in_table {
            let mut root = table.root_page;
            TableBTree::put(tx, &mut root, row_id, &self.record)?;
            table.root_page = root;
        }
        for (index, root) in roots {
            let index = index.of_mut(catalog).expect("its root was just read");
            index.root_page = root;
        }
        Ok(())
    }

    /// Finds where the row goes in its table and in each index, and has the
    /// pages in the write set. There is no spot where the page is full, and
    /// nothing at all if the row does not go as simply as that.
    fn find<V: Vfs>(
        &mut self,
        tx: &mut WriteTx<V>,
        catalog: &CatalogState,
        values: &[Option<DataType>],
    ) -> ferrous_storage::Result<Option<(RowId, Option<Spot>)>> {
        let types = values.iter().map(|value| value.as_ref().map(discriminant));
        if !types.eq(self.types.iter().copied().map(Some)) {
            return Ok(None);
        }
        let (at, id) = self.place;
        let Some(table) = catalog.tables.at(at).filter(|table| table.object_id == id) else {
            return Ok(None);
        };
        let row_id = table.next_id;
        if row_id == RowId::MAX {
            return Ok(None);
        }

        // The record is made later: until then its place is for the key of
        // the parent, with the number that is below that of any row.
        for parent in &mut self.parents {
            encode_entry_into(
                &mut self.record,
                lent_value(values[parent.column].as_ref()),
                RowId::MIN,
            );
            if parent.known.has(&self.record, tx.taken()) {
                continue;
            }
            let Some(index) = parent.key.of(catalog) else {
                return Ok(None);
            };
            if IndexBTree::has_value(tx, index.root_page, &self.record)? != Some(true) {
                return Ok(None);
            }
            let count = index.entry_count;
            parent.known.add(&self.record, tx.taken(), count);
        }
        for tree in &mut self.trees {
            let Some(index) = tree.index.of(catalog) else {
                return Ok(None);
            };
            encode_entry_into(
                &mut tree.entry,
                lent_value(values[tree.column].as_ref()),
                row_id,
            );
            let root = index.root_page;
            let room = IndexBTree::spot(tx, root, &mut tree.trail, &tree.entry, tree.unique)?;
            tree.spot = match room {
                Room::Here(spot) => Some(spot),
                Room::Full => None,
                Room::Unsure => return Ok(None),
            };
        }
        encode_values_into(
            &mut self.record,
            values.len(),
            values.iter().map(Option::as_ref),
        );
        let len = self.record.len();
        let room = TableBTree::spot_after_last(tx, table.root_page, &mut self.tail, row_id, len)?;
        let spot = match room {
            Room::Here(spot) => Some(spot),
            Room::Full => None,
            Room::Unsure => return Ok(None),
        };

        let spots = self.trees.iter().filter_map(|tree| tree.spot.as_ref());
        for spot in spots.chain(&spot) {
            tx.hold(spot)?;
        }
        Ok(Some((row_id, spot)))
    }

    /// What is told of a row that was added. `say` words it, once.
    pub(crate) fn message(&mut self, say: impl FnOnce(&str) -> String) -> String {
        let table = &self.table;
        self.message.get_or_insert_with(|| say(table)).clone()
    }
}

/// The type of the values that go in a column as they are.
fn type_of(column: &ColumnSchema) -> Option<Discriminant<DataType>> {
    let samples = [
        DataType::Text(String::new()),
        DataType::Integer(0),
        DataType::Boolean(false),
        DataType::Real(Real::new(0.0)?),
        DataType::Blob(Box::default()),
    ];
    let declared = column.data_type.as_str();
    let is_of = |name: &str| declared == name || canonical_type(declared) == Some(name);
    let sample = samples.iter().find(|sample| is_of(sample.get_type()))?;
    Some(discriminant(sample))
}
