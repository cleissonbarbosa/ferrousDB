//! Joins of the tables of a database that is kept in pages.
//!
//! The tables are put together one after the other, each row of those so far
//! with the rows that go with it of the next, and nothing that is put together
//! is kept: there is one row, which has the values of a row of each table, and
//! it goes to the end before the next one is made ([`run`]).
//!
//! What makes one fast is which table is next ([`join_order`]) and how its rows
//! are found: by an index, for each row of those before it; in a table of its
//! rows by their values, which is made once; or in all of them, where nothing
//! links it with the others. All of that is decided here, from how many rows
//! there are and what is known of their values, and it changes nothing of the
//! result. That has the rows in the order of the `FROM` as it is written, and
//! where they are put together in another the rows have a rank, by the ids of
//! the rows that they are made of ([`Rank`]).
//!
//! A `WHERE` and the `ON`s are taken apart, and each part is tested as soon as
//! the tables that it names are there, or is what the rows are looked up by.
//! That leaves rows out before the other parts are asked of them, so it is done
//! only when none of them may fail: a statement fails for the rows that it is
//! written to fail for.
//!
//! Some of the tables may be of the statement and not of the database: what a
//! `WITH`, a query in the `FROM` or the step before this one of a recursion
//! gave. Their rows are in memory and no index finds them, but they are put
//! together with the others in the same ways ([`made`]).

mod any_values;
mod made;
mod remembered;
mod run;
mod sought;

use std::{borrow::Cow, collections::HashSet, sync::Arc};

use ferrous_storage::PageId;

use crate::core::{
    condition::{Comparison, Condition, Quick},
    join::{Joining, Source, Sources},
    join_order::{self, End, Link, Node, FOUND, MOST, PROBE},
    paged::{CatalogState, IndexMeta, TableDef, TableMeta},
    planner::{self, IndexKeyRange, PlanCost, Then},
    query::{JoinKind, Prepared, Select},
    row::{DataType, Slot},
    scalar::{Collation, Columns, Kind, Record, Scalar},
    stats::TableStats,
    table::{canonical_type, ColumnSchema, Table},
};

pub(crate) use made::{has_its_types, Again};
pub(crate) use remembered::{find_out, Ran, Remembered};
pub(crate) use run::{
    each::{Around, Asks, ForEach, Keeping, WithSubqueries},
    run, PagesAtHand,
};
use sought::Sought;

/// What an entry of an index costs next to reading a row, where nothing else is
/// read.
const ENTRY: f64 = 0.25;

/// What a statement that makes a list costs more than one that does not, next
/// to reading a row: it is two that are planned.
const LIST: f64 = 500.0;

/// About how many rows there are in a page.
const ROWS_OF_A_PAGE: f64 = 40.0;

/// How many rows of a table there are for each value of a column of which
/// nothing is known.
const EACH: f64 = 10.0;

/// What keeping a row in memory costs, next to reading it.
const KEPT: f64 = 0.5;

/// What keeping the rows of a table costs, however few they are.
const MAKING: f64 = 50.0;

/// The most values that are kept in memory of a table that has an index to
/// look them up in: about 100 MB of them.
const MOST_KEPT: f64 = 3e6;

/// How a `SELECT` of several tables puts their rows together.
pub struct JoinPlan {
    /// The `SELECT`, without its `WHERE` and its `ON`s, which are in the steps.
    prepared: Prepared,
    /// In the order of the `FROM`.
    tables: Vec<Joined>,
    /// In the order that they are read.
    steps: Vec<Step>,
    /// What names no column, and is tested once.
    before: Vec<Condition>,
    /// How many columns all the tables have, and after them how many values
    /// it is given: see [`any_values`].
    width: usize,
    given: usize,
    rank: Rank,
    /// Whether only the first row of each rank is given.
    once: bool,
    /// Whether the first table is the one that there may be no row of.
    is_right: bool,
    /// The aggregates that take the rows in the order of the `FROM`.
    late: Vec<usize>,
    /// Whether only how many rows there are is asked.
    counts: bool,
    /// Whether that is asked of each group.
    counts_in_groups: bool,
    /// Whether that is how many entries the range of the only table has.
    counts_entries: bool,
    /// Whether the rows come in the order that they are sorted by.
    sorted: bool,
    /// Whether it stops at the first rows that are enough.
    stops: bool,
    /// Whether the others are tested too, as that may fail.
    tests_all: bool,
    /// Whether it reads every row of some table.
    pub(crate) reads_whole: bool,
    pub(crate) cost: PlanCost,
}

/// One of the tables.
struct Joined {
    name: String,
    qualifier: String,
    place: Place,
}

/// Where a table is.
enum Place {
    /// Among the tables of the catalog that it was planned with.
    Stored(usize),
    /// In memory: the statement made it. It has no pages, and this is what was
    /// known of it then.
    Made(Box<TableMeta>),
}

impl Place {
    /// What there is to know of the table, in the catalog that it was planned
    /// with.
    fn of<'c>(&'c self, catalog: &'c CatalogState) -> Option<&'c TableMeta> {
        match self {
            Place::Stored(at) => catalog.tables.at(*at),
            Place::Made(meta) => Some(meta),
        }
    }
}

/// How the rows of a table are put together with those of the ones before it.
struct Step {
    table: usize,
    /// Whether a row that none of its rows goes with stays, without one.
    optional: bool,
    /// What has to be true of the tables before it for any of its rows to go
    /// with them: what the `ON` of a `LEFT JOIN` says of those alone.
    gate: Vec<Condition>,
    own: Own,
    by: By,
    /// What is tested of the row that one of its rows makes, or that stays
    /// without one.
    then: Vec<Condition>,
    /// The places of the columns that are of use after it.
    used: Vec<usize>,
}

/// What is known of a table alone.
#[derive(Default)]
struct Own {
    /// The ranges of an index that have its rows, if one is asked.
    ranges: Vec<IndexKeyRange>,
    /// What they are made of instead, if that is given when it is run.
    sought: Option<Sought>,
    /// What is told from what is stored of a row.
    quick: Option<Quick>,
    /// What is not.
    tests: Vec<Condition>,
    /// All of it.
    all: Vec<Condition>,
    /// What is read instead of the table, where that is less.
    cover: Option<Cover>,
    /// What gives its rows in the order that the result is sorted by, if only
    /// the first ones of that are needed.
    sorted: Option<Sorted>,
}

/// An index that is read for the order of its entries, until there are enough
/// rows.
struct Sorted {
    root: PageId,
    low: Option<Vec<u8>>,
    high: Option<Vec<u8>>,
    backwards: bool,
}

/// An index that has all that is asked of a table, which is less to read than
/// the table is, and has the rows with the same values together. They are not
/// in the order of their ids.
struct Cover {
    root: PageId,
    /// The place of each of its first columns, and whether it is descending.
    /// They are whole numbers.
    parts: Vec<(usize, bool)>,
}

/// How its rows are found for a row of the tables before it.
enum By {
    /// It has one row, of values that are computed from the rows before it.
    Computed(Rows),
    /// All of them are read, each time: there is only one row before it.
    Reading(Rows),
    /// By an index. When many are looked up, which is not known before they
    /// are, its rows are kept in memory instead.
    Index {
        lookup: Lookup,
        /// What keeping them is worth, and how they are then found.
        instead: Option<(f64, Kept)>,
        /// Whether that is what is expected.
        mostly_kept: bool,
    },
    /// By what is kept of them in memory.
    Kept(Kept),
}

/// How each row is read and what is still tested of it.
struct Rows {
    /// The columns to read and their places, in the order of the columns.
    read: Vec<(usize, usize)>,
    tests: Vec<Condition>,
}

/// Finds rows by the values of the first columns of an index.
struct Lookup {
    root: PageId,
    keys: Vec<Key>,
    /// Whether these are all its columns, so that the rows with the same
    /// values are in the order of their ids.
    whole: bool,
    /// Whether there is no more than one row with the same values.
    one: bool,
    /// The place of the column of the only key, if that is most likely the id
    /// of its row.
    is_id: Option<usize>,
    /// The places that have the values of some keys, if nothing else of the
    /// table is needed.
    covers: Option<Vec<(usize, usize)>>,
    /// Whether what is said of the table alone is to be tested: it is not if
    /// that is what the keys are.
    alone: bool,
    rows: Rows,
}

/// What a column has to be equal to.
struct Key {
    from: Scalar,
    /// The place that it is, if it is a column that is a whole number, as this
    /// one.
    place: Option<usize>,
    /// The type of the column.
    kind: &'static str,
    descending: bool,
}

/// A comparison of two whole numbers that are columns: one of the rows that are
/// kept in memory, and one of the tables before them.
struct Swift {
    /// Where it is in what is kept.
    kept: usize,
    comparison: Comparison,
    place: usize,
}

/// The rows of a table in memory.
struct Kept {
    /// What is equal: what is said of the tables before it, and of this one.
    keys: Vec<(Key, Scalar)>,
    /// The names of what they are looked up by.
    names: Vec<String>,
    /// As they are read to be kept.
    read: Vec<(usize, usize)>,
    /// The places of what is kept.
    kept: Vec<usize>,
    /// Where each key is in that, if it is a column.
    at: Vec<Option<usize>>,
    /// What is tested before a row is put with the others, and after that.
    swift: Vec<Swift>,
    tests: Vec<Condition>,
}

impl Kept {
    /// Whether they are looked up by one whole number.
    fn is_number(&self) -> bool {
        matches!(self.keys.as_slice(), [(key, _)] if key.kind == "INTEGER")
    }
}

/// The values that are kept of a row, which are those of some places.
#[derive(Clone, Copy)]
struct Placed<'a> {
    values: &'a [Option<DataType>],
    places: &'a [usize],
}

impl<'a> Record<'a> for Placed<'a> {
    fn at(self, slot: Slot) -> Option<Cow<'a, DataType>> {
        let Slot::Column(place) = slot else {
            return None;
        };
        let at = self.places.binary_search(&place).ok()?;
        self.values.get(at)?.as_ref().map(Cow::Borrowed)
    }
}

/// How the order of the `FROM` is told from the ids of the rows, in as few
/// numbers as they fit in.
#[derive(Default)]
struct Rank {
    words: usize,
    /// For each of the tables that tell it, in order: the number where its id
    /// is, where it is there, and how many bits it has.
    parts: Vec<(usize, usize, u32, u32)>,
}

/// A part of the `WHERE` or of an `ON`.
struct Part {
    condition: Condition,
    /// The tables that it names, a bit for each.
    of: u64,
    /// The table that is joined with `LEFT JOIN` by the `ON` that it is of. The
    /// others are asked of the rows of the result.
    left: Option<usize>,
    /// Whether it may fail for some row, or has something in it that may.
    fails: bool,
    /// Whether it is several that have to be tested in the order that they are
    /// written, as one may fail for rows that another is not true of.
    whole: bool,
    /// Whether it is of a step.
    is_done: bool,
}

/// What an `AND` joins in an `ON` or in the `WHERE`, in the order that they are
/// written.
struct Asked {
    condition: Condition,
    of: u64,
    /// The table that is joined by the `ON`, or as many as there are tables for
    /// the `WHERE`.
    list: usize,
    fails: bool,
    /// Whether it is true or false for every row, and never unknown.
    sure: bool,
}

/// An `=` of a part, as what it says of one table.
#[derive(Clone, Copy)]
struct Equal {
    part: usize,
    /// Whether the table is on the right.
    is_right: bool,
    /// The column of the table, if it is one and not something computed.
    column: Option<usize>,
    /// The tables of the other side.
    of: u64,
    kind: &'static str,
}

/// What is known of the tables while they are planned.
struct Planning<'c> {
    catalog: &'c CatalogState,
    metas: Vec<&'c TableMeta>,
    /// Those that the statement made, a bit for each: nothing that the catalog
    /// has is of them, even if it has a table of the same name.
    made: u64,
    stats: Vec<Option<&'c TableStats>>,
    starts: Vec<usize>,
    qualifiers: Vec<String>,
    indexes: Vec<Vec<OfTable<'c>>>,
    optional: Vec<bool>,
    parts: Vec<Part>,
    equals: Vec<Vec<Equal>>,
    /// How many of the tables, the first ones, each row of the result is given
    /// once for, if the others may have more that go with it.
    once: Option<usize>,
    /// Whether a value of which nothing is known is taken to be that of many
    /// rows, and not of few.
    guesses_many: bool,
    /// Whether the first table is joined with the second, by a `RIGHT JOIN`.
    is_right: bool,
    /// Whether something that is said of the rows may fail for some of them.
    may_fail: bool,
    /// Whether what is equal in two tables has to wait for that, and so is not
    /// what their rows are found by.
    links_wait: bool,
    /// The tables that have to be there before each one.
    after: Vec<u64>,
    /// Whether it stops at the first rows, however many there are.
    stops: bool,
    how: How,
    /// How many times it is run, if it is for each row of the first table.
    times: Option<f64>,
    /// The places of a row that something asks for, once that is known.
    asked: Vec<bool>,
    /// The tables whose values are computed from those of the ones before them,
    /// and the places that they are computed from.
    computed: Vec<(usize, Vec<usize>)>,
    /// Those of them that may fail to be, if there are any: the row of the first
    /// table is then there before all others.
    of_rows: Option<u64>,
    /// Where the first table is a row of another one: how many rows that has,
    /// and which of its columns are keys.
    around: Option<(f64, Vec<bool>)>,
}

/// How much more a subquery that is run once costs than it does by what it
/// reads: its rows are put in groups, and these are then looked up.
const ONCE: f64 = 16.0;

/// What is known of a `SELECT` besides what it says.
#[derive(Default)]
struct About<'a> {
    how: How,
    /// The tables that the statement made, a bit for each.
    made: u64,
    /// The types of its parameters, where only those are known.
    given: &'a [&'static str],
    /// Where the others are read for a row of the first table: those, a bit for
    /// each, whose values may fail to be.
    of_rows: Option<u64>,
}

/// A `SELECT` whose names were found in the tables that it reads, which is
/// still to be planned.
struct Read<'c> {
    planning: Planning<'c>,
    prepared: Prepared,
    sources: Sources<'c>,
}

/// An index of a table, by the positions of its columns.
struct OfTable<'c> {
    meta: &'c IndexMeta,
    columns: Vec<(usize, bool)>,
}

fn bit(table: usize) -> u64 {
    1 << table
}

/// What a plan is made for.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum How {
    #[default]
    Once,
    /// It is run many times, with other rows in the tables that the statement
    /// made alone. What its columns are called is not asked.
    Again,
    /// To read the entries of an index, which are in another order than the
    /// rows.
    ByEntries,
}

impl JoinPlan {
    /// How `select` is run, if all it reads are tables and nothing that it
    /// says of their rows may fail.
    pub(crate) fn new(catalog: &CatalogState, select: &Select) -> Option<JoinPlan> {
        match select.joins.is_empty() {
            true => None,
            false => JoinPlan::even_of_one(catalog, select),
        }
    }

    /// The same, where there may be only one table.
    pub(crate) fn even_of_one(catalog: &CatalogState, select: &Select) -> Option<JoinPlan> {
        JoinPlan::beside(catalog, select, &[], How::Once, &[])
    }

    /// The same of a `SELECT` of one table, if it is read by the entries of an
    /// index and not by its rows.
    pub(crate) fn by_entries(catalog: &CatalogState, select: &Select) -> Option<JoinPlan> {
        let meta = catalog.tables.get(&select.from.as_ref()?.table)?;
        let mut indexes = catalog.indexes.values();
        if !indexes.any(|index| index.table_name == meta.name) {
            return None;
        }
        let plan = JoinPlan::beside(catalog, select, &[], How::ByEntries, &[])?;
        plan.is_by_entries().then_some(plan)
    }

    /// Whether all it reads are the entries of an index.
    fn is_by_entries(&self) -> bool {
        matches!(self.steps.as_slice(), [step] if step.own.cover.is_some())
    }

    /// How `select`, which is of one table, is run where an index has its rows
    /// in the order that they are sorted by and only the first are asked for.
    pub(crate) fn in_order(catalog: &CatalogState, select: &Select) -> Option<JoinPlan> {
        let plan = JoinPlan::even_of_one(catalog, select)?;
        plan.sorted.then_some(plan)
    }

    /// How it is run where these ranges of an index have its rows.
    pub(crate) fn by_ranges(
        catalog: &CatalogState,
        select: &Select,
        ranges: &[IndexKeyRange],
    ) -> Option<JoinPlan> {
        let plan = JoinPlan::even_of_one(catalog, select)?;
        plan.is_by(ranges).then_some(plan)
    }

    /// The same of a `SELECT` of one or several tables. It reads those in `made`
    /// too, each known by its name, before one of the database that is called
    /// the same. Of its parameters only the types may be known, which are
    /// `given` then.
    fn beside(
        catalog: &CatalogState,
        select: &Select,
        made: &[TableMeta],
        how: How,
        given: &[&'static str],
    ) -> Option<JoinPlan> {
        let count = select.joins.len() + 1;
        let is_right = matches!(select.joins.as_slice(), [one] if one.kind == JoinKind::Right);
        let keeps_the_right = select.joins.iter().any(|join| join.kind.keeps_the_right());
        // How many ids the rows of a table that is made have is not known.
        let is_known = !keeps_the_right || (is_right && made.is_empty());
        if count > MOST || !is_known {
            return None;
        }
        let mut is_made = 0;
        let relations = select.relations().enumerate();
        let metas = relations.map(|(at, one)| {
            let of_statement = made.iter().find(|made| made.name == one.table);
            is_made |= of_statement.map_or(0, |_| bit(at));
            of_statement.or_else(|| catalog.tables.get(&one.table))
        });
        let metas: Vec<&TableMeta> = metas.collect::<Option<_>>()?;
        let about = About {
            how,
            made: is_made,
            given,
            of_rows: None,
        };
        Some(Read::of(catalog, metas, select, &about)?.plan())
    }

    /// How `select` runs for the rows of the first `tables`, each of which is given once
    /// however many rows that go with it the others have, unless it costs less to
    /// look for each row of those in a list of what the others give.
    fn once_each(catalog: &CatalogState, select: &Select, tables: usize) -> Option<JoinPlan> {
        let count = select.joins.len() + 1;
        let keeps_the_right = select.joins.iter().any(|join| join.kind.keeps_the_right());
        if count > MOST || keeps_the_right {
            return None;
        }
        let metas = select.relations().map(|one| catalog.tables.get(&one.table));
        let metas = metas.collect::<Option<_>>()?;
        let mut read = Read::of(catalog, metas, select, &About::default())?;
        // Which rows it would fail for is another matter in a join.
        if read.planning.may_fail {
            return None;
        }
        read.planning.find_equals(&read.sources);
        let written: Vec<usize> = (0..count).collect();
        let telling = read.planning.telling(&written);
        let may_repeat = telling.into_iter().any(|table| table >= tables);
        read.planning.once = may_repeat.then_some(tables);
        // A list is looked at when it is there, and a plan is made before.
        read.planning.guesses_many = true;
        let (as_join, as_list) = read.planning.costs(tables);
        read.planning.guesses_many = false;
        (as_join <= as_list + LIST).then(|| read.plan())
    }

    /// The names of the tables, in the order they are read.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.steps.iter().map(|step| {
            let table = &self.tables[step.table];
            table.qualifier.as_str()
        })
    }
}

impl std::fmt::Debug for JoinPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.names()).finish()
    }
}

/// How a table is read by a step, for `EXPLAIN QUERY PLAN`.
pub(crate) enum Told<'p> {
    All,
    /// All the entries of the index at a page.
    Entries(PageId),
    /// The entries, or those of a range, in their order, or backwards, until
    /// there are enough.
    Sorted(PageId, Option<&'p IndexKeyRange>, bool),
    Range(&'p IndexKeyRange),
    /// By the first columns of the index at a page.
    Index(PageId, usize),
    Values(&'p [String]),
}

impl JoinPlan {
    /// How each table is read, in the order they are: its name, what it is
    /// called, and how its rows are found.
    pub(crate) fn told(&self) -> impl Iterator<Item = (&str, &str, Told<'_>)> {
        self.steps.iter().map(|step| {
            let table = &self.tables[step.table];
            let by_values = |kept: &'_ Kept| !kept.keys.is_empty();
            let told = match &step.by {
                By::Index {
                    instead: Some((_, kept)),
                    mostly_kept: true,
                    ..
                } => Told::Values(&kept.names),
                By::Index { lookup, .. } => Told::Index(lookup.root, lookup.keys.len()),
                By::Kept(kept) if by_values(kept) => Told::Values(&kept.names),
                By::Reading(_) if step.own.sorted.is_some() => {
                    let sorted = step.own.sorted.as_ref();
                    let range = step.own.ranges.first();
                    sorted.map_or(Told::All, |one| {
                        Told::Sorted(one.root, range, one.backwards)
                    })
                }
                By::Kept(_) | By::Reading(_) | By::Computed(_) => {
                    match (&step.own.cover, step.own.ranges.first()) {
                        (Some(cover), _) => Told::Entries(cover.root),
                        (None, Some(range)) => Told::Range(range),
                        (None, None) => Told::All,
                    }
                }
            };
            (table.name.as_str(), table.qualifier.as_str(), told)
        })
    }
}

/// A table that is not in the database, with `rows` whose ids are all less than
/// `next_id`.
fn not_stored(name: &str, schema: Vec<ColumnSchema>, next_id: i64, rows: usize) -> TableMeta {
    TableMeta {
        def: Arc::new(TableDef {
            object_id: 0,
            name: name.to_string(),
            schema,
            constraints: Vec::new(),
            shell: Default::default(),
            stored: Default::default(),
            defaults: Default::default(),
            generated: Default::default(),
            other_ids: Default::default(),
        }),
        root_page: 0,
        next_id,
        row_count: rows as u64,
        dirty: false,
        rows_changed: false,
    }
}

/// The parts of a condition, which all have to be true for it to be.
fn taken_apart(condition: Condition) -> Vec<Condition> {
    let mut parts = Vec::new();
    let mut left = vec![condition];
    while let Some(one) = left.pop() {
        match one {
            Condition::And(inner) => left.extend(inner.into_iter().rev()),
            one => parts.push(one),
        }
    }
    parts
}

/// The places of the columns that a condition names.
fn places_of(condition: &Condition, places: &mut dyn FnMut(usize)) {
    condition.each_column(&mut |column| {
        if let Some(Slot::Column(at)) = column.slot {
            places(at);
        }
    });
}

fn places_in(scalar: &Scalar, places: &mut dyn FnMut(usize)) {
    scalar.visit(&mut |one| {
        if let Scalar::Column(column) = one {
            if let Some(Slot::Column(at)) = column.slot {
                places(at);
            }
        }
    });
}

/// The place of a column, if it is one on its own.
fn place_of(scalar: &Scalar) -> Option<usize> {
    match scalar {
        Scalar::Column(column) => match column.slot {
            Some(Slot::Column(at)) => Some(at),
            _ => None,
        },
        Scalar::Collate(inner, _) => place_of(inner),
        _ => None,
    }
}

/// Whether it is true for no row where all that `is_null` says is NULL.
fn refuses_null(condition: &Condition, is_null: &dyn Fn(&Scalar) -> bool) -> bool {
    match condition {
        Condition::Compare(left, _, right) => is_null(left) || is_null(right),
        Condition::Test(operand)
        | Condition::IsNull {
            operand,
            negated: true,
        }
        | Condition::In {
            operand,
            negated: false,
            ..
        }
        | Condition::Between {
            operand,
            negated: false,
            ..
        } => is_null(operand),
        Condition::Like {
            operand, pattern, ..
        }
        | Condition::Glob { operand, pattern } => is_null(operand) || is_null(pattern),
        Condition::And(parts) => parts.iter().any(|part| refuses_null(part, is_null)),
        Condition::Or(parts) => parts.iter().all(|part| refuses_null(part, is_null)),
        _ => false,
    }
}

impl<'c> Read<'c> {
    /// `select`, which reads the tables in `metas`, if all that it says of their
    /// rows is something that is done here.
    fn of(
        catalog: &'c CatalogState,
        metas: Vec<&'c TableMeta>,
        select: &Select,
        about: &About<'_>,
    ) -> Option<Self> {
        let mut all = Vec::with_capacity(metas.len());
        for (meta, relation) in metas.iter().copied().zip(select.relations()) {
            all.push(Source {
                qualifier: relation.qualifier().to_string(),
                table: Cow::Borrowed(meta.shell().as_ref()),
                indexes: Vec::new(),
                rows_known: true,
            });
        }
        let sources = Sources::new(all).with_given(about.given);
        // What is wrong with it is told by what runs it then.
        let mut prepared = Prepared::new(select, &sources).ok()?;
        match about.how {
            // The entries of an index that are the same are taken as one row.
            How::ByEntries if prepared.reads_ids() => return None,
            How::Again => prepared.forget_names(),
            How::ByEntries | How::Once => {}
        }
        let joins = std::mem::take(&mut prepared.joins);
        let filter = prepared.filter.take();
        let mut asked = (joins.iter().filter_map(Joining::condition)).chain(&filter);
        if !about.given.is_empty() && !asked.all(|one| any_values::can_take(one, &sources)) {
            return None;
        }
        let mut planning = Planning::new(catalog, metas, about.made, select);
        (planning.how, planning.of_rows) = (about.how, about.of_rows);
        planning.take_parts(&sources, joins, filter)?;
        // It is put together in every way to know if it fails for one. Where
        // the rows are in memory that is known of them, and is most often no.
        if about.made != 0 && planning.links_wait {
            return None;
        }
        planning.ask_first_what_none_has();
        // It fails for what may fail of a row that is not needed as well.
        if planning.may_fail && select.limit.is_some() && prepared.needs_none() {
            return None;
        }
        Some(Read {
            planning,
            prepared,
            sources,
        })
    }

    fn plan(mut self) -> JoinPlan {
        self.planning.find_equals(&self.sources);
        self.planning.plan(self.prepared, &self.sources)
    }
}

impl<'c> Planning<'c> {
    fn new(
        catalog: &'c CatalogState,
        metas: Vec<&'c TableMeta>,
        made: u64,
        select: &Select,
    ) -> Self {
        let mut starts = Vec::with_capacity(metas.len());
        let mut width = 0;
        for meta in &metas {
            starts.push(width);
            width += meta.schema.len();
        }
        let mut indexes: Vec<Vec<OfTable>> = metas.iter().map(|_| Vec::new()).collect();
        // Those that were made for keys first, whose ids are most likely those
        // of the rows.
        for meta in (catalog.key_indexes.values()).chain(catalog.indexes.values()) {
            for (at, (table, indexes)) in metas.iter().zip(&mut indexes).enumerate() {
                if meta.table_name != table.name || made & bit(at) != 0 {
                    continue;
                }
                let Some(columns) = meta.plain_columns() else {
                    break;
                };
                let columns = columns.into_iter();
                let columns = columns.map(|(name, desc)| Some((table.position(name)?, desc)));
                if let Some(columns) = columns.collect() {
                    indexes.push(OfTable { meta, columns });
                }
            }
        }
        // The first table of a RIGHT JOIN is joined with the other.
        let is_right = select
            .joins
            .first()
            .is_some_and(|join| join.kind == JoinKind::Right);
        let mut after = vec![0; metas.len()];
        if is_right {
            after[0] = bit(1);
        }
        Planning {
            catalog,
            stats: (metas.iter().enumerate())
                .map(|(at, meta)| match made & bit(at) {
                    0 => catalog.stats.get(&meta.name),
                    _ => None,
                })
                .collect(),
            made,
            starts,
            qualifiers: (select.relations().map(|one| one.qualifier().to_string())).collect(),
            indexes,
            optional: (std::iter::once(is_right))
                .chain(select.joins.iter().map(|join| join.kind == JoinKind::Left))
                .collect(),
            parts: Vec::new(),
            equals: metas.iter().map(|_| Vec::new()).collect(),
            may_fail: false,
            links_wait: false,
            how: How::Once,
            after,
            once: None,
            guesses_many: false,
            is_right,
            stops: false,
            times: None,
            asked: Vec::new(),
            computed: Vec::new(),
            of_rows: None,
            around: None,
            metas,
        }
    }

    fn count(&self) -> usize {
        self.metas.len()
    }

    fn rows(&self, table: usize) -> f64 {
        match self.times {
            Some(times) if table == 0 => times,
            _ => self.metas[table].row_count as f64,
        }
    }

    /// The table of a column of all of them.
    fn table_of(&self, place: usize) -> usize {
        self.starts.partition_point(|start| *start <= place) - 1
    }

    /// Takes the `ON`s and the `WHERE` apart. `None` if that is not something
    /// that is done here.
    fn take_parts(
        &mut self,
        sources: &Sources,
        joins: Vec<Joining>,
        filter: Option<Condition>,
    ) -> Option<()> {
        let all = u64::MAX >> (64 - self.count());
        let mut asked: Vec<Asked> = Vec::new();
        let mut inner = Vec::new();
        let ons = joins
            .into_iter()
            .zip(1..)
            .map(|(joining, table)| match joining.kind {
                JoinKind::Left => (joining.on, table),
                JoinKind::Right => (joining.on, 0),
                _ => {
                    inner.push(table);
                    (joining.on, table)
                }
            });
        let mut ons: Vec<_> = ons.collect();
        ons.push((filter.map(Ok), self.count()));
        for (condition, list) in ons {
            let Some(condition) = condition else {
                continue;
            };
            for condition in taken_apart(condition.ok()?) {
                let (mut of, mut is_random) = (0, false);
                condition.each_column(&mut |column| {
                    if let Some(Slot::Given(_)) = column.slot {
                        return;
                    }
                    let place = column.slot.and_then(|slot| sources.place(slot));
                    of |= place.map_or(all, |(table, _)| bit(table));
                });
                condition.visit(&mut |scalar| is_random |= scalar.is_random());
                // Each pair of rows has another value.
                if is_random {
                    of = all;
                }
                let may_not_be = self.of_rows.is_some_and(|tables| of & tables != 0);
                let fails = may_not_be || !condition.never_fails();
                if fails && self.of_rows.is_some() {
                    of |= bit(0);
                }
                let is_left = list < self.count() && !inner.contains(&list);
                if is_left {
                    if fails || is_random {
                        return None;
                    }
                    self.parts.push(Part {
                        condition,
                        of,
                        left: Some(list),
                        fails,
                        whole: false,
                        is_done: false,
                    });
                    continue;
                }
                let sure = self.is_sure(&condition);
                asked.push(Asked {
                    condition,
                    of,
                    list,
                    fails,
                    sure,
                });
            }
        }
        self.may_fail = asked.iter().any(|one| one.fails);
        self.take_asked(asked, &inner)?;
        // The `ON` of one would leave out rows that what may fail is tested for.
        if !self.may_fail {
            self.join_what_needs_rows();
        }
        Some(())
    }

    /// What is true of no row is asked before any of them is read.
    fn ask_first_what_none_has(&mut self) {
        if self.may_fail {
            return;
        }
        for part in &mut self.parts {
            if part.left.is_none() && planner::is_never_true(&part.condition) {
                part.of = 0;
            }
        }
    }

    /// Takes what is asked of the rows of the result, so that the statement
    /// fails for the same rows as it does as it is written. What may fail is
    /// then tested for all the rows that it is as it is written, and at times
    /// for more: if it fails for one, the statement is run as it is written,
    /// which tells. So a row is left out only by what
    ///
    /// - is written before all that may fail, and is never unknown in the same
    ///   `AND`, as what comes after something unknown is computed all the same;
    /// - or is tested once all that may fail and is not so was: that is where
    ///   the tables that it is said of are read first, or at the end.
    fn take_asked(&mut self, asked: Vec<Asked>, inner: &[usize]) -> Option<()> {
        let everything = u64::MAX >> (64 - self.count());
        // The tables that are joined after an `ON`, and leave rows out.
        let later = |list: usize| {
            let tables = inner.iter().filter(|&&table| table > list);
            tables.fold(0, |tables, &table| tables | bit(table))
        };
        // Whether one has to wait for another, that may fail. What is said of
        // a table comes after all that may fail in the `ON`s before its own.
        let waits = |one: usize, other: usize| {
            let (left, right) = (&asked[one], &asked[other]);
            one != other
                && right.fails
                && (other < one || (left.list == right.list && !left.sure))
                && left.of & later(right.list) == 0
        };
        let all = 0..asked.len();
        // The tables of something that may fail, which then can be tested as
        // soon as they are there, as it waits for nothing else.
        let is_of = |one: usize, tables: u64| asked[one].fails && asked[one].of == tables;
        let optional = (0..self.count()).filter(|&table| self.optional[table]);
        let optional = optional.fold(0, |tables, table| tables | bit(table));
        let first = (asked.iter().filter(|one| one.fails).map(|one| one.of))
            .filter(|&of| of != 0 && of != everything && of & optional == 0)
            .find(|&of| {
                let mut others = all.clone().filter(|&other| !is_of(other, of));
                !others.any(|other| all.clone().any(|one| is_of(one, of) && waits(one, other)))
            });
        let first = first.unwrap_or(0);
        let is_first = |one: usize| first != 0 && is_of(one, first);

        let mut after = vec![0; self.count()];
        let (mut reads_first, mut together, mut last) = (false, Vec::new(), Vec::new());
        let mut parts = Vec::new();
        for at in all.clone() {
            let waits_for_first = all.clone().any(|other| is_first(other) && waits(at, other));
            let waits_for_others = (all.clone()).any(|other| !is_first(other) && waits(at, other));
            let one = &asked[at];
            let mut is_last = false;
            if is_first(at) {
                together.push(at);
            } else if waits_for_others || (one.of == 0 && waits_for_first) {
                is_last = true;
                last.push(at);
            } else if waits_for_first && one.of & !first == 0 {
                together.push(at);
            } else {
                reads_first |= waits_for_first;
                parts.push(at);
            }
            // It is tested for the rows that a later table has none for, too.
            let later = later(one.list);
            if one.fails && later != 0 {
                if is_last || one.of & later != 0 {
                    return None;
                }
                for &table in inner.iter().filter(|&&table| table > one.list) {
                    after[table] |= one.of;
                }
            }
        }
        if reads_first {
            for (table, after) in after.iter_mut().enumerate() {
                match first & bit(table) {
                    0 => *after |= first,
                    _ if *after & !first != 0 => return None,
                    _ => {}
                }
            }
        }
        self.after = after;

        self.links_wait = together.iter().chain(&last).any(|&at| {
            let is_equal = matches!(
                asked[at].condition,
                Condition::Compare(_, Comparison::Eq, _)
            );
            is_equal && asked[at].of.count_ones() > 1
        });
        let mut asked: Vec<Option<Asked>> = asked.into_iter().map(Some).collect();
        let mut take = |at: usize| asked[at].take();
        for one in parts.into_iter().filter_map(&mut take) {
            self.parts.push(Part {
                condition: one.condition,
                of: one.of,
                left: None,
                fails: one.fails,
                whole: false,
                is_done: false,
            });
        }
        for (conditions, of) in [(together, first), (last, everything)] {
            let conditions = conditions.into_iter().filter_map(&mut take);
            let Some(condition) = Condition::all(conditions.map(|one| one.condition)) else {
                continue;
            };
            self.parts.push(Part {
                condition,
                of,
                left: None,
                fails: true,
                whole: true,
                is_done: false,
            });
        }
        Some(())
    }

    /// Whether a condition is true or false for every row, and never unknown.
    /// It may say that one is not that is.
    fn is_sure(&self, condition: &Condition) -> bool {
        let are_alike = |scalars: &[&Scalar]| {
            let kinds = scalars.iter().map(|scalar| self.sure_kind(scalar));
            let Some(kinds) = kinds.collect::<Option<Vec<&str>>>() else {
                return false;
            };
            let is_number = |kind: &&str| matches!(*kind, "INTEGER" | "REAL");
            kinds.iter().all(is_number) || kinds.iter().all(|kind| *kind == kinds[0])
        };
        match condition {
            Condition::Compare(left, _, right) => are_alike(&[left, right]),
            Condition::Between {
                operand, low, high, ..
            } => are_alike(&[operand, low, high]),
            Condition::IsNull { .. } | Condition::Is { .. } => true,
            Condition::And(parts) | Condition::Or(parts) => {
                parts.iter().all(|part| self.is_sure(part))
            }
            Condition::Not(inner) => self.is_sure(inner),
            _ => false,
        }
    }

    /// Whether every row of a table has a value in a column.
    fn has_values(&self, table: usize, column: usize) -> bool {
        let meta = self.metas[table];
        meta.is_never_null(column)
            || self.indexes[table].iter().any(|index| {
                matches!(index.columns.as_slice(), [(of, _)] if *of == column)
                    && self.has_every_row(table, index)
            })
    }

    /// The type of something that always has a value.
    fn sure_kind(&self, scalar: &Scalar) -> Option<&'static str> {
        match scalar {
            Scalar::Value(DataType::Integer(_)) => Some("INTEGER"),
            Scalar::Value(DataType::Real(_)) => Some("REAL"),
            Scalar::Value(DataType::Text(_)) => Some("TEXT"),
            Scalar::Value(DataType::Boolean(_)) => Some("BOOLEAN"),
            Scalar::Column(_) => {
                let place = place_of(scalar)?;
                let table = self.table_of(place);
                let column = place - self.starts[table];
                let meta = self.metas[table];
                let is_sure = !self.optional[table] && self.has_values(table, column);
                canonical_type(&meta.schema[column].data_type).filter(|_| is_sure)
            }
            _ => None,
        }
    }

    /// Joins with `JOIN` those that are joined with `LEFT JOIN` and that the
    /// result has no rows without: what is asked of it is not true of them.
    fn join_what_needs_rows(&mut self) {
        while let Some(table) = (0..self.count()).find(|&table| {
            let is_null = |scalar: &Scalar| {
                let place = place_of(scalar);
                place.is_some_and(|place| self.table_of(place) == table)
            };
            let mut asked = self.parts.iter().filter(|part| part.left.is_none());
            self.optional[table]
                && asked.any(|part| {
                    part.of & bit(table) != 0 && refuses_null(&part.condition, &is_null)
                })
        }) {
            self.optional[table] = false;
            if table == 0 {
                (self.is_right, self.after[0]) = (false, 0);
            }
            for part in &mut self.parts {
                if part.left == Some(table) {
                    part.left = None;
                }
            }
        }
    }

    /// Finds what the parts say that is equal.
    fn find_equals(&mut self, sources: &Sources) {
        let of = |scalar: &Scalar| {
            let mut of = 0;
            places_in(scalar, &mut |place| of |= bit(self.table_of(place)));
            of
        };
        let mut equals: Vec<Vec<Equal>> = self.metas.iter().map(|_| Vec::new()).collect();
        for (at, part) in self.parts.iter().enumerate() {
            let Condition::Compare(left, Comparison::Eq, right) = &part.condition else {
                continue;
            };
            if part.whole
                || part.of == 0
                || part.of.count_ones() != of(left).count_ones() + of(right).count_ones()
                || Collation::of(left, right).is_some()
            {
                continue;
            }
            let kinds = (kind_of(left, sources), kind_of(right, sources));
            let (Some(left_kind), Some(right_kind)) = kinds else {
                continue;
            };
            let are_numbers = |kind| matches!(kind, "INTEGER" | "REAL");
            if left_kind != right_kind && !(are_numbers(left_kind) && are_numbers(right_kind)) {
                continue;
            }
            for (is_right, one, other, kind) in [
                (false, left, right, left_kind),
                (true, right, left, right_kind),
            ] {
                if of(one).count_ones() != 1 {
                    continue;
                }
                let table = of(one).trailing_zeros() as usize;
                // Of one with a LEFT JOIN only its ON says which rows go with
                // the others.
                let is_said = match self.optional[table] {
                    true => part.left == Some(table),
                    false => part.left.is_none(),
                };
                if is_said {
                    equals[table].push(Equal {
                        part: at,
                        is_right,
                        column: place_of(one).map(|place| place - self.starts[table]),
                        of: of(other),
                        kind,
                    });
                }
            }
        }
        self.equals = equals;
    }

    /// What a table is equal to, and what of it that is.
    fn sides(&self, equal: &Equal) -> (&Scalar, &Scalar) {
        match &self.parts[equal.part].condition {
            Condition::Compare(left, _, right) if equal.is_right => (left, right),
            Condition::Compare(left, _, right) => (right, left),
            _ => (&Scalar::Null, &Scalar::Null),
        }
    }

    /// What says that a column of a table is equal to something of the tables
    /// in `known`.
    fn given(&self, table: usize, column: usize, known: u64) -> Option<&Equal> {
        let mut equals = self.equals[table].iter();
        equals.find(|equal| equal.column == Some(column) && equal.of & !known == 0)
    }

    /// Whether a column has the id of its row.
    fn is_id(&self, table: usize, column: usize) -> bool {
        let is_whole = self.is_whole(self.starts[table] + column);
        let mut indexes = self.indexes[table].iter();
        is_whole
            && !self.metas[table].has_other_ids()
            && indexes.any(|index| {
                index.meta.is_internal_key
                    && matches!(index.columns.as_slice(), [(one, _)] if *one == column)
            })
    }

    /// Whether a column is a key on its own.
    fn is_key(&self, table: usize, column: usize) -> bool {
        let mut indexes = self.indexes[table].iter();
        indexes.any(|index| {
            index.meta.unique && matches!(index.columns.as_slice(), [(one, _)] if *one == column)
        })
    }

    /// Whether no more than one row of a table goes with one row of those in
    /// `known`.
    fn is_told_by(&self, table: usize, known: u64) -> bool {
        let is_given = |column: usize| self.given(table, column, known).is_some();
        self.metas[table].row_count <= 1
            || self.indexes[table].iter().any(|index| {
                index.meta.unique && index.columns.iter().all(|&(column, _)| is_given(column))
            })
    }

    /// The tables of an order that the ones before them do not tell the row
    /// of: what tells one row of the result from another.
    fn telling(&self, order: &[usize]) -> Vec<usize> {
        let mut known = 0;
        let mut telling = Vec::new();
        for &table in order {
            if !self.is_told_by(table, known) {
                telling.push(table);
            }
            known |= bit(table);
        }
        telling
    }

    /// How many rows of a table have each value of a column, as far as is
    /// known.
    fn each(&self, table: usize, column: usize, equal: Option<&Equal>) -> f64 {
        let known = self.known_each(table, column, equal);
        known.unwrap_or_else(|| EACH.min(self.rows(table).max(1.0)))
    }

    fn known_each(&self, table: usize, column: usize, equal: Option<&Equal>) -> Option<f64> {
        let rows = self.rows(table).max(1.0);
        if self.is_key(table, column) {
            return Some(1.0);
        }
        let name = &self.metas[table].schema[column].name;
        if let Some(stats) = self.stats[table] {
            if stats.column(name).is_some() {
                return Some((rows * stats.estimate_eq_selectivity(name)).max(1.0));
            }
        }
        // As many as there are for each row of the table that it is the key
        // of.
        let of_each = |of: f64| (rows / of.max(1.0)).clamp(1.0, rows);
        let other = equal.and_then(|equal| place_of(self.sides(equal).0));
        if let Some(place) = other {
            let other = self.table_of(place);
            if let Some((of, keys)) = self.around.as_ref().filter(|_| other == 0) {
                return keys[place].then(|| of_each(*of));
            }
            if self.is_key(other, place - self.starts[other]) {
                return Some(of_each(self.rows(other)));
            }
        }
        let mut keys = self.metas[table].shell().foreign_keys();
        let to = keys.find(|key| key.column == name)?.to;
        let of = self.catalog.tables.get(&to.table)?;
        Some(of_each(of.row_count as f64))
    }

    /// Which part of the rows of a table a condition on it alone leaves.
    fn share(&self, table: usize, condition: &Condition) -> f64 {
        let rows = self.rows(table).max(1.0);
        let column = |scalar: &Scalar| place_of(scalar).map(|place| place - self.starts[table]);
        let name = |column: usize| self.metas[table].schema[column].name.as_str();
        let equal = |column: usize| {
            let is_first = |index: &OfTable| index.columns.first().map(|one| one.0) == Some(column);
            let is_guess = self.guesses_many && !self.indexes[table].iter().any(is_first);
            match self.known_each(table, column, None) {
                None if is_guess => 0.25,
                _ => (self.each(table, column, None) / rows).min(1.0),
            }
        };
        let within = |column: usize, low, high| match self.stats[table] {
            Some(stats) => stats.estimate_range_selectivity(name(column), low, high),
            None if self.is_id(table, column) => {
                // They are most often given one after the other.
                let last = self.metas[table].next_id.saturating_sub(1).max(1) as f64;
                let at = |value: Option<&DataType>, instead: f64| match value {
                    Some(DataType::Integer(id)) => (*id as f64 / last).clamp(0.0, 1.0),
                    _ => instead,
                };
                let share = at(high, 1.0) - at(low, 0.0);
                share.max((EACH / rows).min(1.0))
            }
            None if low.is_some() && high.is_some() => 0.1,
            None => 0.33,
        };
        let value = |scalar: &Scalar| match scalar {
            Scalar::Value(value) => Some(value.clone()),
            _ => None,
        };
        match condition {
            Condition::Compare(left, comparison, right) => {
                let (column, value, is_right) = match (column(left), column(right)) {
                    (Some(column), None) => (column, value(right), false),
                    (None, Some(column)) => (column, value(left), true),
                    _ => return 0.33,
                };
                match (comparison, is_right) {
                    (Comparison::Eq, _) => equal(column),
                    (Comparison::NotEq, _) => 0.9,
                    (Comparison::Lt | Comparison::LtEq, false)
                    | (Comparison::Gt | Comparison::GtEq, true) => {
                        within(column, None, value.as_ref())
                    }
                    _ => within(column, value.as_ref(), None),
                }
            }
            Condition::Between {
                operand,
                low,
                high,
                negated: false,
            } => match column(operand) {
                Some(column) => within(column, value(low).as_ref(), value(high).as_ref()),
                None => 0.25,
            },
            Condition::In {
                operand,
                list,
                negated: false,
            } => match column(operand) {
                Some(column) => (equal(column) * list.len() as f64).min(0.9),
                None => 0.25,
            },
            Condition::IsNull { negated: false, .. } => 0.1,
            Condition::Like { negated: false, .. } | Condition::Glob { .. } => 0.25,
            Condition::Or(parts) => {
                let shares = parts.iter().map(|part| self.share(table, part));
                shares.sum::<f64>().min(0.9)
            }
            Condition::Test(_) => 0.5,
            Condition::And(parts) => parts.iter().map(|part| self.share(table, part)).product(),
            _ => 0.9,
        }
    }

    /// The parts that are of a table alone, and leave rows of it out before it
    /// is put together with the others.
    fn alone(&self, table: usize) -> impl Iterator<Item = usize> + '_ {
        let left = self.optional[table].then_some(table);
        let parts = self.parts.iter().enumerate();
        parts
            .filter(move |(_, part)| part.of == bit(table) && part.left == left)
            .map(|(at, _)| at)
    }

    /// How the rows of a table are found by what is said of it alone, with
    /// how many are read and how many are left.
    fn own(&self, table: usize) -> (Own, f64, f64) {
        let meta = self.metas[table];
        let rows = self.rows(table);
        let alone: Vec<&Condition> = (self.alone(table))
            .map(|part| &self.parts[part].condition)
            .collect();
        let shares = alone.iter().map(|part| self.share(table, part));
        let kept = rows * shares.product::<f64>();
        let start = self.starts[table];
        if alone.is_empty() {
            return (Own::default(), rows, rows);
        }
        if self.made & bit(table) != 0 {
            let all: Vec<Condition> = alone.into_iter().cloned().collect();
            let own = Own {
                tests: all.clone(),
                all,
                ..Own::default()
            };
            return (own, rows, kept);
        }
        // What may fail is asked of every row that the others leave.
        let fails = self.alone(table).any(|part| self.parts[part].fails);
        let steady = self.alone(table).filter(|&part| !self.parts[part].fails);
        let steady = steady.map(|part| moved(&self.parts[part].condition, start));
        let filter = Condition::all(steady);
        let shell: &Table = meta.shell();
        let ranges = filter.as_ref().map_or(Vec::new(), |filter| {
            planner::ranges_of(self.catalog, meta, shell, self.stats[table], filter)
        });
        let quick = filter.and_then(|filter| filter.quick());
        let quick = quick.filter(|_| !meta.has_virtual());
        let all: Vec<Condition> = alone.into_iter().cloned().collect();
        let tests = match !fails && quick.as_ref().is_some_and(|quick| quick.complete) {
            true => Vec::new(),
            false => all.clone(),
        };
        let found: f64 = ranges.iter().map(|range| range.estimated_rows).sum();
        let read = match ranges.as_slice() {
            [] => rows,
            // What is equal to a value is told better by what is left.
            [one] if one.then == Then::Nothing => PROBE + FOUND * found.min(kept.max(EACH)),
            // And what is between two by what is said of the first column of the
            // index.
            [one] => PROBE + FOUND * found.min(rows * self.share_of_first(table, one.root_page)),
            _ => ranges.len() as f64 * PROBE + FOUND * found,
        };
        let own = Own {
            ranges,
            sought: None,
            quick,
            tests,
            all,
            cover: None,
            sorted: None,
        };
        (own, read, kept)
    }

    /// Which part of the rows of a table is left by what is said of the first
    /// column of an index alone.
    fn share_of_first(&self, table: usize, root: PageId) -> f64 {
        let index = (self.indexes[table].iter()).find(|index| index.meta.root_page == root);
        let Some(&(first, _)) = index.and_then(|index| index.columns.first()) else {
            return 1.0;
        };
        let place = self.starts[table] + first;
        let parts = self.alone(table).map(|part| &self.parts[part].condition);
        let of_it = parts.filter(|part| {
            let mut is_alone = true;
            places_of(part, &mut |of| is_alone &= of == place);
            is_alone
        });
        of_it.map(|part| self.share(table, part)).product()
    }

    /// The index that finds the fewest rows of a table for each row of those
    /// in `known`, with what its columns are equal to and how many it finds.
    fn index_for(&self, table: usize, known: u64) -> Option<(&OfTable<'c>, Vec<Equal>, f64)> {
        let rows = self.rows(table).max(1.0);
        let mut best: Option<(&OfTable, Vec<Equal>, f64)> = None;
        for index in &self.indexes[table] {
            let given = index.columns.iter();
            let given = given.map_while(|&(column, _)| self.given(table, column, known));
            let given: Vec<Equal> = given.copied().collect();
            if given.is_empty() || !index.meta.has_the_rows_with(self.metas[table], given.len()) {
                continue;
            }
            let each = match index.meta.unique && given.len() == index.columns.len() {
                true => 1.0,
                false => {
                    let columns = index.columns.iter().zip(&given);
                    let shares = columns
                        .map(|(&(column, _), equal)| self.each(table, column, Some(equal)) / rows);
                    (rows * shares.product::<f64>()).max(1.0)
                }
            };
            if best.as_ref().is_none_or(|(_, _, least)| each < *least) {
                best = Some((index, given, each));
            }
        }
        best
    }

    fn plan(mut self, prepared: Prepared, sources: &Sources) -> JoinPlan {
        let count = self.count();
        let mut asked = vec![false; self.width()];
        let others = self.computed.iter().flat_map(|(_, from)| from);
        for place in prepared.columns_read().into_iter().chain(others.copied()) {
            if let Some(asked) = asked.get_mut(place) {
                *asked = true;
            }
        }
        for part in &self.parts {
            places_of(&part.condition, &mut |place| asked[place] = true);
        }
        self.asked = asked;
        let mut owns = Vec::with_capacity(count);
        let mut nodes = Vec::with_capacity(count);
        for table in 0..count {
            let (own, read, kept) = self.own(table);
            let ons = self.parts.iter().filter(|part| part.left == Some(table));
            nodes.push(Node {
                rows: self.rows(table),
                kept,
                read,
                after: ons.fold(self.after[table], |after, part| after | part.of) & !bit(table),
                optional: self.optional[table],
            });
            owns.push(own);
        }
        let links = self.links();
        // All the rows are tested if that may fail for one.
        let needed = prepared.first_needed().filter(|_| !self.may_fail);
        let mut order = self.order(&nodes, &links, needed);
        let (mut cost, mut so_far) = join_order::told(&nodes, &links, &order);
        let mut sorted = false;
        // The rank tells which rows were given.
        let may_sort = !self.may_fail && self.once.is_none();
        if let Some(by) = prepared.sorted_by().filter(|_| may_sort) {
            let first = self.sorted(by, &owns, &nodes, &links, (cost, &so_far));
            if let Some((found, index, least)) = first {
                sorted = true;
                owns[found[0]].sorted = Some(index);
                so_far = join_order::told(&nodes, &links, &found).1;
                (order, cost) = (found, least);
            }
        }

        let late = prepared.late(sources);
        let needs_order = prepared.tells_order() || !late.is_empty();
        let rank = match needs_order && !sorted {
            true => self.rank(&order),
            false if self.once.is_some() => self.rank(&order),
            false => Rank::default(),
        };
        self.stops = sorted || (needed.is_some() && rank.words == 0);
        let is_once = self.once.is_some();
        let counts = prepared.only_counts() && !is_once;
        let counts_in_groups = prepared.counts_in_groups() && !is_once;
        let mut before = Vec::new();
        for part in &mut self.parts {
            if part.of == 0 && part.left.is_none() {
                part.is_done = true;
                before.push(part.condition.clone());
            }
        }
        let mut steps = Vec::with_capacity(count);
        let (mut known, mut only_row) = (0, true);
        for (at, &table) in order.iter().enumerate() {
            let own = std::mem::take(&mut owns[table]);
            let rows = at.checked_sub(1).map_or(1.0, |before| so_far[before]);
            let tells = self.is_told_by(table, known);
            steps.push(self.step(table, own, &nodes[table], known, rows, only_row));
            // It is read for each of the rows that the first table may have.
            only_row &= tells && self.times.is_none_or(|times| at > 0 || times <= 1.0);
            known |= bit(table);
        }
        // What each step has to read is what those after it ask for.
        let mut used = vec![false; self.width()];
        let others = self.computed.iter().flat_map(|(_, from)| from);
        for place in prepared.columns_read().into_iter().chain(others.copied()) {
            if let Some(used) = used.get_mut(place) {
                *used = true;
            }
        }
        for step in steps.iter_mut().rev() {
            self.read_by(step, &mut used);
            // One table alone may be asked for the ids of its rows.
            let may_be_asked = count == 1 && self.how != How::ByEntries;
            if !may_be_asked && (!needs_order || rank.words > 0) {
                step.own.cover = self.cover_of(step);
            }
        }
        let reads_whole = steps.iter().any(|step| match &step.by {
            _ if step.own.sorted.is_some() => false,
            By::Reading(_) | By::Kept(_) => step.own.ranges.is_empty(),
            By::Index { mostly_kept, .. } => *mostly_kept,
            By::Computed(_) => false,
        });
        let reads_whole = reads_whole && !before.iter().any(planner::is_never_true);
        let tables = self.metas.iter().zip(&self.qualifiers).enumerate();
        JoinPlan {
            tables: tables
                .map(|(at, (&meta, qualifier))| Joined {
                    name: meta.name.clone(),
                    qualifier: qualifier.clone(),
                    place: match self.made & bit(at) {
                        // One that is nowhere is not run.
                        0 => {
                            let place = self.catalog.tables.place(&meta.name);
                            Place::Stored(place.unwrap_or(usize::MAX))
                        }
                        _ => Place::Made(Box::new(meta.clone())),
                    },
                })
                .collect(),
            prepared,
            steps,
            before,
            width: self.width(),
            given: 0,
            stops: self.stops,
            rank,
            once: self.once.is_some(),
            is_right: self.is_right,
            late,
            counts,
            counts_in_groups,
            counts_entries: false,
            sorted,
            tests_all: self.may_fail,
            reads_whole,
            cost: PlanCost {
                estimated_rows: so_far.last().copied().unwrap_or(1.0),
                // That of the others is told in pages.
                total_cost: cost / ROWS_OF_A_PAGE,
            },
        }
    }

    fn width(&self) -> usize {
        let last = self.starts.last().zip(self.metas.last());
        last.map_or(0, |(start, meta)| start + meta.schema.len())
    }

    /// Whether running it without the row of the first table, once, and finding
    /// what goes with each of those rows by its values then costs much less than
    /// running it for each of them. It can be where that row is only said to be
    /// equal to something.
    fn is_better_once(&self) -> bool {
        let is_equal = |at: usize, part: &Part| {
            part.of & bit(0) == 0
                || (part.of != bit(0) && self.equals[0].iter().any(|equal| equal.part == at))
        };
        if !(self.parts.iter().enumerate()).all(|(at, part)| is_equal(at, part)) {
            return false;
        }
        let mut nodes = self.nodes();
        let mut links = self.links();
        let cost = |nodes: &[Node], links: &[Link]| {
            let order = join_order::order(nodes, links);
            let (cost, rows) = join_order::told(nodes, links, &order);
            cost + rows.last().copied().unwrap_or(0.0)
        };
        let times = nodes[0].rows;
        let each = cost(&nodes, &links);
        links.retain(|link| link.ends.iter().all(|end| end.table != 0));
        (nodes[0].rows, nodes[0].kept, nodes[0].read) = (1.0, 1.0, 1.0);
        (cost(&nodes, &links) + times) * ONCE < each
    }

    fn nodes(&self) -> Vec<Node> {
        let node = |table| {
            let (_, read, kept) = self.own(table);
            Node {
                rows: self.rows(table),
                kept,
                read,
                after: self.after[table],
                optional: self.optional[table],
            }
        };
        (0..self.count()).map(node).collect()
    }

    /// About what it costs to put all the tables together, and to make a list
    /// of what those after the first `tables` give and look for the rows of
    /// these in it.
    fn costs(&self, tables: usize) -> (f64, f64) {
        let (mut nodes, links) = (self.nodes(), self.links());
        let is_first = |end: &End| end.table < tables;
        let moved = |link: &Link| {
            let mut ends = link.ends.clone();
            for end in &mut ends {
                end.table -= tables;
            }
            Link { ends }
        };
        let of = |link: &&Link, first| link.ends.iter().all(|end| is_first(end) == first);
        let cost = |nodes: &[Node], links: &[Link]| {
            let (cost, rows) = join_order::told(nodes, links, &join_order::order(nodes, links));
            (cost, rows.last().copied().unwrap_or(0.0))
        };
        let as_join = cost(&nodes, &links).0;
        let mut others = nodes.split_off(tables);
        for node in &mut others {
            node.after >>= tables;
        }
        let inner: Vec<Link> = links
            .iter()
            .filter(|link| of(link, false))
            .map(moved)
            .collect();
        let (made, listed) = cost(&others, &inner);
        for link in &links {
            let [one, other] = &link.ends;
            let end = match (is_first(one), is_first(other)) {
                (true, false) => one,
                (false, true) => other,
                _ => continue,
            };
            let node = &mut nodes[end.table];
            let all = node.rows.max(1.0);
            let values = listed.min(all / end.each.max(1.0));
            node.kept *= (values * end.each / all).min(1.0);
            if end.indexed {
                node.read = node.read.min(values * (PROBE + FOUND * end.each));
            }
        }
        let own: Vec<Link> = links
            .iter()
            .filter(|link| of(link, true))
            .cloned()
            .collect();
        (as_join, made + listed * KEPT + cost(&nodes, &own).0)
    }

    /// What says that something of one table is equal to something of another.
    fn links(&self) -> Vec<Link> {
        let mut links = Vec::new();
        for (table, equals) in self.equals.iter().enumerate() {
            for equal in equals {
                let other = equal.of.trailing_zeros() as usize;
                if equal.of.count_ones() != 1 {
                    continue;
                }
                let back = self.equals[other].iter().find(|one| one.part == equal.part);
                // It is found from both.
                if back.is_some() && other < table {
                    continue;
                }
                let end = |table: usize, equal: Option<&Equal>| End {
                    table,
                    each: match equal {
                        Some(equal) => match equal.column {
                            Some(column) => self.each(table, column, Some(equal)),
                            None => EACH.min(self.rows(table)),
                        },
                        // One that a LEFT JOIN does not look up by this.
                        None => EACH.min(self.rows(table)),
                    },
                    indexed: equal.is_some_and(|equal| self.is_indexed(table, equal)),
                };
                links.push(Link {
                    ends: [end(table, Some(equal)), end(other, back)],
                });
            }
        }
        links
    }

    /// Whether an index finds the rows of a table by a column, once what is
    /// said of it alone gives the columns before it.
    fn is_indexed(&self, table: usize, equal: &Equal) -> bool {
        let Some(column) = equal.column else {
            return false;
        };
        self.indexes[table].iter().any(|index| {
            let at = index.columns.iter().position(|(one, _)| *one == column);
            at.is_some_and(|at| {
                let mut before = index.columns[..at].iter();
                before.all(|(column, _)| self.given(table, *column, 0).is_some())
                    && index.meta.has_the_rows_with(self.metas[table], at + 1)
            })
        })
    }

    /// The order to put them together in. When only the first rows of the
    /// result are `needed`, that is the one of the `FROM` if they are there
    /// before all of them would be in the other.
    fn order(&self, nodes: &[Node], links: &[Link], needed: Option<usize>) -> Vec<usize> {
        let order = join_order::order(nodes, links);
        let written: Vec<usize> = (0..self.count()).collect();
        let Some(needed) = needed.filter(|_| order != written) else {
            return order;
        };
        let least = join_order::told(nodes, links, &order).0;
        let (cost, rows) = join_order::told(nodes, links, &written);
        let share = (needed as f64 / rows.last().copied().unwrap_or(0.0).max(1.0)).min(1.0);
        match cost * share < least {
            true => written,
            false => order,
        }
    }

    /// The order to put the tables together in so that the rows come sorted by
    /// a column, with the index of it, where the first ones that are needed are
    /// there before all of them would be in an order that costs `least`, which
    /// gives these rows.
    fn sorted(
        &self,
        (place, ascending, needed): (usize, bool, usize),
        owns: &[Own],
        nodes: &[Node],
        links: &[Link],
        (least, rows): (f64, &[f64]),
    ) -> Option<(Vec<usize>, Sorted, f64)> {
        let first = self.table_of(place);
        let column = place - self.starts[first];
        let (node, own) = (&nodes[first], &owns[first]);
        if node.optional || node.after != 0 || self.index_for(first, 0).is_some() {
            return None;
        }
        let index = self.indexes[first].iter().find(|index| {
            matches!(index.columns.as_slice(), [(of, false)] if *of == column)
                && self.has_every_row(first, index)
        })?;
        let (low, high) = match own.ranges.as_slice() {
            [] => (None, None),
            [one] if one.root_page == index.meta.root_page => (one.low.clone(), one.high.clone()),
            _ => return None,
        };
        let order = join_order::starting_with(nodes, links, first)?;
        // Those with the same value have to come in the order of the `FROM`.
        let is_one_each = index.meta.unique && self.telling(&order).len() < 2;
        if !is_one_each && self.rank(&order).words > 0 {
            return None;
        }
        let share = (needed as f64 / rows.last().copied().unwrap_or(0.0).max(1.0)).min(1.0);
        let (cost, _) = join_order::told(nodes, links, &order);
        // Each row is looked up by its id.
        let cost = PROBE + share * (cost + FOUND * node.read);
        let sorted = Sorted {
            root: index.meta.root_page,
            low,
            high,
            backwards: !ascending,
        };
        (cost < least).then_some((order, sorted, cost))
    }

    /// How the rows that come in `order` are put in that of the `FROM`.
    fn rank(&self, order: &[usize]) -> Rank {
        let written: Vec<usize> = (0..self.count()).collect();
        let mut tells = self.telling(&written);
        let comes = self.telling(order);
        if self.is_right {
            // The rows that have none of the first table come after the others.
            tells = written;
        } else if let Some(tables) = self.once {
            tells.retain(|table| *table < tables);
        } else if (tells == comes && self.how != How::ByEntries)
            || tells.is_empty()
            || comes.is_empty()
        {
            // They come in order, or there is only one.
            return Rank::default();
        }
        let mut parts = Vec::with_capacity(tells.len());
        let (mut word, mut left) = (0, 64);
        for table in tells {
            let most = self.metas[table].next_id.max(1) as u64;
            let bits = 64 - most.leading_zeros();
            if bits > left {
                word += 1;
                left = 64;
            }
            left -= bits;
            parts.push((table, word, left, bits));
        }
        Rank {
            words: word + 1,
            parts,
        }
    }

    /// The parts of a table that are not done and can be tested once it is
    /// there, which they then are.
    fn take(&mut self, known: u64, left: Option<usize>) -> Vec<usize> {
        let mut taken = Vec::new();
        for (at, part) in self.parts.iter_mut().enumerate() {
            if !part.is_done && part.of & !known == 0 && part.left == left {
                part.is_done = true;
                taken.push(at);
            }
        }
        taken
    }

    /// How a table is put together with those in `known`, of which there are
    /// about `so_far` rows, and no more than one if it is the `only_row`.
    fn step(
        &mut self,
        table: usize,
        own: Own,
        node: &Node,
        known: u64,
        so_far: f64,
        only_row: bool,
    ) -> Step {
        let optional = self.optional[table];
        let alone: Vec<usize> = self.alone(table).collect();
        for &part in &alone {
            self.parts[part].is_done = true;
        }
        let gate = match optional {
            true => self.take(known, Some(table)),
            false => Vec::new(),
        };
        let here = known | bit(table);
        let tests = match optional {
            true => self.take(here, Some(table)),
            false => self.take(here, None),
        };
        let then = match optional {
            true => self.take(here, None),
            false => Vec::new(),
        };
        let conditions = |parts: &[usize]| -> Vec<Condition> {
            let conditions = parts.iter().map(|&part| self.parts[part].condition.clone());
            conditions.collect()
        };
        let rest = |done: &[usize]| -> Vec<Condition> {
            let left = tests.iter().filter(|part| !done.contains(part));
            conditions(&left.copied().collect::<Vec<_>>())
        };

        // In a table of its rows by their values.
        let linked = (self.equals[table].iter())
            .filter(|equal| equal.of != 0 && equal.of & !known == 0)
            .copied();
        let linked: Vec<Equal> = linked.collect();
        let done: Vec<usize> = linked.iter().map(|equal| equal.part).collect();
        let kept = Kept {
            keys: (linked.iter())
                .map(|equal| {
                    let (from, own) = self.sides(equal);
                    (self.key(equal, from, false), own.clone())
                })
                .collect(),
            names: linked
                .iter()
                .map(|equal| self.name_of(table, equal))
                .collect(),
            read: Vec::new(),
            kept: Vec::new(),
            at: Vec::new(),
            swift: Vec::new(),
            tests: rest(&done),
        };
        let worth = node.read + node.kept * KEPT + MAKING;
        let is_stored = self.made & bit(table) == 0;

        // A range of an index can say more than what its columns are equal to.
        let is_found_by_range = |index: &OfTable, least: f64| match own.ranges.as_slice() {
            [] => false,
            [one] if one.root_page == index.meta.root_page => one.then != Then::Nothing,
            _ => node.read < least,
        };

        let by = match self.index_for(table, known) {
            _ if self.computed.iter().any(|(computed, _)| *computed == table) => {
                By::Computed(Rows {
                    read: Vec::new(),
                    tests: conditions(&tests),
                })
            }
            // The first one is found by what it is equal to as well, unless
            // what is said of it alone finds fewer.
            Some((index, given, each))
                if known == 0
                    && is_found_by_range(index, self.probe(table, index, &given, each)) =>
            {
                By::Reading(Rows {
                    read: Vec::new(),
                    tests: conditions(&tests),
                })
            }
            Some((index, given, each))
                if so_far * self.probe(table, index, &given, each) <= worth
                    || (known != 0 && !linked.is_empty() && !self.is_large(table, node)) =>
            {
                let done: Vec<usize> = given.iter().map(|equal| equal.part).collect();
                let columns = index.columns.iter().zip(&given);
                let lookup = Lookup {
                    root: index.meta.root_page,
                    keys: columns
                        .map(|(&(_, descending), equal)| {
                            self.key(equal, self.sides(equal).0, descending)
                        })
                        .collect(),
                    whole: given.len() == index.columns.len(),
                    one: index.meta.unique && given.len() == index.columns.len(),
                    is_id: self.id_of(table, index, &given),
                    covers: None,
                    alone: alone.iter().any(|part| !done.contains(part)),
                    rows: Rows {
                        read: Vec::new(),
                        tests: rest(&done),
                    },
                };
                let mostly_kept = so_far * self.probe(table, index, &given, each) > worth;
                // What is known may be wrong: it is not waited for to be as
                // expensive as the other way when that is the expected one.
                let after = match mostly_kept {
                    true => worth * 0.1,
                    false => worth,
                };
                let can_be_kept = !linked.is_empty() && !self.is_large(table, node);
                By::Index {
                    lookup,
                    instead: can_be_kept.then_some((after, kept)),
                    mostly_kept: mostly_kept && can_be_kept && !self.stops,
                }
            }
            // It is not read for each of the times that the plan is run.
            _ if only_row
                && !(self.how == How::Again && is_stored && !self.is_large(table, node)) =>
            {
                By::Reading(Rows {
                    read: Vec::new(),
                    tests: conditions(&tests),
                })
            }
            _ => By::Kept(kept),
        };
        Step {
            table,
            optional,
            gate: conditions(&gate),
            own,
            by,
            then: conditions(&then),
            used: Vec::new(),
        }
    }

    /// The place of the column that is the key of an index, if a row is looked
    /// up by it alone and it is most likely its id.
    fn id_of(&self, table: usize, index: &OfTable, given: &[Equal]) -> Option<usize> {
        match (given, index.columns.as_slice()) {
            ([one], [(column, _)]) if index.meta.is_internal_key && one.kind == "INTEGER" => {
                Some(self.starts[table] + column)
            }
            _ => None,
        }
    }

    /// What finding the rows of a table for one of those before it costs, of
    /// which there are `each`.
    fn probe(&self, table: usize, index: &OfTable, given: &[Equal], each: f64) -> f64 {
        match self.id_of(table, index, given) {
            // The row itself is found.
            Some(_) => PROBE,
            None if self.has_what_is_asked(table, &index.columns[..given.len()]) => {
                PROBE + ENTRY * each
            }
            None => PROBE + FOUND * each,
        }
    }

    /// Whether nothing else is asked of a table than what it is looked up by.
    fn has_what_is_asked(&self, table: usize, columns: &[(usize, bool)]) -> bool {
        let start = self.starts[table];
        let asked = self
            .asked
            .get(start..start + self.metas[table].schema.len());
        let mut asked = asked.into_iter().flatten().zip(0..);
        !self.asked.is_empty()
            && asked.all(|(asked, at)| !asked || columns.iter().any(|(column, _)| *column == at))
    }

    /// Whether the rows of a table are too many to be kept in memory when
    /// there is another way.
    fn is_large(&self, table: usize, node: &Node) -> bool {
        node.kept * (self.metas[table].schema.len() as f64) > MOST_KEPT
    }

    fn is_whole(&self, place: usize) -> bool {
        let table = self.table_of(place);
        let column = &self.metas[table].schema[place - self.starts[table]];
        canonical_type(&column.data_type) == Some("INTEGER")
    }

    fn key(&self, equal: &Equal, from: &Scalar, descending: bool) -> Key {
        Key {
            from: from.clone(),
            place: place_of(from).filter(|&place| equal.kind == "INTEGER" && self.is_whole(place)),
            kind: equal.kind,
            descending,
        }
    }

    /// What a table is looked up by, as it is told.
    fn name_of(&self, table: usize, equal: &Equal) -> String {
        match equal.column {
            Some(column) => self.metas[table].schema[column].name.clone(),
            None => self.sides(equal).1.brief(),
        }
    }

    /// Says what a step reads of its table: what it asks for itself and what
    /// those after it do, which `used` has. Adds to that what it asks of the
    /// tables before it.
    fn read_by(&self, step: &mut Step, used: &mut [bool]) {
        let start = self.starts[step.table];
        let places = start..start + self.metas[step.table].schema.len();
        for condition in &step.then {
            places_of(condition, &mut |place| used[place] = true);
        }
        step.used = places.clone().filter(|&place| used[place]).collect();
        let is_own = |place: usize| places.contains(&place);

        // The places of `used` with those that some conditions name.
        let with = |more: &[&[Condition]], others: &[usize]| {
            let mut all: HashSet<usize> = step.used.iter().copied().collect();
            all.extend(others);
            for condition in more.iter().copied().flatten() {
                places_of(condition, &mut |place| {
                    if is_own(place) {
                        all.insert(place);
                    }
                });
            }
            let mut all: Vec<usize> = all.into_iter().collect();
            all.sort_unstable();
            all
        };
        let columns = |places: &[usize]| -> Vec<(usize, usize)> {
            places.iter().map(|&place| (place - start, place)).collect()
        };
        let fill_kept = |kept: &mut Kept| {
            let mut keys = Vec::new();
            for (_, own) in &kept.keys {
                places_in(own, &mut |place| keys.push(place));
            }
            // A whole number is looked up by itself, and is not kept for that.
            let compared: &[usize] = if kept.is_number() { &[] } else { &keys };
            kept.kept = with(&[&kept.tests], compared);
            let at = kept.keys.iter().map(|(_, own)| {
                let place = place_of(own)?;
                kept.kept.binary_search(&place).ok()
            });
            kept.at = at.collect();
            kept.read = columns(&with(&[&kept.tests, &step.own.tests], &keys));
            let swift = |test: &Condition| {
                let Condition::Compare(left, comparison, right) = test else {
                    return None;
                };
                let (left, right) = (place_of(left)?, place_of(right)?);
                if !self.is_whole(left) || !self.is_whole(right) {
                    return None;
                }
                let (own, comparison, place) = match (is_own(left), is_own(right)) {
                    (true, false) => (left, *comparison, right),
                    (false, true) => (right, comparison.turned(), left),
                    _ => return None,
                };
                Some(Swift {
                    kept: kept.kept.binary_search(&own).ok()?,
                    comparison,
                    place,
                })
            };
            let tests = std::mem::take(&mut kept.tests);
            let (mut swifts, mut rest) = (Vec::new(), Vec::new());
            // They are tested before the rest, which is not for one that comes
            // after something that may fail.
            let mut may_fail = false;
            for test in tests {
                may_fail |= !test.never_fails();
                match swift(&test).filter(|_| !may_fail) {
                    Some(one) => swifts.push(one),
                    None => rest.push(test),
                }
            }
            (kept.swift, kept.tests) = (swifts, rest);
        };
        match &mut step.by {
            By::Reading(rows) | By::Computed(rows) => {
                rows.read = columns(&with(&[&rows.tests, &step.own.tests], &[]));
            }
            By::Kept(kept) => fill_kept(kept),
            By::Index {
                lookup, instead, ..
            } => {
                // The row of an id is read before it is known to be the one
                // that is looked for, and then tested.
                let alone: &[Condition] = match (lookup.alone, lookup.is_id) {
                    (false, _) => &[],
                    (true, None) => &step.own.tests,
                    (true, Some(_)) => &step.own.all,
                };
                let tests = [lookup.rows.tests.as_slice(), alone];
                let asked = with(&tests, &[]);
                let columns_of = self.columns_of(step.table, lookup);
                let covers = asked.iter().map(|&place| {
                    let at = columns_of.iter().position(|column| start + column == place);
                    at.map(|at| (at, place))
                });
                lookup.covers = covers.collect::<Option<Vec<_>>>().filter(|_| !lookup.alone);
                let id: Vec<usize> = lookup.is_id.into_iter().collect();
                lookup.rows.read = columns(&with(&tests, &id));
                if let Some((_, kept)) = instead {
                    fill_kept(kept);
                }
            }
        }

        let mut ask = |condition: &Condition| {
            places_of(condition, &mut |place| used[place] = true);
        };
        step.gate.iter().for_each(&mut ask);
        let mut keys: Vec<&Key> = Vec::new();
        let mut swift: Vec<usize> = Vec::new();
        match &step.by {
            By::Reading(rows) | By::Computed(rows) => rows.tests.iter().for_each(&mut ask),
            By::Kept(kept) => {
                kept.tests.iter().for_each(&mut ask);
                swift.extend(kept.swift.iter().map(|one| one.place));
                keys.extend(kept.keys.iter().map(|(key, _)| key));
            }
            By::Index {
                lookup, instead, ..
            } => {
                lookup.rows.tests.iter().for_each(&mut ask);
                keys.extend(&lookup.keys);
                if let Some((_, kept)) = instead {
                    kept.tests.iter().for_each(&mut ask);
                    swift.extend(kept.swift.iter().map(|one| one.place));
                    keys.extend(kept.keys.iter().map(|(key, _)| key));
                }
            }
        }
        for place in swift {
            used[place] = true;
        }
        for key in keys {
            places_in(&key.from, &mut |place| used[place] = true);
        }
    }

    /// Whether an index has an entry for every row of its table. One of a
    /// single column has none for those with a NULL there, and one made for a
    /// key for those with a NULL in any of its columns.
    fn has_every_row(&self, table: usize, index: &OfTable) -> bool {
        let meta = self.metas[table];
        let is_enough = match index.columns.as_slice() {
            [(column, _)] => {
                meta.is_never_null(*column) || index.meta.entry_count == meta.row_count
            }
            _ => true,
        };
        is_enough && index.meta.has_the_rows_with(meta, 0)
    }

    /// The index to read for all the rows of a step, if one has what is asked
    /// of them.
    fn cover_of(&self, step: &Step) -> Option<Cover> {
        let (read, keys) = match &step.by {
            By::Reading(rows) | By::Computed(rows) => (&rows.read, &[][..]),
            By::Kept(kept) => (&kept.read, kept.keys.as_slice()),
            By::Index { .. } => return None,
        };
        let meta = self.metas[step.table];
        if !step.own.ranges.is_empty() || meta.has_virtual() {
            return None;
        }
        let start = self.starts[step.table];
        let mut asked: HashSet<usize> = read.iter().map(|(column, _)| *column).collect();
        for condition in &step.own.all {
            places_of(condition, &mut |place| {
                asked.insert(place - start);
            });
        }
        let covers = |index: &OfTable| {
            let at = |column: &usize| index.columns.iter().position(|(one, _)| one == column);
            let asked = asked.iter().map(at).collect::<Option<Vec<usize>>>()?;
            // Those after the last one that is asked for are not read.
            let last = asked.into_iter().max().unwrap_or(0);
            let parts = index.columns.get(..=last)?.iter();
            let parts: Vec<(usize, bool)> = parts.map(|&(at, down)| (start + at, down)).collect();
            // A row with a NULL in what it is looked up by is never found.
            let is_key = |column| {
                let mut keys = keys.iter().map(|(_, own)| place_of(own));
                keys.any(|place| place == Some(start + column))
            };
            let has_all = self.has_every_row(step.table, index)
                || matches!(index.columns.as_slice(), [(column, _)] if is_key(*column));
            (has_all && parts.iter().all(|(place, _)| self.is_whole(*place))).then_some(Cover {
                root: index.meta.root_page,
                parts,
            })
        };
        let found = self.indexes[step.table].iter().filter_map(covers);
        found.min_by_key(|cover| cover.parts.len())
    }

    /// The columns that an index is asked for.
    fn columns_of(&self, table: usize, lookup: &Lookup) -> Vec<usize> {
        let mut indexes = self.indexes[table].iter();
        let index = indexes.find(|index| index.meta.root_page == lookup.root);
        let columns = index.map_or(&[][..], |index| &index.columns);
        let columns = columns.iter().take(lookup.keys.len());
        columns.map(|(column, _)| *column).collect()
    }
}

/// The type of what an expression gives.
fn kind_of(scalar: &Scalar, sources: &Sources) -> Kind {
    match scalar {
        Scalar::Column(column) => sources.kind(column.slot?),
        scalar => scalar.clone().bind(sources as &dyn Columns).ok()?,
    }
}

/// A condition of a table alone, whose columns start at `start` among those of
/// all the tables, as one of the columns of the table.
fn moved(condition: &Condition, start: usize) -> Condition {
    let mut condition = condition.clone();
    let moved = condition.change(&mut |scalar| {
        if let Scalar::Column(column) = scalar {
            if let Some(Slot::Column(at)) = &mut column.slot {
                *at -= start;
            }
        }
        Ok(false)
    });
    debug_assert!(moved.is_ok());
    condition
}
