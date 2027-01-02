//! The result of a `SELECT` of rows that were put together in another order
//! than that of its `FROM`.
//!
//! What a `SELECT` gives is told by the order of its `FROM`: the order of the
//! rows without an `ORDER BY`, which of those that are equal in it comes first,
//! the order of the groups and, where numbers are rounded as they are added,
//! a sum. Each row is given here with its rank, some numbers that are in the
//! order of the `FROM`, and the result is the one that the rows would give if
//! they came in that order.

use super::*;
use crate::core::hashed::{Hash, Numbered};

/// What a row is handed to, which is only lent, with its rank and how many rows
/// it stands for. That is one, unless they are [only counted by
/// group](Prepared::counts_in_groups). It says whether more rows are needed.
pub(crate) type RankedSink<'s> = dyn FnMut(&Row, &[u64], u64) -> Result<bool, FerrousDBError> + 's;

/// After how many rows that are each of another group than the one before it is
/// taken that they come in no order.
const STRANGERS: u32 = 32;

/// How many more rows than a `LIMIT` needs are kept before those that are not
/// among the first are let go.
const SPARE: usize = 256;

impl Prepared {
    /// Gives the columns of the result no names, where nobody asks for them.
    pub(crate) fn forget_names(&mut self) {
        for output in &mut self.query.outputs {
            output.name = String::new();
        }
    }

    /// Whether it tells nothing of the rows but how many there are.
    pub(crate) fn only_counts(&self) -> bool {
        self.query.grouping.as_ref().is_some_and(|grouping| {
            grouping.keys.is_empty() && grouping.aggregates.iter().all(Aggregate::counts_rows)
        })
    }

    /// Whether it tells nothing of the rows of a group but what they are grouped
    /// by and how many there are.
    pub(crate) fn counts_in_groups(&self) -> bool {
        self.query.grouping.as_ref().is_some_and(|grouping| {
            !grouping.keys.is_empty() && grouping.aggregates.iter().all(Aggregate::counts_rows)
        })
    }

    /// What it gives of `count` rows, when it [only counts](Self::only_counts)
    /// them.
    pub(crate) fn of_count(&self, count: u64) -> Result<ResultSet, FerrousDBError> {
        let Some(grouping) = &self.query.grouping else {
            return self.run_ranked(0, &[], |_| Ok(()));
        };
        let mut groups = RankedGroups::new(grouping, 0, &[]);
        for total in &mut groups.totals {
            total.add_rows(count);
        }
        let groups = groups.finish()?;
        let rows = self.query.plan.rows(groups.iter().map(Vec::as_slice))?;
        Ok(self.result(rows))
    }

    /// The aggregates that are not the same when the rows come in another
    /// order, by their places.
    pub(crate) fn late(&self, sources: &Sources) -> Vec<usize> {
        let aggregates = self.query.grouping.iter().flat_map(|one| &one.aggregates);
        let late = aggregates
            .enumerate()
            .filter(|(_, one)| one.tells_order(sources));
        late.map(|(at, _)| at).collect()
    }

    /// Whether the result tells in which order the rows come, where
    /// [`Prepared::late`] tells of none.
    pub(crate) fn tells_order(&self) -> bool {
        let grouping = self.query.grouping.as_ref();
        grouping.is_none_or(|grouping| !grouping.keys.is_empty())
    }

    /// Whether EXISTS can stop at the first row without skipping an error
    /// in the select list or ORDER BY.
    pub(crate) fn has_what_it_reads(&self) -> bool {
        let plan = &self.query.plan;
        self.query.grouping.is_none()
            && plan.offset == 0
            && plan.limit != Some(0)
            && plan.never_fails()
    }

    /// Whether it has no more rows than one, whatever it reads.
    pub(crate) fn gives_one_row(&self) -> bool {
        self.gives_one_group() || self.query.plan.limit.is_some_and(|limit| limit <= 1)
    }

    /// Whether it puts all that it reads in one group.
    pub(crate) fn gives_one_group(&self) -> bool {
        let grouping = self.query.grouping.as_ref();
        grouping.is_some_and(|grouping| grouping.keys.is_empty())
    }

    /// Whether nothing of what it computes of the rows that it reads may fail.
    pub(crate) fn computes_without_failing(&self, sources: &Sources) -> bool {
        let grouping = self.query.grouping.as_ref();
        grouping.is_none_or(|grouping| grouping.never_fails_with(sources))
            && self.query.plan.never_fails()
    }

    /// Whether its `LIMIT` leaves it no row.
    pub(crate) fn needs_none(&self) -> bool {
        self.query.plan.limit == Some(0)
    }

    /// How many rows it needs, if those are the first ones that it is given.
    pub(crate) fn first_needed(&self) -> Option<usize> {
        self.first_rows()
    }

    /// The column that the rows are sorted by, whether from the smallest on, and
    /// how many of the first ones are needed, if that is all there is to tell of
    /// the order of those that have a value there.
    pub(crate) fn sorted_by(&self) -> Option<(usize, bool, usize)> {
        let plan = &self.query.plan;
        let [SortKey { scalar, direction }] = plan.order.as_slice() else {
            return None;
        };
        let Scalar::Column(Column {
            slot: Some(Slot::Column(at)),
            ..
        }) = scalar
        else {
            return None;
        };
        // What may fail does for a row that is not needed too.
        let is_plain = self.query.grouping.is_none() && !plan.distinct && plan.never_fails();
        let limit = plan
            .limit
            .filter(|_| is_plain && direction.collation.is_none())?;
        let needed = limit.saturating_add(plan.offset);
        Some((*at, direction.ascending, needed))
    }

    /// Runs it over rows that are given in the order that they are sorted by.
    pub(crate) fn run_sorted(
        &self,
        feed: impl FnOnce(&mut RankedSink<'_>) -> Result<(), FerrousDBError>,
    ) -> Result<ResultSet, FerrousDBError> {
        let rows = self.query.plan.rows_in_order(feed)?;
        Ok(self.result(rows))
    }

    /// Runs it over rows that are handed over one at a time, each with its
    /// rank of `words` numbers. With none, they come in the order of the
    /// `FROM`. The `WHERE` was tested on them.
    pub(crate) fn run_ranked(
        &self,
        words: usize,
        late: &[usize],
        feed: impl FnOnce(&mut RankedSink<'_>) -> Result<(), FerrousDBError>,
    ) -> Result<ResultSet, FerrousDBError> {
        let plan = &self.query.plan;
        let rows = match &self.query.grouping {
            Some(grouping) => {
                let mut groups = RankedGroups::new(grouping, words, late);
                feed(&mut |row, rank, rows| {
                    groups.add_rows(row, rank, rows)?;
                    Ok(true)
                })?;
                let groups = groups.finish()?;
                plan.rows(groups.iter().map(Vec::as_slice))?
            }
            None if words == 0 && plan.order.is_empty() => plan.rows_in_order(feed)?,
            None => plan.rows_ranked(words, feed)?,
        };
        Ok(self.result(rows))
    }

    fn result(&self, rows: Vec<Vec<Option<DataType>>>) -> ResultSet {
        let columns = self.query.outputs.iter().map(|output| output.name.clone());
        ResultSet {
            columns: columns.collect(),
            rows,
        }
    }
}

impl Plan {
    fn computed(&self, row: &Row, more: usize) -> Result<Vec<Option<DataType>>, FerrousDBError> {
        let mut values = Vec::with_capacity(self.outputs.len() + more);
        for output in &self.outputs {
            values.push(output.eval(row)?.map(Cow::into_owned));
        }
        Ok(values)
    }

    /// The rows of the result of rows that come in its order.
    fn rows_in_order(
        &self,
        feed: impl FnOnce(&mut RankedSink<'_>) -> Result<(), FerrousDBError>,
    ) -> Result<Vec<Vec<Option<DataType>>>, FerrousDBError> {
        let limit = self.limit.unwrap_or(usize::MAX);
        let mut rows = Vec::new();
        if limit == 0 {
            return Ok(rows);
        }
        let mut left_out = self.offset;
        let mut seen: HashSet<Vec<Option<DataType>>> = HashSet::new();
        feed(&mut |row, _, _| {
            // Only to tell equal rows are those that are left out computed.
            if !self.distinct && left_out > 0 {
                left_out -= 1;
                return Ok(true);
            }
            let values = self.computed(row, 0)?;
            if self.distinct {
                if !seen.insert(values.clone()) {
                    return Ok(true);
                }
                if left_out > 0 {
                    left_out -= 1;
                    return Ok(true);
                }
            }
            rows.push(values);
            Ok(rows.len() < limit)
        })?;
        Ok(rows)
    }

    /// The rows of the result of rows that come with their ranks, or in the
    /// order of the `FROM` when those have no `words`.
    fn rows_ranked(
        &self,
        words: usize,
        feed: impl FnOnce(&mut RankedSink<'_>) -> Result<(), FerrousDBError>,
    ) -> Result<Vec<Vec<Option<DataType>>>, FerrousDBError> {
        let limit = self.limit.unwrap_or(usize::MAX);
        if limit == 0 && self.order.is_empty() {
            return Ok(Vec::new());
        }
        let mut kept = Ranked::new(self, words);
        feed(&mut |row, rank, _| {
            kept.offer(row, rank)?;
            Ok(true)
        })?;
        let order = kept.in_order()?;
        let mut rows = kept.rows;
        let count = self.outputs.len();
        let mut given: Vec<Vec<Option<DataType>>> = Vec::new();
        let most = limit.saturating_add(self.offset);
        let mut numbered = self.distinct.then(Numbered::new);
        for spot in order {
            if given.len() >= most {
                break;
            }
            stop::tick()?;
            let mut row = std::mem::take(&mut rows[spot.at as usize]);
            row.truncate(count);
            if let Some(numbered) = &mut numbered {
                let mut hash = Hash::new();
                for value in &row {
                    hash.value(value.as_ref());
                }
                if !numbered.of(hash.finish(), |other| given[other] == row).1 {
                    continue;
                }
            }
            given.push(row);
        }
        given.drain(..self.offset.min(given.len()));
        Ok(given)
    }
}

/// Where a row that is kept is, with the most of what it is sorted by that
/// fits in a number.
#[derive(Clone, Copy)]
struct Spot {
    /// What comes first: what has no value or has one of each type.
    class: u8,
    at: u32,
    first: u64,
}

impl Spot {
    fn compare(&self, other: &Spot) -> Ordering {
        (self.class, self.first).cmp(&(other.class, other.first))
    }
}

/// The rows of the result as they come, to be sorted.
struct Ranked<'p> {
    plan: &'p Plan,
    /// What each is computed to, with what it is sorted by that is not in it
    /// after that.
    rows: Vec<Vec<Option<DataType>>>,
    /// Where each key of the `ORDER BY` is in a row.
    keys: Vec<usize>,
    /// Those that are not in the result.
    more: Vec<&'p Scalar>,
    words: usize,
    ranks: Vec<u64>,
    /// How many came, which is the rank of those that come in order.
    came: u64,
    spots: Vec<Spot>,
    /// How many of the first ones are of use, if not all are.
    most: Option<usize>,
    /// The last of the first ones so far, if as many as that are kept.
    last: Option<Spot>,
}

impl<'p> Ranked<'p> {
    fn new(plan: &'p Plan, words: usize) -> Self {
        let mut more: Vec<&Scalar> = Vec::new();
        let mut keys = Vec::with_capacity(plan.order.len());
        for key in &plan.order {
            // What it sorts, which may be a selected text with a collation.
            let sorted = match &key.scalar {
                Scalar::Collate(inner, _) => inner,
                scalar => scalar,
            };
            let known = plan.outputs.iter().position(|output| output == sorted);
            keys.push(match known.filter(|_| !sorted.is_random()) {
                Some(at) => at,
                None => {
                    more.push(sorted);
                    plan.outputs.len() + more.len() - 1
                }
            });
        }
        // They are told as the rows come only where that computes nothing that
        // may fail, or not be the same twice, for a row that is left out.
        let steady = |key: &SortKey| key.scalar.never_fails() && key.scalar.volatile().is_none();
        let most = (plan.limit).filter(|_| !plan.distinct && plan.order.iter().all(steady));
        Ranked {
            plan,
            rows: Vec::new(),
            keys,
            more,
            words: words.max(1),
            ranks: Vec::new(),
            came: 0,
            spots: Vec::new(),
            most: most.map(|limit| limit.saturating_add(plan.offset)),
            last: None,
        }
    }

    fn rank(&self, at: u32) -> &[u64] {
        let from = at as usize * self.words;
        &self.ranks[from..from + self.words]
    }

    /// Orders two rows that are kept.
    fn compare(&self, one: &Spot, other: &Spot) -> Ordering {
        one.compare(other).then_with(|| {
            let (left, right) = (&self.rows[one.at as usize], &self.rows[other.at as usize]);
            let keys = self.plan.order.iter().zip(&self.keys);
            let orderings = keys.map(|(key, &at)| {
                let (left, right) = (left[at].as_ref(), right[at].as_ref());
                key.direction.compare(left, right)
            });
            let ordering = orderings.into_iter().find(|ordering| ordering.is_ne());
            ordering.unwrap_or_else(|| self.rank(one.at).cmp(self.rank(other.at)))
        })
    }

    /// Whether a row comes after the last of the first ones, which most do. A
    /// key is computed once, and only if the ones before it do not tell.
    #[inline]
    fn is_past(&self, row: &Row, rank: &[u64]) -> Result<bool, FerrousDBError> {
        let Some(last) = &self.last else {
            return Ok(false);
        };
        let held = &self.rows[last.at as usize];
        for (place, (key, &at)) in self.plan.order.iter().zip(&self.keys).enumerate() {
            let value = match key.scalar.simple(row) {
                Some(value) => value,
                None => key.scalar.eval(row)?,
            };
            let value = value.as_deref();
            if place == 0 {
                let ordering = key.direction.most_of(value).cmp(&(last.class, last.first));
                if ordering.is_ne() {
                    return Ok(ordering.is_gt());
                }
            }
            let ordering = key.direction.compare(value, held[at].as_ref());
            if ordering.is_ne() {
                return Ok(ordering.is_gt());
            }
        }
        Ok(rank > self.rank(last.at))
    }

    fn offer(&mut self, row: &Row, rank: &[u64]) -> Result<(), FerrousDBError> {
        let came = [self.came];
        self.came += 1;
        let rank = if rank.is_empty() { &came } else { rank };
        if self.is_past(row, rank)? {
            return Ok(());
        }
        let Ok(at) = u32::try_from(self.rows.len()) else {
            return Err(too_many());
        };
        let mut values = self.plan.computed(row, self.more.len())?;
        for key in &self.more {
            values.push(key.eval(row)?.map(Cow::into_owned));
        }
        let (class, first) = match (self.plan.order.first(), self.keys.first()) {
            (Some(key), Some(&at)) => key.direction.most_of(values[at].as_ref()),
            _ => (0, rank[0]),
        };
        self.rows.push(values);
        self.ranks.extend_from_slice(rank);
        self.spots.push(Spot { class, at, first });
        if let Some(most) = self.most {
            if self.rows.len() >= most.saturating_mul(2).max(most.saturating_add(SPARE)) {
                self.let_go(most);
            }
        }
        Ok(())
    }

    /// Keeps only the first `most` rows of those there are.
    fn let_go(&mut self, most: usize) {
        let mut spots = std::mem::take(&mut self.spots);
        if most == 0 {
            self.rows.clear();
            self.ranks.clear();
            return;
        }
        spots.select_nth_unstable_by(most - 1, |one, other| self.compare(one, other));
        spots.truncate(most);
        let mut rows = Vec::with_capacity(self.rows.len());
        let mut ranks = Vec::with_capacity(self.ranks.len());
        for (at, spot) in spots.iter_mut().enumerate() {
            rows.push(std::mem::take(&mut self.rows[spot.at as usize]));
            ranks.extend_from_slice(self.rank(spot.at));
            spot.at = at as u32;
        }
        self.last = spots.last().copied();
        (self.rows, self.ranks, self.spots) = (rows, ranks, spots);
    }

    /// The rows that are kept in their order.
    fn in_order(&mut self) -> Result<Vec<Spot>, FerrousDBError> {
        let mut spots = std::mem::take(&mut self.spots);
        stop::sort_by(&mut spots, |one, other| self.compare(one, other))?;
        Ok(spots)
    }
}

fn too_many() -> FerrousDBError {
    FerrousDBError::LimitExceeded("the statement has more rows than can be sorted".to_string())
}

impl Direction {
    /// The most of what a value is sorted by that fits in two numbers: where
    /// those are the same the values still have to be compared.
    fn most_of(&self, value: Option<&DataType>) -> (u8, u64) {
        const SIGN: u64 = 1 << 63;
        let start = |bytes: &[u8]| {
            let mut first = [0u8; 8];
            let count = bytes.len().min(8);
            first[..count].copy_from_slice(&bytes[..count]);
            u64::from_be_bytes(first)
        };
        let (class, first) = match value {
            None if self.nulls_first => return (0, 0),
            None => return (u8::MAX, 0),
            Some(DataType::Text(_)) if self.collation.is_some() => (1, 0),
            Some(DataType::Text(text)) => (1, start(text.as_bytes())),
            Some(DataType::Integer(number)) => (2, *number as u64 ^ SIGN),
            Some(DataType::Boolean(flag)) => (3, u64::from(*flag)),
            Some(DataType::Real(real)) => {
                // Those below zero are in the opposite order as bits.
                let bits = real.get().to_bits();
                (4, if bits & SIGN == 0 { bits | SIGN } else { !bits })
            }
            Some(DataType::Blob(blob)) => (5, start(blob)),
        };
        match self.ascending {
            true => (class, first),
            false => (10 - class, !first),
        }
    }
}

/// The groups of rows that come with their ranks, as [`Grouping::groups`]
/// makes them of rows that come in order.
pub(super) struct RankedGroups<'g> {
    grouping: &'g Grouping,
    /// The columns that are the keys, if all of them are columns.
    columns: Option<Vec<usize>>,
    /// The keys of the row that is being added, if not.
    key: Vec<Option<DataType>>,
    numbered: Numbered,
    /// What the groups have for keys and the totals of each, one group after
    /// the other.
    keys: Vec<Option<DataType>>,
    totals: Vec<Total<'g>>,
    words: usize,
    /// The lowest rank of the rows of each group.
    ranks: Vec<u64>,
    /// The group of the last row, which the next one is most often of too where
    /// they come in the order of an index, or of what they were added by.
    last: usize,
    /// How many rows in a row were of another group than the one before. After
    /// [`STRANGERS`] they are not compared with it any more.
    strangers: u32,
    /// The aggregates that take the rows in order, once all are there.
    late: Vec<usize>,
    /// The others.
    early: Vec<usize>,
    waiting: Waiting,
}

/// What the aggregates that take the rows in order are computed on.
#[derive(Default)]
struct Waiting {
    ranks: Vec<u64>,
    groups: Vec<u32>,
    /// A value for each of those aggregates, for each row.
    values: Vec<Option<DataType>>,
}

impl<'g> RankedGroups<'g> {
    pub(super) fn new(grouping: &'g Grouping, words: usize, late: &[usize]) -> Self {
        let column = |key: &Scalar| match key {
            Scalar::Column(Column {
                slot: Some(Slot::Column(at)),
                ..
            }) => Some(*at),
            _ => None,
        };
        // Those that come in order are added as they come.
        let late = if words == 0 { &[] } else { late };
        let all = 0..grouping.aggregates.len();
        let mut groups = RankedGroups {
            grouping,
            columns: grouping.keys.iter().map(column).collect(),
            key: Vec::new(),
            numbered: Numbered::new(),
            keys: Vec::new(),
            totals: Vec::new(),
            words,
            ranks: Vec::new(),
            last: 0,
            strangers: 0,
            late: late.to_vec(),
            early: all.filter(|at| !late.contains(at)).collect(),
            waiting: Waiting::default(),
        };
        if grouping.keys.is_empty() {
            // Without keys all rows are one group, even when there are none.
            groups.numbered.of(0, |_| true);
            groups.add_totals();
            groups.ranks.resize(words, 0);
        }
        groups
    }

    fn add_totals(&mut self) {
        self.totals
            .extend(self.grouping.aggregates.iter().map(Total::new));
    }

    /// The group of a row, and whether it is a new one.
    #[inline]
    fn group_of(&mut self, row: &Row) -> Result<(usize, bool), FerrousDBError> {
        let count = self.grouping.keys.len();
        let mut hash = Hash::new();
        let keys = &mut self.keys;
        if let Some(columns) = &self.columns {
            let is_of = |keys: &[Option<DataType>], group: usize| {
                let held = &keys[group * count..][..count];
                let mut both = columns.iter().zip(held);
                both.all(|(&at, held)| row.get(at) == held.as_ref())
            };
            if self.strangers < STRANGERS && !keys.is_empty() {
                if is_of(keys, self.last) {
                    self.strangers = 0;
                    return Ok((self.last, false));
                }
                self.strangers += 1;
            }
            for &at in columns {
                hash.value(row.get(at));
            }
            let (group, is_new) = (self.numbered).of(hash.finish(), |group| is_of(keys, group));
            if is_new {
                keys.extend(columns.iter().map(|&at| row.get(at).cloned()));
            }
            self.last = group;
            return Ok((group, is_new));
        }
        self.key.clear();
        for key in &self.grouping.keys {
            let value = key.eval(row)?.map(Cow::into_owned);
            hash.value(value.as_ref());
            self.key.push(value);
        }
        let key = &mut self.key;
        let (group, is_new) = self.numbered.of(hash.finish(), |group| {
            keys[group * count..][..count] == key[..]
        });
        if is_new {
            keys.append(key);
        }
        Ok((group, is_new))
    }

    #[inline]
    pub(super) fn add(&mut self, row: &Row, rank: &[u64]) -> Result<(), FerrousDBError> {
        self.add_rows(row, rank, 1)
    }

    /// Adds a row that stands for as many as `rows`, which are more than one
    /// only where they are counted and nothing else.
    #[inline]
    fn add_rows(&mut self, row: &Row, rank: &[u64], rows: u64) -> Result<(), FerrousDBError> {
        let mut group = 0;
        if !self.grouping.keys.is_empty() {
            let is_new;
            (group, is_new) = self.group_of(row)?;
            if is_new {
                self.add_totals();
                self.ranks.extend_from_slice(rank);
            } else if self.words > 0 {
                let held = &mut self.ranks[group * self.words..][..self.words];
                if *rank < *held {
                    held.copy_from_slice(rank);
                }
            }
        }
        let aggregates = self.grouping.aggregates.len();
        let totals = &mut self.totals[group * aggregates..][..aggregates];
        if rows != 1 {
            for total in totals {
                total.add_rows(rows);
            }
            return Ok(());
        }
        if self.late.is_empty() {
            for total in totals {
                total.add_owned(row)?;
            }
        } else {
            for &at in &self.early {
                totals[at].add_owned(row)?;
            }
            let Ok(group) = u32::try_from(group) else {
                return Err(too_many());
            };
            self.waiting.ranks.extend_from_slice(rank);
            self.waiting.groups.push(group);
            for &at in &self.late {
                let value = self.grouping.aggregates[at].value(row)?;
                self.waiting.values.push(value.map(Cow::into_owned));
            }
        }
        Ok(())
    }

    /// The places of some ranks in their order.
    fn in_order(ranks: &[u64], words: usize) -> Result<Vec<(u64, u32)>, FerrousDBError> {
        let rows = ranks.chunks_exact(words).enumerate();
        let mut order: Vec<(u64, u32)> = rows.map(|(at, rank)| (rank[0], at as u32)).collect();
        match words {
            1 => stop::sort_by(&mut order, |one, other| one.cmp(other))?,
            _ => {
                let rank = |at: u32| &ranks[at as usize * words..][..words];
                stop::sort_by(&mut order, |one, other| rank(one.1).cmp(rank(other.1)))?;
            }
        }
        Ok(order)
    }

    /// The groups that are kept, in the order of their first rows.
    pub(super) fn finish(mut self) -> Result<Vec<Group<'g>>, FerrousDBError> {
        let count = self.grouping.keys.len();
        let aggregates = self.grouping.aggregates.len();
        if !self.late.is_empty() {
            let late = self.late.len();
            for (_, row) in Self::in_order(&self.waiting.ranks, self.words)? {
                stop::tick()?;
                let group = self.waiting.groups[row as usize] as usize;
                let values = &mut self.waiting.values[row as usize * late..][..late];
                for (&at, value) in self.late.iter().zip(values) {
                    if let Some(value) = value.take() {
                        self.totals[group * aggregates + at].add_value(Cow::Owned(value))?;
                    }
                }
            }
        }
        let mut groups: Vec<Group<'g>> = Vec::with_capacity(self.numbered.len());
        let mut keys = self.keys.into_iter();
        let mut totals = self.totals.into_iter();
        for _ in 0..self.numbered.len() {
            let mut group = Group::with_capacity(count + aggregates);
            group.extend(keys.by_ref().take(count).map(|key| key.map(Cow::Owned)));
            for total in totals.by_ref().take(aggregates) {
                group.push(total.finish()?);
            }
            groups.push(group);
        }
        if self.words > 0 && groups.len() > 1 {
            let order = Self::in_order(&self.ranks, self.words)?;
            let sorted = order.into_iter();
            groups = sorted
                .map(|(_, at)| std::mem::take(&mut groups[at as usize]))
                .collect();
        }
        let Some(filter) = &self.grouping.filter else {
            return Ok(groups);
        };
        let mut kept = Vec::with_capacity(groups.len());
        for group in groups {
            if filter.matches(group.as_slice())? {
                kept.push(group);
            }
        }
        Ok(kept)
    }
}
