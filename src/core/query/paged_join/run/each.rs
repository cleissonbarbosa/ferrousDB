//! A `SELECT` with subqueries that read its row.
//!
//! It is run as it is written: for each row of its table that what it says of
//! that alone is true of, each subquery is run, and what they give is one more
//! table for it, which always has one row. A subquery is a join too, of the row
//! around it with its own tables. That row comes first, so that they are looked
//! up by what it has, and the plan, which is made once, is run for each row.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
};

use super::{
    super::{bit, not_stored, places_of, About, Read},
    run_on, AtHand, By, FerrousDBError, JoinPlan, Out, PageReader, Pages, PagesAtHand, ResultSet,
    Row, Running, State, Step, TableMeta,
};
use crate::core::{
    paged::CatalogState,
    query::Select,
    row::{keep, DataType},
    table::{canonical_type, ColumnSchema, Constraint},
};

/// What is asked of a subquery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asks {
    /// Whether it has a row, or that it has none.
    Exists { negated: bool },
    /// The value that it has, of the only row that it may have.
    Value,
    /// The same, where that is how many rows there are.
    Count,
}

/// A subquery that reads the row of the `SELECT` around it.
pub(crate) struct Around {
    /// The first of its tables, called [`Around::TABLE`], has one row: what
    /// `columns` of the table around it have.
    pub(crate) select: Select,
    pub(crate) columns: Vec<usize>,
    pub(crate) asks: Asks,
}

impl Around {
    /// The row of `table` that it reads, as a table that has it.
    fn row_of(&self, table: &TableMeta) -> Option<TableMeta> {
        let columns = self.columns.iter().enumerate();
        let columns = columns.map(|(place, &at)| {
            let kind = table.schema.get(at)?.data_type.clone();
            let mut alone = ColumnSchema::new(Around::column(place), kind);
            if table.is_never_null(at) {
                alone.constraints.push(Constraint::NotNull);
            }
            Some(alone)
        });
        Some(meta_of(Around::TABLE, columns.collect::<Option<_>>()?))
    }

    fn read<'c>(&self, catalog: &'c CatalogState, row: &'c TableMeta) -> Option<Read<'c>> {
        let own = self.select.relations().skip(1);
        let own = own.map(|relation| catalog.tables.get(&relation.table));
        let metas = std::iter::once(Some(row))
            .chain(own)
            .collect::<Option<_>>()?;
        let mut read = Read::of(catalog, metas, &self.select, &of_rows(0))?;
        read.planning.find_equals(&read.sources);
        Some(read)
    }

    pub(crate) const TABLE: &'static str = "__ferrous_around";

    /// How a column of it is called, which no column of another table is.
    pub(crate) fn column(at: usize) -> String {
        format!("__ferrous_a{at}")
    }
}

/// A `SELECT` with subqueries that read its row.
pub(crate) struct WithSubqueries {
    /// It reads its table and, after it, those called [`WithSubqueries::TABLES`]
    /// that there are subqueries for.
    pub(crate) select: Select,
    /// The subqueries in its `WHERE`, and those in what it gives: each is a
    /// column of its table.
    pub(crate) subqueries: [Vec<Around>; 2],
    /// How its columns are called.
    pub(crate) names: Vec<String>,
    /// Whether what other subqueries gave is in it.
    pub(crate) has_given: bool,
    /// Whether an `EXISTS` of it may be a list of values instead.
    pub(crate) has_list: bool,
    /// Where it has no subquery: how many of its tables, the first ones, each
    /// row of the result is a row of. It gives each once, however many rows
    /// that go with it the others have.
    pub(crate) once: Option<usize>,
}

impl WithSubqueries {
    pub(crate) const TABLES: [&'static str; 2] = ["__ferrous_asked", "__ferrous_given"];

    /// How the column of a subquery is called.
    pub(crate) fn column(at: usize) -> String {
        format!("__ferrous_s{at}")
    }
}

/// How an [`WithSubqueries`] is run on a catalog.
pub(crate) struct ForEach {
    plan: JoinPlan,
    /// The tables that have what the subqueries give.
    computed: Vec<TableMeta>,
    each: Vec<Each>,
    names: Vec<String>,
}

/// What is found out of a query while it is run, for the next time that it is.
pub(crate) struct Keeping {
    /// Whether nothing of it is run so, as is known from another time.
    is_not: bool,
    asked: AtomicBool,
    gave: AtomicBool,
    plan: OnceLock<ForEach>,
}

impl Keeping {
    pub(crate) fn new(is_not: bool) -> Self {
        Keeping {
            is_not,
            asked: AtomicBool::new(false),
            gave: AtomicBool::new(false),
            plan: OnceLock::new(),
        }
    }

    /// Whether to look if a part of the statement is run so.
    pub(crate) fn may_ask(&self) -> bool {
        self.asked.store(true, Ordering::Relaxed);
        !self.is_not
    }

    /// A part of it was, which may be all of it.
    pub(crate) fn gave(&self, plan: ForEach, is_all: bool) {
        self.gave.store(true, Ordering::Relaxed);
        if is_all {
            let _ = self.plan.set(plan);
        }
    }

    /// What is known of the statement then, if anything new is.
    pub(crate) fn told(self) -> Option<Option<ForEach>> {
        match self.plan.into_inner() {
            Some(plan) => Some(Some(plan)),
            None => {
                let is_not = self.asked.into_inner() && !self.gave.into_inner();
                (is_not && !self.is_not).then_some(None)
            }
        }
    }
}

/// How a subquery is run for a row.
struct Each {
    /// Which table what it gives is of, and its place in a row of them all.
    table: usize,
    place: usize,
    plan: JoinPlan,
    around: TableMeta,
    /// The places of what it reads of the row around it, there and in its own.
    from: Vec<(usize, usize)>,
    asks: Asks,
    /// The type of the value.
    kind: &'static str,
    /// Whether what it reads of a row may be the same in others.
    may_repeat: bool,
}

/// What is known of a `SELECT` of a row with these tables, a bit for each, whose
/// values may fail to be.
fn of_rows(tables: u64) -> About<'static> {
    About {
        of_rows: Some(tables),
        ..About::default()
    }
}

/// A table that is not in the database, of which there is only one row.
fn meta_of(name: &str, schema: Vec<ColumnSchema>) -> TableMeta {
    not_stored(name, schema, 2, 1)
}

impl ForEach {
    /// How it is run, if what it reads are tables and that gives what running
    /// the subqueries for every row of its own does.
    pub(crate) fn new(catalog: &CatalogState, asked: WithSubqueries) -> Option<ForEach> {
        let WithSubqueries {
            select,
            subqueries,
            names,
            has_given: _,
            has_list,
            once,
        } = asked;
        if let Some(tables) = once {
            return Some(ForEach {
                plan: JoinPlan::once_each(catalog, &select, tables)?,
                computed: Vec::new(),
                each: Vec::new(),
                names,
            });
        }
        let table = catalog.tables.get(&select.from.as_ref()?.table)?;
        let lists = subqueries.iter().zip(WithSubqueries::TABLES);
        let lists: Vec<(&Vec<Around>, &str)> = lists.filter(|(list, _)| !list.is_empty()).collect();
        let arounds: Vec<(usize, &Around)> = (lists.iter().zip(1..))
            .flat_map(|((list, _), table)| list.iter().map(move |one| (table, one)))
            .collect();
        let rows = arounds.iter().map(|(_, one)| one.row_of(table));
        let rows: Vec<TableMeta> = rows.collect::<Option<_>>()?;
        let mut reads = Vec::with_capacity(arounds.len());
        let (mut schemas, mut may_fail) = (vec![Vec::new(); lists.len()], 0);
        for (&(at, one), row) in arounds.iter().zip(&rows) {
            let read = one.read(catalog, row)?;
            let kind = match one.asks {
                Asks::Exists { .. } => "BOOLEAN",
                Asks::Count => "INTEGER",
                Asks::Value => {
                    let mut columns = read.prepared.columns(&read.sources);
                    let (only, None) = (columns.next()?, columns.next()) else {
                        return None;
                    };
                    canonical_type(only.1?)?
                }
            };
            if read.may_fail(one.asks) {
                may_fail |= bit(at);
            }
            let schema: &mut Vec<ColumnSchema> = &mut schemas[at - 1];
            let name = WithSubqueries::column(schema.len());
            let mut column = ColumnSchema::new(name, kind.to_string());
            if one.asks != Asks::Value {
                column.constraints.push(Constraint::NotNull);
            }
            reads.push((read, kind, schema.len()));
            schema.push(column);
        }

        let computed = lists.iter().zip(schemas);
        let computed = computed.map(|((_, name), schema)| meta_of(name, schema));
        let computed: Vec<TableMeta> = computed.collect();
        let metas = std::iter::once(table).chain(&computed).collect();
        let mut read = Read::of(catalog, metas, &select, &of_rows(may_fail))?;
        if may_fail != 0 {
            // One fails for every row that there is, and not only for those
            // that are then needed.
            read.planning.may_fail = true;
            if read.prepared.needs_none() {
                return None;
            }
        }
        let is_kept = |step: &Step| matches!(step.by, By::Kept(_));
        let (_, _, times) = read.planning.own(0);
        let keys = (0..table.schema.len()).map(|column| read.planning.is_key(0, column));
        let keys: Vec<bool> = keys.collect();

        let mut each = Vec::with_capacity(reads.len());
        let mut from = vec![Vec::new(); computed.len()];
        for (((mut read, kind, column), (at, one)), row) in
            reads.into_iter().zip(arounds).zip(&rows)
        {
            read.planning.times = Some(times.max(1.0));
            read.planning.around = Some((table.row_count as f64, keys.clone()));
            for after in read.planning.after.iter_mut().skip(1) {
                *after |= bit(0);
            }
            if read.gives_one_for_many(one.asks) && read.planning.is_better_once() {
                return None;
            }
            let plan = read.planning.plan(read.prepared, &read.sources);
            // Each value is looked for among rows that are all read: those that
            // are there are fewer to look up than all the rows around.
            if has_list && rows.len() == 1 && plan.steps.iter().any(is_kept) {
                return None;
            }
            let first = plan.steps.first().filter(|first| first.table == 0)?;
            let By::Reading(rows) = &first.by else {
                return None;
            };
            let mut places: Vec<usize> = rows.read.iter().map(|&(_, place)| place).collect();
            for condition in &first.own.all {
                places_of(condition, &mut |place| places.push(place));
            }
            places.sort_unstable();
            places.dedup();
            let places = places.into_iter().map(|place| (one.columns[place], place));
            let places: Vec<(usize, usize)> = places.collect();
            from[at - 1].extend(places.iter().map(|(from, _)| *from));
            let is_told = places.iter().any(|(from, _)| keys[*from]);
            let before = computed[..at - 1].iter().map(|meta| meta.schema.len());
            each.push(Each {
                table: at,
                place: table.schema.len() + before.sum::<usize>() + column,
                plan,
                around: row.clone(),
                from: places,
                asks: one.asks,
                kind,
                may_repeat: !is_told,
            });
        }
        for (at, from) in (1..).zip(from) {
            read.planning.after[at] |= bit(at) - 1;
            read.planning.computed.push((at, from));
        }
        read.planning.find_equals(&read.sources);
        Some(ForEach {
            plan: read.planning.plan(read.prepared, &read.sources),
            computed,
            each,
            names,
        })
    }

    /// Runs it. `None` is of one that has to be run as it is written, which
    /// tells what fails.
    pub(crate) fn run<R: PageReader>(
        &self,
        reader: &R,
        catalog: &CatalogState,
    ) -> Result<Option<ResultSet>, FerrousDBError> {
        let called = |mut found: ResultSet| {
            found.columns.clone_from(&self.names);
            found
        };
        if self.each.is_empty() {
            return Ok(super::run(reader, catalog, &self.plan)?.map(called));
        }
        let Some(table) = catalog.tables.get(&self.plan.tables[0].name) else {
            return Ok(None);
        };
        let mut pages = PagesAtHand::default();
        let pages = Pages::new(reader, &mut pages);
        let mut runs = Vec::with_capacity(self.each.len());
        for each in &self.each {
            let own = each.plan.tables.iter().skip(1);
            let own = own.map(|one| one.place.of(catalog));
            let metas = std::iter::once(Some(&each.around)).chain(own).collect();
            let Some(metas) = metas else {
                return Ok(None);
            };
            runs.push(Run {
                each,
                pages: &pages,
                metas,
                left: AtHand::default(),
                given: each.may_repeat.then(Given::default),
            });
        }
        let runs = RefCell::new(runs);
        let computing = |table: usize, row: &mut Row| {
            let mut runs = runs.borrow_mut();
            for run in runs.iter_mut().filter(|run| run.each.table == table) {
                let Some(value) = run.give(row)? else {
                    return Ok(false);
                };
                row.values[run.each.place] = value;
            }
            Ok(true)
        };
        let metas: Vec<&TableMeta> = std::iter::once(table).chain(&self.computed).collect();
        let mut at_hand = AtHand::default();
        let computing = Some(&computing as _);
        let found = run_on(
            &pages,
            &metas,
            &self.plan,
            &[],
            &mut [],
            &mut at_hand,
            computing,
        )?;
        Ok(found.map(called))
    }
}

impl Read<'_> {
    /// Whether what a subquery gives for a row is known of what it gives for
    /// all of them at once.
    fn gives_one_for_many(&self, asks: Asks) -> bool {
        match asks {
            Asks::Exists { .. } => self.prepared.has_what_it_reads(),
            Asks::Count => true,
            Asks::Value => self.prepared.gives_one_group(),
        }
    }

    /// Whether a subquery that is asked this may fail for a row around it. One
    /// that is asked for a value does where it has more rows than one.
    fn may_fail(&self, asks: Asks) -> bool {
        let written: Vec<usize> = (0..self.planning.count()).collect();
        let has_one = || {
            let telling = self.planning.telling(&written);
            telling.iter().all(|table| *table == 0) || self.prepared.gives_one_row()
        };
        self.planning.may_fail
            || !self.prepared.computes_without_failing(&self.sources)
            || (asks == Asks::Value && !has_one())
    }
}

/// A subquery while the `SELECT` around it is run.
struct Run<'r, 'p, R> {
    each: &'r Each,
    pages: &'r Pages<'p, R>,
    metas: Vec<&'r TableMeta>,
    /// What one row leaves for the next, with what was read of a table to find
    /// its rows by their values: that is the same for every row around it.
    left: AtHand,
    given: Option<Given>,
}

/// What a subquery gave, by what it read of the row around it.
#[derive(Default)]
struct Given {
    values: HashMap<Vec<Option<DataType>>, Option<DataType>>,
    asked: usize,
}

impl Given {
    /// How many are kept, and how many are asked for before it is told from
    /// how many of them were there whether that is worth it.
    const MOST: usize = 10_000;
    const TRIED: usize = 64;
}

impl<R: PageReader> Run<'_, '_, R> {
    /// What it gives for a row, which may be what it gave for another one.
    fn give(&mut self, around: &Row) -> Result<Option<Option<DataType>>, FerrousDBError> {
        let Some(mut given) = self.given.take() else {
            return self.value(around);
        };
        let from = self.each.from.iter();
        let from: Vec<_> = from.map(|&(from, _)| around.get(from).cloned()).collect();
        given.asked += 1;
        if let Some(value) = given.values.get(&from) {
            let value = value.clone();
            self.given = Some(given);
            return Ok(Some(value));
        }
        let value = self.value(around)?;
        if let Some(value) = &value {
            given.values.insert(from, value.clone());
            let few = given.asked < Given::TRIED || given.values.len() * 2 < given.asked;
            if few && given.values.len() < Given::MOST {
                self.given = Some(given);
            }
        }
        Ok(value)
    }

    /// What it gives for a row. `None` is of what it is not planned for.
    fn value(&mut self, around: &Row) -> Result<Option<Option<DataType>>, FerrousDBError> {
        let Each { plan, asks, .. } = self.each;
        let rows = match asks {
            Asks::Count => {
                let count = self.feed(around, Out::Count(0))?;
                let count = count.and_then(|count| i64::try_from(count).ok());
                return Ok(count.map(|count| Some(DataType::Integer(count))));
            }
            Asks::Exists { negated } if plan.prepared.has_what_it_reads() => {
                let mut found = false;
                let mut sink = |_: &Row, _: &[u64], _: u64| {
                    found = true;
                    Ok(false)
                };
                let is_right = self.feed(around, Out::Rows(&mut sink))?.is_some();
                return Ok(is_right.then_some(Some(DataType::Boolean(found != *negated))));
            }
            _ => {
                let mut is_right = true;
                let mut feed = |out: Out<'_>| -> Result<u64, FerrousDBError> {
                    let count = self.feed(around, out)?;
                    is_right = count.is_some();
                    Ok(count.unwrap_or(0))
                };
                let prepared = &plan.prepared;
                let found = match plan.counts {
                    true => feed(Out::Count(0)).and_then(|count| prepared.of_count(count)),
                    false if plan.sorted => {
                        prepared.run_sorted(|sink| feed(Out::Rows(sink)).map(|_| ()))
                    }
                    false => prepared.run_ranked(plan.rank.words, &plan.late, |sink| {
                        feed(Out::Rows(sink)).map(|_| ())
                    }),
                }?;
                if !is_right {
                    return Ok(None);
                }
                found.rows
            }
        };
        if let Asks::Exists { negated } = asks {
            return Ok(Some(Some(DataType::Boolean(rows.is_empty() == *negated))));
        }
        let mut rows = rows.into_iter();
        let value = rows.next().and_then(|mut row| row.pop().flatten());
        let is_of_its_kind = match &value {
            None => true,
            Some(DataType::Integer(_)) => self.each.kind == "INTEGER",
            Some(DataType::Real(_)) => self.each.kind == "REAL",
            Some(DataType::Text(_)) => self.each.kind == "TEXT",
            Some(DataType::Boolean(_)) => self.each.kind == "BOOLEAN",
            Some(DataType::Blob(_)) => self.each.kind == "BLOB",
        };
        Ok((rows.next().is_none() && is_of_its_kind).then_some(value))
    }

    /// Hands over the rows that it makes with a row, and says how many there
    /// are where they are only counted.
    fn feed(&mut self, around: &Row, out: Out<'_>) -> Result<Option<u64>, FerrousDBError> {
        let plan = &self.each.plan;
        let mut values = std::mem::take(&mut self.left.values);
        values.resize(plan.width, None);
        for &(from, to) in &self.each.from {
            keep(&mut values[to], around.get(from));
        }
        let mut ids = std::mem::take(&mut self.left.ids);
        ids.resize(self.metas.len(), 0);
        let mut states = std::mem::take(&mut self.left.states);
        states.resize_with(plan.steps.len(), State::default);
        let mut rank = std::mem::take(&mut self.left.rank);
        rank.resize(plan.rank.words, 0);
        let mut running = Running {
            plan,
            pages: self.pages,
            both: Row { id: 0, values },
            ids,
            states,
            rank,
            metas: &self.metas,
            made: &[],
            weight: 1,
            out,
            is_enough: false,
            gave_up: false,
            computing: None,
        };
        running.of_first()?;
        let count = match running.out {
            Out::Count(count) => count,
            Out::Rows(_) => 0,
        };
        self.left.values = running.both.values;
        self.left.ids = running.ids;
        self.left.states = running.states;
        self.left.rank = running.rank;
        Ok((!running.gave_up).then_some(count))
    }
}

impl<R: PageReader> Running<'_, '_, '_, R> {
    /// Goes through the rows that go with the one of the first table, which is
    /// there.
    fn of_first(&mut self) -> Result<(), FerrousDBError> {
        let plan = self.plan;
        let Some(first) = plan.steps.first() else {
            return Ok(());
        };
        if !self.starts()? {
            return Ok(());
        }
        for condition in &first.own.all {
            if !condition.matches(&self.both)? {
                return Ok(());
            }
        }
        let By::Reading(rows) = &first.by else {
            self.gave_up = true;
            return Ok(());
        };
        self.put(0, first, &rows.tests, 1, &mut false).map(|_| ())
    }
}
