//! The rows that a branch merge leaves in a table.
//!
//! It is worked out whole before anything is changed, from the rows of the
//! snapshot taken when the branch was made and those of both branches, so that
//! a preview, a conflict and the merge itself say the same.
//!
//! The same row is known on the three by its primary key. One whose key a
//! branch changed is known by its id, which a row of the snapshot keeps on
//! both. The ids of rows added later say nothing: each branch gives them on
//! its own. In a table without a primary key, two rows that were added, one on
//! each branch, are the same one if they have the same values.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
};

use ferrous_storage::RowId;
use serde_json::Value;

use crate::core::{
    condition::converted,
    defaults::Defaults,
    engine::{
        branch::{MergeConflict, MergeStrategy, RawRows},
        safety::{datatype_to_json, RowChange},
    },
    error_handling::FerrousDBError,
    generated::Generated,
    index::{Index, IndexKey, IndexType, Reader},
    paged::{CatalogState, IndexSchema, PagedWriteTx, TableSchema},
    paged_dml::{
        paged_add_rows, paged_check_constraints, paged_delete_rows, paged_follow_fks,
        paged_write_rows, PagedDone, PagedNewValues, RowValues, RowsToChange,
    },
    row::{DataType, Row},
    table::{canonical_type, Constraint, Table, TableRule},
};

type Values = [Option<DataType>];

/// The branches of a merge by their names, and what is done in a conflict.
#[derive(Clone, Copy)]
pub(super) struct Between<'a> {
    pub(super) target: &'a str,
    pub(super) source: &'a str,
    pub(super) strategy: MergeStrategy,
}

/// A table as it is in the snapshot or on a branch.
#[derive(Clone, Copy)]
pub(super) struct Side<'a> {
    pub(super) schema: &'a TableSchema,
    pub(super) rows: &'a RawRows,
}

impl<'a> Side<'a> {
    /// Whether any row of it has in a column what it does not have in `base`,
    /// or what is not given by itself to a new one.
    pub(super) fn gives(self, base: Side<'_>, column: &str) -> Result<bool, FerrousDBError> {
        let place = |side: Side<'_>| {
            let columns = &side.schema.columns;
            columns.iter().position(|one| one.name == column)
        };
        let (Some(at), Some(was_at)) = (place(self), place(base)) else {
            return Ok(false);
        };
        let table = Table::new(self.schema.name.clone(), self.schema.columns.clone());
        if Generated::of(&table)?.has(at) {
            return Ok(false);
        }
        let default = Defaults::of(&table)?.value(at)?;
        Ok(self.rows.iter().any(|(id, values)| {
            let value = values.get(at).unwrap_or(&None);
            match base.rows.get(id) {
                Some(was) => value != was.get(was_at).unwrap_or(&None),
                None => value.is_some() && *value != default,
            }
        }))
    }

    /// Its rows, with values of the types that the columns of `table` have
    /// where those are others. One that cannot be read as such stays as it is
    /// or, if all have to be (`whole`), this fails with the name of its column.
    pub(super) fn read_as(
        self,
        table: &TableSchema,
        whole: bool,
    ) -> Result<Cow<'a, RawRows>, String> {
        let columns = self.schema.columns.iter().enumerate();
        let retyped: Vec<(usize, &str, &str)> = columns
            .filter_map(|(at, column)| {
                let now = table.columns.iter().find(|one| one.name == column.name)?;
                let was = canonical_type(&column.data_type)?;
                let now = canonical_type(&now.data_type)?;
                (was != now).then_some((at, now, column.name.as_str()))
            })
            .collect();
        if retyped.is_empty() {
            return Ok(Cow::Borrowed(self.rows));
        }
        let mut rows = self.rows.clone();
        for values in rows.values_mut() {
            for &(at, kind, name) in &retyped {
                let Some(Some(value)) = values.get_mut(at) else {
                    continue;
                };
                match converted(kind, value.clone()) {
                    Some(read) => *value = read,
                    None if whole => return Err(name.to_string()),
                    None => {}
                }
            }
        }
        Ok(Cow::Owned(rows))
    }
}

/// The table in the snapshot and on both branches, where they have it.
#[derive(Clone, Copy, Default)]
pub(super) struct Sides<'a> {
    pub(super) base: Option<Side<'a>>,
    pub(super) ours: Option<Side<'a>>,
    pub(super) theirs: Option<Side<'a>>,
}

/// The rows of a [`Side`], read by the columns of the merged table.
struct Seen<'a> {
    rows: Option<&'a RawRows>,
    /// Where it has each column of the merged table.
    places: Vec<Option<usize>>,
}

impl<'a> Seen<'a> {
    fn new(side: Option<Side<'a>>, table: &Table) -> Self {
        let place = |name: &str| {
            let columns = &side.as_ref()?.schema.columns;
            columns.iter().position(|column| column.name == name)
        };
        Seen {
            rows: side.map(|side| side.rows),
            places: (table.schema.iter())
                .map(|column| place(&column.name))
                .collect(),
        }
    }

    fn row(&self, id: Option<RowId>) -> Option<&'a Values> {
        self.rows?.get(&id?).map(Vec::as_slice)
    }

    /// What a row has in a column. `None` if this side has no such column.
    fn value(&self, row: &'a Values, column: usize) -> Option<&'a Option<DataType>> {
        let place = self.places[column]?;
        Some(row.get(place).unwrap_or(&None))
    }

    fn key(&self, row: &'a Values, columns: &[usize]) -> Option<Vec<&'a DataType>> {
        (columns.iter())
            .map(|&column| self.value(row, column)?.as_ref())
            .collect()
    }
}

/// A row, by the id it has on each branch.
struct Slot {
    ours: Option<RowId>,
    theirs: Option<RowId>,
    /// Whether the merge leaves it as the source branch has it, which may be
    /// nowhere. It stays as the active branch has it otherwise.
    takes: bool,
}

/// What no two rows of a table may have the same, as it is told to a person.
pub(super) struct Unique {
    told: String,
    index: Index,
}

impl Unique {
    /// The keys of a table, and those of its named indexes that are unique.
    pub(super) fn of<'a>(
        schema: &TableSchema,
        indexes: impl IntoIterator<Item = &'a IndexSchema>,
    ) -> Vec<Self> {
        let key = |told: &str, columns: &[String]| {
            let keys = columns.iter().map(IndexKey::column).collect();
            let index = Index::on(schema.name.clone(), keys, None, IndexType::BTree);
            Unique {
                told: format!("{told} ({})", columns.join(", ")),
                index: index.unique(),
            }
        };
        let mut uniques = Vec::new();
        for column in &schema.columns {
            let name = std::slice::from_ref(&column.name);
            for constraint in &column.constraints {
                match constraint {
                    Constraint::PrimaryKey => uniques.push(key("PRIMARY KEY", name)),
                    Constraint::Unique => uniques.push(key("UNIQUE", name)),
                    _ => {}
                }
            }
        }
        for constraint in &schema.constraints {
            match &constraint.rule {
                TableRule::PrimaryKey(columns) => uniques.push(key("PRIMARY KEY", columns)),
                TableRule::Unique(columns) => uniques.push(key("UNIQUE", columns)),
                _ => {}
            }
        }
        let named = indexes.into_iter().filter(|index| index.unique);
        uniques.extend(named.map(|index| Unique {
            told: format!("the unique index '{}'", index.name),
            index: index.empty_index(),
        }));
        uniques
    }
}

/// The columns of the primary key of a table, or none if it has no such key.
fn key_of(schema: &TableSchema) -> Vec<&str> {
    let in_constraint = schema.constraints.iter().find_map(|one| match &one.rule {
        TableRule::PrimaryKey(columns) => Some(columns.iter().map(String::as_str).collect()),
        _ => None,
    });
    in_constraint.unwrap_or_else(|| {
        let is_key = |constraint: &Constraint| matches!(constraint, Constraint::PrimaryKey);
        (schema.columns.iter())
            .filter(|column| column.constraints.iter().any(is_key))
            .map(|column| column.name.as_str())
            .collect()
    })
}

/// The rows of a table after a merge, as what each one is made from.
pub(super) struct MergedTable<'a> {
    between: Between<'a>,
    /// The table as the merge leaves it, without rows.
    table: Table,
    /// The columns that are not generated.
    writable: Vec<usize>,
    /// What a row has in a column that the branch it comes from does not have.
    defaults: Vec<Option<DataType>>,
    generated: Generated,
    base: Seen<'a>,
    ours: Seen<'a>,
    theirs: Seen<'a>,
    slots: Vec<Slot>,
    /// The columns of the primary key, where the three have the same.
    key: Vec<usize>,
    /// The id that the active branch gives to the next row.
    next_id: RowId,
}

impl<'a> MergedTable<'a> {
    /// `schema` is the table as the merge leaves it. The conflicts are the
    /// rows that both branches changed, each in its way.
    pub(super) fn new(
        schema: &TableSchema,
        sides: Sides<'a>,
        between: Between<'a>,
    ) -> Result<(Self, Vec<MergeConflict>), FerrousDBError> {
        let mut table = Table::new(schema.name.clone(), schema.columns.clone());
        table.constraints.clone_from(&schema.constraints);
        let generated = Generated::of(&table)?;
        let given = Defaults::of(&table)?;
        let columns = 0..table.schema.len();

        let key = key_of(schema);
        let mut sides_there = [sides.base, sides.ours, sides.theirs].into_iter().flatten();
        let same_key = sides_there.all(|side| key_of(side.schema) == key);
        let key = match same_key {
            true => key.iter().filter_map(|name| table.position(name)).collect(),
            false => Vec::new(),
        };

        let mut merged = MergedTable {
            between,
            writable: (columns.clone())
                .filter(|&column| !generated.has(column))
                .collect(),
            defaults: columns
                .map(|column| given.value(column))
                .collect::<Result<_, _>>()?,
            generated,
            base: Seen::new(sides.base, &table),
            ours: Seen::new(sides.ours, &table),
            theirs: Seen::new(sides.theirs, &table),
            slots: Vec::new(),
            key,
            next_id: sides.ours.map_or(1, |side| side.schema.next_id),
            table,
        };
        let conflicts = merged.pair();
        Ok((merged, conflicts))
    }

    /// Finds the rows that are the same on the three, and what each becomes.
    fn pair(&mut self) -> Vec<MergeConflict> {
        let (mut ours, ours_new) = self.since_the_snapshot(&self.ours);
        let (mut theirs, theirs_new) = self.since_the_snapshot(&self.theirs);
        let mut same = self.added_on_both(&ours_new, &theirs_new);
        let paired: HashSet<RowId> = same.values().copied().collect();

        let mut rows: Vec<[Option<RowId>; 3]> = Vec::new();
        for id in self.base.rows.into_iter().flat_map(BTreeMap::keys) {
            rows.push([Some(*id), ours.remove(id), theirs.remove(id)]);
        }
        for id in ours_new {
            rows.push([None, Some(id), same.remove(&id)]);
        }
        for id in theirs_new.into_iter().filter(|id| !paired.contains(id)) {
            rows.push([None, None, Some(id)]);
        }

        let mut conflicts = Vec::new();
        self.slots = (rows.into_iter())
            .map(|ids| self.decided(ids, &mut conflicts))
            .collect();
        conflicts
    }

    /// The id on a branch of each row of the snapshot that it still has, and
    /// the rows that it added.
    fn since_the_snapshot(&self, side: &Seen<'a>) -> (HashMap<RowId, RowId>, Vec<RowId>) {
        let mut same = HashMap::new();
        let Some(rows) = side.rows else {
            return (same, Vec::new());
        };
        let Some(base) = self.base.rows else {
            return (same, rows.keys().copied().collect());
        };
        let mut left = Vec::new();
        if self.key.is_empty() {
            left.extend(rows.keys().copied());
        } else {
            let ids: HashMap<Vec<&DataType>, RowId> = (base.iter())
                .filter_map(|(id, row)| Some((self.base.key(row, &self.key)?, *id)))
                .collect();
            for (id, row) in rows {
                let key = side.key(row, &self.key);
                match key.and_then(|key| ids.get(&key)) {
                    Some(was) => {
                        same.insert(*was, *id);
                    }
                    None => left.push(*id),
                }
            }
        }
        let mut added = Vec::new();
        for id in left {
            if base.contains_key(&id) && !same.contains_key(&id) {
                same.insert(id, id);
            } else {
                added.push(id);
            }
        }
        (same, added)
    }

    /// Those of the rows that the source branch added that are the same as one
    /// that the active branch added, by the id of that one.
    fn added_on_both(&self, ours: &[RowId], theirs: &[RowId]) -> HashMap<RowId, RowId> {
        let mut same = HashMap::new();
        if !self.key.is_empty() {
            let keyed: HashMap<Vec<&DataType>, RowId> = (theirs.iter())
                .filter_map(|&id| {
                    let row = self.theirs.row(Some(id))?;
                    Some((self.theirs.key(row, &self.key)?, id))
                })
                .collect();
            for &id in ours {
                let row = self.ours.row(Some(id));
                let key = row.and_then(|row| self.ours.key(row, &self.key));
                if let Some(&other) = key.and_then(|key| keyed.get(&key)) {
                    same.insert(id, other);
                }
            }
            return same;
        }

        // Those with the same in the columns that both have, one for one.
        let common: Vec<usize> = (self.writable.iter().copied())
            .filter(|&column| {
                self.ours.places[column].is_some() && self.theirs.places[column].is_some()
            })
            .collect();
        let values = |side: &Seen<'a>, row: &'a Values| -> Vec<Option<&'a Option<DataType>>> {
            let values = common.iter().map(|&column| side.value(row, column));
            values.collect()
        };
        let mut there: HashMap<_, Vec<RowId>> = HashMap::new();
        // Backwards, to take the first ones first.
        for &id in ours.iter().rev() {
            if let Some(row) = self.ours.row(Some(id)) {
                there.entry(values(&self.ours, row)).or_default().push(id);
            }
        }
        for &id in theirs {
            let Some(row) = self.theirs.row(Some(id)) else {
                continue;
            };
            let Some(alike) = there.get_mut(&values(&self.theirs, row)) else {
                continue;
            };
            let other = alike.last().copied();
            let Some(other_row) = self.ours.row(other) else {
                continue;
            };
            if self.adds_nothing(row, other_row) {
                alike.pop();
                same.extend(other.map(|other| (other, id)));
            }
        }
        same
    }

    /// Whether a branch changed, added or deleted a row of the snapshot.
    fn changed(&self, side: &Seen<'a>, row: Option<&'a Values>, was: Option<&'a Values>) -> bool {
        match (row, was) {
            (None, None) => false,
            (Some(row), Some(was)) => self.writable.iter().any(|&column| {
                match (side.value(row, column), self.base.value(was, column)) {
                    (Some(value), Some(was)) => value != was,
                    (Some(value), None) => *value != self.defaults[column],
                    // It cannot have changed what it does not have.
                    (None, _) => false,
                }
            }),
            _ => true,
        }
    }

    /// Whether a row of the source branch has nothing that the one of the
    /// active branch does not have.
    fn adds_nothing(&self, theirs: &'a Values, ours: &'a Values) -> bool {
        self.writable.iter().all(|&column| {
            let there = self.ours.value(ours, column);
            match (self.theirs.value(theirs, column), there) {
                (Some(value), Some(there)) => value == there,
                (Some(value), None) => *value == self.defaults[column],
                (None, _) => true,
            }
        })
    }

    /// What becomes of a row, by its ids in the snapshot, on the active branch
    /// and on the source branch.
    fn decided(
        &self,
        [base, ours, theirs]: [Option<RowId>; 3],
        conflicts: &mut Vec<MergeConflict>,
    ) -> Slot {
        let slot = |takes| Slot {
            ours,
            theirs,
            takes,
        };
        let was = self.base.row(base);
        let [our_row, their_row] = [self.ours.row(ours), self.theirs.row(theirs)];
        if !self.changed(&self.theirs, their_row, was) {
            return slot(false);
        }
        if !self.changed(&self.ours, our_row, was) {
            return slot(true);
        }
        match (our_row, their_row) {
            (None, None) => return slot(false),
            (Some(ours), Some(theirs)) if self.adds_nothing(theirs, ours) => return slot(false),
            _ => {}
        }

        let row_id = ours.or(base).or(theirs);
        let Between { target, source, .. } = self.between;
        let (id, name) = (row_id.unwrap_or_default(), &self.table.name);
        let detail = match (was, our_row, their_row) {
            (None, Some(row), _) => format!(
                "A row with {} was added to '{name}' on both '{target}' and '{source}', with \
                 other values on each",
                self.told_key(row)
            ),
            (_, None, _) => {
                format!("Row {id} in '{name}' was deleted on '{target}' and modified on '{source}'")
            }
            (_, _, None) => {
                format!("Row {id} in '{name}' was modified on '{target}' and deleted on '{source}'")
            }
            _ => format!("Row {id} in '{name}' was modified on both '{target}' and '{source}'"),
        };
        conflicts.push(MergeConflict {
            table: name.clone(),
            kind: "row_conflict".to_string(),
            row_id,
            detail,
            ours: our_row.map(json_row),
            theirs: their_row.map(json_row),
        });
        slot(self.between.strategy == MergeStrategy::Theirs)
    }

    /// The primary key of a row of the active branch, to a person.
    fn told_key(&self, row: &'a Values) -> String {
        let one = |&column: &usize| {
            let value = self.ours.value(row, column).and_then(Option::as_ref);
            let value = value.map_or("NULL".to_string(), DataType::to_sql);
            format!("{} = {value}", self.table.schema[column].name)
        };
        let key: Vec<String> = self.key.iter().map(one).collect();
        key.join(", ")
    }

    /// The rows that the merge leaves as the source branch has them, with
    /// their places in `slots`.
    fn taken(&self) -> impl Iterator<Item = (usize, &Slot)> {
        self.slots.iter().enumerate().filter(|(_, slot)| slot.takes)
    }

    /// The others, which stay as the active branch has them.
    fn kept(&self) -> impl Iterator<Item = (usize, &Slot)> {
        (self.slots.iter().enumerate()).filter(|(_, slot)| !slot.takes)
    }

    /// A row as the merge leaves it, or `None` where it leaves none.
    fn left(&self, slot: &Slot) -> Result<Option<Vec<Option<DataType>>>, FerrousDBError> {
        let ours = self.ours.row(slot.ours);
        let theirs = self.theirs.row(slot.theirs).filter(|_| slot.takes);
        let there = match slot.takes {
            true => theirs.is_some(),
            false => ours.is_some(),
        };
        if !there {
            return Ok(None);
        }
        let mut values = vec![None; self.table.schema.len()];
        for &column in &self.writable {
            let value = (theirs.and_then(|row| self.theirs.value(row, column)))
                .or_else(|| ours.and_then(|row| self.ours.value(row, column)));
            values[column].clone_from(value.unwrap_or(&self.defaults[column]));
        }
        self.generated.fill(&mut values)?;
        Ok(Some(values))
    }

    /// The groups of rows that would have the same in `unique`, of which the
    /// source branch brings at least one. Each is the places of its rows in
    /// `slots`, with one of those first.
    fn alike(&self, unique: &Index) -> Result<Vec<Vec<usize>>, FerrousDBError> {
        let reader = Reader::of(unique, &self.table)?;
        let place = |slot: &Slot| {
            let Some(values) = self.left(slot)? else {
                return Ok(None);
            };
            let place = reader.place(&Row { id: 0, values })?;
            Ok::<_, FerrousDBError>(place.filter(|place| !place.has_null()))
        };
        let mut brought = unique.emptied();
        for (at, slot) in self.taken() {
            if let Some(place) = place(slot)? {
                brought.add(place, at);
            }
        }
        if brought.len() == 0 {
            return Ok(Vec::new());
        }
        let mut groups: BTreeMap<usize, Vec<usize>> = (brought.repeated())
            .map(|rows| (rows[0], rows.to_vec()))
            .collect();
        for (at, slot) in self.kept() {
            let Some(place) = place(slot)? else {
                continue;
            };
            let rows = brought.rows_at(&place);
            if let [first, ..] = rows {
                let group = groups.entry(*first).or_insert_with(|| rows.to_vec());
                group.push(at);
            }
        }
        Ok(groups.into_values().collect())
    }

    /// Leaves no two rows with the same in a key or a unique index of the
    /// active branch. Where a row of each branch would have it, the strategy
    /// says which branch has its way in both. That can put back a row that has
    /// the same as another, so it goes on until there are none. It ends: the
    /// rows as either branch has them are the last thing that it can come to.
    ///
    /// The conflicts that it finds go to `conflicts`. It says whether the
    /// strategy settled them. `theirs` does not where the source branch itself
    /// repeats what only the active branch wants to be unique.
    pub(super) fn settle(
        &mut self,
        uniques: &[Unique],
        conflicts: &mut Vec<MergeConflict>,
    ) -> Result<bool, FerrousDBError> {
        let mut told: BTreeSet<(usize, Vec<usize>)> = BTreeSet::new();
        loop {
            let mut settled = true;
            let mut moved = false;
            for (n, unique) in uniques.iter().enumerate() {
                for group in self.alike(&unique.index)? {
                    settled = false;
                    if told.insert((n, group.clone())) {
                        conflicts.push(self.told_alike(unique, &group));
                    }
                    let takes = match self.between.strategy {
                        MergeStrategy::Fail => continue,
                        MergeStrategy::Ours => false,
                        MergeStrategy::Theirs => true,
                    };
                    for at in group {
                        moved |= self.slots[at].takes != takes;
                        self.slots[at].takes = takes;
                    }
                }
            }
            if !moved {
                return Ok(settled);
            }
        }
    }

    fn told_alike(&self, unique: &Unique, group: &[usize]) -> MergeConflict {
        let Between { target, source, .. } = self.between;
        let others = || group[1..].iter().map(|&at| &self.slots[at]);
        let ours = others().find(|slot| !slot.takes);
        let theirs = self.slots[group[0]].theirs;
        let other = match (ours, others().next()) {
            (Some(ours), _) => format!("row {} on '{target}'", ours.ours.unwrap_or_default()),
            (None, other) => {
                let id = other.and_then(|other| other.theirs).unwrap_or_default();
                format!("row {id} on '{source}'")
            }
        };
        let row_id = ours.and_then(|slot| slot.ours);
        MergeConflict {
            table: self.table.name.clone(),
            kind: "unique_conflict".to_string(),
            row_id,
            detail: format!(
                "In '{}', row {} on '{source}' and {other} would have the same in {}",
                self.table.name,
                theirs.unwrap_or_default(),
                unique.told
            ),
            ours: self.ours.row(row_id).map(json_row),
            theirs: self.theirs.row(theirs).map(json_row),
        }
    }

    /// The rows that the source branch brings, each by its place in `slots`
    /// and with the id that it has on the active branch once it is merged.
    fn brought(&self) -> Result<BTreeMap<usize, Row>, FerrousDBError> {
        let counts = |constraint: &Constraint| matches!(constraint, Constraint::AutoIncrement);
        let counter =
            (self.table.schema.iter()).position(|column| column.constraints.iter().any(counts));
        let mut next = self.next_id;
        let mut rows = BTreeMap::new();
        for (at, slot) in self.taken() {
            let Some(values) = self.left(slot)? else {
                continue;
            };
            let id = slot.ours.unwrap_or_else(|| {
                // As `paged_add_rows` gives them.
                let id = next;
                next = id.saturating_add(1);
                if let Some(Some(DataType::Integer(given))) = counter.map(|at| &values[at]) {
                    next = next.max(given.saturating_add(1));
                }
                id
            });
            rows.insert(at, Row { id, values });
        }
        Ok(rows)
    }

    /// The table with all the rows that the merge leaves. What triggers and
    /// foreign keys do as it is made is not in it.
    pub(super) fn with_rows(&self) -> Result<Table, FerrousDBError> {
        let mut table = self.table.clone();
        table.rows = self.brought()?.into_values().collect();
        for (_, slot) in self.kept() {
            if let Some((id, values)) = slot.ours.zip(self.left(slot)?) {
                table.rows.push(Row { id, values });
            }
        }
        table.rows.sort_unstable_by_key(|row| row.id);
        Ok(table)
    }

    /// What has to change in the rows of the active branch, which has the
    /// columns of the merged table by then, and how it is told.
    pub(super) fn changes(&self) -> Result<(RowsToMerge, Vec<RowChange>), FerrousDBError> {
        let name = &self.table.name;
        let mut rows = RowsToMerge::of(name);
        let mut told = Vec::new();
        let mut brought = self.brought()?;
        for (at, slot) in self.taken() {
            let ours = slot.ours.zip(self.ours.row(slot.ours));
            match (ours, brought.remove(&at)) {
                (None, None) => {}
                (Some((row_id, old)), None) => {
                    rows.deletes.push(row_id);
                    told.push(RowChange::Delete {
                        table: name.clone(),
                        row_id,
                        old: json_row(old),
                    });
                }
                (None, Some(row)) => {
                    told.push(RowChange::Insert {
                        table: name.clone(),
                        row_id: row.id,
                        values: json_row(&row.values),
                    });
                    rows.inserts.push(row.values);
                }
                (Some((row_id, old)), Some(row)) => {
                    let differs =
                        |column: &usize| self.ours.value(old, *column) != row.values.get(*column);
                    let written: Vec<usize> =
                        self.writable.iter().copied().filter(differs).collect();
                    if written.is_empty() {
                        continue;
                    }
                    told.push(RowChange::Update {
                        table: name.clone(),
                        row_id,
                        old: json_row(old),
                        new: json_row(&row.values),
                    });
                    let computed = self.generated.following(&written, &[]);
                    let computed = computed.into_iter().map(|one| one.position());
                    let values = (written.iter().copied().chain(computed))
                        .map(|column| (column, row.values[column].clone()))
                        .collect();
                    let alike = rows.updates.entry(written).or_default();
                    alike.push((row_id, values));
                }
            }
        }
        Ok((rows, told))
    }
}

fn json_row(row: &Values) -> Vec<Value> {
    row.iter().map(datatype_to_json).collect()
}

/// What a merge changes in the rows of a table.
pub(crate) struct RowsToMerge {
    table: String,
    deletes: Vec<RowId>,
    /// The values that rows are given, by the columns that change in them.
    updates: BTreeMap<Vec<usize>, Vec<(RowId, RowValues)>>,
    inserts: Vec<Vec<Option<DataType>>>,
}

impl RowsToMerge {
    fn of(table: &str) -> Self {
        RowsToMerge {
            table: table.to_string(),
            deletes: Vec::new(),
            updates: BTreeMap::new(),
            inserts: Vec::new(),
        }
    }

    fn len(&self) -> usize {
        let updates: usize = self.updates.values().map(Vec::len).sum();
        self.deletes.len() + updates + self.inserts.len()
    }
}

/// What a merge did in the rows.
pub(crate) struct RowsMerged {
    pub(crate) rows: usize,
    /// How many of the events are of those rows.
    pub(crate) events: usize,
}

/// Makes the changes of a merge in the rows of all the tables, as those of a
/// single statement: the foreign keys are followed and the constraints are
/// checked once they are all made, so that the order of the rows and of the
/// tables makes no merge fail.
///
/// The events of the rows themselves are the first ones. The others are of rows
/// that followed a foreign key.
pub(crate) fn paged_merge_rows(
    tx: &mut PagedWriteTx,
    catalog: &mut CatalogState,
    tables: Vec<RowsToMerge>,
    done: &mut PagedDone,
) -> Result<RowsMerged, FerrousDBError> {
    let rows = tables.iter().map(RowsToMerge::len).sum();
    let mut moved = Vec::new();
    for one in &tables {
        let gone = RowsToChange::Ids(&one.deletes);
        moved.extend(paged_delete_rows(tx, catalog, &one.table, gone, done)?);
    }
    let mut added = Vec::new();
    for one in tables {
        for (columns, rows) in one.updates {
            let (ids, values): (Vec<RowId>, Vec<RowValues>) = rows.into_iter().unzip();
            moved.extend(paged_write_rows(
                tx,
                catalog,
                &one.table,
                RowsToChange::Ids(&ids),
                &PagedNewValues::Each(values),
                &columns,
                done,
            )?);
        }
        added.push((one.table, one.inserts));
    }
    for (table, rows) in added.into_iter().filter(|(_, rows)| !rows.is_empty()) {
        paged_add_rows(tx, catalog, &table, rows, done)?;
    }
    let events = done.events.len();
    paged_follow_fks(tx, catalog, moved, done)?;
    paged_check_constraints(tx, catalog, done)?;
    Ok(RowsMerged { rows, events })
}
