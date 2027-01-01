//! Running a [`JoinPlan`].

pub(super) mod each;

use std::{borrow::Cow, cell::RefCell, sync::Arc};

use ferrous_storage::{
    decode_index_entry_rowid, record, DbHeader, IndexBTree, IndexScan, Near, PageId, PageReader,
    RowId, StorageError, TableBTree, TableScan,
};

use super::{
    By, Cover, JoinPlan, Kept, Key, Lookup, Own, Place, Placed, Rows, Sorted, Step, ENTRY, FOUND,
    PROBE,
};
use crate::core::{
    condition::{Comparison, Condition},
    error_handling::FerrousDBError,
    generated::Generated,
    hashed::{Chains, Hash, Numbered, NONE},
    paged::{
        decode_table_row_into, index_scan_raw_range, lent_value, CatalogState, PagedReadView,
        TableMeta,
    },
    planner::IndexKeyRange,
    query::{RankedSink, ResultSet},
    row::{keep, DataType, Real, Row},
    stop,
};

/// The places there are for the pages at hand at first, and at most, which is
/// 16 MB of them. There are more each time that too many pages have to go to the
/// place of another.
const PAGES: (usize, usize) = (64, 4096);

/// What a run has that the next one of the same plan uses again.
#[derive(Default)]
pub(super) struct AtHand {
    values: Vec<Option<DataType>>,
    ids: Vec<i64>,
    states: Vec<State>,
    rank: Vec<u64>,
    /// Whether what is kept in memory of the tables of the database is there
    /// for the next run too: only the runs of one statement read the same rows.
    keeps: bool,
}

impl AtHand {
    pub(super) fn that_keeps() -> Self {
        AtHand {
            keeps: true,
            ..AtHand::default()
        }
    }

    pub(super) fn forget_rows(&mut self) {
        for state in &mut self.states {
            (state.kept, state.spent) = (None, 0.0);
        }
    }
}

/// The pages that the statements of a connection read last, which are most often
/// those that the next one looks for. They are had without asking for them what
/// every other reader of the database asks too.
#[derive(Default)]
pub(crate) struct PagesAtHand {
    /// Each page in the place that its number says.
    places: Vec<Option<Page>>,
    /// The places that have one.
    taken: Vec<usize>,
    /// How many took the place of another since there are so many places.
    crowded: usize,
    /// What they are as of.
    version: (u64, u32),
}

struct Page {
    id: PageId,
    bytes: Arc<[u8]>,
}

impl PagesAtHand {
    /// Says what the pages are as of from now on. Those of before are of no use.
    fn go_to(&mut self, version: (u64, u32)) {
        if self.version != version {
            self.let_go();
            self.version = version;
        }
    }

    /// Lets go of all of them, as who is about to change them does: a page that
    /// is held is copied first.
    pub(crate) fn let_go(&mut self) {
        for at in self.taken.drain(..) {
            self.places[at] = None;
        }
    }

    #[inline]
    fn get(&self, id: PageId) -> Option<Arc<[u8]>> {
        let at = id as usize & self.places.len().wrapping_sub(1);
        let page = self.places.get(at)?.as_ref()?;
        (page.id == id).then(|| Arc::clone(&page.bytes))
    }

    fn put(&mut self, page: Page) {
        if self.crowded > self.places.len() / 4 && self.places.len() < PAGES.1 {
            self.make_room();
        }
        let at = page.id as usize & (self.places.len() - 1);
        match self.places[at].replace(page) {
            Some(_) => self.crowded += 1,
            None => self.taken.push(at),
        }
    }

    fn make_room(&mut self) {
        let places = self.places.len() * 4;
        let before = std::mem::take(&mut self.places);
        self.places.resize_with(places, || None);
        self.taken.clear();
        self.crowded = 0;
        before.into_iter().flatten().for_each(|page| self.put(page));
    }

    /// How many there are.
    pub(super) fn count(&self) -> usize {
        self.taken.len()
    }
}

/// The pages that a statement looks rows up in.
struct Pages<'r, R> {
    reader: &'r R,
    at_hand: RefCell<&'r mut PagesAtHand>,
}

impl<R: PageReader> PageReader for Pages<'_, R> {
    fn page_size(&self) -> usize {
        self.reader.page_size()
    }

    fn header(&self) -> &DbHeader {
        self.reader.header()
    }

    #[inline]
    fn read_page(&self, id: PageId) -> ferrous_storage::Result<Arc<[u8]>> {
        let held = self.at_hand.borrow().get(id);
        match held {
            Some(page) => Ok(page),
            None => self.miss(id),
        }
    }
}

impl<'r, R: PageReader> Pages<'r, R> {
    fn new(reader: &'r R, at_hand: &'r mut PagesAtHand) -> Self {
        if at_hand.places.is_empty() {
            at_hand.places.resize_with(PAGES.0, || None);
        }
        Pages {
            reader,
            at_hand: RefCell::new(at_hand),
        }
    }

    #[inline(never)]
    fn miss(&self, id: PageId) -> ferrous_storage::Result<Arc<[u8]>> {
        let bytes = self.reader.read_page(id)?;
        self.at_hand.borrow_mut().put(Page {
            id,
            bytes: Arc::clone(&bytes),
        });
        Ok(bytes)
    }
}

/// Where the rows go.
enum Out<'s> {
    Rows(&'s mut RankedSink<'s>),
    /// Only how many there are is asked.
    Count(u64),
}

/// What a step has while it runs.
#[derive(Default)]
struct State {
    kept: Option<Box<Held>>,
    /// What the rows that were looked up cost so far, next to reading one.
    spent: f64,
    /// Used again for each row that is looked up.
    key: Vec<u8>,
    ids: Vec<RowId>,
    /// The page that has the last row that was looked up.
    near: Near,
    swift: Vec<Compared>,
    /// What computes the columns of a row that are not stored, and the row.
    computed: Option<Box<(Generated, Row)>>,
}

/// The value at a place of a row that is kept, and what it is compared with.
type Compared = (usize, Comparison, i64);

/// The rows that are looked for among those kept.
#[derive(Clone, Copy)]
struct Wanted<'w> {
    chains: &'w Chains,
    swift: &'w [Compared],
    only_counts: bool,
}

/// How many rows are compared before it is asked again whether to stop.
const ROWS_AT_ONCE: usize = 64;

/// Whether all the comparisons are true of the values of a row.
#[inline]
fn are_true(swift: &[Compared], values: &[Option<DataType>]) -> bool {
    swift
        .iter()
        .all(|(at, comparison, number)| match &values[*at] {
            Some(DataType::Integer(value)) => comparison.holds(value.cmp(number)),
            _ => false,
        })
}

#[inline]
fn is_true_of(swift: &[Compared], kept: &Kept, held: &Held, row: usize) -> bool {
    let width = kept.kept.len();
    swift.is_empty() || are_true(swift, &held.values[row * width..][..width])
}

/// The rows of a table that are kept in memory.
struct Held {
    rows: usize,
    /// The values of each row, one row after the other.
    values: Vec<Option<DataType>>,
    ids: Vec<i64>,
    chains: Option<Chains>,
}

struct Running<'r, 'p, 's, R> {
    plan: &'r JoinPlan,
    pages: &'r Pages<'p, R>,
    metas: &'r [&'r TableMeta],
    /// The rows of each table that the statement made, if it made any.
    made: &'r [Option<&'r [Row]>],
    /// The row of all the tables, which is the same one for every row of the
    /// result.
    both: Row,
    /// The ids of the rows that it is made of.
    ids: Vec<i64>,
    states: Vec<State>,
    rank: Vec<u64>,
    /// How many rows the one there is stands for, where they are only counted,
    /// all together or by group.
    weight: u64,
    out: Out<'s>,
    /// Whether there are as many rows as are needed.
    is_enough: bool,
    /// Whether something is not as it was planned, and it has to be run in
    /// another way.
    gave_up: bool,
    /// What computes the values of the table that has them of those before it.
    computing: Option<&'r Computing<'r>>,
}

/// Puts the values of a table that are computed from a row in their places in
/// it. It says whether they are what the plan is for.
type Computing<'c> = dyn Fn(usize, &mut Row) -> Result<bool, FerrousDBError> + 'c;

/// Runs a plan that was made of `catalog`. `None` is of a statement that has to
/// be run in another way: one that fails, which then says why as it does for
/// the rows in the order that they are written to be read.
pub(crate) fn run<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    plan: &JoinPlan,
) -> Result<Option<ResultSet>, FerrousDBError> {
    let mut pages = PagesAtHand::default();
    let pages = Pages::new(reader, &mut pages);
    let left = &mut AtHand::default();
    run_with(&pages, catalog, plan, &[], &mut [], left)
}

/// The same of a view of the pages for a statement that is run again, with the
/// values of its parameters, if it is [for any values](super::any_values), with
/// the pages at hand and with what the last run of it left, which it leaves for
/// the next one.
pub(super) fn run_again(
    view: &PagedReadView,
    catalog: &CatalogState,
    plan: &JoinPlan,
    given: &mut [Option<DataType>],
    pages: &mut PagesAtHand,
    left: &mut AtHand,
) -> Result<Option<ResultSet>, FerrousDBError> {
    pages.go_to(view.version());
    let pages = Pages::new(view, pages);
    run_with(&pages, catalog, plan, &[], given, left)
}

/// The same of a plan that reads tables that the statement made, whose rows are
/// in `made`. What the pages at hand are as of is for who has them to know.
pub(super) fn run_beside<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    plan: &JoinPlan,
    made: &[Option<&[Row]>],
    pages: &mut PagesAtHand,
    left: &mut AtHand,
) -> Result<Option<ResultSet>, FerrousDBError> {
    let pages = Pages::new(reader, pages);
    run_with(&pages, catalog, plan, made, &mut [], left)
}

fn run_with<R: PageReader>(
    pages: &Pages<'_, R>,
    catalog: &CatalogState,
    plan: &JoinPlan,
    made: &[Option<&[Row]>],
    given: &mut [Option<DataType>],
    at_hand: &mut AtHand,
) -> Result<Option<ResultSet>, FerrousDBError> {
    let mut metas = plan.tables.iter().map(|one| one.place.of(catalog));
    // Most are of few tables, which have no list made for them.
    let Some(mut few) = metas.next().flatten().map(|first| [first; 4]) else {
        return Ok(None);
    };
    let mut many = Vec::new();
    for (meta, at) in metas.zip(1..) {
        match (meta, few.get_mut(at)) {
            (None, _) => return Ok(None),
            (Some(meta), Some(place)) if plan.tables.len() <= 4 => *place = meta,
            (Some(meta), _) => many.push(meta),
        }
    }
    let metas: &[&TableMeta] = match many.is_empty() {
        true => &few[..plan.tables.len()],
        false => {
            many.insert(0, few[0]);
            &many
        }
    };
    if plan.counts_entries {
        let [step] = plan.steps.as_slice() else {
            return Ok(None);
        };
        let count = match &step.own.sought {
            Some(sought) => {
                let Some((low, high)) = sought.range(given) else {
                    return Ok(None);
                };
                IndexBTree::count_range(pages, sought.root, low.as_deref(), high.as_deref())?
            }
            None => {
                let mut count = 0;
                for range in &step.own.ranges {
                    stop::tick()?;
                    let (low, high) = (range.low.as_deref(), range.high.as_deref());
                    count += IndexBTree::count_range(pages, range.root_page, low, high)?;
                }
                count
            }
        };
        return plan.prepared.of_count(count).map(Some);
    }
    run_on(pages, metas, plan, made, given, at_hand, None)
}

/// The same on the tables in `metas`, with what is computed from their rows.
fn run_on<R: PageReader>(
    pages: &Pages<'_, R>,
    metas: &[&TableMeta],
    plan: &JoinPlan,
    made: &[Option<&[Row]>],
    given: &mut [Option<DataType>],
    at_hand: &mut AtHand,
    computing: Option<&Computing<'_>>,
) -> Result<Option<ResultSet>, FerrousDBError> {
    let mut gave_up = false;
    let mut feed = |out: Out<'_>| -> Result<u64, FerrousDBError> {
        let mut values = std::mem::take(&mut at_hand.values);
        values.resize(plan.width, None);
        // They are only lent to the row, for who runs it in another way.
        let first_given = plan.width - plan.given;
        for (place, value) in values[first_given..].iter_mut().zip(given.iter_mut()) {
            std::mem::swap(place, value);
        }
        let mut ids = std::mem::take(&mut at_hand.ids);
        ids.resize(metas.len(), 0);
        let mut states = std::mem::take(&mut at_hand.states);
        states.resize_with(plan.steps.len(), State::default);
        let mut rank = std::mem::take(&mut at_hand.rank);
        rank.resize(plan.rank.words, 0);
        let mut running = Running {
            plan,
            pages,
            both: Row { id: 0, values },
            ids,
            states,
            rank,
            metas,
            made,
            weight: 1,
            out,
            is_enough: false,
            gave_up: false,
            computing,
        };
        let done = running.run();
        gave_up = running.gave_up;
        let count = match running.out {
            Out::Count(count) => count,
            Out::Rows(_) => 0,
        };
        for (state, step) in running.states.iter_mut().zip(&plan.steps) {
            state.near = Near::default();
            let is_stored = matches!(plan.tables[step.table].place, Place::Stored(_));
            if !at_hand.keeps || !is_stored {
                (state.kept, state.spent) = (None, 0.0);
            }
        }
        let values = &mut running.both.values;
        for (place, value) in values[first_given..].iter_mut().zip(given.iter_mut()) {
            std::mem::swap(place, value);
        }
        at_hand.values = running.both.values;
        at_hand.ids = running.ids;
        at_hand.states = running.states;
        at_hand.rank = running.rank;
        done.map(|()| count)
    };
    let result = match plan.counts {
        true => feed(Out::Count(0)).and_then(|count| plan.prepared.of_count(count)),
        false if plan.sorted => {
            (plan.prepared).run_sorted(|sink| feed(Out::Rows(sink)).map(|_| ()))
        }
        false => plan
            .prepared
            .run_ranked(plan.rank.words, &plan.late, |sink| {
                if !plan.once {
                    return feed(Out::Rows(sink)).map(|_| ());
                }
                let mut given = Ranks::default();
                let mut first = |row: &Row, rank: &[u64], rows: u64| match given.is_new(rank) {
                    true => sink(row, rank, rows),
                    false => Ok(true),
                };
                feed(Out::Rows(&mut first)).map(|_| ())
            }),
    };
    match result {
        _ if gave_up => Ok(None),
        // Which of the rows fails first is for their order to say.
        Err(
            FerrousDBError::Evaluation(_)
            | FerrousDBError::TypeMismatch(_)
            | FerrousDBError::ConstraintViolation(_),
        ) => Ok(None),
        result => result.map(Some),
    }
}

/// The ranks of the rows that were given.
#[derive(Default)]
struct Ranks {
    told: Option<Numbered>,
    ranks: Vec<u64>,
}

impl Ranks {
    fn is_new(&mut self, rank: &[u64]) -> bool {
        let told = self.told.get_or_insert_with(Numbered::new);
        let mut hash = Hash::new();
        rank.iter().for_each(|word| hash.add(*word));
        let words = rank.len();
        let is_it = |at: usize| self.ranks[at * words..][..words] == *rank;
        let (_, is_new) = told.of(hash.finish(), is_it);
        if is_new {
            self.ranks.extend_from_slice(rank);
        }
        is_new
    }
}

/// The whole number that a key has to be equal to, or `None` if there is none:
/// the key is of a column that is one.
#[inline]
fn number_of(key: &Key, row: &Row) -> Result<Option<i64>, FerrousDBError> {
    if let Some(place) = key.place {
        match &row.values[place] {
            Some(DataType::Integer(number)) => return Ok(Some(*number)),
            None => return Ok(None),
            _ => {}
        }
    }
    Ok(match value_of(key, row)?.as_deref() {
        Some(DataType::Integer(number)) => Some(*number),
        _ => None,
    })
}

/// What a key has to be equal to, as the column has it: a number of another
/// type is one of its own, or is equal to none.
#[inline]
fn value_of<'k>(key: &'k Key, row: &'k Row) -> Result<Option<Cow<'k, DataType>>, FerrousDBError> {
    let value = key.from.eval(row)?;
    Ok(match value.as_deref() {
        Some(DataType::Integer(number)) if key.kind == "REAL" => {
            Real::exact(*number).map(|real| Cow::Owned(DataType::Real(real)))
        }
        Some(DataType::Real(real)) if key.kind == "INTEGER" => real
            .whole()
            .map(|number| Cow::Owned(DataType::Integer(number))),
        _ => value,
    })
}

/// Reads some columns of a row that is stored, in order, each to its place.
#[inline]
fn read_columns(
    meta: &TableMeta,
    id: i64,
    bytes: &[u8],
    columns: &[(usize, usize)],
    values: &mut [Option<DataType>],
) -> Result<(), FerrousDBError> {
    use record::{
        get_uvarint, skip_record_value, zigzag_decode, REC_BLOB, REC_FALSE, REC_INT, REC_NULL,
        REC_REAL, REC_TEXT, REC_TRUE,
    };
    let corrupt = |reason: &str| FerrousDBError::from(StorageError::Corrupt(reason.into()));
    let mut cursor = 0usize;
    let count = get_uvarint(bytes, &mut cursor)? as usize;
    let mut at = 0;
    for &(column, place) in columns {
        if column >= count {
            return Err(StorageError::Corrupt(format!(
                "row {id} in table '{}' has fewer columns than schema",
                meta.name
            ))
            .into());
        }
        let mut tag;
        loop {
            tag = match bytes.get(cursor) {
                Some(tag) => *tag,
                None => return Err(corrupt("truncated record column")),
            };
            cursor += 1;
            if at == column {
                break;
            }
            skip_record_value(tag, bytes, &mut cursor)?;
            at += 1;
        }
        at += 1;
        let value = &mut values[place];
        *value = match tag {
            REC_INT => Some(DataType::Integer(zigzag_decode(get_uvarint(
                bytes,
                &mut cursor,
            )?))),
            REC_NULL => None,
            REC_FALSE => Some(DataType::Boolean(false)),
            REC_TRUE => Some(DataType::Boolean(true)),
            REC_REAL => {
                let Some(raw) = bytes.get(cursor..).and_then(<[u8]>::first_chunk) else {
                    return Err(corrupt("truncated real value"));
                };
                cursor += 8;
                let real = Real::new(f64::from_le_bytes(*raw));
                let real = real.ok_or_else(|| corrupt("non-finite real value"))?;
                Some(DataType::Real(real))
            }
            REC_TEXT | REC_BLOB => {
                let length = get_uvarint(bytes, &mut cursor)? as usize;
                let end = cursor.checked_add(length);
                let Some(raw) = end.and_then(|end| bytes.get(cursor..end)) else {
                    return Err(corrupt("truncated variable value"));
                };
                cursor += length;
                if tag == REC_BLOB {
                    Some(DataType::Blob(raw.into()))
                } else {
                    let text = std::str::from_utf8(raw);
                    let text = text.map_err(|_| corrupt("invalid UTF-8 in text value"))?;
                    if let Some(DataType::Text(held)) = value {
                        held.clear();
                        held.push_str(text);
                        continue;
                    }
                    Some(DataType::Text(text.to_string()))
                }
            }
            other => {
                return Err(
                    StorageError::Corrupt(format!("unknown record value tag {other}")).into(),
                )
            }
        };
    }
    Ok(())
}

impl<'r, R: PageReader> Running<'r, '_, '_, R> {
    fn run(&mut self) -> Result<(), FerrousDBError> {
        match self.starts()? {
            true => self.step(0).map(|_| ()),
            false => Ok(()),
        }
    }

    /// Whether there may be a row at all.
    fn starts(&mut self) -> Result<bool, FerrousDBError> {
        for condition in &self.plan.before {
            if !condition.matches(&self.both)? {
                return Ok(false);
            }
        }
        for (at, step) in self.plan.steps.iter().enumerate() {
            let meta = self.metas[step.table];
            if meta.has_virtual() {
                let computed = Generated::virtual_of(meta.shell())?;
                let row = Row {
                    id: 0,
                    values: Vec::new(),
                };
                self.states[at].computed = Some(Box::new((computed, row)));
            }
        }
        Ok(true)
    }

    /// Goes through the rows that a step finds for the row there is, and with
    /// each of them through the steps after it. Says whether more are needed.
    fn step(&mut self, at: usize) -> Result<bool, FerrousDBError> {
        let plan = self.plan;
        let Some(step) = plan.steps.get(at) else {
            return self.give();
        };
        let mut found = false;
        let mut is_open = true;
        for condition in &step.gate {
            is_open = is_open && condition.matches(&self.both)?;
        }
        if is_open {
            let goes_on = match &step.by {
                By::Reading(rows) => self.read_own(at, step, &rows.read, |running, id| {
                    running.put(at, step, &rows.tests, id, &mut found)
                }),
                By::Computed(rows) => self.compute(at, step, rows, &mut found),
                By::Kept(kept) => self.by_kept(at, step, kept, &mut found),
                By::Index {
                    instead: Some((after, kept)),
                    ..
                } if self.states[at].spent > *after => self.by_kept(at, step, kept, &mut found),
                By::Index { lookup, .. } => self.by_index(at, step, lookup, &mut found),
            };
            if !goes_on? {
                return Ok(false);
            }
        }
        if step.optional && !found {
            for &place in &step.used {
                self.both.values[place] = None;
            }
            self.ids[step.table] = match self.plan.is_right {
                // No row has this one or comes after it.
                true => self.metas[step.table].next_id.max(1),
                false => 0,
            };
            return self.follow(at, step);
        }
        Ok(true)
    }

    /// Gives the row that the steps made.
    #[inline]
    fn give(&mut self) -> Result<bool, FerrousDBError> {
        let sink = match &mut self.out {
            Out::Count(count) => {
                *count += self.weight;
                return Ok(true);
            }
            Out::Rows(_) if self.is_enough => return Ok(true),
            Out::Rows(sink) => sink,
        };
        if !self.rank.is_empty() {
            self.rank.fill(0);
            for &(table, word, shift, bits) in &self.plan.rank.parts {
                let id = self.ids[table] as u64;
                if id >> bits != 0 {
                    self.gave_up = true;
                    return Ok(false);
                }
                self.rank[word] |= id << shift;
            }
        }
        let goes_on = sink(&self.both, &self.rank, self.weight)?;
        self.is_enough = !goes_on;
        Ok(goes_on || self.plan.tests_all)
    }

    /// Goes on with a row of the table of a step, which is where it goes, if
    /// it goes with those before it.
    #[inline]
    fn put(
        &mut self,
        at: usize,
        step: &'r Step,
        tests: &[Condition],
        id: i64,
        found: &mut bool,
    ) -> Result<bool, FerrousDBError> {
        self.both.id = id;
        for condition in tests {
            if !condition.matches(&self.both)? {
                return Ok(true);
            }
        }
        *found = true;
        self.ids[step.table] = id;
        self.follow(at, step)
    }

    #[inline]
    fn follow(&mut self, at: usize, step: &'r Step) -> Result<bool, FerrousDBError> {
        for condition in &step.then {
            if !condition.matches(&self.both)? {
                return Ok(true);
            }
        }
        self.step(at + 1)
    }

    /// Whether what comes after a step only counts the rows that it finds.
    fn only_counts(&self, at: usize, step: &Step) -> bool {
        at + 1 == self.plan.steps.len() && step.then.is_empty() && matches!(self.out, Out::Count(_))
    }

    fn count(&mut self, rows: usize, found: &mut bool) {
        *found = rows > 0;
        if let Out::Count(count) = &mut self.out {
            *count += rows as u64 * self.weight;
        }
    }

    /// Reads a row where it is stored, unless what is said of the table alone
    /// is not true of it.
    #[inline]
    fn read(
        &mut self,
        at: usize,
        own: Option<&Own>,
        columns: &[(usize, usize)],
        id: i64,
        bytes: &[u8],
    ) -> Result<bool, FerrousDBError> {
        let meta = self.metas[self.plan.steps[at].table];
        // Of the only table that there is, where its id has a name.
        self.both.id = id;
        let values = &mut self.both.values;
        if let Some(computed) = &mut self.states[at].computed {
            let (computed, row) = &mut **computed;
            decode_table_row_into(meta, id, bytes, None, Some(computed), row)?;
            for &(column, place) in columns {
                keep(&mut values[place], row.get(column));
            }
        } else {
            if let Some(quick) = own.and_then(|own| own.quick.as_ref()) {
                match quick.holds(bytes) {
                    Some(true) => {}
                    Some(false) => return Ok(false),
                    None => {
                        // Reading all of it says what is wrong.
                        let mut row = Row {
                            id,
                            values: Vec::new(),
                        };
                        decode_table_row_into(meta, id, bytes, None, None, &mut row)?;
                    }
                }
            }
            read_columns(meta, id, bytes, columns, values)?;
        }
        for condition in own.into_iter().flat_map(|own| &own.tests) {
            if !condition.matches(&self.both)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Reads the row with an id, if there is one and what is said of the table
    /// alone is true of it.
    #[inline]
    fn read_at(
        &mut self,
        at: usize,
        own: Option<&Own>,
        columns: &[(usize, usize)],
        id: RowId,
    ) -> Result<Option<bool>, FerrousDBError> {
        let root = self.metas[self.plan.steps[at].table].root_page;
        let pages = self.pages;
        // Most often several are read, and the next is not far.
        let mut near = std::mem::take(&mut self.states[at].near);
        let read = TableBTree::get_near(pages, root, id, &mut near, |bytes| {
            self.read(at, own, columns, id, bytes)
        })?;
        self.states[at].near = near;
        read.transpose()
    }

    /// Goes on with the row of values that are computed from the one there is.
    fn compute(
        &mut self,
        at: usize,
        step: &'r Step,
        rows: &'r Rows,
        found: &mut bool,
    ) -> Result<bool, FerrousDBError> {
        let computed = match self.computing {
            Some(computing) => computing(step.table, &mut self.both)?,
            None => false,
        };
        if !computed {
            self.gave_up = true;
            return Ok(false);
        }
        for condition in &step.own.all {
            if !condition.matches(&self.both)? {
                return Ok(true);
            }
        }
        self.put(at, step, &rows.tests, 1, found)
    }

    /// Calls `each` with the rows of a table that what is said of it alone is
    /// true of, in the order of their ids.
    fn read_own(
        &mut self,
        at: usize,
        step: &'r Step,
        columns: &[(usize, usize)],
        mut each: impl FnMut(&mut Self, i64) -> Result<bool, FerrousDBError>,
    ) -> Result<bool, FerrousDBError> {
        if let Some(Some(rows)) = self.made.get(step.table) {
            return self.read_made(step, columns, rows, each);
        }
        if let Some(cover) = &step.own.cover {
            return match self.rank.is_empty() {
                true => self.read_cover::<false>(step, cover, each),
                false => self.read_cover::<true>(step, cover, each),
            };
        }
        if let Some(sorted) = &step.own.sorted {
            return self.read_sorted(at, step, columns, sorted, each);
        }
        let own = Some(&step.own);
        let Some(ids) = self.ids_of_ranges(step)? else {
            let root = self.metas[step.table].root_page;
            let mut scan = TableScan::new(self.pages.reader, root)?;
            while let Some((id, bytes)) = scan.next()? {
                stop::tick()?;
                if self.read(at, own, columns, id, bytes)? && !each(self, id)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        };
        if self.gave_up {
            return Ok(false);
        }
        for id in ids {
            stop::tick()?;
            if self.read_at(at, own, columns, id)? == Some(true) && !each(self, id)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The same of a table that the statement made.
    fn read_made(
        &mut self,
        step: &'r Step,
        columns: &[(usize, usize)],
        rows: &[Row],
        mut each: impl FnMut(&mut Self, i64) -> Result<bool, FerrousDBError>,
    ) -> Result<bool, FerrousDBError> {
        'rows: for row in rows {
            stop::tick()?;
            for &(column, place) in columns {
                keep(&mut self.both.values[place], row.get(column));
            }
            // What reads it alone may ask for its id.
            self.both.id = row.id;
            for condition in &step.own.tests {
                if !condition.matches(&self.both)? {
                    continue 'rows;
                }
            }
            if !each(self, row.id)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The rows of a step that the ranges of an index have, in order, or `None`
    /// if all the rows of its table are read.
    // It runs once for many rows, and within the loop over them it slows that.
    #[inline(never)]
    fn ids_of_ranges(&mut self, step: &'r Step) -> Result<Option<Vec<RowId>>, FerrousDBError> {
        let mut ids: Vec<RowId> = Vec::new();
        if let Some(sought) = &step.own.sought {
            let Some((low, high)) = sought.range(self.given()) else {
                self.gave_up = true;
                return Ok(Some(ids));
            };
            let (low, high) = (low.as_deref(), high.as_deref());
            ids = index_scan_raw_range(self.pages, sought.root, low, high, false, usize::MAX)?;
            // It was planned for other values. All the rows are read where that
            // is less than finding so many, and each is tested either way.
            if ids.len() as f64 * FOUND > self.metas[step.table].row_count as f64 {
                return Ok(None);
            }
        } else if step.own.ranges.is_empty() {
            return Ok(None);
        } else {
            let rows = self.metas[step.table].row_count;
            for (read, range) in (1..).zip(&step.own.ranges) {
                let (low, high) = (range.low.as_deref(), range.high.as_deref());
                let root = range.root_page;
                let found = index_scan_raw_range(self.pages, root, low, high, false, usize::MAX)?;
                ids.extend(found);
                if IndexKeyRange::finds_too_many(&step.own.ranges, read, ids.len(), rows) {
                    return Ok(None);
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(Some(ids))
    }

    /// The values that the statement is given.
    fn given(&self) -> &[Option<DataType>] {
        &self.both.values[self.plan.width - self.plan.given..]
    }

    /// The same in the order of the entries of an index, those of the same value
    /// in the order of their ids.
    // Apart from the loop that reads a whole table, as `ids_of_ranges` is.
    #[inline(never)]
    fn read_sorted(
        &mut self,
        at: usize,
        step: &'r Step,
        columns: &[(usize, usize)],
        sorted: &'r Sorted,
        mut each: impl FnMut(&mut Self, i64) -> Result<bool, FerrousDBError>,
    ) -> Result<bool, FerrousDBError> {
        let own = Some(&step.own);
        let pages = self.pages;
        let mut read = |running: &mut Self, id: RowId| -> Result<bool, FerrousDBError> {
            stop::tick()?;
            match running.read_at(at, own, columns, id)? {
                Some(true) => each(running, id),
                _ => Ok(true),
            }
        };
        let made = match &step.own.sought {
            Some(sought) => match sought.range(self.given()) {
                Some(range) => range,
                None => {
                    self.gave_up = true;
                    return Ok(false);
                }
            },
            None => (None, None),
        };
        let low = made.0.as_deref().or(sorted.low.as_deref());
        let high = made.1.as_deref().or(sorted.high.as_deref());
        if !sorted.backwards {
            let mut entries = IndexScan::new(pages, sorted.root, low)?;
            while let Some(entry) = entries.next()? {
                if high.is_some_and(|high| entry > high) {
                    break;
                }
                if !read(self, decode_index_entry_rowid(entry)?)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let mut cursor = match high {
            Some(high) => IndexBTree::cursor_seek_le(pages, sorted.root, high)?,
            None => IndexBTree::cursor_last(pages, sorted.root)?,
        };
        // The ids of the entries of one value, from the last one on.
        let mut ids: Vec<RowId> = Vec::new();
        let mut value: Vec<u8> = Vec::new();
        loop {
            let entry = cursor.current(pages)?;
            let entry = entry.filter(|entry| low.is_none_or(|low| entry.as_slice() >= low));
            let of = entry
                .as_deref()
                .map(|entry| entry.split_at(entry.len().saturating_sub(8)).0);
            if of != Some(value.as_slice()) {
                for id in ids.drain(..).rev() {
                    if !read(self, id)? {
                        return Ok(false);
                    }
                }
            }
            let (Some(entry), Some(of)) = (&entry, of) else {
                return Ok(true);
            };
            stop::tick()?;
            value.clear();
            value.extend_from_slice(of);
            ids.push(decode_index_entry_rowid(entry)?);
            cursor.prev(pages)?;
        }
    }

    /// The same by the entries of an index, which has the rows with the same
    /// values together. Where the rows are only counted, those are taken as one,
    /// with the id of the first of them if it `ASKS_FIRST`.
    fn read_cover<const ASKS_FIRST: bool>(
        &mut self,
        step: &'r Step,
        cover: &'r Cover,
        mut each: impl FnMut(&mut Self, i64) -> Result<bool, FerrousDBError>,
    ) -> Result<bool, FerrousDBError> {
        let counts = matches!(self.out, Out::Count(_)) || self.plan.counts_in_groups;
        let only_counts = matches!(step.by, By::Reading(_)) && counts;
        let weight = self.weight;
        let entries = IndexScan::new(self.pages.reader, cover.root, None)?;
        // What the last entry has of the columns, and how many have the same.
        let mut last: Vec<u8> = Vec::new();
        let mut same = 0;
        let mut first = 0;
        let mut goes_on = true;
        entries.for_each(|entry| {
            stop::tick()?;
            if same > 0 {
                if entry.starts_with(&last) {
                    same += 1;
                    if ASKS_FIRST {
                        first = first.min(decode_index_entry_rowid(entry)?);
                    }
                    return Ok(true);
                }
                self.weight = weight * same;
                same = 0;
                goes_on = each(self, first)?;
                if !goes_on {
                    return Ok(false);
                }
            }
            let mut rest = entry;
            for &(place, descending) in &cover.parts {
                let Some((number, after)) = record::decode_key_number(rest, descending) else {
                    self.gave_up = true;
                    goes_on = false;
                    return Ok(false);
                };
                self.both.values[place] = number.map(DataType::Integer);
                rest = after;
            }
            for condition in &step.own.all {
                if !condition.matches(&self.both)? {
                    return Ok(true);
                }
            }
            if only_counts {
                last.clear();
                last.extend_from_slice(&entry[..entry.len() - rest.len()]);
                same = 1;
                if ASKS_FIRST {
                    first = decode_index_entry_rowid(entry)?;
                }
            } else {
                goes_on = each(self, decode_index_entry_rowid(entry)?)?;
            }
            Ok::<bool, FerrousDBError>(goes_on)
        })?;
        if same > 0 && goes_on {
            self.weight = weight * same;
            goes_on = each(self, first)?;
        }
        self.weight = weight;
        Ok(goes_on)
    }

    /// Finds the rows of a step in an index.
    fn by_index(
        &mut self,
        at: usize,
        step: &'r Step,
        lookup: &'r Lookup,
        found: &mut bool,
    ) -> Result<bool, FerrousDBError> {
        stop::tick()?;
        let own = lookup.alone.then_some(&step.own);
        let rows = &lookup.rows;
        if let (Some(place), [key], None) = (lookup.is_id, &lookup.keys[..], &lookup.covers) {
            let meta = self.metas[step.table];
            let Some(number) = number_of(key, &self.both)? else {
                return Ok(true);
            };
            if (1..meta.next_id).contains(&number) && !meta.has_other_ids() {
                let root = meta.root_page;
                let pages = self.pages;
                let mut near = std::mem::take(&mut self.states[at].near);
                let read = TableBTree::get_near(pages, root, number, &mut near, |bytes| {
                    self.read(at, None, &rows.read, number, bytes)
                })?;
                self.states[at].near = near;
                if read.transpose()?.is_some() {
                    if matches!(&self.both.values[place], Some(DataType::Integer(it)) if *it == number)
                    {
                        self.states[at].spent += PROBE;
                        if !self.is_wanted(own)? {
                            return Ok(true);
                        }
                        return self.put(at, step, &rows.tests, number, found);
                    }
                    meta.found_other_ids();
                }
            }
        }

        let mut bytes = std::mem::take(&mut self.states[at].key);
        let mut ids = std::mem::take(&mut self.states[at].ids);
        bytes.clear();
        ids.clear();
        let mut is_known = true;
        for key in &lookup.keys {
            let value = value_of(key, &self.both)?;
            // NULL is equal to nothing.
            is_known &= value.is_some();
            record::encode_lent_key_part(&mut bytes, lent_value(value.as_deref()), key.descending);
        }
        // The next ones may not be needed, and are in the order of their ids.
        if is_known && self.plan.stops && lookup.whole && lookup.covers.is_none() {
            let goes_on = self.one_by_one(at, step, lookup, &bytes, found);
            let state = &mut self.states[at];
            (state.key, state.ids) = (bytes, ids);
            return goes_on;
        }
        if is_known {
            IndexBTree::for_each_from(self.pages, lookup.root, &bytes, |entry| {
                if !entry.starts_with(&bytes) {
                    return Ok::<bool, FerrousDBError>(false);
                }
                ids.push(decode_index_entry_rowid(entry)?);
                Ok(!lookup.one)
            })?;
        }
        let goes_on = self.at_ids(at, step, lookup, &mut ids, found);
        let state = &mut self.states[at];
        (state.key, state.ids) = (bytes, ids);
        goes_on
    }

    /// Goes on with each row that an index finds before it looks for the next.
    fn one_by_one(
        &mut self,
        at: usize,
        step: &'r Step,
        lookup: &'r Lookup,
        key: &[u8],
        found: &mut bool,
    ) -> Result<bool, FerrousDBError> {
        let mut entries = IndexScan::new(self.pages, lookup.root, Some(key))?;
        while let Some(entry) = entries.next()? {
            if !entry.starts_with(key) {
                break;
            }
            let mut id = [decode_index_entry_rowid(entry)?];
            if !self.at_ids(at, step, lookup, &mut id, found)? {
                return Ok(false);
            }
            if lookup.one {
                break;
            }
        }
        Ok(true)
    }

    /// Goes on with the rows that an index found.
    fn at_ids(
        &mut self,
        at: usize,
        step: &'r Step,
        lookup: &'r Lookup,
        ids: &mut [RowId],
        found: &mut bool,
    ) -> Result<bool, FerrousDBError> {
        let rows = &lookup.rows;
        let count = ids.len();
        if let Some(covers) = &lookup.covers {
            self.states[at].spent += PROBE + ENTRY * count as f64;
            if rows.tests.is_empty() && self.only_counts(at, step) {
                self.count(count, found);
                return Ok(true);
            }
            if count == 0 {
                return Ok(true);
            }
            for &(key, place) in covers {
                let value = value_of(&lookup.keys[key], &self.both)?.map(Cow::into_owned);
                self.both.values[place] = value;
            }
        } else {
            self.states[at].spent += PROBE + FOUND * count as f64;
        }
        if !lookup.whole {
            ids.sort_unstable();
        }
        let own = lookup.alone.then_some(&step.own);
        for &mut id in ids {
            stop::tick()?;
            if lookup.covers.is_none() && self.read_at(at, own, &rows.read, id)? != Some(true) {
                continue;
            }
            if !self.put(at, step, &rows.tests, id, found)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether what is said of a table alone is true of the row of it that was
    /// read.
    fn is_wanted(&self, own: Option<&Own>) -> Result<bool, FerrousDBError> {
        for condition in own.into_iter().flat_map(|own| &own.all) {
            if !condition.matches(&self.both)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Finds the rows of a step among those that are kept in memory, which
    /// they are the first time.
    fn by_kept(
        &mut self,
        at: usize,
        step: &'r Step,
        kept: &'r Kept,
        found: &mut bool,
    ) -> Result<bool, FerrousDBError> {
        stop::tick()?;
        let mut held = match self.states[at].kept.take() {
            Some(held) => held,
            None => Box::new(self.keep(at, step, kept)?),
        };
        if self.gave_up {
            return Ok(false);
        }
        let goes_on = self.among(at, step, kept, &mut held, found);
        self.states[at].kept = Some(held);
        goes_on
    }

    /// Reads the rows of a table that are kept in memory.
    fn keep(&mut self, at: usize, step: &'r Step, kept: &'r Kept) -> Result<Held, FerrousDBError> {
        // What is there is of the rows before it, or of nothing.
        let mut held = Held {
            rows: 0,
            values: Vec::new(),
            ids: Vec::new(),
            chains: None,
        };
        let is_number = kept.is_number();
        let mut numbers: Vec<i64> = Vec::new();
        let mut hashes: Vec<u64> = Vec::new();
        self.read_own(at, step, &kept.read, |running, id| {
            let mut hash = Hash::new();
            for (_, own) in &kept.keys {
                match own.eval(&running.both)?.as_deref() {
                    // NULL is equal to nothing.
                    None => return Ok(true),
                    Some(DataType::Integer(number)) if is_number => numbers.push(*number),
                    Some(_) if is_number => {
                        running.gave_up = true;
                        return Ok(false);
                    }
                    value => hash.value(value),
                }
            }
            if !is_number && !kept.keys.is_empty() {
                hashes.push(hash.finish());
            }
            if held.rows as u64 + 1 >= u64::from(NONE) {
                return Err(FerrousDBError::LimitExceeded(
                    "a table has more rows than a join can keep in memory".to_string(),
                ));
            }
            held.rows += 1;
            held.ids.push(id);
            let values = &mut running.both.values;
            let values = kept.kept.iter().map(|&place| values[place].take());
            held.values.extend(values);
            Ok(true)
        })?;
        held.chains = match (is_number, kept.keys.is_empty()) {
            (true, _) => Some(Chains::of_numbers(numbers)),
            (_, false) => Some(Chains::of_hashes(hashes)),
            _ => None,
        };
        Ok(held)
    }

    /// Goes on with the rows among those kept that go with the row there is.
    fn among(
        &mut self,
        at: usize,
        step: &'r Step,
        kept: &'r Kept,
        held: &mut Held,
        found: &mut bool,
    ) -> Result<bool, FerrousDBError> {
        let mut swift = std::mem::take(&mut self.states[at].swift);
        swift.clear();
        for one in &kept.swift {
            match &self.both.values[one.place] {
                Some(DataType::Integer(number)) => swift.push((one.kept, one.comparison, *number)),
                // Nothing is true of NULL.
                None => {
                    self.states[at].swift = swift;
                    return Ok(true);
                }
                _ => self.gave_up = true,
            }
        }
        if self.gave_up {
            return Ok(false);
        }
        let only_counts = kept.tests.is_empty() && self.only_counts(at, step);
        let goes_on = match held.chains.take() {
            None => self.among_all(at, step, kept, held, &swift, only_counts, found),
            Some(chains) => {
                let wanted = Wanted {
                    chains: &chains,
                    swift: &swift,
                    only_counts,
                };
                let goes_on = match kept.is_number() {
                    true => self.among_numbers(at, step, kept, held, wanted, found),
                    false => self.among_values(at, step, kept, held, wanted, found),
                };
                held.chains = Some(chains);
                goes_on
            }
        };
        self.states[at].swift = swift;
        goes_on
    }

    /// Goes on with all the rows that are kept of which `swift` is true.
    #[allow(clippy::too_many_arguments)]
    fn among_all(
        &mut self,
        at: usize,
        step: &'r Step,
        kept: &'r Kept,
        held: &mut Held,
        swift: &[Compared],
        only_counts: bool,
        found: &mut bool,
    ) -> Result<bool, FerrousDBError> {
        if only_counts {
            let mut count = held.rows;
            if !swift.is_empty() {
                count = 0;
                for rows in held.values.chunks(ROWS_AT_ONCE * kept.kept.len()) {
                    stop::tick()?;
                    let rows = rows.chunks_exact(kept.kept.len());
                    // There is one most often, which takes less when it is known.
                    count += match swift {
                        [one] => rows.filter(|values| are_true(&[*one], values)).count(),
                        _ => rows.filter(|values| are_true(swift, values)).count(),
                    };
                }
            }
            self.count(count, found);
            return Ok(true);
        }
        for row in 0..held.rows {
            if is_true_of(swift, kept, held, row) {
                if !self.put_kept(at, step, kept, held, row, found)? {
                    return Ok(false);
                }
            } else {
                stop::tick()?;
            }
        }
        Ok(true)
    }

    fn among_numbers(
        &mut self,
        at: usize,
        step: &'r Step,
        kept: &'r Kept,
        held: &mut Held,
        wanted: Wanted<'_>,
        found: &mut bool,
    ) -> Result<bool, FerrousDBError> {
        let Wanted {
            chains,
            swift,
            only_counts,
        } = wanted;
        let [(key, _)] = kept.keys.as_slice() else {
            return Ok(true);
        };
        let Some(number) = number_of(key, &self.both)? else {
            return Ok(true);
        };
        let mut row = chains.of_number(number);
        let mut count = 0;
        while row != NONE {
            if !is_true_of(swift, kept, held, row as usize) {
                stop::tick()?;
            } else if only_counts {
                count += 1;
            } else if !self.put_kept(at, step, kept, held, row as usize, found)? {
                return Ok(false);
            }
            row = chains.after(row);
        }
        if only_counts {
            self.count(count, found);
        }
        Ok(true)
    }

    fn among_values(
        &mut self,
        at: usize,
        step: &'r Step,
        kept: &'r Kept,
        held: &mut Held,
        wanted: Wanted<'_>,
        found: &mut bool,
    ) -> Result<bool, FerrousDBError> {
        let Wanted {
            chains,
            swift,
            only_counts,
        } = wanted;
        let mut hash = Hash::new();
        for (key, _) in &kept.keys {
            match value_of(key, &self.both)? {
                Some(value) => hash.value(Some(&value)),
                None => return Ok(true),
            }
        }
        let hash = hash.finish();
        let mut last = None;
        let mut count = 0;
        loop {
            let row = chains.of_hash(hash, last);
            if row == NONE {
                break;
            }
            last = Some(row);
            stop::tick()?;
            if !is_true_of(swift, kept, held, row as usize)
                || !self.is_equal(kept, held, row as usize)?
            {
                continue;
            }
            if only_counts {
                count += 1;
            } else if !self.put_kept(at, step, kept, held, row as usize, found)? {
                return Ok(false);
            }
        }
        if only_counts {
            self.count(count, found);
        }
        Ok(true)
    }

    /// Whether the keys of a row that is kept are those that are looked for.
    #[inline]
    fn is_equal(&self, kept: &Kept, held: &Held, row: usize) -> Result<bool, FerrousDBError> {
        let width = kept.kept.len();
        let values = &held.values[row * width..][..width];
        for ((key, own), at) in kept.keys.iter().zip(&kept.at) {
            let value = value_of(key, &self.both)?;
            let is_it = match at {
                Some(at) => value.as_deref() == values[*at].as_ref(),
                None => {
                    let places = kept.kept.as_slice();
                    value == own.eval(Placed { values, places })?
                }
            };
            if !is_it {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Goes on with a row that is kept. Its values are only lent to the row of
    /// all the tables.
    #[inline]
    fn put_kept(
        &mut self,
        at: usize,
        step: &'r Step,
        kept: &'r Kept,
        held: &mut Held,
        row: usize,
        found: &mut bool,
    ) -> Result<bool, FerrousDBError> {
        stop::tick()?;
        let width = kept.kept.len();
        let from = row * width;
        for (&place, value) in kept.kept.iter().zip(&mut held.values[from..from + width]) {
            std::mem::swap(value, &mut self.both.values[place]);
        }
        let goes_on = self.put(at, step, &kept.tests, held.ids[row], found);
        for (&place, value) in kept.kept.iter().zip(&mut held.values[from..from + width]) {
            std::mem::swap(value, &mut self.both.values[place]);
        }
        goes_on
    }
}
