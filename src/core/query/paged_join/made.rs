//! Joins that read tables which the statement itself made: what a `WITH`, a
//! query in the `FROM` or the step before this one of a recursion gave.
//!
//! Their rows are in memory, and there they stay: they are read where they
//! are, and look up the rows of the tables of the database that go with them
//! by its indexes. Nothing that is stored is copied beside them.
//!
//! The step of a recursion is one `SELECT` that is run again with other rows
//! in one of its tables, and most often with one or two. Planning it takes
//! longer than that, so a plan is kept for about as many rows, with what was
//! read of the tables of the database to find the rows by their values.

use ferrous_storage::PageReader;

use super::{
    run::{run_beside, AtHand, PagesAtHand},
    How, JoinPlan,
};
use crate::core::{
    error_handling::FerrousDBError,
    paged::{CatalogState, TableMeta},
    query::{ResultSet, Select},
    row::{DataType, Row},
    table::{canonical_type, ColumnSchema, Constraint, Table},
};

/// How a `SELECT` that reads tables of the statement is run each time that it
/// is, while what the database has stays the same.
#[derive(Default)]
pub(crate) struct Again {
    plans: Vec<Planned>,
    /// Whether it will be run more than once, as the step of a recursion is.
    repeats: bool,
    /// Whether it was found that it is not run in this way.
    gave_up: bool,
}

/// A plan, and what it was made for.
struct Planned {
    /// About how many rows each of the tables of the statement has.
    sizes: Vec<u32>,
    made: Vec<TableMeta>,
    /// There is none where it is not planned.
    plan: Option<JoinPlan>,
    pages: PagesAtHand,
    at_hand: AtHand,
}

/// Counts of rows that are about the same have the same size. There is one for
/// no more than one row, of which a plan makes use.
fn size_of(rows: usize) -> u32 {
    match rows {
        0 | 1 => 0,
        _ => 1 + rows.ilog2() / 4,
    }
}

/// The most plans that are kept of one `SELECT`.
const PLANS: usize = 16;

/// The most pages that are left for the next time that a statement is run.
const PAGES: usize = 64;

/// A table of the statement as what it is planned with, with the columns that
/// are `full` known to have no NULL.
fn meta_of(table: &Table, full: &[bool]) -> TableMeta {
    let mut schema = table.schema.clone();
    for (column, &is_full) in schema.iter_mut().zip(full) {
        if is_full {
            column.constraints.push(Constraint::NotNull);
        }
    }
    let most = 1_i64.checked_shl(4 * size_of(table.rows.len()));
    // More than the id of any row, for as many as have the same size.
    let next_id = most.unwrap_or(i64::MAX).max(2);
    super::not_stored(&table.name, schema, next_id, table.rows.len())
}

/// Whether each column of a table has a value in every row. `None` if one of
/// them has one that is not of the type of its column, which is that of its
/// first value: what compares it with another may then fail.
fn full_columns(table: &Table) -> Option<Vec<bool>> {
    let kinds = table.schema.iter();
    let kinds = kinds.map(|one| canonical_type(&one.data_type));
    let kinds = kinds.collect::<Option<Vec<&str>>>()?;
    let mut full = vec![true; kinds.len()];
    for row in &table.rows {
        if row.values.len() != kinds.len() {
            return None;
        }
        for ((value, kind), full) in row.values.iter().zip(&kinds).zip(&mut full) {
            match value {
                None => *full = false,
                Some(value) if is_of(value, kind) => {}
                Some(_) => return None,
            }
        }
    }
    Some(full)
}

/// Whether each value of a table is of the type of its column. In one that is
/// made of a `UNION ALL` of other types it may not be, and then what is known
/// not to fail for the type may fail for the value.
pub(crate) fn has_its_types(table: &Table) -> bool {
    let kinds = table.schema.iter();
    let kinds: Vec<Option<&str>> = kinds.map(|one| canonical_type(&one.data_type)).collect();
    table.rows.iter().all(|row| {
        let mut values = row.values.iter().zip(&kinds);
        values.all(|(value, kind)| match (value, kind) {
            (Some(value), Some(kind)) => is_of(value, kind),
            _ => true,
        })
    })
}

impl Again {
    /// It is of a `SELECT` that will be run many times in this statement.
    pub(crate) fn will_repeat(&mut self) {
        if !self.repeats {
            self.repeats = true;
            self.plans.clear();
        }
    }

    /// Forgets the pages at hand: they may not be as the database has them.
    pub(crate) fn forget_pages(&mut self) {
        for planned in &mut self.plans {
            planned.pages.let_go();
        }
    }

    /// Ends a statement: what was kept of the rows of the database is of no use
    /// to the next one, and the pages that it read are if they are few.
    pub(crate) fn rest(&mut self) {
        let mut left = PAGES;
        for planned in &mut self.plans {
            planned.at_hand.forget_rows();
            match left.checked_sub(planned.pages.count()) {
                Some(after) => left = after,
                None => planned.pages.let_go(),
            }
        }
    }

    /// Runs `select`, which reads the tables of the statement in `made` and
    /// tables of the database. `None` is of one that has to be run in another
    /// way, as in [`run`](super::run), and of one that reads a whole table of
    /// the database where that is not to be done.
    pub(crate) fn run<R: PageReader>(
        &mut self,
        reader: &R,
        catalog: &CatalogState,
        select: &Select,
        made: &[&Table],
        may_read_whole: bool,
    ) -> Result<Option<ResultSet>, FerrousDBError> {
        if self.gave_up {
            return Ok(None);
        }
        let Some(planned) = self.plan_for(catalog, select, made) else {
            return Ok(None);
        };
        let Some(plan) = &planned.plan else {
            self.gave_up = true;
            return Ok(None);
        };
        if plan.reads_whole && !may_read_whole {
            return Ok(None);
        }
        // The step of a recursion takes less time than it takes to ask for the
        // memory of a list, and most often reads few tables.
        let (mut few, mut many) = ([None; 4], Vec::new());
        let count = select.joins.len() + 1;
        let rows: &mut [Option<&[Row]>] = match few.get_mut(..count) {
            Some(few) => few,
            None => {
                many.resize(count, None);
                &mut many
            }
        };
        for (rows, relation) in rows.iter_mut().zip(select.relations()) {
            let table = made.iter().find(|table| table.name == relation.table);
            *rows = table.map(|table| table.rows.as_slice());
        }
        let (pages, left) = (&mut planned.pages, &mut planned.at_hand);
        let found = run_beside(reader, catalog, plan, rows, pages, left)?;
        self.gave_up = found.is_none();
        Ok(found)
    }

    /// Whether it reads a table of the database whole.
    pub(crate) fn reads_whole(&self) -> bool {
        let mut plans = self.plans.iter().filter_map(|one| one.plan.as_ref());
        plans.any(|plan| plan.reads_whole)
    }

    /// The plan for tables such as these, which is made if there is none. `None`
    /// is of tables with a value that is not of the type of its column.
    fn plan_for(
        &mut self,
        catalog: &CatalogState,
        select: &Select,
        made: &[&Table],
    ) -> Option<&mut Planned> {
        let at = match self.plans.iter().position(|one| one.is_for(made)) {
            Some(at) => at,
            None => {
                let full = made.iter().map(|table| full_columns(table));
                let full = full.collect::<Option<Vec<Vec<bool>>>>()?;
                let metas = made.iter().zip(&full);
                let metas: Vec<TableMeta> =
                    metas.map(|(table, full)| meta_of(table, full)).collect();
                if self.plans.len() == PLANS {
                    self.plans.remove(0);
                }
                let how = match self.repeats {
                    true => How::Again,
                    false => How::Once,
                };
                self.plans.push(Planned {
                    sizes: made.iter().map(|table| size_of(table.rows.len())).collect(),
                    plan: JoinPlan::beside(catalog, select, &metas, how, &[]),
                    made: metas,
                    pages: PagesAtHand::default(),
                    at_hand: AtHand::that_keeps(),
                });
                self.plans.len() - 1
            }
        };
        self.plans.get_mut(at)
    }
}

impl Planned {
    /// Whether it is of use for these tables: they have about as many rows, the
    /// same columns, and a value where the plan knows that there is one.
    fn is_for(&self, made: &[&Table]) -> bool {
        let mut tables = self.made.iter().zip(&self.sizes).zip(made);
        self.made.len() == made.len()
            && tables.all(|((meta, &size), table)| {
                size == size_of(table.rows.len())
                    && meta.schema.len() == table.schema.len()
                    && (meta.schema.iter().zip(&table.schema).enumerate())
                        .all(|(at, (one, other))| has_such_values(at, one, other, &table.rows))
            })
    }
}

/// Whether what a plan knows of a column is so for the one of these rows.
fn has_such_values(at: usize, known: &ColumnSchema, column: &ColumnSchema, rows: &[Row]) -> bool {
    if known.data_type != column.data_type || known.name != column.name {
        return false;
    }
    let Some(kind) = canonical_type(&known.data_type) else {
        return false;
    };
    let may_be_null = known.constraints.is_empty();
    rows.iter().all(|row| match row.values.get(at) {
        Some(Some(value)) => is_of(value, kind),
        Some(None) => may_be_null,
        None => false,
    })
}

fn is_of(value: &DataType, kind: &str) -> bool {
    match value {
        DataType::Integer(_) => kind == "INTEGER",
        DataType::Real(_) => kind == "REAL",
        DataType::Text(_) => kind == "TEXT",
        DataType::Boolean(_) => kind == "BOOLEAN",
        DataType::Blob(_) => kind == "BLOB",
    }
}
