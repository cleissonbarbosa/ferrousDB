//! The rows of a new table, from what a query gives or from another table.

use std::ops::Range;

use ferrous_storage::{
    record::{
        get_uvarint, put_record_value, put_uvarint, skip_record_value, zigzag_decode, ValueRef,
        REC_BLOB, REC_FALSE, REC_INT, REC_NULL, REC_REAL, REC_TEXT, REC_TRUE,
    },
    PageReader, StorageError, TableLoad, TableScan,
};

use super::{
    numbers::{self, Number},
    Type,
};
use crate::core::{
    condition::Condition,
    error_handling::FerrousDBError,
    paged::{decode_table_row_into, lent_value, TableMeta},
    row::{DataType, Real, Row, Slot},
    scalar::{check_length, Column, Operator, Scalar},
    stop,
};

/// The rows of the new table, in the leaves of its tree.
pub(super) struct NewRows {
    /// Those that nothing has told yet are told by the first value.
    pub(super) types: Vec<Option<Type>>,
    pub(super) load: TableLoad,
    record: Vec<u8>,
}

/// What is made of each row of a table that `filter` is true of.
pub(super) struct RowByRow<'c> {
    pub(super) table: &'c TableMeta,
    pub(super) filter: Option<Condition>,
    pub(super) values: Vec<Scalar>,
}

/// Whether all the values were of the type of their column.
pub(super) type Kept = bool;

impl NewRows {
    pub(super) fn new<R: PageReader>(reader: &R, types: Vec<Option<Type>>) -> Self {
        Self {
            types,
            load: TableLoad::new(reader),
            record: Vec::new(),
        }
    }

    fn start_row(&mut self) {
        self.record.clear();
        put_uvarint(&mut self.record, self.types.len() as u64);
    }

    #[inline]
    fn put(&mut self, at: usize, value: ValueRef<'_>) -> Kept {
        let is = &mut self.types[at];
        if is.is_none() {
            *is = Type::of(value);
        }
        match is.map_or(Some(value), |is| is.keeps(value)) {
            Some(value) => put_record_value(&mut self.record, value),
            None => return false,
        }
        true
    }

    fn end_row(&mut self) -> Result<(), FerrousDBError> {
        let id = self.load.rows() as i64 + 1;
        Ok(self.load.push(id, &self.record)?)
    }

    pub(super) fn add_all(
        &mut self,
        rows: Vec<Vec<Option<DataType>>>,
    ) -> Result<Kept, FerrousDBError> {
        for row in rows {
            stop::tick()?;
            self.start_row();
            for (at, value) in row.iter().enumerate() {
                if !self.put(at, lent_value(value.as_ref())) {
                    return Ok(false);
                }
            }
            self.end_row()?;
        }
        Ok(true)
    }

    pub(super) fn add_of_table<R: PageReader>(
        &mut self,
        reader: &R,
        part: &RowByRow<'_>,
    ) -> Result<Kept, FerrousDBError> {
        let RowByRow {
            table,
            filter,
            values,
        } = part;
        let quick = filter.as_ref().and_then(Condition::quick);
        // What the stored bytes do not tell of the WHERE.
        let told = quick.as_ref().is_some_and(|quick| quick.complete);
        let filter = filter.as_ref().filter(|_| !told);
        let compares = filter.is_some_and(numbers::is_compared);

        let steps = self.steps(table, values);
        // The columns that the WHERE is tested on, and those that are read to
        // compute something.
        let tested = filter.map_or_else(Vec::new, |filter| {
            let mut columns = Vec::new();
            filter.visit(&mut |scalar| columns.extend(stored_column(scalar)));
            columns
        });
        let mut read = Vec::new();
        let mut needed = Vec::new();
        for step in &steps {
            if let Step::Computed { columns, how, .. } = step {
                needed.extend_from_slice(columns);
                if matches!(how, How::Other) {
                    read.extend(columns);
                }
            }
        }
        read.sort_unstable();
        read.dedup();
        let end_of = |columns: &[usize]| columns.iter().max().map_or(0, |last| last + 1);
        let to_test = end_of(&tested);
        let mut fields = Fields::of(&steps, &self.types, to_test.max(end_of(&needed)));
        // Whether a row of the new table is stored as the one that it is of.
        let all = 0..table.schema.len();
        let same = matches!(&steps[..], [Step::Stored { columns, .. }] if *columns == all);

        let mut row = Row {
            id: 0,
            values: vec![None; table.schema.len()],
        };
        let mut scan = TableScan::new(reader, table.root_page)?;
        while let Some((id, record)) = scan.next()? {
            if quick.as_ref().is_some_and(|quick| !quick.may_hold(record)) {
                continue;
            }
            row.id = id;
            let mut found = fields.start(record);
            if let Some(filter) = filter {
                found = found.and_then(|()| fields.find(record, to_test));
                if found.is_ok() {
                    let stored = Stored {
                        record,
                        fields: &fields,
                    };
                    let holds = match compares {
                        true => numbers::holds(filter, stored),
                        false => None,
                    };
                    let holds = match holds {
                        Some(holds) => holds,
                        None => {
                            fields.read(record, &tested, &mut row)?;
                            filter.matches(&row)?
                        }
                    };
                    if !holds {
                        continue;
                    }
                }
            }
            match found.and_then(|()| fields.find(record, fields.may_be.len())) {
                Ok(()) => {}
                Err(NotFound::Other) => return Ok(false),
                Err(NotFound::Damaged) => {
                    // Reading all of it says what is wrong with it.
                    decode_table_row_into(table, id, record, None, None, &mut row)?;
                    return Err(corrupt("truncated record column"));
                }
            }
            if same && fields.are_all(record) {
                self.load.push(self.load.rows() as i64 + 1, record)?;
                continue;
            }
            fields.read(record, &read, &mut row)?;
            self.start_row();
            for step in &steps {
                match step {
                    Step::Stored { columns, .. } => {
                        let stored = &record[fields.bytes_of(columns)];
                        self.record.extend_from_slice(stored);
                    }
                    Step::Computed {
                        at,
                        value,
                        columns,
                        how,
                    } => {
                        let stored = Stored {
                            record,
                            fields: &fields,
                        };
                        let kept = match self.put_simple(*at, value, how, stored) {
                            Some(kept) => kept,
                            None => {
                                if !matches!(how, How::Other) {
                                    fields.read(record, columns, &mut row)?;
                                }
                                self.put(*at, lent_value(value.eval(&row)?.as_deref()))
                            }
                        };
                        if !kept {
                            return Ok(false);
                        }
                    }
                }
            }
            self.end_row()?;
        }
        Ok(true)
    }

    /// Adds what is computed of numbers or texts alone, or says that it is
    /// not so for this row.
    #[inline]
    fn put_simple(&mut self, at: usize, value: &Scalar, how: &How, stored: Stored) -> Option<Kept> {
        match (how, value) {
            (How::Number, value) => Some(match numbers::computed(value, stored)? {
                Number::Integer(number) => self.put(at, ValueRef::Integer(number)),
                Number::Real(number) => self.put(at, ValueRef::Real(number.get())),
            }),
            (How::Joined, Scalar::Chain(first, links)) if self.types[at] == Some(Type::Text) => {
                let parts =
                    || std::iter::once(&**first).chain(links.iter().map(|(_, right)| right));
                let mut length = 0;
                for part in parts() {
                    length += stored.text(part)?.len();
                }
                check_length("||", length).ok()?;
                self.record.push(REC_TEXT);
                put_uvarint(&mut self.record, length as u64);
                for part in parts() {
                    self.record.extend_from_slice(stored.text(part)?);
                }
                Some(true)
            }
            _ => None,
        }
    }

    /// How a row is made of one of `table`, with as few steps as there can be.
    fn steps<'s>(&self, table: &TableMeta, values: &'s [Scalar]) -> Vec<Step<'s>> {
        let mut steps: Vec<Step<'s>> = Vec::with_capacity(values.len());
        for (at, value) in values.iter().enumerate() {
            let as_it_is = |column: &usize| {
                let is = Type::named(&table.schema[*column].data_type);
                is.is_some() && is == self.types[at]
            };
            match (stored_column(value).filter(as_it_is), steps.last_mut()) {
                (Some(column), Some(Step::Stored { columns, .. })) if columns.end == column => {
                    columns.end += 1;
                }
                (Some(column), _) => steps.push(Step::Stored {
                    at,
                    columns: column..column + 1,
                }),
                (None, _) => steps.push(Step::Computed {
                    at,
                    value,
                    columns: columns_of(value),
                    how: How::of(value),
                }),
            }
        }
        steps
    }
}

/// How some values of a row are made, which are at `at` of it.
enum Step<'s> {
    /// They are those of these columns, one after the other, as they are stored.
    Stored { at: usize, columns: Range<usize> },
    Computed {
        at: usize,
        value: &'s Scalar,
        /// Those that it is computed of.
        columns: Vec<usize>,
        how: How,
    },
}

/// How a value is computed: of what is stored, or by [`Scalar::eval`], which
/// also tells what the others do not.
enum How {
    /// A number, of numbers.
    Number,
    /// Texts that are joined by `||`.
    Joined,
    Other,
}

impl How {
    fn of(value: &Scalar) -> Self {
        let joins = |links: &[(Operator, Scalar)]| {
            let simple = |right: &Scalar| matches!(right, Scalar::Column(_) | Scalar::Value(_));
            let mut links = links.iter();
            links.all(|(operator, right)| *operator == Operator::Concatenate && simple(right))
        };
        match value {
            value if numbers::is_computed(value) => Self::Number,
            Scalar::Chain(first, links)
                if matches!(**first, Scalar::Column(_) | Scalar::Value(_)) && joins(links) =>
            {
                Self::Joined
            }
            _ => Self::Other,
        }
    }
}

fn corrupt(what: &str) -> FerrousDBError {
    StorageError::Corrupt(what.into()).into()
}

/// The columns that `scalar` is computed of.
fn columns_of(scalar: &Scalar) -> Vec<usize> {
    let mut columns = Vec::new();
    scalar.visit(&mut |scalar| columns.extend(stored_column(scalar)));
    columns
}

/// The column that is all there is of `scalar`.
fn stored_column(scalar: &Scalar) -> Option<usize> {
    match scalar {
        Scalar::Column(Column {
            slot: Some(Slot::Column(at)),
            ..
        }) => Some(*at),
        _ => None,
    }
}

/// Where the fields of a record are, up to the last one that is looked for.
struct Fields {
    /// What each may be, as a bit for each of the tags.
    may_be: Vec<u8>,
    /// Where each starts, and then where the last of them ends, of those that
    /// were found.
    starts: Vec<usize>,
    found: usize,
    /// How many the record has.
    count: u64,
}

enum NotFound {
    /// A field has a value that its column does not take.
    Other,
    /// It is not a record with so many fields.
    Damaged,
}

impl Fields {
    /// The first `least` fields, and those that `steps` store as they are in
    /// columns of `types`.
    fn of(steps: &[Step<'_>], types: &[Option<Type>], least: usize) -> Self {
        let bits = |tags: &[u8]| tags.iter().fold(1 << REC_NULL, |bits, tag| bits | 1 << tag);
        let mut may_be: Vec<u8> = vec![u8::MAX; least];
        for step in steps {
            let Step::Stored { at, columns } = step else {
                continue;
            };
            if may_be.len() < columns.end {
                may_be.resize(columns.end, u8::MAX);
            }
            for (is, column) in types[*at..].iter().zip(columns.clone()) {
                may_be[column] &= match is {
                    Some(Type::Integer) => bits(&[REC_INT]),
                    Some(Type::Text) => bits(&[REC_TEXT]),
                    Some(Type::Real) => bits(&[REC_REAL]),
                    Some(Type::Blob) => bits(&[REC_BLOB]),
                    Some(Type::Boolean) => bits(&[REC_FALSE, REC_TRUE]),
                    None => bits(&[]),
                };
            }
        }
        Self {
            starts: vec![0; may_be.len() + 1],
            may_be,
            found: 0,
            count: 0,
        }
    }

    /// Goes to another record.
    #[inline]
    fn start(&mut self, record: &[u8]) -> Result<(), NotFound> {
        self.found = 0;
        self.starts[0] = 0;
        match get_uvarint(record, &mut self.starts[0]) {
            Ok(count) if count >= self.may_be.len() as u64 => self.count = count,
            _ => return Err(NotFound::Damaged),
        }
        Ok(())
    }

    /// Finds the fields before the one at `end`.
    #[inline]
    fn find(&mut self, record: &[u8], end: usize) -> Result<(), NotFound> {
        let mut at = self.starts[self.found];
        while self.found < end {
            let tag = *record.get(at).ok_or(NotFound::Damaged)?;
            at += 1;
            skip_record_value(tag, record, &mut at).map_err(|_| NotFound::Damaged)?;
            // There is no tag from 8 on: it would not have been skipped.
            if self.may_be[self.found] & 1 << tag == 0 {
                return Err(NotFound::Other);
            }
            self.found += 1;
            self.starts[self.found] = at;
        }
        Ok(())
    }

    /// Whether those that were found are all that the record has.
    #[inline]
    fn are_all(&self, record: &[u8]) -> bool {
        self.count == self.found as u64 && self.starts[self.found] == record.len()
    }

    /// Puts the values of some of those that were found in `row`, whose
    /// buffers are used again.
    fn read(&self, record: &[u8], columns: &[usize], row: &mut Row) -> Result<(), FerrousDBError> {
        let stored = Stored {
            record,
            fields: self,
        };
        for &column in columns {
            let slot = &mut row.values[column];
            *slot = match stored.field(column) {
                [REC_NULL] => None,
                [REC_FALSE] => Some(DataType::Boolean(false)),
                [REC_TRUE] => Some(DataType::Boolean(true)),
                [REC_TEXT, ..] => {
                    let text = stored
                        .bytes(column)
                        .and_then(|text| str::from_utf8(text).ok());
                    let text = text.ok_or_else(|| corrupt("invalid UTF-8 in text value"))?;
                    match slot {
                        Some(DataType::Text(held)) => {
                            held.clear();
                            held.push_str(text);
                            continue;
                        }
                        _ => Some(DataType::Text(text.to_string())),
                    }
                }
                [REC_BLOB, ..] => stored
                    .bytes(column)
                    .map(|bytes| DataType::Blob(bytes.into())),
                _ => match stored.number(column) {
                    Some(Number::Integer(number)) => Some(DataType::Integer(number)),
                    Some(Number::Real(number)) => Some(DataType::Real(number)),
                    None => return Err(corrupt("a value that is no number")),
                },
            };
        }
        Ok(())
    }

    #[inline]
    fn bytes_of(&self, columns: &Range<usize>) -> Range<usize> {
        self.starts[columns.start]..self.starts[columns.end]
    }
}

/// A record whose fields were found, as far as they are asked for.
#[derive(Clone, Copy)]
pub(super) struct Stored<'r> {
    record: &'r [u8],
    fields: &'r Fields,
}

impl<'r> Stored<'r> {
    #[inline]
    fn field(self, column: usize) -> &'r [u8] {
        &self.record[self.fields.bytes_of(&(column..column + 1))]
    }

    /// The number that a column has, if it has one.
    #[inline]
    pub(super) fn number(self, column: usize) -> Option<Number> {
        let field = self.field(column);
        match *field.first()? {
            REC_INT => {
                let number = get_uvarint(field, &mut 1).ok()?;
                Some(Number::Integer(zigzag_decode(number)))
            }
            REC_REAL => {
                let real = f64::from_le_bytes(field[1..].try_into().ok()?);
                Real::new(real).map(Number::Real)
            }
            _ => None,
        }
    }

    /// The bytes of the text or the BLOB that a column has.
    #[inline]
    fn bytes(self, column: usize) -> Option<&'r [u8]> {
        let field = self.field(column);
        let mut at = 1;
        get_uvarint(field, &mut at).ok()?;
        field.get(at..)
    }

    /// The bytes of the text that `scalar` is, if it is a text.
    #[inline]
    fn text(self, scalar: &'r Scalar) -> Option<&'r [u8]> {
        if let Scalar::Value(DataType::Text(text)) = scalar {
            return Some(text.as_bytes());
        }
        let column = stored_column(scalar)?;
        match self.field(column).first() {
            Some(&REC_TEXT) => self.bytes(column),
            _ => None,
        }
    }
}
