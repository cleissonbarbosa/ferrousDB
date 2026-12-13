//! A SQLite database copied into FerrousDB, with a report of what FerrousDB
//! refused of it.
//!
//! The tables are made first, parents before the tables whose foreign keys
//! point at them, then their rows are copied, and only then the indexes,
//! views and triggers are made, in the order SQLite made them, so no trigger
//! runs on rows that are only being copied. All of it is one transaction:
//! FerrousDB writes the file once, at the end. Last, every table and view
//! FerrousDB has is read in both, to tell whether they give the same rows.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
};

use ferrous_db::{Connection as FerrousConn, Database, Param};
use rusqlite::{types::ValueRef, Connection, OpenFlags};

use crate::{
    compare::{contents, quote},
    outcome::run_ferrous,
};

/// What there was of one table, index, view or trigger.
#[derive(Debug, Clone)]
pub struct Item {
    /// `table`, `index`, `view` or `trigger`.
    pub kind: String,
    pub name: String,
    pub sql: String,
    /// Why FerrousDB did not make it.
    pub refused: Option<String>,
    /// For a table: what became of its rows.
    pub rows: Option<Copied>,
    /// For a table or view that FerrousDB has: what each gives, if it is not
    /// the same.
    pub differs: Option<(String, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct Copied {
    pub total: u64,
    pub copied: u64,
    /// The errors of the rows that were refused, with how many had each, the
    /// most frequent first.
    pub refused: Vec<(String, u64)>,
}

/// What an import did.
#[derive(Debug, Clone)]
pub struct Report {
    pub source: PathBuf,
    /// `None` when nothing was written.
    pub target: Option<PathBuf>,
    pub items: Vec<Item>,
    /// Tables left out, with why.
    pub left_out: Vec<(String, String)>,
}

impl Report {
    /// Whether everything was made and copied, and gives the same rows.
    pub fn is_whole(&self) -> bool {
        self.items.iter().all(|item| {
            let rows_copied = item
                .rows
                .as_ref()
                .is_none_or(|rows| rows.refused.is_empty());
            item.refused.is_none() && rows_copied && item.differs.is_none()
        })
    }
}

/// Copies the SQLite database at `source` into a new FerrousDB database at
/// `target`, or into one in memory when there is no `target`. An error is
/// something that kept the import from being tried at all.
pub fn import(source: &Path, target: Option<&Path>) -> Result<Report, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let sqlite = Connection::open_with_flags(source, flags)
        .map_err(|err| format!("{}: {err}", source.display()))?;
    let schema = read_schema(&sqlite).map_err(|err| format!("{}: {err}", source.display()))?;

    if let Some(target) = target {
        if target.exists() {
            return Err(format!(
                "{} already exists, and is left as it is",
                target.display()
            ));
        }
    }
    let mut db = match target {
        Some(target) => Database::open(target)
            .map_err(|err| format!("{}: {err}", target.display()))?
            .connect(),
        None => Database::in_memory().connect(),
    };
    db.execute("BEGIN").map_err(|err| err.to_string())?;

    let mut items = Vec::new();
    let mut left_out = Vec::new();
    let tables: Vec<&Object> = schema
        .objects
        .iter()
        .filter(|object| object.kind == "table")
        .filter(
            |object| match schema.table_kinds.get(&object.name).map(String::as_str) {
                Some("shadow") => {
                    left_out.push((object.name.clone(), "part of a virtual table".to_string()));
                    false
                }
                _ if object.name.starts_with("sqlite_") => false,
                _ => true,
            },
        )
        .collect();
    for table in parents_first(&sqlite, tables) {
        let mut item = Item::new(table);
        item.refused = refusal(&mut db, &table.sql);
        if item.refused.is_none() {
            item.rows = Some(copy_rows(&sqlite, &mut db, &table.name));
        }
        items.push(item);
    }
    let others = schema
        .objects
        .iter()
        .filter(|object| object.kind != "table");
    for object in others {
        let mut item = Item::new(object);
        item.refused = refusal(&mut db, &object.sql);
        items.push(item);
    }
    db.execute("COMMIT").map_err(|err| err.to_string())?;

    for item in &mut items {
        let readable = item.kind == "table" || item.kind == "view";
        let whole = item
            .rows
            .as_ref()
            .is_none_or(|rows| rows.refused.is_empty());
        if readable && item.refused.is_none() && whole {
            let difference = contents(&sqlite, &db, &item.name);
            if !difference.is_same() {
                item.differs = Some((difference.sqlite.describe(), difference.ferrous.describe()));
            }
        }
    }
    Ok(Report {
        source: source.to_path_buf(),
        target: target.map(Path::to_path_buf),
        items,
        left_out,
    })
}

impl Item {
    fn new(object: &Object) -> Item {
        Item {
            kind: object.kind.clone(),
            name: object.name.clone(),
            sql: object.sql.clone(),
            refused: None,
            rows: None,
            differs: None,
        }
    }
}

/// A line of `sqlite_schema` that has SQL: what the database was made with.
struct Object {
    kind: String,
    name: String,
    sql: String,
}

struct Schema {
    /// In the order SQLite made them.
    objects: Vec<Object>,
    /// `table`, `virtual` or `shadow`, by name.
    table_kinds: BTreeMap<String, String>,
}

fn read_schema(sqlite: &Connection) -> rusqlite::Result<Schema> {
    // The indexes SQLite makes for UNIQUE and PRIMARY KEY have no SQL: they
    // come with their tables.
    let mut statement = sqlite.prepare(
        "SELECT type, name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY rowid",
    )?;
    let objects = statement.query_map([], |row| {
        Ok(Object {
            kind: row.get(0)?,
            name: row.get(1)?,
            sql: row.get(2)?,
        })
    })?;
    let objects = objects.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut statement =
        sqlite.prepare("SELECT name, type FROM pragma_table_list WHERE schema = 'main'")?;
    let kinds = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let table_kinds = kinds.collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    Ok(Schema {
        objects,
        table_kinds,
    })
}

/// `tables` in the order SQLite made them, but each after the tables its
/// foreign keys point at. Tables that point at each other stay in that order.
fn parents_first<'a>(sqlite: &Connection, tables: Vec<&'a Object>) -> Vec<&'a Object> {
    let names: BTreeSet<&str> = tables.iter().map(|table| table.name.as_str()).collect();
    let parents_of = |name: &str| -> BTreeSet<String> {
        let sql = format!(
            "SELECT \"table\" FROM pragma_foreign_key_list({})",
            quote_text(name)
        );
        let Ok(mut statement) = sqlite.prepare(&sql) else {
            return BTreeSet::new();
        };
        let parents = statement.query_map([], |row| row.get::<_, String>(0));
        let parents = parents.into_iter().flatten().flatten();
        parents
            .filter(|parent| parent != name && names.contains(parent.as_str()))
            .collect()
    };
    let mut waiting: Vec<(&Object, BTreeSet<String>)> = tables
        .into_iter()
        .map(|table| (table, parents_of(&table.name)))
        .collect();
    let mut ordered: Vec<&Object> = Vec::new();
    while !waiting.is_empty() {
        let made: BTreeSet<&str> = ordered.iter().map(|table| table.name.as_str()).collect();
        let ready = waiting
            .iter()
            .position(|(_, parents)| parents.iter().all(|parent| made.contains(parent.as_str())))
            // A cycle: the first of it goes first.
            .unwrap_or(0);
        ordered.push(waiting.remove(ready).0);
    }
    ordered
}

/// Runs `sql` in FerrousDB, and returns its error, if it has one.
fn refusal(db: &mut FerrousConn, sql: &str) -> Option<String> {
    let outcome = run_ferrous(db, sql);
    outcome.is_error().then(|| outcome.describe())
}

/// Copies every row of table `name`, but its generated columns, which
/// FerrousDB computes itself.
fn copy_rows(sqlite: &Connection, db: &mut FerrousConn, name: &str) -> Copied {
    const BATCH_ROWS: usize = 32;
    const BATCH_BYTES: usize = 1024 * 1024;

    let mut copied = Copied::default();
    let mut refused: BTreeMap<String, u64> = BTreeMap::new();
    let columns = match stored_columns(sqlite, name) {
        Ok(columns) if !columns.is_empty() => columns,
        Ok(_) => return copied,
        Err(err) => {
            copied
                .refused
                .push((format!("SQLite could not read it: {err}"), 0));
            return copied;
        }
    };
    let list: Vec<String> = columns.iter().map(|column| quote(column)).collect();
    let list = list.join(", ");
    let select = format!("SELECT {list} FROM {}", quote(name));
    let prefix = format!("INSERT INTO {} ({list}) VALUES", quote(name));
    let tuple = format!("({})", vec!["?"; columns.len()].join(", "));
    let insert = format!("{prefix} {tuple}");
    // A self-reference must not be satisfied by a later row in the batch.
    let can_batch = db.table_schema(name).ok().flatten().is_some_and(|schema| {
        !schema
            .foreign_keys()
            .iter()
            .any(|(_, fk)| fk.table.eq_ignore_ascii_case(&schema.name))
    });
    let mut batch = None;
    let mut flush = |values: &mut Vec<Param>, bytes: usize| {
        if can_batch && bytes <= BATCH_BYTES && values.len() == BATCH_ROWS * columns.len() {
            let prepared = batch.get_or_insert_with(|| {
                let tuples = vec![tuple.as_str(); BATCH_ROWS].join(", ");
                db.prepare(&format!("{prefix} {tuples}"))
            });
            if let Ok(stmt) = prepared {
                if stmt.execute_on(db, values.iter().cloned()).is_ok() {
                    copied.copied += BATCH_ROWS as u64;
                    values.clear();
                    return;
                }
            }
        }
        // The statement savepoint has undone any partial writes. Retry
        // individually so each refused row keeps its own error and count.
        let mut pending = values.drain(..);
        while pending.len() > 0 {
            // Consume the full row even if binding rejects an early parameter.
            let row = pending.by_ref().take(columns.len()).collect::<Vec<_>>();
            match db.execute_with(&insert, row) {
                Ok(_) => copied.copied += 1,
                Err(err) => *refused.entry(err.to_string()).or_default() += 1,
            }
        }
    };

    let mut values = Vec::new();
    let mut bytes = 0;
    let read = sqlite.prepare(&select).and_then(|mut statement| {
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            for index in 0..columns.len() {
                let value = row.get_ref_unwrap(index);
                if let ValueRef::Text(data) | ValueRef::Blob(data) = value {
                    bytes += data.len();
                }
                values.push(param(value));
            }
            copied.total += 1;
            if values.len() == BATCH_ROWS * columns.len() || bytes >= BATCH_BYTES {
                flush(&mut values, bytes);
                bytes = 0;
            }
        }
        Ok(())
    });
    flush(&mut values, bytes);
    if let Err(err) = read {
        refused.insert(format!("SQLite could not read it: {err}"), 0);
    }
    copied.refused = refused.into_iter().collect();
    copied
        .refused
        .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    copied
}

/// The columns of a table that are not generated, in order.
fn stored_columns(sqlite: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    // `hidden` is 0 for a plain column, 2 and 3 for generated ones.
    let sql = format!(
        "SELECT name FROM pragma_table_xinfo({}) WHERE hidden = 0 ORDER BY cid",
        quote_text(table)
    );
    let mut statement = sqlite.prepare(&sql)?;
    let names = statement.query_map([], |row| row.get(0))?;
    names.collect()
}

fn param(value: ValueRef<'_>) -> Param {
    match value {
        ValueRef::Null => Param::NULL,
        ValueRef::Integer(number) => number.into(),
        ValueRef::Real(number) => number.into(),
        ValueRef::Text(bytes) => String::from_utf8_lossy(bytes).into_owned().into(),
        ValueRef::Blob(bytes) => bytes.into(),
    }
}

/// `text` in single quotes.
fn quote_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.target {
            Some(target) => writeln!(
                f,
                "{} copied into {}.",
                self.source.display(),
                target.display()
            )?,
            None => writeln!(
                f,
                "{} read; nothing was written, as no file to write was given.",
                self.source.display()
            )?,
        }
        writeln!(f)?;
        writeln!(f, "            made  refused")?;
        let kinds = [
            ("table", "tables"),
            ("index", "indexes"),
            ("view", "views"),
            ("trigger", "triggers"),
        ];
        for (kind, label) in kinds {
            let of_kind = self.items.iter().filter(|item| item.kind == kind);
            let (made, refused): (Vec<&Item>, Vec<&Item>) =
                of_kind.partition(|item| item.refused.is_none());
            writeln!(f, "{label:<10}{:>6}{:>9}", made.len(), refused.len())?;
        }
        let rows = self.items.iter().filter_map(|item| item.rows.as_ref());
        let (copied, total) = rows.fold((0, 0), |(copied, total), rows| {
            (copied + rows.copied, total + rows.total)
        });
        writeln!(f, "rows      {copied} of {total} copied")?;

        let refused: Vec<&Item> = self
            .items
            .iter()
            .filter(|item| item.refused.is_some())
            .collect();
        let partial: Vec<&Item> = self
            .items
            .iter()
            .filter(|item| {
                item.rows
                    .as_ref()
                    .is_some_and(|rows| !rows.refused.is_empty())
            })
            .collect();
        if !refused.is_empty() || !partial.is_empty() {
            writeln!(f)?;
            writeln!(f, "Refused:")?;
        }
        for item in refused {
            writeln!(f, "  {} {}", item.kind, item.name)?;
            writeln!(f, "    {}", one_line(&item.sql, 100))?;
            writeln!(f, "    {}", item.refused.as_deref().unwrap_or_default())?;
        }
        for item in partial {
            let rows = item.rows.as_ref().expect("filtered on it");
            let count = rows.total - rows.copied;
            writeln!(f, "  {count} of the {} rows of {}", rows.total, item.name)?;
            const SHOWN: usize = 5;
            for (message, count) in rows.refused.iter().take(SHOWN) {
                writeln!(f, "    {count:>6} × {}", one_line(message, 100))?;
            }
            if rows.refused.len() > SHOWN {
                writeln!(f, "    and {} other errors", rows.refused.len() - SHOWN)?;
            }
        }

        let differing: Vec<&Item> = self
            .items
            .iter()
            .filter(|item| item.differs.is_some())
            .collect();
        if !differing.is_empty() {
            writeln!(f)?;
            writeln!(f, "Not the same rows in FerrousDB:")?;
        }
        for item in differing {
            let (sqlite, ferrous) = item.differs.as_ref().expect("filtered on it");
            writeln!(f, "  {} {}", item.kind, item.name)?;
            writeln!(f, "    SQLite:    {}", one_line(sqlite, 100))?;
            writeln!(f, "    FerrousDB: {}", one_line(ferrous, 100))?;
        }
        if !self.left_out.is_empty() {
            writeln!(f)?;
            writeln!(f, "Left out:")?;
            for (name, why) in &self.left_out {
                writeln!(f, "  {name}, {why}")?;
            }
        }
        Ok(())
    }
}

/// `text` on one line, cut at `longest` characters.
fn one_line(text: &str, longest: usize) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let line = words.join(" ");
    if line.chars().count() <= longest {
        return line;
    }
    line.chars().take(longest).collect::<String>() + "…"
}
