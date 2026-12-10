//! What the window needs from the engine: rows for the grid, the work that
//! runs away from the screen, and errors in words the person can act on.

use std::{
    fs::File,
    io::{self, Read as _},
    ops::Range,
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use ferrous_db::{
    hex, sql_name, ColumnSchema, Constraint, DataType, EditError, FerrousDB, FerrousDBError,
    Output, PageResult, ResultSet, Row, RowEdits, Table,
};

use crate::{
    editor::statements::verb,
    exchange::{import, Sheet},
    explain::{self, filter_message, io_message, message, rows_message},
    format::count,
    grid::{Align, Column, RowSource},
    pending::{change_of, SortKey, StoredSource, TableSql, ValueKind, SEEN_BYTES},
};

/// What the list of objects shows about a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableInfo {
    pub name: String,
    pub rows: usize,
    /// Name and type of each column.
    pub columns: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexInfo {
    pub name: String,
    pub table: String,
    /// The column it is on, or all that it is on.
    pub column: String,
}

pub fn tables(db: &FerrousDB) -> Vec<TableInfo> {
    let mut tables: Vec<TableInfo> = (db.tables.iter())
        .map(|(name, table)| TableInfo {
            name: name.clone(),
            rows: table.rows.len(),
            columns: (table.schema.iter())
                .map(|column| (column.name.clone(), column.data_type.clone()))
                .collect(),
        })
        .collect();
    tables.sort_by_key(|table| (table.name.to_lowercase(), table.name.clone()));
    tables
}

pub fn indexes(db: &FerrousDB) -> Vec<IndexInfo> {
    let mut indexes: Vec<IndexInfo> = (db.indexes.iter())
        .map(|(name, index)| IndexInfo {
            name: name.clone(),
            table: index.table_name().to_string(),
            column: match index.column_name() {
                Some(column) => column.to_string(),
                None => index.on_sql(),
            },
        })
        .collect();
    indexes.sort_by_key(|index| (index.name.to_lowercase(), index.name.clone()));
    indexes
}

/// What the list of objects shows about a view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewInfo {
    pub name: String,
    /// The tables and views it is made of.
    pub of: Vec<String>,
    /// Name and type of each column, or none if it cannot be read.
    pub columns: Vec<(String, String)>,
}

pub fn views(db: &FerrousDB) -> Vec<ViewInfo> {
    let mut views: Vec<ViewInfo> = (db.views.keys())
        .map(|name| ViewInfo {
            name: name.clone(),
            of: db.sources_of_view(name),
            columns: (db.view_columns(name).unwrap_or_default().into_iter())
                .map(|column| (column.name, column.data_type))
                .collect(),
        })
        .collect();
    views.sort_by_key(|view| (view.name.to_lowercase(), view.name.clone()));
    views
}

/// The positions of rows as they are arranged, where `None` is all of them in
/// their own order; or why they could not be.
pub type Arranged = Result<Option<Vec<usize>>, String>;

/// What a view shows: a database that has it as a table, and the rows of it as
/// they are arranged.
pub fn read_view(
    db: &FerrousDB,
    name: &str,
    arrangement: &Arrangement,
) -> Result<(FerrousDB, Arranged), String> {
    guard(|| {
        let table = db.view_table(name).map_err(|err| message(&err))?;
        let mut own = FerrousDB::in_memory();
        own.tables.insert(name.to_string(), table);
        let rows = match arrangement.is_natural() {
            true => Ok(None),
            false => arranged(&own, name, arrangement).map(Some),
        };
        Ok((own, rows))
    })?
}

/// A view as a table that has no rows yet.
pub fn unread_view(db: &FerrousDB, name: &str) -> Option<FerrousDB> {
    let schema = db.view_columns(name).ok()?;
    let mut own = FerrousDB::in_memory();
    let table = Table::new(name.to_string(), schema);
    own.tables.insert(name.to_string(), table);
    Some(own)
}

/// The statements that make a view another, for the person to change.
pub fn view_to_change(db: &FerrousDB, name: &str) -> Option<String> {
    let view = db.views.get(name)?;
    let drop = format!("DROP VIEW {};", sql_name(name));
    Some(format!("{drop}\n\n{};\n", view.to_sql()))
}

/// The columns of a table, as the grid shows them.
pub fn columns(schema: &[ColumnSchema]) -> Vec<Column> {
    (schema.iter())
        .map(|column| {
            let align = match ValueKind::of(&column.data_type).is_number() {
                true => Align::Right,
                false => Align::Left,
            };
            Column {
                generated: column.generated().is_some(),
                ..Column::new(&column.name, &column.data_type, align)
            }
        })
        .collect()
}

/// How the table is written in SQL, and what tells one of its rows from the
/// others: a column that is never NULL and never repeats, if there is one.
pub fn table_sql(table: &Table) -> TableSql {
    let is_key = |column: &ColumnSchema| {
        let has = |wanted: &Constraint| column.constraints.contains(wanted);
        has(&Constraint::PrimaryKey) || has(&Constraint::Unique) && has(&Constraint::NotNull)
    };
    let primary = |column: &ColumnSchema| column.constraints.contains(&Constraint::PrimaryKey);
    let key =
        (table.schema.iter().position(primary)).or_else(|| table.schema.iter().position(is_key));
    TableSql {
        table: sql_name(&table.name),
        columns: (table.schema.iter())
            .map(|column| sql_name(&column.name))
            .collect(),
        key,
    }
}

/// The rows of a table, read where they are.
pub struct StoredRows<'a> {
    pub columns: &'a [Column],
    pub rows: &'a [Row],
}

impl RowSource for StoredRows<'_> {
    fn columns(&self) -> &[Column] {
        self.columns
    }

    fn row_count(&self) -> usize {
        self.rows.len()
    }

    fn cell(&self, row: usize, column: usize) -> Option<String> {
        self.rows.get(row)?.get(column).map(DataType::get_value)
    }

    fn glimpse(&self, row: usize, column: usize) -> Option<String> {
        self.rows.get(row)?.get(column).map(glimpse)
    }
}

impl StoredSource for StoredRows<'_> {
    fn id(&self, position: usize) -> Option<i64> {
        Some(self.rows.get(position)?.id)
    }

    fn position(&self, id: i64) -> Option<usize> {
        self.rows.binary_search_by_key(&id, |row| row.id).ok()
    }
}

/// What is shown of a value in the grid.
fn glimpse(value: &DataType) -> String {
    match value {
        // All of it can be very large, and its digits say little.
        DataType::Blob(bytes) if bytes.len() > SEEN_BYTES => {
            let start = hex::encode(&bytes[..SEEN_BYTES]);
            format!("{}: x'{start}…", count(bytes.len(), "byte", "bytes"))
        }
        value => value.get_value(),
    }
}

/// Rows that are not copied to be read somewhere else.
pub type SharedRows = Arc<Vec<Vec<Option<DataType>>>>;

/// The rows a query returned.
#[derive(Debug)]
pub struct ResultRows {
    columns: Vec<Column>,
    rows: SharedRows,
}

impl ResultRows {
    pub fn new(result: ResultSet) -> Self {
        let columns = (result.columns.iter().enumerate())
            .map(|(c, name)| {
                // A result does not say its types, but its values do.
                let value = result.rows.iter().find_map(|row| row[c].as_ref());
                let data_type = value.map_or("", DataType::get_type);
                let align = match value {
                    Some(DataType::Integer(_) | DataType::Real(_)) => Align::Right,
                    _ => Align::Left,
                };
                Column::new(name, data_type, align)
            })
            .collect();
        ResultRows {
            columns,
            rows: Arc::new(result.rows),
        }
    }

    /// The names of the columns and the rows, without copying these.
    pub fn share(&self) -> (Vec<String>, SharedRows) {
        let names = self.columns.iter().map(|column| column.name.clone());
        (names.collect(), Arc::clone(&self.rows))
    }
}

impl RowSource for ResultRows {
    fn columns(&self) -> &[Column] {
        &self.columns
    }

    fn row_count(&self) -> usize {
        self.rows.len()
    }

    fn cell(&self, row: usize, column: usize) -> Option<String> {
        self.rows[row][column].as_ref().map(DataType::get_value)
    }

    fn glimpse(&self, row: usize, column: usize) -> Option<String> {
        self.rows[row][column].as_ref().map(glimpse)
    }
}

/// Why a database was not opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotOpened {
    /// Its file is encrypted, and opens only with its key ([`open_encrypted`]).
    Encrypted,
    /// The key given does not open it. It is said where the key is asked for.
    WrongKey(String),
    /// Anything else, in words the person can act on.
    Said(String),
}

impl std::fmt::Display for NotOpened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotOpened::Encrypted => f.write_str(tr!(
                "Este banco está criptografado: ele só abre com a sua chave.",
                "This database is encrypted: it opens only with its key."
            )),
            NotOpened::WrongKey(text) | NotOpened::Said(text) => f.write_str(text),
        }
    }
}

impl From<String> for NotOpened {
    fn from(text: String) -> Self {
        NotOpened::Said(text)
    }
}

/// Opens an existing database.
pub fn open(path: &Path) -> Result<FerrousDB, NotOpened> {
    // The engine takes a missing file for a new database, and locks a file
    // before it looks inside.
    let explain = |err: io::Error| match err.kind() {
        io::ErrorKind::NotFound => tr!(
            "O arquivo não existe. Ele pode ter sido movido, renomeado ou apagado.",
            "The file does not exist. It may have been moved, renamed or deleted."
        )
        .to_string(),
        _ => io_message(&err),
    };
    let kind = path.metadata().map_err(explain)?;
    if kind.is_dir() {
        return Err(io_message(&io::ErrorKind::IsADirectory.into()).into());
    }
    if !kind.is_file() {
        // Reading a pipe or a device could wait forever.
        return Err(tr!(
            "Isto não é um arquivo comum.",
            "This is not a regular file."
        )
        .to_string()
        .into());
    }
    let mut file = File::open(path).map_err(explain)?;
    let mut start = [0; 16];
    let read = file.read_exact(&mut start).is_ok();
    if read && &start == b"SQLite format 3\0" {
        return Err(tr!(
            "Este arquivo é um banco SQLite. Aqui só abrem bancos criados pelo FerrousDB.",
            "This file is a SQLite database. Only databases created by FerrousDB open here."
        )
        .to_string()
        .into());
    }
    // How a file written encrypted starts. Without its key the engine can
    // only call it damaged.
    if read && start.starts_with(b"FeENC001") {
        return Err(NotOpened::Encrypted);
    }
    drop(file);
    Ok(open_with_engine(path)?)
}

/// Opens an existing database whose file is encrypted with `key`.
pub fn open_encrypted(path: &Path, key: [u8; 32]) -> Result<FerrousDB, NotOpened> {
    match guard(|| FerrousDB::open_encrypted(path, key))? {
        Ok(db) => Ok(db),
        Err(err @ FerrousDBError::WrongKey { .. }) => Err(NotOpened::WrongKey(message(&err))),
        Err(err) => Err(NotOpened::Said(message(&err))),
    }
}

/// How many hexadecimal digits a key has: two for each of its 32 bytes.
const KEY_DIGITS: usize = 64;

/// The key written in `text`: 64 hexadecimal digits, the 32 bytes the library
/// takes, in order. Spaces and a `0x` before it are left out.
pub fn parse_key(text: &str) -> Result<[u8; 32], String> {
    let digits: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let digits = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
        .unwrap_or(&digits);
    if let Some(wrong) = digits.chars().find(|c| !c.is_ascii_hexdigit()) {
        return Err(tr!(
            format!("A chave só tem algarismos hexadecimais, de 0 a 9 e de a a f; “{wrong}” não é um deles."),
            format!("A key has only hexadecimal digits, 0 to 9 and a to f; “{wrong}” is not one of them.")
        ));
    }
    let count = digits.len();
    if count != KEY_DIGITS {
        return Err(tr!(
            format!("A chave tem {KEY_DIGITS} algarismos hexadecimais, os 32 bytes dela; esta tem {count}."),
            format!("A key has {KEY_DIGITS} hexadecimal digits, its 32 bytes; this one has {count}.")
        ));
    }
    let mut key = [0; 32];
    for (byte, pair) in key.iter_mut().zip(digits.as_bytes().chunks(2)) {
        let pair = std::str::from_utf8(pair).unwrap_or_default();
        *byte = u8::from_str_radix(pair, 16).unwrap_or_default();
    }
    Ok(key)
}

/// Starts a new database. Its file is written by the first change.
pub fn create(path: &Path) -> Result<FerrousDB, String> {
    if path.exists() {
        return Err(tr!(
            "Já existe um arquivo com esse nome. Abra-o, ou escolha outro nome para o banco novo.",
            "A file with this name already exists. Open it, or choose another name for the new database."
        )
        .to_string());
    }
    open_with_engine(path)
}

fn open_with_engine(path: &Path) -> Result<FerrousDB, String> {
    guard(|| FerrousDB::open(path)).and_then(|db| db.map_err(|err| message(&err)))
}

/// Runs engine code, turning a panic into an error.
fn guard<T>(work: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(work)).map_err(|_| {
        tr!(
            "O motor falhou de forma inesperada. Nada do que foi pedido foi gravado.",
            "The engine failed unexpectedly. Nothing that was asked for was saved."
        )
        .to_string()
    })
}

/// Which rows of a table are shown, and in which order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Arrangement {
    /// The columns the rows are sorted by, the most important first.
    pub sort: Vec<SortKey>,
    /// What a row has to satisfy, as in a `WHERE`. Empty for all rows.
    pub filter: String,
}

impl Arrangement {
    /// Whether it leaves the rows as they are.
    pub fn is_natural(&self) -> bool {
        self.sort.is_empty() && self.filter.trim().is_empty()
    }
}

/// The positions of the rows of a table, as they are arranged.
pub fn arrange(
    db: &FerrousDB,
    table: &str,
    arrangement: &Arrangement,
) -> Result<Vec<usize>, String> {
    guard(|| arranged(db, table, arrangement))?
}

fn arranged(db: &FerrousDB, name: &str, arrangement: &Arrangement) -> Result<Vec<usize>, String> {
    let gone = || message(&FerrousDBError::TableNotFound(name.to_string()));
    let table = db.tables.get(name).ok_or_else(gone)?;
    let filter = arrangement.filter.trim();
    let mut positions: Vec<usize> = if filter.is_empty() {
        (0..table.rows.len()).collect()
    } else {
        let all = table.rows.len().max(1);
        match db.get_page_where(name, Some(filter), 1, all, None, None) {
            // The rows are references into the table, so where each one is in
            // memory says its position.
            Ok(PageResult::Page(rows)) => {
                let first = table.rows.as_ptr() as usize;
                (rows.into_iter())
                    .map(|row| (std::ptr::from_ref(row) as usize - first) / size_of::<Row>())
                    .collect()
            }
            Ok(_) => return Err(gone()),
            Err(err) => return Err(filter_message(&err)),
        }
    };

    // As the engine sorts: NULL before any value, or after in descending
    // order, and equal rows in the order they were in.
    for key in arrangement.sort.iter().rev() {
        if key.column >= table.schema.len() {
            return Err(tr!(
                "A coluna da ordenação não existe mais.",
                "The sort column no longer exists."
            )
            .to_string());
        }
        // Each value is looked up once, and not in every comparison.
        let mut keyed: Vec<(Option<&DataType>, usize)> = (positions.into_iter())
            .map(|at| (table.rows[at].get(key.column), at))
            .collect();
        if key.descending {
            keyed.sort_by(|a, b| b.0.cmp(&a.0));
        } else {
            keyed.sort_by(|a, b| a.0.cmp(&b.0));
        }
        positions = keyed.into_iter().map(|(_, at)| at).collect();
    }
    Ok(positions)
}

/// The changes to one table.
pub struct TableEdits {
    pub table: String,
    pub edits: RowEdits,
}

/// Why changes were not written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveError {
    /// The table the problem is in, when it is in one.
    pub table: Option<String>,
    /// Position of the change that failed, when it was one of them.
    pub change: Option<usize>,
    pub message: String,
}

/// Writes all the changes, or none of them.
pub fn save(db: &mut FerrousDB, tables: &[TableEdits]) -> Result<(), SaveError> {
    let edits: Vec<(&str, &RowEdits)> = (tables.iter())
        .map(|one| (one.table.as_str(), &one.edits))
        .collect();
    let result = guard(|| db.edit_rows(&edits));
    if db.in_transaction() {
        // Left open by a panic.
        let _ = db.rollback();
    }
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(EditError { table, row, error })) => {
            let edits = (tables.iter()).find(|one| Some(&one.table) == table.as_ref());
            let change = match (edits, row) {
                (Some(one), Some(row)) => Some(change_of(&one.edits, row)),
                _ => None,
            };
            Err(SaveError {
                table,
                change,
                message: message(&error),
            })
        }
        Err(message) => Err(SaveError {
            table: None,
            change: None,
            message,
        }),
    }
}

/// Runs statements that change definitions, all of them or none.
pub fn define(db: &mut FerrousDB, statements: &[String]) -> Result<(), String> {
    let result = guard(|| match statements {
        [one] => db.execute(one).map(|_| ()),
        many => db.transaction(|db| {
            for statement in many {
                db.execute(statement)?;
            }
            Ok(())
        }),
    });
    if db.in_transaction() {
        // Left open by a panic.
        let _ = db.rollback();
    }
    result?.map_err(|err| rows_message(&err))
}

/// Takes the rows of a file, all or none.
pub fn import(
    db: &mut FerrousDB,
    sheet: &Sheet,
    plan: &import::Plan,
) -> Result<usize, import::ImportError> {
    let result = guard(|| import::run(db, sheet, plan));
    if db.in_transaction() {
        // Left open by a panic.
        let _ = db.rollback();
    }
    result.unwrap_or_else(|message| {
        Err(import::ImportError {
            line: None,
            message,
        })
    })
}

/// Writes the database to another file.
pub fn save_copy(db: &FerrousDB, path: &Path) -> Result<(), String> {
    guard(|| db.save_copy(path))?.map_err(|err| message(&err))
}

/// What a statement gave back.
#[derive(Debug)]
pub enum Answer {
    Rows(ResultRows),
    Message(String),
}

/// A statement of a text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    pub sql: String,
    /// Where it starts in the text, in bytes.
    pub start: usize,
}

impl Statement {
    /// Whether it can only read.
    pub fn only_reads(&self) -> bool {
        verb(&self.sql) == "SELECT"
    }

    fn is_of_transaction(&self) -> bool {
        matches!(
            verb(&self.sql).as_str(),
            "BEGIN" | "START" | "COMMIT" | "END" | "ROLLBACK"
        )
    }
}

/// Why a statement failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub message: String,
    /// Where in the text it is, in bytes, when it can be told.
    pub at: Option<Range<usize>>,
}

impl Failure {
    pub fn new(message: impl Into<String>) -> Self {
        Failure {
            message: message.into(),
            at: None,
        }
    }

    fn of(statement: &Statement, err: &FerrousDBError) -> Self {
        let at = explain::place(&statement.sql, err);
        Failure {
            message: message(err),
            at: at.map(|at| statement.start + at.start..statement.start + at.end),
        }
    }
}

/// A statement that was run.
#[derive(Debug)]
pub struct Step {
    pub statement: Statement,
    pub result: Result<Answer, Failure>,
    pub took: Duration,
    /// Whether what it changed was taken back because of another statement.
    pub undone: bool,
}

impl Step {
    /// Whether it changed the database, until it is taken back.
    fn changed(&self) -> bool {
        self.result.is_ok() && !self.statement.only_reads() && !self.statement.is_of_transaction()
    }
}

/// What running statements gave. They stop at the first one that fails.
#[derive(Debug, Default)]
pub struct Script {
    pub steps: Vec<Step>,
    /// What to know about them all.
    pub note: Option<String>,
}

impl Script {
    pub fn failed(&self) -> bool {
        self.steps.iter().any(|step| step.result.is_err())
    }

    /// Whether everything that was asked for was done and kept. What the text
    /// itself takes back was asked for.
    pub fn is_fine(&self) -> bool {
        !self.failed() && self.note.is_none()
    }
}

/// Runs statements that only read.
pub fn query_script(db: &FerrousDB, statements: Vec<Statement>) -> Script {
    let mut script = Script::default();
    for statement in statements {
        let start = Instant::now();
        let result = match guard(|| db.query(&statement.sql)) {
            Ok(Ok(result)) => Ok(Answer::Rows(ResultRows::new(result))),
            Ok(Err(err)) => Err(Failure::of(&statement, &err)),
            Err(message) => Err(Failure::new(message)),
        };
        let failed = result.is_err();
        script.steps.push(Step {
            statement,
            result,
            took: start.elapsed(),
            undone: false,
        });
        if failed {
            break;
        }
    }
    script
}

/// Runs statements that may change the database. With `together`, either all
/// of them are kept or none is. No transaction is left open.
pub fn run_script(db: &mut FerrousDB, statements: Vec<Statement>, together: bool) -> Script {
    let mut script = Script::default();
    let own = statements.iter().any(Statement::is_of_transaction);
    let together = together && !own && statements.len() > 1;
    if together {
        if let Err(err) = db.begin() {
            let failure = Failure::new(message(&err));
            script
                .steps
                .extend(statements.into_iter().next().map(|one| Step {
                    statement: one,
                    result: Err(failure),
                    took: Duration::ZERO,
                    undone: false,
                }));
            return script;
        }
    }
    // The first step of the transaction that is open.
    let mut open_at = together.then_some(0);
    for statement in statements {
        let start = Instant::now();
        let result = execute(db, &statement);
        let failed = result.is_err();
        match (open_at, db.in_transaction()) {
            (None, true) => open_at = Some(script.steps.len()),
            (Some(first), false) => {
                if verb(&statement.sql) == "ROLLBACK" {
                    undo(&mut script, first);
                }
                open_at = None;
            }
            _ => {}
        }
        script.steps.push(Step {
            statement,
            result,
            took: start.elapsed(),
            undone: false,
        });
        if failed {
            break;
        }
    }

    let failed = script.failed();
    if together && !failed {
        if let Err(err) = db.commit() {
            let why = message(&err);
            script.note = Some(tr!(
                format!("Nada foi gravado. {why}"),
                format!("Nothing was saved. {why}")
            ));
            undo(&mut script, 0);
        }
    } else if failed {
        // What the text itself took back before is another matter.
        let undone = open_at.is_some_and(|first| undo(&mut script, first));
        // What was changed before the error.
        let kept = script.steps.iter().filter(|step| step.changed());
        let kept = kept.filter(|step| !step.undone).count();
        let mut notes = Vec::new();
        match kept {
            0 => {}
            1 => notes.push(
                tr!(
                    "Um comando antes do erro já foi gravado.",
                    "One statement before the error was already saved."
                )
                .to_string(),
            ),
            n => notes.push(tr!(
                format!("{n} comandos antes do erro já foram gravados."),
                format!("{n} statements before the error were already saved.")
            )),
        }
        if undone {
            notes.push(if together {
                tr!(
                    "Nada foi gravado: o que veio antes do erro foi desfeito.",
                    "Nothing was saved: what came before the error was undone."
                )
                .to_string()
            } else {
                tr!(
                    "A transação foi desfeita por causa do erro.",
                    "The transaction was rolled back because of the error."
                )
                .to_string()
            });
        }
        script.note = (!notes.is_empty()).then(|| notes.join(" "));
    } else if let Some(first) = open_at {
        undo(&mut script, first);
        script.note = Some(
            tr!(
                "A transação não teve COMMIT, e por isso foi desfeita.",
                "The transaction had no COMMIT, so it was rolled back."
            )
            .to_string(),
        );
    }
    if db.in_transaction() {
        // Nothing here could end it.
        let _ = db.rollback();
    }
    script
}

/// Marks what the steps from one on changed as taken back. Returns whether
/// there was anything.
fn undo(script: &mut Script, first: usize) -> bool {
    let mut any = false;
    for step in script.steps.iter_mut().skip(first) {
        step.undone = step.changed();
        any |= step.undone;
    }
    any
}

/// Runs one statement.
fn execute(db: &mut FerrousDB, statement: &Statement) -> Result<Answer, Failure> {
    let verb = verb(&statement.sql);
    let output = guard(|| db.execute(&statement.sql)).map_err(Failure::new)?;
    let output = output.map_err(|err| Failure::of(statement, &err))?;
    Ok(match output {
        Output::Rows(result) => Answer::Rows(ResultRows::new(result)),
        Output::Affected { rows, .. } => Answer::Message(affected(&verb, rows)),
        Output::Done(_) => Answer::Message(done(&verb)),
    })
}

fn affected(verb: &str, rows: usize) -> String {
    let (one, many) = match verb {
        "INSERT" => tr!(
            ("linha inserida", "linhas inseridas"),
            ("row inserted", "rows inserted")
        ),
        "DELETE" => tr!(
            ("linha excluída", "linhas excluídas"),
            ("row deleted", "rows deleted")
        ),
        _ => tr!(
            ("linha alterada", "linhas alteradas"),
            ("row changed", "rows changed")
        ),
    };
    format!("{}.", count(rows, one, many))
}

fn done(verb: &str) -> String {
    match verb {
        "BEGIN" | "START" => tr!("Transação aberta.", "Transaction started."),
        "COMMIT" | "END" => tr!("Transação gravada.", "Transaction committed."),
        "ROLLBACK" => tr!("Transação desfeita.", "Transaction rolled back."),
        _ => tr!("Comando executado.", "Statement executed."),
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pending::{Pending, RowId};

    fn db(statements: &[&str]) -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        for statement in statements {
            db.execute(statement).unwrap();
        }
        db
    }

    fn people() -> FerrousDB {
        db(&[
            "CREATE TABLE pessoas (id INTEGER PRIMARY KEY, nome TEXT, ativa BOOLEAN)",
            "INSERT INTO pessoas VALUES (1, 'Ana', true), (2, 'Ivo', NULL), (3, NULL, false)",
        ])
    }

    /// Changes made to a table, as they are written and as SQL.
    struct Changed {
        edits: Vec<TableEdits>,
        sql: Vec<String>,
    }

    fn changes(
        db: &FerrousDB,
        name: &str,
        edit: impl FnOnce(&mut Pending, &StoredRows),
    ) -> Changed {
        let table = &db.tables[name];
        let columns = columns(&table.schema);
        let stored = StoredRows {
            columns: &columns,
            rows: &table.rows,
        };
        let mut pending = Pending::default();
        edit(&mut pending, &stored);
        let changes = pending.changes(&table_sql(table), &stored);
        Changed {
            edits: vec![TableEdits {
                table: name.to_string(),
                edits: pending.row_edits(&columns),
            }],
            sql: changes.into_iter().map(|change| change.sql).collect(),
        }
    }

    fn all(db: &FerrousDB, table: &str) -> Vec<Vec<Option<String>>> {
        let result = db.query(&format!("SELECT * FROM {table}")).unwrap();
        let text = |value: &Option<DataType>| value.as_ref().map(DataType::get_value);
        (result.rows.iter())
            .map(|row| row.iter().map(text).collect())
            .collect()
    }

    fn some(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    #[test]
    fn stored_rows_are_read_by_column_with_null_as_none() {
        let db = people();
        let columns = columns(&db.tables["pessoas"].schema);
        let rows = StoredRows {
            columns: &columns,
            rows: &db.tables["pessoas"].rows,
        };
        assert_eq!(rows.row_count(), 3);
        assert_eq!(rows.cell(0, 1), some("Ana"));
        assert_eq!(rows.cell(1, 2), None);
        assert_eq!(rows.cell(2, 2), some("false"));
        let aligns = |types: &[&str]| -> Vec<Align> {
            let of = |data_type: &&str| ColumnSchema::new("c".to_string(), data_type.to_string());
            let schema: Vec<ColumnSchema> = types.iter().map(of).collect();
            super::columns(&schema)
                .iter()
                .map(|one| one.align)
                .collect()
        };
        assert_eq!(aligns(&["INTEGER", "REAL"]), [Align::Right; 2]);
        assert_eq!(aligns(&["TEXT", "BOOLEAN", "BLOB"]), [Align::Left; 3]);
        assert_eq!(columns[0].align, Align::Right);
    }

    #[test]
    fn saving_writes_edits_deletions_and_new_rows() {
        let mut db = people();
        let changes = changes(&db, "pessoas", |pending, stored| {
            pending
                .set(stored, RowId::Stored(1), 1, some("Ana 'A' \\ -- ; \n fim"))
                .unwrap();
            pending.set(stored, RowId::Stored(2), 1, None).unwrap();
            pending.toggle_delete(&[RowId::Stored(3)]);
            let row = pending.insert(stored.columns().len());
            pending.set(stored, row, 0, some("3")).unwrap();
        });
        assert_eq!(save(&mut db, &changes.edits), Ok(()));
        assert_eq!(
            all(&db, "pessoas"),
            [
                vec![some("1"), some("Ana 'A' \\ -- ; \n fim"), some("true")],
                vec![some("2"), None, None],
                vec![some("3"), None, None],
            ]
        );
    }

    /// The cells of a column that the database computes are not changed, and
    /// no statement gives it a value.
    #[test]
    fn a_column_the_database_computes_is_left_to_it() {
        use crate::pending::Overlay;
        let mut db = db(&[
            "CREATE TABLE riscos (pontos INTEGER, nivel TEXT GENERATED ALWAYS AS \
             (CASE WHEN pontos >= 90 THEN 'alto' ELSE 'baixo' END) STORED)",
            "INSERT INTO riscos (pontos) VALUES (95), (10)",
        ]);
        let told = "A coluna nivel é calculada pelo banco: ela não recebe valor.";
        let changes = changes(&db, "riscos", |pending, stored| {
            let generated: Vec<bool> = (stored.columns().iter())
                .map(|column| column.generated)
                .collect();
            assert_eq!(generated, [false, true]);
            let overlay = Overlay::new(StoredRows { ..*stored }, pending);
            assert!(overlay.can_edit(0) && !overlay.can_edit(1));
            assert!(!stored.can_edit(0), "only what is edited through");

            let first = RowId::Stored(1);
            for value in [some("alto"), some(""), None] {
                let refused = pending.set(stored, first, 1, value);
                assert_eq!(refused, Err(told.to_string()));
            }
            pending
                .set(stored, RowId::Stored(2), 0, some("90"))
                .unwrap();
            let row = pending.insert(stored.columns().len());
            assert!(pending.set(stored, row, 1, some("alto")).is_err());
            pending.set(stored, row, 0, some("5")).unwrap();
        });
        assert_eq!(
            changes.sql,
            [
                "UPDATE riscos SET pontos = 90 WHERE rowid = 2;",
                "INSERT INTO riscos (pontos) VALUES (5);",
            ]
        );
        assert_eq!(save(&mut db, &changes.edits), Ok(()));
        assert_eq!(
            all(&db, "riscos"),
            [
                vec![some("95"), some("alto")],
                vec![some("90"), some("alto")],
                vec![some("5"), some("baixo")],
            ]
        );
        // What the engine says to a value for it is told in the same words.
        let error = db.execute("UPDATE riscos SET nivel = 'alto'").unwrap_err();
        assert_eq!(explain::message(&error), told);
    }

    #[test]
    fn a_change_that_fails_leaves_everything_as_it_was() {
        let mut db = people();
        let before = all(&db, "pessoas");
        let changes = changes(&db, "pessoas", |pending, stored| {
            pending
                .set(stored, RowId::Stored(1), 1, some("Outra"))
                .unwrap();
            let row = pending.insert(stored.columns().len());
            pending.set(stored, row, 0, some("2")).unwrap();
        });
        let error = save(&mut db, &changes.edits).unwrap_err();
        assert_eq!(error.change, Some(1));
        assert!(
            error.message.contains("chave primária"),
            "{}",
            error.message
        );
        assert_eq!(all(&db, "pessoas"), before);
        assert!(!db.in_transaction());
    }

    #[test]
    fn rows_without_a_key_are_found_by_their_ids() {
        let mut db = db(&[
            "CREATE TABLE notas (aluno TEXT, nota INTEGER)",
            "INSERT INTO notas VALUES ('Ana', 7), ('Ana', NULL), ('Ivo', 7), ('Ivo', 7)",
        ]);
        let unique = changes(&db, "notas", |pending, stored| {
            pending.set(stored, RowId::Stored(2), 1, some("9")).unwrap();
        });
        assert_eq!(unique.sql[0], "UPDATE notas SET nota = 9 WHERE rowid = 2;");
        assert_eq!(save(&mut db, &unique.edits), Ok(()));
        assert_eq!(all(&db, "notas")[1], [some("Ana"), some("9")]);

        let repeated = changes(&db, "notas", |pending, _| {
            pending.toggle_delete(&[RowId::Stored(4)]);
        });
        // Only the row that was marked goes, and the SQL says so.
        assert_eq!(repeated.sql[0], "DELETE FROM notas WHERE rowid = 4;");
        assert_eq!(save(&mut db, &repeated.edits), Ok(()));
        assert_eq!(all(&db, "notas").len(), 3);
        assert_eq!(all(&db, "notas")[2], [some("Ivo"), some("7")]);

        db.execute("DELETE FROM notas WHERE aluno = 'Ivo'").unwrap();
        db.execute("INSERT INTO notas VALUES ('Eva', 8)").unwrap();
        let table = &db.tables["notas"];
        let columns = columns(&table.schema);
        let rows = StoredRows {
            columns: &columns,
            rows: &table.rows,
        };
        let positions: Vec<_> = (1..=6).map(|id| rows.position(id)).collect();
        assert_eq!(positions, [Some(0), Some(1), None, None, Some(2), None]);
        assert_eq!(rows.value(5, 0), some("Eva"));
    }

    /// Also in a table where rows can be the same.
    #[test]
    fn the_reviewed_sql_of_a_table_without_a_key_does_the_same_too() {
        let table = || {
            db(&[
                "CREATE TABLE m (a TEXT, r REAL, z BLOB)",
                "INSERT INTO m VALUES ('x', 1, x'00'), ('x', 1, x'00'), ('y', NULL, NULL), ('x', 1, x'00')",
                "DELETE FROM m WHERE a = 'y'",
            ])
        };
        let mut db = table();
        let changes = changes(&db, "m", |pending, stored| {
            let mut set = |row, column, value| {
                pending.set(stored, row, column, value).unwrap();
            };
            set(RowId::Stored(4), 1, some("2,5"));
            set(RowId::Stored(4), 2, some("ff00"));
            set(RowId::Stored(1), 2, None);
            pending.toggle_delete(&[RowId::Stored(2)]);
            let new = pending.insert(3);
            pending.set(stored, new, 1, some("7")).unwrap();
            pending.set(stored, new, 2, some("x'0a'")).unwrap();
        });
        assert_eq!(
            changes.sql,
            [
                "DELETE FROM m WHERE rowid = 2;",
                "UPDATE m SET z = NULL WHERE rowid = 1;",
                "UPDATE m SET r = 2.5, z = x'FF00' WHERE rowid = 4;",
                "INSERT INTO m (r, z) VALUES (7.0, x'0A');",
            ]
        );
        let mut by_sql = table();
        for sql in &changes.sql {
            by_sql.execute(sql).unwrap();
        }
        assert_eq!(save(&mut db, &changes.edits), Ok(()));
        assert!(db == by_sql);
    }

    /// Where `rowid` is a column like any other.
    #[test]
    fn a_column_called_rowid_is_not_taken_for_the_id() {
        let mut db = db(&[
            "CREATE TABLE t (rowid INTEGER, v TEXT)",
            "INSERT INTO t VALUES (10, 'a'), (10, NULL), (3, 'c')",
        ]);
        let changes = changes(&db, "t", |pending, stored| {
            pending.set(stored, RowId::Stored(2), 1, some("x")).unwrap();
            pending.toggle_delete(&[RowId::Stored(3)]);
        });
        assert_eq!(
            changes.sql,
            [
                "DELETE FROM t WHERE rowid = 3 AND v = 'c'; -- só a linha 3",
                "UPDATE t SET v = 'x' WHERE rowid = 10 AND v IS NULL; -- só a linha 2",
            ]
        );
        assert_eq!(save(&mut db, &changes.edits), Ok(()));
        assert_eq!(
            all(&db, "t"),
            [[some("10"), some("a")], [some("10"), some("x")]]
        );
    }

    #[test]
    fn large_blobs_are_only_seen_in_part() {
        let mut db = db(&["CREATE TABLE m (z BLOB)"]);
        for bytes in [24, 25, 1_234_567] {
            let blob = DataType::Blob(vec![0xab; bytes].into());
            db.insert_into("m", [("z".to_string(), blob)].into())
                .unwrap();
        }
        let table = &db.tables["m"];
        let columns = columns(&table.schema);
        let rows = StoredRows {
            columns: &columns,
            rows: &table.rows,
        };
        let start = "AB".repeat(24);
        assert_eq!(rows.glimpse(0, 0), rows.cell(0, 0));
        assert_eq!(rows.glimpse(1, 0), Some(format!("25 bytes: x'{start}…")));
        let large = format!("1.234.567 bytes: x'{start}…");
        assert_eq!(rows.glimpse(2, 0).as_ref(), Some(&large));
        // The same when it waits to be written.
        let all = rows.cell(2, 0).unwrap();
        assert_eq!(crate::pending::glimpse(&all), large);
    }

    /// What is written is what the SQL that was reviewed does.
    #[test]
    fn the_reviewed_sql_does_the_same_as_what_is_written() {
        let mut db = people();
        let changes = changes(&db, "pessoas", |pending, stored| {
            let set = |pending: &mut Pending, row, column, value| {
                pending.set(stored, row, column, value).unwrap();
            };
            set(pending, RowId::Stored(1), 1, some("D'Ávila -- ;"));
            set(pending, RowId::Stored(2), 2, some("true"));
            set(pending, RowId::Stored(2), 1, None);
            pending.toggle_delete(&[RowId::Stored(3)]);
            let new = pending.insert(3);
            set(pending, new, 0, some("3"));
            set(pending, new, 1, some(""));
        });
        let mut by_sql = people();
        for sql in &changes.sql {
            by_sql.execute(sql).unwrap();
        }
        assert_eq!(save(&mut db, &changes.edits), Ok(()));
        assert!(db == by_sql);
    }

    #[test]
    fn names_that_need_quotes_are_quoted() {
        let mut db = db(&[
            "CREATE TABLE \"minha tabela\" (\"select\" INTEGER PRIMARY KEY, \"a b\" TEXT)",
            "INSERT INTO \"minha tabela\" VALUES (1, 'x')",
        ]);
        let changes = changes(&db, "minha tabela", |pending, stored| {
            pending.set(stored, RowId::Stored(1), 1, some("y")).unwrap();
        });
        assert_eq!(save(&mut db, &changes.edits), Ok(()));
        assert_eq!(all(&db, "\"minha tabela\"")[0][1], some("y"));
    }

    #[test]
    fn a_table_at_fault_is_named() {
        let mut db = people();
        db.execute("CREATE TABLE t (a INTEGER)").unwrap();
        let good = changes(&db, "t", |pending, stored| {
            let row = pending.insert(1);
            pending.set(stored, row, 0, some("1")).unwrap();
        });
        let bad = changes(&db, "pessoas", |pending, stored| {
            pending.set(stored, RowId::Stored(2), 0, some("1")).unwrap();
        });
        let both: Vec<TableEdits> = good.edits.into_iter().chain(bad.edits).collect();
        let error = save(&mut db, &both).unwrap_err();
        assert_eq!(error.table.as_deref(), Some("pessoas"));
        assert_eq!(error.change, Some(0));
        assert!(all(&db, "t").is_empty());
    }

    fn key(column: usize, descending: bool) -> SortKey {
        SortKey { column, descending }
    }

    #[test]
    fn rows_are_arranged_as_the_engine_would() {
        let db = db(&[
            "CREATE TABLE t (a INTEGER, b TEXT)",
            "INSERT INTO t VALUES (3, 'x'), (NULL, 'y'), (1, 'x'), (3, 'a'), (2, NULL)",
        ]);
        let arrange = |filter: &str, sort: &[SortKey]| {
            let arrangement = Arrangement {
                sort: sort.to_vec(),
                filter: filter.to_string(),
            };
            super::arrange(&db, "t", &arrangement)
        };
        let rows = |sql: &str| db.query(sql).unwrap().rows;
        let same = |positions: Vec<usize>, sql: &str| {
            let table = &db.tables["t"].rows;
            let shown: Vec<Vec<Option<DataType>>> = positions
                .iter()
                .map(|&at| table[at].values.clone())
                .collect();
            assert_eq!(shown, rows(sql), "{sql}");
        };
        same(arrange("", &[]).unwrap(), "SELECT * FROM t");
        same(
            arrange("", &[key(0, false)]).unwrap(),
            "SELECT * FROM t ORDER BY a",
        );
        same(
            arrange("", &[key(0, true)]).unwrap(),
            "SELECT * FROM t ORDER BY a DESC",
        );
        same(
            arrange("", &[key(1, true), key(0, false)]).unwrap(),
            "SELECT * FROM t ORDER BY b DESC, a",
        );
        same(
            arrange(" a >= 2 ", &[key(1, false)]).unwrap(),
            "SELECT * FROM t WHERE a >= 2 ORDER BY b",
        );
        assert_eq!(arrange("a = 99", &[]), Ok(vec![]));
        assert_eq!(arrange("b IS NULL", &[]), Ok(vec![4]));
    }

    #[test]
    fn a_filter_that_is_not_understood_is_explained() {
        let db = people();
        let say = |filter: &str| {
            let arrangement = Arrangement {
                filter: filter.to_string(),
                ..Default::default()
            };
            super::arrange(&db, "pessoas", &arrangement).unwrap_err()
        };
        assert!(say("id >").contains("O filtro está incompleto"));
        assert!(say("id = 1 ORDER BY id").contains("O filtro não foi entendido"));
        assert!(say("id = 1; SELECT 2").contains("O filtro não foi entendido"));
        assert_eq!(say("nada = 1"), "A coluna nada não existe.");
        assert!(say("id = 'abc'").contains("tipo"));
        let none = super::arrange(&db, "sumiu", &Arrangement::default());
        assert!(none.is_err());
        let gone = Arrangement {
            sort: vec![key(9, false)],
            ..Default::default()
        };
        assert!(super::arrange(&db, "pessoas", &gone).is_err());
    }

    #[test]
    fn an_empty_table_can_be_arranged() {
        let db = db(&["CREATE TABLE t (a INTEGER)"]);
        let arrangement = Arrangement {
            sort: vec![key(0, true)],
            filter: "a > 1".to_string(),
        };
        assert_eq!(super::arrange(&db, "t", &arrangement), Ok(vec![]));
    }

    #[test]
    fn a_unique_column_that_is_never_null_identifies_the_row() {
        let db = db(&["CREATE TABLE t (a TEXT UNIQUE, b TEXT UNIQUE NOT NULL, c TEXT)"]);
        assert_eq!(table_sql(&db.tables["t"]).key, Some(1));
        let db = self::db(&["CREATE TABLE t (a TEXT UNIQUE NOT NULL, b INTEGER PRIMARY KEY)"]);
        assert_eq!(table_sql(&db.tables["t"]).key, Some(1));
        let db = self::db(&["CREATE TABLE t (a TEXT UNIQUE, b TEXT NOT NULL)"]);
        assert_eq!(table_sql(&db.tables["t"]).key, None);
    }

    fn script(sql: &str) -> Vec<Statement> {
        let found = crate::editor::statements::statements(sql);
        (found.into_iter())
            .map(|range| Statement {
                start: range.start,
                sql: sql[range].to_string(),
            })
            .collect()
    }

    fn run(db: &mut FerrousDB, sql: &str, together: bool) -> Script {
        let script = run_script(db, script(sql), together);
        assert!(!db.in_transaction(), "{sql}");
        script
    }

    /// What each step gave, in few words.
    fn told(script: &Script) -> Vec<String> {
        let one = |step: &Step| {
            let text = match &step.result {
                Ok(Answer::Rows(rows)) => format!("{} linhas", rows.row_count()),
                Ok(Answer::Message(text)) => text.clone(),
                Err(failure) => format!("erro: {}", failure.message),
            };
            match step.undone {
                true => format!("{text} (desfeito)"),
                false => text,
            }
        };
        script.steps.iter().map(one).collect()
    }

    #[test]
    fn a_statement_that_only_reads_is_told_from_one_that_writes() {
        let reads = |sql: &str| {
            let one = Statement {
                sql: sql.to_string(),
                start: 0,
            };
            one.only_reads()
        };
        for sql in [
            "SELECT 1",
            "  -- nota\n select * from t",
            "/* a */SELECT a FROM t",
        ] {
            assert!(reads(sql), "{sql}");
        }
        for sql in [
            "",
            "INSERT INTO t VALUES (1)",
            "-- SELECT\nUPDATE t SET a = 1",
            "selected",
        ] {
            assert!(!reads(sql), "{sql}");
        }
    }

    #[test]
    fn statements_are_run_in_order_until_one_fails() {
        let mut db = people();
        let sql = "SELECT id FROM pessoas;\nINSERT INTO pessoas (id) VALUES (8), (9);\nSELECT nada FROM pessoas;\nCREATE TABLE t (a INTEGER)";
        let script = run(&mut db, sql, false);
        assert_eq!(
            told(&script),
            [
                "3 linhas",
                "2 linhas inseridas.",
                "erro: A coluna nada não existe."
            ]
        );
        assert_eq!(
            script.note.as_deref(),
            Some("Um comando antes do erro já foi gravado.")
        );
        assert_eq!(all(&db, "pessoas").len(), 5);
        assert!(!db.tables.contains_key("t"));
        let Err(failure) = &script.steps[2].result else {
            panic!("it fails");
        };
        assert_eq!(&sql[failure.at.clone().unwrap()], "nada");
    }

    /// The end of a trigger is not that of a transaction, so a text with one
    /// in it is still all or nothing.
    #[test]
    fn a_trigger_does_not_undo_what_together_means() {
        let text = "CREATE TABLE x (a INT); INSERT INTO x VALUES (1);\n\
                    CREATE TRIGGER IF NOT EXISTS g BEFORE UPDATE ON x FOR EACH ROW\n\
                    BEGIN\n  UPDATE x SET a = 2;\nEND;";
        let mut db = db(&[]);
        let ran = run(&mut db, text, true);
        assert_eq!(ran.steps.len(), 3);
        assert!(!db.tables.contains_key("x"), "nothing is kept");
        assert_eq!(
            ran.note.as_deref(),
            Some("Nada foi gravado: o que veio antes do erro foi desfeito.")
        );
        let failure = ran.steps[2].result.as_ref().unwrap_err();
        assert_eq!(
            failure.message,
            "O motor não aceita gatilho que não seja AFTER."
        );
        let text = text.replace("BEFORE", "AFTER");
        let ran = run(&mut db, &text, true);
        assert!(ran.is_fine(), "{:?}", ran.note);
        assert!(db.triggers.contains_key("g"));
        // Alone, the word is still the end of a transaction.
        assert!(script("END")[0].is_of_transaction());
    }

    #[test]
    fn together_either_all_is_kept_or_nothing_is() {
        let mut db = people();
        let before = all(&db, "pessoas");
        let script = run(
            &mut db,
            "INSERT INTO pessoas (id) VALUES (8); SELECT id FROM pessoas; INSERT INTO pessoas (id) VALUES (1)",
            true,
        );
        let told = told(&script);
        assert_eq!(told[0], "1 linha inserida. (desfeito)");
        assert_eq!(told[1], "4 linhas", "it saw what came before");
        assert!(told[2].contains("chave primária"));
        assert!(script.note.unwrap().contains("Nada foi gravado"));
        assert_eq!(all(&db, "pessoas"), before);

        let script = run(
            &mut db,
            "INSERT INTO pessoas (id) VALUES (8); UPDATE pessoas SET nome = 'x' WHERE id = 8",
            true,
        );
        assert!(!script.failed() && script.note.is_none());
        assert_eq!(all(&db, "pessoas").len(), 4);
    }

    #[test]
    fn transactions_written_in_the_text_work_and_none_is_left_open() {
        let mut db = people();
        let script = run(
            &mut db,
            "BEGIN; INSERT INTO pessoas (id) VALUES (8); COMMIT; INSERT INTO pessoas (id) VALUES (9)",
            true,
        );
        assert_eq!(
            told(&script),
            [
                "Transação aberta.",
                "1 linha inserida.",
                "Transação gravada.",
                "1 linha inserida."
            ]
        );
        assert_eq!(all(&db, "pessoas").len(), 5);

        let script = run(
            &mut db,
            "BEGIN; INSERT INTO pessoas (id) VALUES (10)",
            false,
        );
        assert!(told(&script)[1].ends_with("(desfeito)"));
        assert!(!script.is_fine(), "it was not kept");
        assert!(script.note.unwrap().contains("não teve COMMIT"));
        assert_eq!(all(&db, "pessoas").len(), 5);

        let script = run(
            &mut db,
            "INSERT INTO pessoas (id) VALUES (11); BEGIN; INSERT INTO pessoas (id) VALUES (12); SELECT x FROM pessoas",
            false,
        );
        assert_eq!(told(&script)[0], "1 linha inserida.");
        assert!(told(&script)[2].ends_with("(desfeito)"));
        let note = script.note.unwrap();
        assert!(note.contains("já foi gravado") && note.contains("desfeita por causa do erro"));
        assert_eq!(all(&db, "pessoas").len(), 6);

        let script = run(&mut db, "COMMIT", false);
        assert!(told(&script)[0].contains("Não há transação aberta"));
        let script = run(
            &mut db,
            "BEGIN; INSERT INTO pessoas (id) VALUES (20); ROLLBACK",
            false,
        );
        assert_eq!(told(&script)[2], "Transação desfeita.");
        assert_eq!(told(&script)[1], "1 linha inserida. (desfeito)");
        assert!(script.is_fine(), "it was asked for");
        assert_eq!(all(&db, "pessoas").len(), 6);

        let script = run(
            &mut db,
            "BEGIN; INSERT INTO pessoas (id) VALUES (20); ROLLBACK; SELECT x FROM pessoas",
            false,
        );
        assert_eq!(script.note, None, "the error took nothing back");
    }

    #[test]
    fn what_statements_did_is_told_in_english() {
        use crate::i18n::{with, Language};
        with(Language::English, || {
            let mut db = people();
            let script = run(
                &mut db,
                "INSERT INTO pessoas (id) VALUES (8), (9); DELETE FROM pessoas WHERE id = 8; \
                 UPDATE pessoas SET nome = 'x' WHERE id = 9; SELECT nada FROM pessoas",
                false,
            );
            assert_eq!(
                told(&script)[..3],
                ["2 rows inserted.", "1 row deleted.", "1 row changed."]
            );
            assert_eq!(
                script.note.as_deref(),
                Some("3 statements before the error were already saved.")
            );
            let script = run(
                &mut db,
                "BEGIN; INSERT INTO pessoas (id) VALUES (10)",
                false,
            );
            assert_eq!(told(&script)[0], "Transaction started.");
            assert_eq!(
                script.note.as_deref(),
                Some("The transaction had no COMMIT, so it was rolled back.")
            );
            let script = run(&mut db, "BEGIN; ROLLBACK", false);
            assert_eq!(
                told(&script),
                ["Transaction started.", "Transaction rolled back."]
            );
            let script = run(&mut db, "CREATE TABLE t (a INTEGER)", false);
            assert_eq!(told(&script), ["Statement executed."]);

            let missing = std::env::temp_dir().join("ferrous-gui-gone-in-english.ferrous");
            assert_eq!(
                open(&missing).err().unwrap().to_string(),
                "The file does not exist. It may have been moved, renamed or deleted."
            );
        });
    }

    #[test]
    fn reading_never_writes() {
        let db = people();
        let script = query_script(
            &db,
            script("SELECT nome, id FROM pessoas ORDER BY id; SELECT id FROM pessoas WHERE id = 1"),
        );
        let Ok(Answer::Rows(rows)) = &script.steps[0].result else {
            panic!("rows were expected");
        };
        assert_eq!(rows.row_count(), 3);
        assert_eq!(rows.columns()[1].align, Align::Right);
        assert_eq!(rows.cell(2, 0), None);
        assert_eq!(told(&script)[1], "1 linhas");
        // Whole or not, numbers are on the right.
        let script = query_script(&db, self::script("SELECT AVG(id), MAX(nome) FROM pessoas"));
        let Ok(Answer::Rows(rows)) = &script.steps[0].result else {
            panic!("rows were expected");
        };
        assert_eq!(rows.columns()[0].align, Align::Right);
        assert_eq!(rows.columns()[1].align, Align::Left);
        let script = query_script(&db, self::script("INSERT INTO pessoas (id) VALUES (9)"));
        assert!(script.failed());
        assert_eq!(all(&db, "pessoas").len(), 3);
    }

    #[test]
    fn files_that_are_not_databases_are_refused_and_left_alone() {
        let dir = std::env::temp_dir().join(format!("ferrous-gui-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let say = |path: &Path| {
            open(path)
                .err()
                .map(|err| err.to_string())
                .unwrap_or_default()
        };

        let missing = dir.join("sumiu.ferrous");
        assert!(say(&missing).contains("não existe"));
        assert!(!missing.exists());

        let sqlite = dir.join("outro.db");
        std::fs::write(&sqlite, b"SQLite format 3\0resto do arquivo").unwrap();
        assert!(say(&sqlite).contains("SQLite"));

        let junk = dir.join("lixo.ferrous");
        std::fs::write(&junk, b"isto nao e um banco").unwrap();
        assert!(say(&junk).contains("não é um banco do FerrousDB"));
        assert_eq!(std::fs::read(&junk).unwrap(), b"isto nao e um banco");
        assert!(create(&junk).err().unwrap().contains("Já existe"));
        assert!(!dir.join("outro.db.lock").exists());

        assert!(say(&dir).contains("pasta"));
        #[cfg(unix)]
        assert!(say(Path::new("/dev/null")).contains("não é um arquivo comum"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_encrypted_database_asks_for_its_key_and_opens_only_with_it() {
        let dir =
            std::env::temp_dir().join(format!("ferrous-gui-encrypted-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cofre.ferrous");
        {
            let db = ferrous_db::Database::open_encrypted(&path, [0x42; 32]).unwrap();
            let mut conn = db.connect();
            conn.execute("CREATE TABLE t (a INTEGER)").unwrap();
            conn.execute("INSERT INTO t VALUES (1)").unwrap();
        }
        // Every file in the directory, with what is in it.
        let files = || {
            let mut files: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    let bytes = std::fs::read(&path).unwrap();
                    (path, bytes)
                })
                .collect();
            files.sort();
            files
        };
        let before = files();
        let (_, bytes) = before.iter().find(|(file, _)| *file == path).unwrap();
        assert!(bytes.starts_with(b"FeENC001"));

        assert_eq!(open(&path).err(), Some(NotOpened::Encrypted));
        assert_eq!(files(), before);

        // Opening locks it: the lock, empty, is all that is new.
        let other = |files: Vec<(std::path::PathBuf, Vec<u8>)>| {
            let lock = |file: &Path| file.extension().is_some_and(|e| e == "lock");
            let rest = files
                .into_iter()
                .filter(|(file, bytes)| !(lock(file) && bytes.is_empty()));
            rest.collect::<Vec<_>>()
        };
        let Err(NotOpened::WrongKey(said)) = open_encrypted(&path, [0x99; 32]) else {
            panic!("a wrong key opened it");
        };
        assert!(said.contains("Esta chave não abre o banco"), "{said}");
        assert_eq!(other(files()), before);

        let mut db = open_encrypted(&path, [0x42; 32]).unwrap();
        assert!(db.is_encrypted());
        db.execute("INSERT INTO t VALUES (2)").unwrap();
        db.execute("CREATE TABLE s (note TEXT)").unwrap();
        db.execute("INSERT INTO s VALUES ('SEGREDO_DO_COFRE')")
            .unwrap();
        let (_, bytes) = files().into_iter().find(|(file, _)| *file == path).unwrap();
        assert!(bytes.starts_with(b"FeENC001"));
        for (file, bytes) in files() {
            assert!(!bytes.windows(7).any(|w| w == b"SEGREDO"), "{file:?}");
        }
        drop(db);
        let db = ferrous_db::Database::open_encrypted(&path, [0x42; 32]).unwrap();
        let rows = db
            .connect()
            .query("SELECT a FROM t ORDER BY a")
            .unwrap()
            .rows;
        assert_eq!(rows.len(), 2);
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_key_is_64_hexadecimal_digits() {
        let digits = "00112233445566778899aabbccddeeff00112233445566778899AABBCCDDEEFF";
        let key = parse_key(digits).unwrap();
        assert_eq!(key[..4], [0x00, 0x11, 0x22, 0x33]);
        assert_eq!(key[31], 0xff);
        // Spaces, line breaks and a `0x` before it are left out.
        let spaced = format!("0x{} \n {}", &digits[..32], &digits[32..]);
        assert_eq!(parse_key(&spaced).unwrap(), key);

        let short = parse_key("abcd").unwrap_err();
        assert!(short.contains("64") && short.contains("tem 4"), "{short}");
        let wrong = parse_key(&digits.replace('9', "g")).unwrap_err();
        assert!(wrong.contains("“g”"), "{wrong}");
        assert!(parse_key("").is_err());
        assert!(parse_key("ç").unwrap_err().contains("“ç”"));
    }

    #[test]
    fn a_database_open_elsewhere_is_explained() {
        let dir = std::env::temp_dir().join(format!("ferrous-gui-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.ferrous");
        let mut first = create(&path).unwrap();
        first.execute("CREATE TABLE t (a INTEGER)").unwrap();
        assert!(open(&path)
            .err()
            .unwrap()
            .to_string()
            .contains("já está aberto"));
        drop(first);
        assert!(open(&path).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
