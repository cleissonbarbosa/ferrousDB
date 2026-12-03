//! What is in a database file.
//!
//! Numbers of a fixed size are little endian. A *count* is a LEB128 number, in
//! the fewest bytes it fits. A *text* is the count of its bytes and then the
//! bytes, in UTF-8.
//!
//! The file starts with 32 bytes:
//!
//! | At | Bytes | What |
//! |---:|---:|---|
//! | 0 | 8 | [`MAGIC`] |
//! | 8 | 4 | [`VERSION`] |
//! | 12 | 4 | Reserved: zero |
//! | 16 | 8 | Bytes in the file |
//! | 24 | 4 | Sections in the file |
//! | 28 | 4 | CRC-32 of the 28 bytes before |
//!
//! Then come the sections, those of a kind after those of the kinds before and
//! by name. Equal databases are therefore equal files. A
//! section is its kind (1 byte), how many bytes its contents have (8), the
//! CRC-32 of the kind, of that number and of the contents (4), and the
//! contents:
//!
//! - Table (1): the name (text), the id of the next row (count), how many
//!   columns and each of them, how many rows and each of them.
//!   - A column: the name (text), the type (1 byte: 1 `INTEGER`, 2 `TEXT`,
//!     3 `BOOLEAN`, 4 `REAL`, 5 `BLOB`), how many constraints and each of them
//!     (1 byte: 1 `NOT NULL`, 2 `UNIQUE`, 3 `PRIMARY KEY`, 4 `REFERENCES`, with
//!     the table and the column, 5 `CHECK`, with the condition, 6 `DEFAULT`,
//!     with the value, which is of the type of the column, 7 `GENERATED`, with
//!     the expression the values of the column are computed from (text). The
//!     rows have those values like any others: they are not computed when the
//!     file is read), 8 `DEFAULT`, with the expression that computes the value
//!     for each row (text), 9 `GENERATED` that is `VIRTUAL`, with the expression
//!     (text), 10 `REFERENCES` that does something, with the table and the
//!     column (texts), and what it does when they are deleted and when they are
//!     updated (1 byte each: 0 refuses, 1 `CASCADE`, 2 `SET NULL`)).
//!   - A row: how much greater its id is than that of the row before, or than
//!     zero (count), and a value for each column but the virtual ones, which
//!     are computed when the file is read.
//!   - A value: what it is (1 byte) and then the value: 0 `NULL`; 1 an integer,
//!     as a count, zigzag; 2 a text; 3 false; 4 true; 5 a real, 8 bytes, IEEE
//!     754; 6 a blob, the count of its bytes and the bytes.
//! - Index on one column, in ascending order and of all the rows (2): the name,
//!   the table and the column (texts), and the kind (1 byte: 1 `BTREE`, 2
//!   `HASH`). The entries are made when it is read.
//! - View (3): the name (text), how many column names and each of them, and the
//!   `SELECT` (text).
//! - Constraints of a table (4): the name of the table (text), how many and each
//!   of them: its name (text, empty without one) and what it is (1 byte: 1
//!   `UNIQUE`, with how many columns and the name of each, 2 `CHECK`, with the
//!   condition, 3 `FOREIGN KEY`, with the column (text) and what it points to, as
//!   in 10 above). A table without any has no such section.
//! - Any other index (5): the name and the table (texts), the kind (1 byte, as
//!   above), how many keys and each of them (1 byte: 0 a column, 1 a column in
//!   descending order, 2 an expression, 3 an expression in descending order, and
//!   then the column or the expression, as text), and the condition for the rows
//!   it is of (text, empty if it is of all).
//! - Trigger (6): the name and the table (texts), what it is fired by (1 byte: 1
//!   `INSERT`, 2 `UPDATE`, 3 `DELETE`), how many columns that is of and each of
//!   them (texts, only of `UPDATE`, none if it is of any), how many statements
//!   and each of them (texts), and the condition (text, empty without one).
//!
//! What a reader does not know, be it a version, a kind or a type, is refused:
//! to leave it out would be to lose it when the file is written again.

use std::{collections::HashMap, fmt};

use super::{
    db::FerrousDB,
    error_handling::FerrousDBError,
    generated::Generated,
    index::{Index, IndexKey, IndexType, IndexedValue},
    row::{DataType, Real, Row},
    table::{
        canonical_type, Action, ColumnSchema, Constraint, Reference, Table, TableConstraint,
        TableRule,
    },
    trigger::{Trigger, TriggerEvent},
    view::View,
};

/// Not text, and changed by whatever changes the ends of lines.
pub(super) const MAGIC: [u8; 8] = *b"\x89FeDB\r\n\x1a";
pub(super) const VERSION: u32 = 1;

const HEADER_BYTES: usize = 32;
const SECTION_HEADER_BYTES: usize = 13;

/// The types of columns, each at the number it is written as.
const TYPES: [&str; 6] = ["", "INTEGER", "TEXT", "BOOLEAN", "REAL", "BLOB"];

/// Why a file cannot be read.
#[derive(Debug, PartialEq)]
pub(super) enum Unreadable {
    /// It is not a database.
    NotADatabase,
    /// It was written by a program that knows more than this one.
    Newer(u32),
    Damaged(String),
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unreadable::NotADatabase => f.write_str("it does not start as one"),
            Unreadable::Newer(version) => write!(f, "its format is {version}"),
            Unreadable::Damaged(how) => f.write_str(how),
        }
    }
}

fn damaged<T>(how: impl Into<String>) -> Result<T, Unreadable> {
    Err(Unreadable::Damaged(how.into()))
}

/// The contents of the file of a database. It fails if the database has what
/// statements never put in one.
pub(super) fn encode(db: &FerrousDB) -> Result<Vec<u8>, FerrousDBError> {
    let mut sections: Vec<(u8, Vec<u8>)> = Vec::new();
    for (name, table) in by_name(&db.tables) {
        sections.push((1, table_contents(name, table)?));
    }
    for (name, index) in by_name(&db.indexes) {
        let Some(column) = plain_column(index) else {
            continue;
        };
        let mut out = Vec::new();
        for text in [name, index.table_name(), column] {
            put_text(&mut out, text);
        }
        out.push(kind_of(index));
        sections.push((2, out));
    }
    for (name, view) in by_name(&db.views) {
        let mut out = Vec::new();
        put_text(&mut out, name);
        put_count(&mut out, view.columns.len() as u64);
        for column in &view.columns {
            put_text(&mut out, column);
        }
        put_text(&mut out, &view.query);
        sections.push((3, out));
    }

    for (name, table) in by_name(&db.tables) {
        if table.constraints.is_empty() {
            continue;
        }
        let mut out = Vec::new();
        put_text(&mut out, name);
        put_count(&mut out, table.constraints.len() as u64);
        for constraint in &table.constraints {
            put_text(&mut out, constraint.name.as_deref().unwrap_or_default());
            match &constraint.rule {
                TableRule::Unique(columns) => {
                    out.push(1);
                    put_count(&mut out, columns.len() as u64);
                    for column in columns {
                        put_text(&mut out, column);
                    }
                }
                TableRule::Check(condition) => {
                    out.push(2);
                    put_text(&mut out, condition);
                }
                TableRule::ForeignKey(column, to) => {
                    out.push(3);
                    put_text(&mut out, column);
                    put_reference(&mut out, to);
                }
            }
        }
        sections.push((4, out));
    }
    for (name, index) in by_name(&db.indexes) {
        if plain_column(index).is_some() {
            continue;
        }
        let mut out = Vec::new();
        put_text(&mut out, name);
        put_text(&mut out, index.table_name());
        out.push(kind_of(index));
        put_count(&mut out, index.keys().len() as u64);
        for key in index.keys() {
            let (kind, text) = match &key.on {
                IndexedValue::Column(name) => (0, name),
                IndexedValue::Expression(text) => (2, text),
            };
            out.push(kind + u8::from(key.descending));
            put_text(&mut out, text);
        }
        put_text(&mut out, index.condition().unwrap_or_default());
        sections.push((5, out));
    }
    for (name, trigger) in by_name(&db.triggers) {
        let mut out = Vec::new();
        put_text(&mut out, name);
        put_text(&mut out, &trigger.table);
        let (kind, columns) = match &trigger.event {
            TriggerEvent::Insert => (1, &[][..]),
            TriggerEvent::Update(columns) => (2, columns.as_slice()),
            TriggerEvent::Delete => (3, &[][..]),
        };
        out.push(kind);
        for texts in [columns, trigger.body.as_slice()] {
            put_count(&mut out, texts.len() as u64);
            for text in texts {
                put_text(&mut out, text);
            }
        }
        put_text(&mut out, trigger.condition.as_deref().unwrap_or_default());
        sections.push((6, out));
    }

    let contents: usize = sections.iter().map(|(_, contents)| contents.len()).sum();
    let length = HEADER_BYTES + SECTION_HEADER_BYTES * sections.len() + contents;
    let count = u32::try_from(sections.len())
        .map_err(|_| wrong("There are too many tables, indexes, views and triggers"))?;
    let crc = Crc::new();
    let mut out = Vec::with_capacity(length);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&(length as u64).to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    let sum = crc.of(&[&out]);
    out.extend_from_slice(&sum.to_le_bytes());
    for (kind, contents) in sections {
        let head = section_head(kind, contents.len());
        out.extend_from_slice(&head);
        out.extend_from_slice(&crc.of(&[&head, &contents]).to_le_bytes());
        out.extend_from_slice(&contents);
    }
    Ok(out)
}

fn by_name<T>(all: &HashMap<String, T>) -> Vec<(&str, &T)> {
    let mut all: Vec<(&str, &T)> = all.iter().map(|(name, one)| (name.as_str(), one)).collect();
    all.sort_unstable_by_key(|(name, _)| *name);
    all
}

fn section_head(kind: u8, length: usize) -> [u8; 9] {
    let mut head = [kind; 9];
    head[1..].copy_from_slice(&(length as u64).to_le_bytes());
    head
}

fn wrong(what: impl Into<String>) -> FerrousDBError {
    FerrousDBError::ParseError(what.into())
}

fn table_contents(name: &str, table: &Table) -> Result<Vec<u8>, FerrousDBError> {
    let mut out = Vec::new();
    put_text(&mut out, name);
    put_count(&mut out, id(table.next_id, name)?);
    put_count(&mut out, table.schema.len() as u64);
    for column in &table.schema {
        put_text(&mut out, &column.name);
        let stored = canonical_type(&column.data_type);
        let kind = TYPES.iter().position(|one| Some(*one) == stored);
        let kind = kind.ok_or_else(|| FerrousDBError::UnsupportedType(column.data_type.clone()))?;
        out.push(kind as u8);
        put_count(&mut out, column.constraints.len() as u64);
        for constraint in &column.constraints {
            match constraint {
                Constraint::NotNull => out.push(1),
                Constraint::Unique => out.push(2),
                Constraint::PrimaryKey => out.push(3),
                // Those that do no more than the first ones did are written
                // as they were.
                Constraint::ForeignKey(to) if is_plain(to) => {
                    out.push(4);
                    put_text(&mut out, &to.table);
                    put_text(&mut out, &to.column);
                }
                Constraint::ForeignKey(to) => {
                    out.push(10);
                    put_reference(&mut out, to);
                }
                Constraint::Check(condition) => {
                    out.push(5);
                    put_text(&mut out, condition);
                }
                Constraint::Default(value) => {
                    if stored != Some(value.get_type()) {
                        return Err(FerrousDBError::TypeMismatch(column.name.clone()));
                    }
                    out.push(6);
                    put_value(&mut out, Some(value));
                }
                Constraint::Generated(expression) => {
                    out.push(7);
                    put_text(&mut out, expression);
                }
                Constraint::DefaultExpression(expression) => {
                    out.push(8);
                    put_text(&mut out, expression);
                }
                Constraint::Virtual(expression) => {
                    out.push(9);
                    put_text(&mut out, expression);
                }
            }
        }
    }
    put_count(&mut out, table.rows.len() as u64);
    let columns = table.schema.iter();
    let virtuals: Vec<bool> = columns.map(ColumnSchema::is_virtual).collect();
    let mut before = 0;
    for row in &table.rows {
        let id = id(row.id, name)?;
        if row.id >= table.next_id || id <= before || row.values.len() != table.schema.len() {
            return Err(wrong(format!(
                "The row of '{name}' with the id {} is not one that can be saved",
                row.id
            )));
        }
        put_count(&mut out, id - before);
        before = id;
        for (value, is_virtual) in row.values.iter().zip(&virtuals) {
            if !is_virtual {
                put_value(&mut out, value.as_ref());
            }
        }
    }
    Ok(out)
}

fn id(id: i64, table: &str) -> Result<u64, FerrousDBError> {
    u64::try_from(id).map_err(|_| wrong(format!("Table '{table}' has a negative id")))
}

/// The column that an index is on, if that is all there is to it.
fn plain_column(index: &Index) -> Option<&str> {
    index.column_name().filter(|_| !index.keys()[0].descending)
}

fn kind_of(index: &Index) -> u8 {
    match index.index_type() {
        IndexType::BTree => 1,
        IndexType::Hash => 2,
    }
}

fn is_plain(to: &Reference) -> bool {
    to.on_delete == Action::Refuse && to.on_update == Action::Refuse
}

fn put_reference(out: &mut Vec<u8>, to: &Reference) {
    put_text(out, &to.table);
    put_text(out, &to.column);
    for action in [to.on_delete, to.on_update] {
        out.push(match action {
            Action::Refuse => 0,
            Action::Cascade => 1,
            Action::SetNull => 2,
        });
    }
}

fn put_count(out: &mut Vec<u8>, mut count: u64) {
    while count >= 0x80 {
        out.push(count as u8 | 0x80);
        count >>= 7;
    }
    out.push(count as u8);
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    put_bytes(out, text.as_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_count(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn put_value(out: &mut Vec<u8>, value: Option<&DataType>) {
    match value {
        None => out.push(0),
        Some(DataType::Integer(number)) => {
            out.push(1);
            put_count(out, ((number << 1) ^ (number >> 63)) as u64);
        }
        Some(DataType::Text(text)) => {
            out.push(2);
            put_text(out, text);
        }
        Some(DataType::Boolean(false)) => out.push(3),
        Some(DataType::Boolean(true)) => out.push(4),
        Some(DataType::Real(number)) => {
            out.push(5);
            out.extend_from_slice(&number.get().to_le_bytes());
        }
        Some(DataType::Blob(bytes)) => {
            out.push(6);
            put_bytes(out, bytes);
        }
    }
}

/// Reads the contents of a database file.
///
/// A length or a count is tested against the bytes there are before anything
/// is kept, so a damaged file never asks for much more memory than a sound one
/// of its size would.
pub(super) fn decode(bytes: &[u8]) -> Result<FerrousDB, Unreadable> {
    if !bytes.starts_with(&MAGIC) {
        return Err(Unreadable::NotADatabase);
    }
    let mut reader = Reader {
        bytes,
        at: MAGIC.len(),
    };
    let version = reader.u32()?;
    let reserved = reader.u32()?;
    let length = reader.u64()?;
    let sections = reader.u32()?;
    let sum = reader.u32()?;
    let crc = Crc::new();
    if crc.of(&[&bytes[..HEADER_BYTES - 4]]) != sum {
        return damaged("its header was changed");
    }
    if version != VERSION || reserved != 0 {
        return Err(Unreadable::Newer(version));
    }
    match length.cmp(&(bytes.len() as u64)) {
        std::cmp::Ordering::Greater => return damaged("the file is truncated"),
        std::cmp::Ordering::Less => return damaged("there is something after its contents"),
        std::cmp::Ordering::Equal => {}
    }

    let mut db = FerrousDB::in_memory();
    for number in 1..=sections {
        let (kind, contents) = reader.section(&crc, number)?;
        let mut reader = Reader {
            bytes: contents,
            at: 0,
        };
        let unique = match kind {
            1 => {
                let table = reader.table()?;
                db.tables.insert(table.name.clone(), table).is_none()
            }
            2 => {
                let name = reader.text()?;
                let (table, column) = (reader.text()?, reader.text()?);
                let kind = reader.index_type(&name)?;
                let index = Index::new(table, column, kind);
                db.indexes.insert(name, index).is_none()
            }
            3 => {
                let name = reader.text()?;
                let count = reader.count(1)?;
                let columns = (0..count)
                    .map(|_| reader.text())
                    .collect::<Result<_, _>>()?;
                let view = View {
                    name: name.clone(),
                    columns,
                    query: reader.text()?,
                };
                db.views.insert(name, view).is_none()
            }
            4 => {
                let name = reader.text()?;
                let count = reader.count(2)?;
                let constraints = (0..count).map(|_| reader.table_constraint());
                let constraints: Vec<_> = constraints.collect::<Result<_, _>>()?;
                let Some(table) = db.tables.get_mut(&name) else {
                    return damaged(format!("there are constraints of no table, '{name}'"));
                };
                let first = table.constraints.is_empty();
                table.constraints = constraints;
                first && count > 0
            }
            5 => {
                let (name, table) = (reader.text()?, reader.text()?);
                let kind = reader.index_type(&name)?;
                let count = reader.count(2)?;
                let keys = (0..count).map(|_| reader.index_key());
                let keys: Vec<IndexKey> = keys.collect::<Result<_, _>>()?;
                let condition = Some(reader.text()?).filter(|text| !text.is_empty());
                let index = Index::on(table, keys, condition, kind);
                // There is one way to write each.
                if index.keys().is_empty() || plain_column(&index).is_some() {
                    return damaged(format!("index '{name}' is not one of its section"));
                }
                db.indexes.insert(name, index).is_none()
            }
            6 => {
                let (name, table) = (reader.text()?, reader.text()?);
                let kind = reader.byte()?;
                let columns = reader.texts()?;
                let trigger = Trigger {
                    name: name.clone(),
                    table,
                    event: match kind {
                        1 if columns.is_empty() => TriggerEvent::Insert,
                        2 => TriggerEvent::Update(columns),
                        3 if columns.is_empty() => TriggerEvent::Delete,
                        _ => {
                            return damaged(format!("trigger '{name}' is of no known kind, {kind}"))
                        }
                    },
                    body: reader.texts()?,
                    condition: Some(reader.text()?).filter(|text| !text.is_empty()),
                };
                db.triggers.insert(name, trigger).is_none()
            }
            other => return damaged(format!("section {number} is of no known kind, {other}")),
        };
        if !unique {
            return damaged(format!("section {number} has the name of another"));
        }
        if reader.left() > 0 {
            return damaged(format!("section {number} has something after its contents"));
        }
    }
    if reader.left() > 0 {
        return damaged("there is something after its sections");
    }
    for table in db.tables.values_mut() {
        table.rebuild_keys();
    }
    for index in db.indexes.values_mut() {
        if let Some(table) = db.tables.get(index.table_name()) {
            index.rebuild(table);
        }
    }
    Ok(db)
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn left(&self) -> usize {
        self.bytes.len() - self.at
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], Unreadable> {
        if count > self.left() {
            return damaged("the file is truncated");
        }
        let taken = &self.bytes[self.at..self.at + count];
        self.at += count;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Unreadable> {
        let mut array = [0; N];
        array.copy_from_slice(self.take(N)?);
        Ok(array)
    }

    fn byte(&mut self) -> Result<u8, Unreadable> {
        Ok(self.array::<1>()?[0])
    }

    fn u32(&mut self) -> Result<u32, Unreadable> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, Unreadable> {
        self.array().map(u64::from_le_bytes)
    }

    fn section(&mut self, crc: &Crc, number: u32) -> Result<(u8, &'a [u8]), Unreadable> {
        let head = self.array::<9>()?;
        let sum = self.u32()?;
        let mut length = [0; 8];
        length.copy_from_slice(&head[1..]);
        let length = usize::try_from(u64::from_le_bytes(length));
        let contents = self.take(length.unwrap_or(usize::MAX))?;
        if crc.of(&[&head, contents]) != sum {
            return damaged(format!("section {number} was changed"));
        }
        Ok((head[0], contents))
    }

    fn number(&mut self) -> Result<u64, Unreadable> {
        let mut number = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            // One way to write each number.
            if (shift == 63 && byte > 1) || (shift > 0 && byte == 0) {
                break;
            }
            number |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(number);
            }
        }
        damaged("a number in it is not one")
    }

    /// How many things there are, which take `least` bytes each or more.
    fn count(&mut self, least: usize) -> Result<usize, Unreadable> {
        let count = self.number()?;
        match usize::try_from(count) {
            Ok(count) if count <= self.left() / least.max(1) => Ok(count),
            _ => damaged("a count in it is more than there can be"),
        }
    }

    fn sized(&mut self) -> Result<&'a [u8], Unreadable> {
        let count = self.count(1)?;
        self.take(count)
    }

    fn text(&mut self) -> Result<String, Unreadable> {
        match std::str::from_utf8(self.sized()?) {
            Ok(text) => Ok(text.to_string()),
            Err(_) => damaged("a text in it is not UTF-8"),
        }
    }

    fn id(&mut self) -> Result<i64, Unreadable> {
        i64::try_from(self.number()?).or_else(|_| damaged("an id in it is too large"))
    }

    fn table(&mut self) -> Result<Table, Unreadable> {
        let mut table = Table::new(self.text()?, Vec::new());
        table.next_id = self.id()?;
        // A name, a type and how many constraints.
        let count = self.count(3)?;
        for _ in 0..count {
            let name = self.text()?;
            let data_type = match TYPES.get(usize::from(self.byte()?)) {
                Some(name) if !name.is_empty() => name.to_string(),
                _ => {
                    return damaged(format!(
                        "column '{}.{name}' is of no known type",
                        table.name
                    ))
                }
            };
            let constraints = (0..self.count(1)?)
                .map(|_| self.constraint(&data_type))
                .collect::<Result<_, _>>()?;
            table.schema.push(ColumnSchema {
                name,
                data_type,
                constraints,
            });
        }
        let columns = table.schema.iter();
        let virtuals: Vec<bool> = columns.map(ColumnSchema::is_virtual).collect();
        let kept = virtuals.iter().filter(|is_virtual| !**is_virtual).count();
        let count = self.count(1 + kept)?;
        // They take more room in memory than here, so they are not all asked
        // for at once.
        let mut before: i64 = 0;
        for _ in 0..count {
            let step = self.id()?;
            let id = before.checked_add(step).filter(|id| *id < table.next_id);
            let Some(id) = id.filter(|_| step > 0) else {
                return damaged(format!("a row of '{}' has a wrong id", table.name));
            };
            before = id;
            let values = virtuals.iter().map(|is_virtual| match is_virtual {
                true => Ok(None),
                false => self.value(),
            });
            let values = values.collect::<Result<_, _>>()?;
            table.rows.push(Row { id, values });
        }
        Generated::fill_virtual(&mut table).or_else(|err| {
            let name = &table.name;
            damaged(format!("a row of '{name}' cannot be computed: {err}"))
        })?;
        Ok(table)
    }

    /// A constraint of a column of this type.
    fn constraint(&mut self, data_type: &str) -> Result<Constraint, Unreadable> {
        Ok(match self.byte()? {
            1 => Constraint::NotNull,
            2 => Constraint::Unique,
            3 => Constraint::PrimaryKey,
            4 => Constraint::ForeignKey(Reference::new(self.text()?, self.text()?)),
            5 => Constraint::Check(self.text()?),
            6 => match self.value()? {
                Some(value) if value.get_type() == data_type => Constraint::Default(value),
                _ => return damaged("a default is not of the type of its column"),
            },
            7 => Constraint::Generated(self.text()?),
            8 => Constraint::DefaultExpression(self.text()?),
            9 => Constraint::Virtual(self.text()?),
            10 => match self.reference()? {
                // There is one way to write each.
                to if is_plain(&to) => return damaged("a foreign key does nothing more"),
                to => Constraint::ForeignKey(to),
            },
            other => return damaged(format!("a constraint is of no known kind, {other}")),
        })
    }

    fn texts(&mut self) -> Result<Vec<String>, Unreadable> {
        let count = self.count(1)?;
        (0..count).map(|_| self.text()).collect()
    }

    fn index_type(&mut self, name: &str) -> Result<IndexType, Unreadable> {
        match self.byte()? {
            1 => Ok(IndexType::BTree),
            2 => Ok(IndexType::Hash),
            other => damaged(format!("index '{name}' is of no known kind, {other}")),
        }
    }

    fn index_key(&mut self) -> Result<IndexKey, Unreadable> {
        let kind = self.byte()?;
        let text = self.text()?;
        Ok(IndexKey {
            on: match kind {
                0 | 1 => IndexedValue::Column(text),
                2 | 3 => IndexedValue::Expression(text),
                other => return damaged(format!("an index is on what is not known, {other}")),
            },
            descending: kind % 2 == 1,
        })
    }

    fn reference(&mut self) -> Result<Reference, Unreadable> {
        Ok(Reference {
            table: self.text()?,
            column: self.text()?,
            on_delete: self.action()?,
            on_update: self.action()?,
        })
    }

    fn action(&mut self) -> Result<Action, Unreadable> {
        match self.byte()? {
            0 => Ok(Action::Refuse),
            1 => Ok(Action::Cascade),
            2 => Ok(Action::SetNull),
            other => damaged(format!("a foreign key does what is not known, {other}")),
        }
    }

    /// A constraint that is kept in no column.
    fn table_constraint(&mut self) -> Result<TableConstraint, Unreadable> {
        // None has no letters.
        let name = Some(self.text()?).filter(|name| !name.is_empty());
        let rule = match self.byte()? {
            1 => {
                let count = self.count(1)?;
                let columns = (0..count).map(|_| self.text());
                TableRule::Unique(columns.collect::<Result<_, _>>()?)
            }
            2 => TableRule::Check(self.text()?),
            3 => TableRule::ForeignKey(self.text()?, self.reference()?),
            other => return damaged(format!("a constraint is of no known kind, {other}")),
        };
        Ok(TableConstraint { name, rule })
    }

    fn value(&mut self) -> Result<Option<DataType>, Unreadable> {
        Ok(Some(match self.byte()? {
            0 => return Ok(None),
            1 => {
                let number = self.number()?;
                DataType::Integer((number >> 1) as i64 ^ -((number & 1) as i64))
            }
            2 => DataType::Text(self.text()?),
            3 => DataType::Boolean(false),
            4 => DataType::Boolean(true),
            5 => {
                let bytes = self.array()?;
                let number = Real::new(f64::from_le_bytes(bytes));
                // Zero has one way to be written too.
                match number.filter(|number| number.get().to_le_bytes() == bytes) {
                    Some(number) => DataType::Real(number),
                    None => return damaged("a real number in it is not one"),
                }
            }
            6 => DataType::Blob(self.sized()?.into()),
            other => return damaged(format!("a value is of no known type, {other}")),
        }))
    }
}

/// The CRC-32 of zip and PNG files, eight bytes at a time.
struct Crc([[u32; 256]; 8]);

impl Crc {
    fn new() -> Self {
        let mut first = [0; 256];
        for (byte, sum) in (0_u32..).zip(&mut first) {
            *sum = (0..8).fold(byte, |sum, _| match sum & 1 {
                1 => 0xedb8_8320 ^ (sum >> 1),
                _ => sum >> 1,
            });
        }
        let mut tables = [first; 8];
        for table in 1..8 {
            let before = tables[table - 1];
            tables[table] = before.map(|sum| (sum >> 8) ^ first[(sum & 0xff) as usize]);
        }
        Crc(tables)
    }

    /// The sum of all the parts, one after the other.
    fn of(&self, parts: &[&[u8]]) -> u32 {
        let at = |table: usize, byte: u32| self.0[table][(byte & 0xff) as usize];
        let mut sum = !0_u32;
        for part in parts {
            let (eights, rest) = part.as_chunks::<8>();
            for eight in eights {
                let first = u32::from_le_bytes([eight[0], eight[1], eight[2], eight[3]]) ^ sum;
                let last = u32::from_le_bytes([eight[4], eight[5], eight[6], eight[7]]);
                sum = at(7, first)
                    ^ at(6, first >> 8)
                    ^ at(5, first >> 16)
                    ^ at(4, first >> 24)
                    ^ at(3, last)
                    ^ at(2, last >> 8)
                    ^ at(1, last >> 16)
                    ^ at(0, last >> 24);
            }
            for byte in rest {
                sum = (sum >> 8) ^ at(0, sum ^ u32::from(*byte));
            }
        }
        !sum
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(db: &mut FerrousDB, statements: &[&str]) {
        for sql in statements {
            db.execute(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
    }

    /// A database with everything a file can have.
    fn everything() -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        run(
            &mut db,
            &[
                "CREATE TABLE a (id INT PRIMARY KEY, t TEXT NOT NULL UNIQUE)",
                "INSERT INTO a VALUES (-9223372036854775808, ''), (9223372036854775807, 'é')",
                "CREATE TABLE b (x INT REFERENCES a (id), y REAL CHECK (y > -1.5), z BLOB, w BOOLEAN)",
                "INSERT INTO b VALUES (NULL, 2.5, x'00FF', true), (NULL, 1, x'', false)",
                "INSERT INTO b VALUES (9223372036854775807, 3, NULL, NULL)",
                "DELETE FROM b WHERE y = 1",
                "CREATE TABLE \"empty one\" (a INT)",
                "CREATE TABLE c (n INT DEFAULT 4, m INT GENERATED ALWAYS AS (n * 2) STORED)",
                "INSERT INTO c DEFAULT VALUES",
                "CREATE INDEX by_x ON b (x)",
                "CREATE INDEX by_t ON a USING HASH (t)",
                "CREATE TABLE d (k TEXT DEFAULT (LOWER(HEX(RANDOMBLOB(2)))), n INT, v INT AS (n + 1) \
                 VIRTUAL, up INT REFERENCES a (id) ON DELETE CASCADE ON UPDATE SET NULL, \
                 UNIQUE (k, n), CONSTRAINT small CHECK (n < 9), CONSTRAINT to_a FOREIGN KEY (up) \
                 REFERENCES a (id) ON DELETE SET NULL)",
                "INSERT INTO d (n) VALUES (1), (NULL)",
                "CREATE INDEX by_several ON d (n DESC, LOWER(k)) WHERE n IS NOT NULL",
                "CREATE INDEX downwards ON d (v DESC)",
                "CREATE TRIGGER g AFTER UPDATE OF n, up ON d WHEN NEW.n > OLD.n BEGIN \
                 UPDATE d SET k = 'x' WHERE n = NEW.n; INSERT INTO c (n) VALUES (1); END",
                "CREATE TRIGGER h AFTER INSERT ON d BEGIN UPDATE c SET n = 2; END",
                "CREATE VIEW v (n) AS SELECT COUNT(*) FROM b",
                "CREATE VIEW u AS SELECT t FROM a",
            ],
        );
        db
    }

    /// What a file of a small database is, byte by byte. A change here is a
    /// change of the format, which needs another [`VERSION`].
    #[test]
    fn the_format_is_this_one() {
        let mut db = FerrousDB::in_memory();
        run(
            &mut db,
            &[
                "CREATE TABLE t (id INT PRIMARY KEY, r REAL CHECK (r > 0), b BLOB)",
                "INSERT INTO t VALUES (1, 2.5, x'0A'), (2, NULL, NULL), (-3, 1, x'')",
                "DELETE FROM t WHERE id = 2",
                "CREATE INDEX i ON t (id)",
                "CREATE VIEW v (n) AS SELECT id FROM t",
            ],
        );
        #[rustfmt::skip]
        let expected: Vec<u8> = [
            // The header.
            &b"\x89FeDB\r\n\x1a"[..], &[1, 0, 0, 0], &[0, 0, 0, 0],
            &[158, 0, 0, 0, 0, 0, 0, 0], &[3, 0, 0, 0], &SUMS[0],
            // The table: its name, the next id and three columns.
            &[1], &[55, 0, 0, 0, 0, 0, 0, 0], &SUMS[1],
            b"\x01t", &[4], &[3],
            b"\x02id", &[1], &[1], &[3],
            b"\x01r", &[4], &[1], &[5], b"\x05r > 0",
            b"\x01b", &[5], &[0],
            // Two rows: one, and two further on.
            &[2],
            &[1], &[1, 2], &[5], &2.5_f64.to_le_bytes(), &[6, 1, 0x0a],
            &[2], &[1, 5], &[5], &1.0_f64.to_le_bytes(), &[6, 0],
            // The index.
            &[2], &[8, 0, 0, 0, 0, 0, 0, 0], &SUMS[2],
            b"\x01i", b"\x01t", b"\x02id", &[1],
            // The view.
            &[3], &[24, 0, 0, 0, 0, 0, 0, 0], &SUMS[3],
            b"\x01v", &[1], b"\x01n", b"\x12SELECT \"id\" FROM t",
        ]
        .concat();
        let bytes = db.to_bytes().unwrap();
        assert_eq!(bytes, expected, "{bytes:02x?}");
    }

    /// Those of the file above, as zlib computes them.
    const SUMS: [[u8; 4]; 4] = [
        [0x81, 0x22, 0xf4, 0x05],
        [0x52, 0x64, 0x86, 0x0f],
        [0x26, 0xc4, 0xd3, 0xe0],
        [0xc6, 0xdf, 0xbe, 0x43],
    ];

    #[test]
    fn the_sum_is_the_one_everybody_uses() {
        let crc = Crc::new();
        assert_eq!(crc.of(&[]), 0);
        assert_eq!(crc.of(&[b"123456789"]), 0xcbf4_3926);
        assert_eq!(crc.of(&[b"1", b"", b"2345678", b"9"]), 0xcbf4_3926);
        assert_eq!(
            crc.of(&[b"The quick brown fox jumps over the lazy dog"]),
            0x414f_a339
        );
    }

    #[test]
    fn what_is_written_is_read_back_the_same() {
        for db in [everything(), FerrousDB::in_memory()] {
            let bytes = encode(&db).unwrap();
            let read = decode(&bytes).unwrap();
            assert!(read == db);
            assert_eq!(encode(&read).unwrap(), bytes);
        }
        // In whatever order it came to be what it is.
        let mut other = FerrousDB::in_memory();
        let db = everything();
        other.views = db.views.clone();
        for (name, table) in by_name(&db.tables).into_iter().rev() {
            other.tables.insert(name.to_string(), table.clone());
        }
        other.indexes = db.indexes.clone();
        other.triggers = db.triggers.clone();
        assert_eq!(encode(&other).unwrap(), encode(&db).unwrap());
    }

    #[test]
    fn every_bit_and_every_byte_counts() {
        let bytes = encode(&everything()).unwrap();
        for at in 0..bytes.len() {
            for bit in 0..8 {
                let mut changed = bytes.clone();
                changed[at] ^= 1 << bit;
                assert!(decode(&changed).is_err(), "bit {bit} of byte {at}");
            }
            assert!(decode(&bytes[..at]).is_err(), "cut at {at}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(decode(&longer).is_err());
        assert!(decode(&vec![0; 4096]).is_err());
    }

    #[test]
    fn what_is_not_a_database_is_told_from_one_that_is_newer() {
        for other in [
            &b""[..],
            b"\x89FeD",
            b"SQLite format 3\0",
            &[0; 64],
            &[1; 64],
        ] {
            assert_eq!(decode(other), Err(Unreadable::NotADatabase));
        }
        let mut bytes = encode(&everything()).unwrap();
        bytes[8] = 2;
        repair(&mut bytes);
        assert_eq!(decode(&bytes), Err(Unreadable::Newer(2)));
        bytes[8] = 1;
        bytes[12] = 1;
        repair(&mut bytes);
        assert_eq!(decode(&bytes), Err(Unreadable::Newer(1)));
        bytes[12] = 0;
        repair(&mut bytes);
        assert!(decode(&bytes).is_ok());
        let err = FerrousDB::from_bytes(b"x").unwrap_err().to_string();
        assert!(err.contains("not a valid FerrousDB file"), "{err}");
    }

    #[test]
    fn what_statements_never_make_is_not_saved() {
        let table = |db: &mut FerrousDB, change: fn(&mut Table)| {
            change(db.tables.get_mut("b").unwrap());
        };
        let changes: [fn(&mut Table); 7] = [
            |table| table.schema[0].data_type = "MONEY".to_string(),
            |table| table.rows[0].values.truncate(1),
            |table| table.rows[0].values.push(None),
            |table| table.rows[1].id = table.rows[0].id,
            |table| table.rows[0].id = 0,
            |table| table.rows[1].id = table.next_id,
            |table| table.next_id = -1,
        ];
        for change in changes {
            let mut db = everything();
            table(&mut db, change);
            assert!(encode(&db).is_err());
        }
    }

    /// Makes the length and the sums of the file right again, so that what is
    /// between them is tested.
    fn repair(bytes: &mut [u8]) {
        let crc = Crc::new();
        let length = (bytes.len() as u64).to_le_bytes();
        bytes[16..24].copy_from_slice(&length);
        let sum = crc.of(&[&bytes[..28]]).to_le_bytes();
        bytes[28..32].copy_from_slice(&sum);
        let mut at = HEADER_BYTES;
        while let Some(head) = bytes.get(at..at + SECTION_HEADER_BYTES) {
            let mut length = [0; 8];
            length.copy_from_slice(&head[1..9]);
            let length = u64::from_le_bytes(length);
            if length > (bytes.len() - at - SECTION_HEADER_BYTES) as u64 {
                return;
            }
            let (from, to) = (
                at + SECTION_HEADER_BYTES,
                at + SECTION_HEADER_BYTES + length as usize,
            );
            let sum = crc
                .of(&[&bytes[at..at + 9], &bytes[from..to]])
                .to_le_bytes();
            bytes[at + 9..at + 13].copy_from_slice(&sum);
            at = to;
        }
    }

    /// A file that was made to deceive, with all its sums right, is refused or
    /// is a database like any other, with one way to be written.
    #[test]
    fn a_file_that_lies_does_no_harm() {
        let good = encode(&everything()).unwrap();
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut random = |limit: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % limit as u64) as usize
        };
        let mut accepted = 0;
        for _ in 0..30_000 {
            let mut bytes = good.clone();
            for _ in 0..=random(4) {
                let at = 24 + random(bytes.len() - 24);
                match random(6) {
                    0 => bytes[at] = 0xff,
                    1 => drop(bytes.remove(at)),
                    2 => bytes.insert(at, random(256) as u8),
                    _ => bytes[at] = random(256) as u8,
                }
            }
            repair(&mut bytes);
            if let Ok(db) = decode(&bytes) {
                accepted += 1;
                assert_eq!(encode(&db).unwrap().len(), bytes.len());
                assert!(decode(&encode(&db).unwrap()).unwrap() == db);
                db.check_integrity();
            }
        }
        // Were nothing accepted, this would have tested little.
        assert!(accepted > 1000, "{accepted}");
    }

    /// Counts are believed only as far as there are bytes for them.
    #[test]
    fn a_count_asks_for_no_more_memory_than_there_is_to_fill() {
        let contents = |tail: &[u8]| [b"\x01t\x02\x01\x01a\x01\x00", tail].concat();
        let file = |contents: &[u8]| {
            let mut bytes = encode(&FerrousDB::in_memory()).unwrap();
            bytes[24] = 1;
            bytes.extend_from_slice(&section_head(1, contents.len()));
            bytes.extend_from_slice(&[0; 4]);
            bytes.extend_from_slice(contents);
            repair(&mut bytes);
            bytes
        };
        assert!(decode(&file(&contents(&[1, 1, 0]))).is_ok());
        for tail in [
            // A row that is not there, and then many.
            &[1][..],
            &[2, 1, 0],
            &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f],
            &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01],
            // Too long, or longer than it has to be.
            &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02],
            &[0x81, 0x00, 1, 0],
            // Ids that are not.
            &[1, 0, 0],
            &[1, 2, 0],
            &[1, 1, 1, 0xff],
            // Values that are not.
            &[1, 1, 7],
            &[1, 1, 2, 1, 0xff],
            &[1, 1, 2, 9, b'x'],
            &[1, 1, 5, 0, 0, 0, 0, 0, 0, 0xf0, 0x7f],
            &[1, 1, 5, 0, 0, 0, 0, 0, 0, 0, 0x80],
            &[1, 1, 6, 5],
            // Something after the last.
            &[1, 1, 0, 0],
        ] {
            assert!(decode(&file(&contents(tail))).is_err(), "{tail:?}");
        }
        for contents in [
            &b"\x01t\x01\x01\x01a\x00\x00\x00"[..],
            b"\x01t\x01\x01\x01a\x06\x00\x00",
            b"\x01t\x01\x01\x01a\x01\x01\x06\x00",
            b"\x01t\x01\xff\xff\xff\xff\x0f",
        ] {
            assert!(decode(&file(contents)).is_err(), "{contents:?}");
        }
        // Two of the same name.
        let mut twice = file(&contents(&[0]));
        let section = twice[HEADER_BYTES..].to_vec();
        twice.extend_from_slice(&section);
        twice[24] = 2;
        repair(&mut twice);
        assert!(matches!(decode(&twice), Err(Unreadable::Damaged(how)) if how.contains("name")));
    }
}
