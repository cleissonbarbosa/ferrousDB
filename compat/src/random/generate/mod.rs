//! The statements of a random run: tables of INTEGER, REAL, TEXT and BLOB
//! columns with NOT NULL, UNIQUE, CHECK, DEFAULT and REFERENCES; INSERT,
//! UPDATE and DELETE; SELECT with WHERE, joins, GROUP BY, aggregates, HAVING,
//! DISTINCT, ORDER BY, LIMIT and OFFSET; indexes, views, AFTER triggers,
//! generated columns, ALTER TABLE and transactions.
//!
//! Each is written in the part of SQL that SQLite and FerrousDB read the same
//! way, so that where they part is a finding. What differs on purpose, as
//! `docs/compat.md` shows it, is never written:
//!
//! - Every value has the type of its column, and every comparison is between
//!   two values of one type or two numbers. FerrousDB converts nothing, and
//!   SQLite converts by the affinity of a column.
//! - Every item of a SELECT is named with `AS`: SQLite promises no other name.
//! - A SELECT is ordered by every column it gives, or not at all, and has a
//!   `LIMIT` only when it is ordered, so that both give the same rows.
//! - There is no `LIKE`, whose case SQLite ignores, and texts are ASCII, whose
//!   case both change the same way.
//! - `/` and `%` divide by a literal that is not zero: SQLite gives NULL for a
//!   division by zero, and FerrousDB an error.
//! - The key of a row is always given, and never NULL ([`Known::NullKey`]).
//! - A foreign key points to a PRIMARY KEY or UNIQUE column of the same type,
//!   and no table or view is dropped while another one needs it.
//! - A trigger writes to a table without triggers, so that none fires
//!   itself, which SQLite does not do by default. ALTER TABLE changes only
//!   tables that no view or trigger names, as FerrousDB refuses to change
//!   those and SQLite changes them along.
//! - An INSERT into a table with a generated column names its columns:
//!   without a list, SQLite expects no value for a generated column, and
//!   FerrousDB expects DEFAULT.
//! - Reals are quarters, and divided only by powers of two, so that a sum is
//!   the same in whatever order it is added up.
//!
//! The differences that runs kept finding are each a [`Known`], and those in
//! [`AVOIDED`] are not written.

use std::fmt;

use super::Rng;

mod changes;
mod expression;
mod query;
mod schema;

/// What a run found, and what the generator stays away from while it is in
/// [`AVOIDED`], so that a run finds something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Known {
    /// Deliberate, in `docs/sql.md` (Constraints). SQLite checks UNIQUE and
    /// PRIMARY KEY row by row in an UPDATE, so `UPDATE t SET id = id + 1`
    /// fails as soon as one row takes a key that another one has not left
    /// yet. FerrousDB checks them on the table the statement leaves, as the
    /// SQL standard does. An UPDATE that sets such a column names one row by
    /// its key.
    UniqueRowByRow,
    /// Deliberate, in `docs/compat.md` (INTEGER PRIMARY KEY is the rowid,
    /// PRIMARY KEY) and `docs/sql.md` (a PRIMARY KEY accepts no NULL): SQLite
    /// gives a NULL INTEGER PRIMARY KEY the next rowid, and keeps a NULL in a
    /// key of another type, where FerrousDB refuses both. A key is given a
    /// value that is never NULL, with COALESCE where it is computed.
    NullKey,
    /// Deliberate, in `docs/sql.md` (Types and literals): a whole number is
    /// kept by a REAL column only if a REAL holds it exactly, and SQLite
    /// rounds it (`INSERT INTO r (x) VALUES (9007199254740993)` is a type
    /// mismatch here). The integers given to REAL columns are small.
    InexactReal,
    /// Deliberate, in `docs/sql.md` (Expressions). SQLite takes the whole
    /// part of each operand, so `5.5 % 2` is 1.0. FerrousDB keeps the
    /// fraction and gives 1.5. `%` is written between integers only.
    RealRemainder,
    /// Deliberate, in `docs/sql.md` (Expressions). A REAL cast to TEXT uses
    /// the fewest digits that read back as the same number in FerrousDB,
    /// which may differ from SQLite's formatting. Only literals whose
    /// digits both write the same are cast to TEXT.
    RealAsText,
    /// Deliberate, in `docs/sql.md` (Functions). `HEX(NULL)` is `''` in
    /// SQLite and NULL in FerrousDB. HEX is given a value that is not NULL,
    /// with COALESCE.
    HexOfNull,
    /// Deliberate: AND and OR stop at what decides them in FerrousDB
    /// (`docs/sql.md`, Expressions), and SQLite does not promise an order, so
    /// a part that fails, such as `ABS(-9223372036854775808)` (integer
    /// overflow), can fail in SQLite where FerrousDB never computes it. The
    /// smallest INTEGER is not written, so it is rare in a column.
    FailureOrder,
    /// Deliberate, in `docs/sql.md`: SUM over integers fails in FerrousDB
    /// only when the total does not fit 64 bits, and in SQLite as soon as a
    /// sum along the way does not, which depends on the order of the rows.
    /// SQLite also adds up reals in another way, which gives other digits
    /// when a big number takes back another. In two episodes of three, the
    /// values kept in columns and what SUM adds up have small integers only;
    /// in the others there is no SUM or AVG.
    SumAlongTheWay,
    /// Deliberate, in `docs/sql.md` (Triggers): the triggers of one row fire
    /// in the order of their names in FerrousDB, and SQLite fires the one made
    /// last first. A table has one trigger for each of INSERT, UPDATE and
    /// DELETE at most.
    TriggerOrder,
    /// Deliberate, in `docs/sql.md` (Triggers): the rows of an UPDATE or a
    /// DELETE fire their triggers in the order of their rowids, or of an
    /// index, in SQLite, and in the order they were inserted in FerrousDB, so
    /// a trigger whose statements overwrite or delete what another row's did
    /// ends otherwise. The triggers of UPDATE and DELETE only insert, which gives
    /// the same rows in any order; those of INSERT, whose rows come in the
    /// order of VALUES in both, do anything.
    TriggerRowOrder,
    /// Deliberate, in `docs/sql.md` (Foreign keys, Triggers): SQLite deletes
    /// and updates rows one by one, and applies the actions of foreign keys as
    /// it goes, also to rows the statement is about to delete itself;
    /// FerrousDB makes the statement's changes first, as the SQL standard
    /// does. They part when a foreign key points to its own table: in the
    /// count of changed rows, in a SET NULL on a NOT NULL column of a row that
    /// goes anyway, and in the triggers that SET NULL fires. A foreign key to
    /// its own table has no action.
    SelfReferenceActions,
    /// SQLite's bug, not FerrousDB's: when a foreign key points to a key of
    /// its own table that is not the rowid (a TEXT or INT PRIMARY KEY, or a
    /// UNIQUE column), setting that key on a row that points to itself, while
    /// another row points to it too, fails, even to the value it has. In
    /// SQLite 3.51 and 3.54, with `PRAGMA foreign_keys = ON`, after `CREATE
    /// TABLE t (k TEXT PRIMARY KEY, a TEXT REFERENCES t (k))` and `INSERT
    /// INTO t VALUES ('b', 'b'), ('c', 'b')`, `UPDATE t SET k = 'b' WHERE k =
    /// 'b'` gives "FOREIGN KEY constraint failed". With one row, with an
    /// INTEGER PRIMARY KEY (the rowid) or with two tables it does not. A
    /// foreign key points to its own table only through its INTEGER PRIMARY
    /// KEY, also when ALTER TABLE adds it.
    SelfKeyNotRowid,
    /// Deliberate, in `docs/sql.md` (Triggers). FerrousDB checks the foreign
    /// keys of what a trigger writes when each statement of the trigger ends,
    /// and SQLite when the statement that fired it ends. With `PRAGMA
    /// foreign_keys = ON`: `CREATE TABLE t4 (id INTEGER PRIMARY KEY, a TEXT);
    /// CREATE TABLE t14 (id INTEGER PRIMARY KEY, b INTEGER REFERENCES t14
    /// (id)); CREATE TRIGGER g19 AFTER INSERT ON t4 BEGIN INSERT INTO t14
    /// (id, b) VALUES (NEW.id, 3); END; INSERT INTO t4 (id) VALUES (19), (20),
    /// (3);` gives 3 rows in SQLite, and in FerrousDB "FOREIGN KEY constraint
    /// failed: b references t14.id (in trigger 'g19')", as row 3 of t14 comes
    /// from a later row. So it is when one statement of a trigger leaves a
    /// row without its parent and the next deletes it. A trigger writes no
    /// table that has a foreign key or that a foreign key points to, and no
    /// foreign key comes to point to one it writes.
    TriggerForeignKeyCheck,
    /// Deliberate, in `docs/sql.md` (Triggers): FerrousDB fires triggers when
    /// the statement has made all its changes, those of foreign keys too, and
    /// SQLite after each row. They part when a trigger writes a table the same
    /// statement changes, through a foreign key: a DELETE that cascades into
    /// the table of the trigger, which inserts into the first table again. A
    /// trigger writes no table that shares a table it points to, at any depth,
    /// with the table it is on.
    TriggersAfterStatement,
    /// SQLite's, not FerrousDB's: in a STRICT table, a VIRTUAL generated REAL
    /// column whose value is a whole number comes out of ORDER BY as an
    /// INTEGER in SQLite (`9`, where FerrousDB gives `9.0`). REAL generated
    /// columns of STRICT tables are STORED.
    StrictVirtualReal,
    /// SQLite's bug, not FerrousDB's: in a transaction, a statement of
    /// several rows that fails the type check of a STRICT table keeps the rows
    /// it changed before the one that failed. In SQLite 3.51 and 3.54, after
    /// `CREATE TABLE t (id INTEGER PRIMARY KEY, c INTEGER) STRICT` and
    /// `INSERT INTO t VALUES (18, 8), (22, 9223372036854775807)`, the
    /// statement `UPDATE t SET c = id * (c - id)` in a transaction fails, as
    /// the product for 22 is a REAL, and leaves `(18, -180)`. Only an integer
    /// that does not fit gives such a REAL here, so the episodes whose columns
    /// keep integers of any size have no STRICT table.
    StrictPartialFailure,
    /// Deliberate, in `docs/sql.md` (Expressions). An UPDATE computes a value of
    /// SET that names no column when it is read, before any row, and fails
    /// for it although it changes no row. `CREATE TABLE t (id INTEGER PRIMARY
    /// KEY, b REAL, i INTEGER); INSERT INTO t VALUES (1, 2.5, 3);` then `UPDATE
    /// t SET b = 9007199254740993 WHERE 1 = 0` fails with "Type mismatch for
    /// column 'b'", and `UPDATE t SET i = CAST('x' AS INTEGER) WHERE 1 = 0`
    /// with "cannot be read as INTEGER"; SQLite changes no row and runs them.
    /// A SELECT with `WHERE 1 = 0` does not fail. The refusals of a CAST or
    /// of an overflow are [`super::Refusal`]s anyway, and the integers given
    /// to REAL columns are small ([`Known::InexactReal`]), so it has no
    /// avoidance of its own, and is not in [`AVOIDED`].
    ConstantSet,
    /// Deliberate, in `docs/sql.md` (Changing a table). FerrousDB drops a column that
    /// leaves a table with generated columns only, which SQLite refuses.
    /// `CREATE TABLE t5 (a REAL, b TEXT GENERATED ALWAYS AS ('') VIRTUAL);
    /// ALTER TABLE t5 DROP COLUMN a;` gives in SQLite "error in table t5 after
    /// drop column: must have at least one non-generated column", and runs in
    /// FerrousDB. DROP COLUMN leaves a column that is not generated.
    OnlyGeneratedColumns,
    /// Deliberate, in `docs/sql.md` (Views). FerrousDB refuses a column of a
    /// view whose expression has no type, as one made of NULL: `CREATE VIEW v
    /// AS SELECT NULL % 3 AS c0 FROM r` gives "Column c0 of view 'v' has no
    /// type: give it one with CAST", and SQLite makes the view. The items of
    /// a view have no NULL in them.
    UntypedViewColumn,
    /// Deliberate, in `docs/sql.md` (SELECT). `SELECT a.id AS x, b.c2 FROM a JOIN b ON a.id =
    /// b.id ORDER BY c2`, where both tables have a `c2`. FerrousDB takes `c2`
    /// for the result column, whose own name it is, as PostgreSQL does;
    /// SQLite takes only the names given with AS, and refuses the name as
    /// ambiguous in the tables. ORDER BY names only what AS named, and a view
    /// with a list of columns, whose items have no AS, is ordered by places.
    OrderByOwnName,
    /// Deliberate, in `docs/sql.md` (Expressions): the values of `COALESCE`
    /// and of `CASE` have to be of one type, and whole numbers become REAL
    /// among REALs; SQLite keeps the type of each, so `COALESCE(NULL, 1, 2.5)`
    /// and `CASE WHEN 1 = 1 THEN 1 ELSE 2.5 END` are 1 there and 1.0 here.
    /// They are written with numbers of one type. `NULLIF` gives its first
    /// value in both, so it mixes them.
    MixedNumbers,
}

/// What the generator does not write. A bug is here until it is fixed. A
/// [`Known`] that is not here is kept out by another one, as its words say.
pub const AVOIDED: &[Known] = &[
    Known::UniqueRowByRow,
    Known::NullKey,
    Known::InexactReal,
    Known::RealRemainder,
    Known::RealAsText,
    Known::HexOfNull,
    Known::FailureOrder,
    Known::SumAlongTheWay,
    Known::TriggerOrder,
    Known::TriggerRowOrder,
    Known::TriggersAfterStatement,
    Known::SelfReferenceActions,
    Known::SelfKeyNotRowid,
    Known::TriggerForeignKeyCheck,
    Known::StrictVirtualReal,
    Known::StrictPartialFailure,
    Known::UntypedViewColumn,
    Known::OnlyGeneratedColumns,
    Known::OrderByOwnName,
    Known::MixedNumbers,
];

/// A statement, with the rows of an INSERT apart so that a reduction can
/// drop them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// The whole statement, or what an INSERT has before its rows.
    pub head: String,
    /// The rows of an INSERT ... VALUES, each in brackets.
    pub rows: Vec<String>,
}

impl Statement {
    fn plain(sql: impl Into<String>) -> Statement {
        Statement {
            head: sql.into(),
            rows: Vec::new(),
        }
    }

    pub fn sql(&self) -> String {
        format!("{}{}", self.head, self.rows.join(", "))
    }
}

impl fmt::Display for Statement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.sql())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ty {
    Int,
    Real,
    Text,
    Blob,
}

impl Ty {
    const ALL: [Ty; 4] = [Ty::Int, Ty::Real, Ty::Text, Ty::Blob];

    fn sql(self) -> &'static str {
        match self {
            Ty::Int => "INTEGER",
            Ty::Real => "REAL",
            Ty::Text => "TEXT",
            Ty::Blob => "BLOB",
        }
    }

    fn is_number(self) -> bool {
        matches!(self, Ty::Int | Ty::Real)
    }

    /// Whether values of the two can be compared.
    fn compares_with(self, other: Ty) -> bool {
        self == other || (self.is_number() && other.is_number())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Column {
    name: String,
    ty: Ty,
    not_null: bool,
    /// UNIQUE or PRIMARY KEY.
    unique: bool,
    /// Whether it has a foreign key.
    foreign: bool,
    /// Whether the database computes it.
    generated: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Table {
    name: String,
    columns: Vec<Column>,
    /// The column that is the PRIMARY KEY.
    key: Option<usize>,
    /// Columns that are UNIQUE together.
    groups: Vec<Vec<usize>>,
    /// The tables its foreign keys point to.
    parents: Vec<String>,
    /// The columns its CHECKs and generated columns name.
    named: Vec<String>,
    strict: bool,
}

impl Table {
    fn is_unique(&self, column: usize) -> bool {
        self.columns[column].unique || self.groups.iter().any(|group| group.contains(&column))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct View {
    name: String,
    columns: Vec<(String, Ty)>,
    /// The tables and views in its FROM.
    reads: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Index {
    name: String,
    table: String,
    /// What it is on, without DESC: FerrousDB has one index for each.
    on: String,
    /// Each column or expression it is on, without DESC.
    keys: Vec<String>,
    /// The columns it names, in what it is on and in its WHERE.
    columns: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Trigger {
    name: String,
    table: String,
    /// The table its statements change.
    writes: String,
    /// INSERT, UPDATE or DELETE.
    event: &'static str,
}

#[derive(Debug, Clone, Default)]
struct Schema {
    tables: Vec<Table>,
    views: Vec<View>,
    indexes: Vec<Index>,
    triggers: Vec<Trigger>,
}

/// What a statement makes of the schema, once both engines have run it.
#[derive(Debug, Clone)]
pub(crate) enum Effect {
    Nothing,
    CreateTable(Table),
    DropTable(String),
    CreateView(View),
    DropView(String),
    CreateIndex(Index),
    DropIndex(String),
    /// ALTER TABLE `from`, which leaves `table`, and the column it renamed.
    Alter {
        from: String,
        table: Table,
        renamed: Option<(String, String)>,
    },
    CreateTrigger(Trigger),
    DropTrigger(String),
    Begin,
    Commit,
    Rollback,
}

/// A column as an expression names it, and its type.
#[derive(Debug, Clone)]
struct Col {
    sql: String,
    ty: Ty,
}

/// What an expression can name.
#[derive(Debug, Clone, Default)]
struct Scope {
    columns: Vec<Col>,
    /// In a query with GROUP BY or aggregates: what it is grouped by. Its
    /// expressions name those, and aggregates of `columns`.
    grouped: Option<Vec<Col>>,
}

impl Scope {
    fn rows(&self) -> Scope {
        Scope {
            columns: self.columns.clone(),
            grouped: None,
        }
    }
}

/// A table or view in a FROM.
struct Source {
    name: String,
    columns: Vec<(String, Ty)>,
}

/// A SELECT, the names and types of what it gives, and what it reads.
struct Query {
    sql: String,
    columns: Vec<(String, Ty)>,
    reads: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
enum Action {
    CreateTable,
    Insert,
    Update,
    Delete,
    Select,
    CreateIndex,
    DropIndex,
    CreateView,
    DropView,
    DropTable,
    AlterTable,
    CreateTrigger,
    DropTrigger,
    Begin,
    Commit,
    Rollback,
    /// BEGIN in a transaction, or COMMIT or ROLLBACK outside one.
    Stray,
}

const TEXTS: &[&str] = &[
    "", "a", "b", "c", "ab", "ba", "abc", "a b", " a", "b ", "A", "Ab", "x'y", "12", "-3", "%", "_",
];
const BLOBS: &[&str] = &[
    "x''", "x'00'", "x'01'", "x'0102'", "X'FF'", "x'00ff'", "x'ab'",
];
const SMALLEST: &str = "-9223372036854775808";
const BIG_INTEGERS: &[&str] = &[
    "9223372036854775807",
    SMALLEST,
    "9007199254740993",
    "4294967296",
    "-2147483648",
];
/// Texts that are numbers, or almost, to be read as numbers by CAST.
const NUMBER_TEXTS: &[&str] = &[
    "12",
    "-3",
    "+5",
    "0",
    "007",
    "-0",
    "2.0",
    "1.5",
    "-2.5",
    " 4",
    "4 ",
    "1e3",
    "",
    "abc",
    "0x10",
    "9223372036854775807",
    "9223372036854775808",
    "1_0",
    ".5",
    "5.",
    "1e",
];
const INTEGER_DIVISORS: &[&str] = &["1", "2", "3", "-2", "5", "7", "-1"];
const REAL_DIVISORS: &[&str] = &["0.5", "2.0", "4.0", "-2.0", "0.25"];
const COMPARISONS: &[&str] = &["=", "=", "<>", "!=", "<", "<=", ">", ">=", "=="];
const COLUMN_NAMES: &[&str] = &["a", "b", "c", "d", "e"];
/// Names for the columns of ALTER TABLE: those added, and those renamed.
const ADDED_NAMES: &[&str] = &["f", "g", "h", "i", "j"];
const NEW_NAMES: &[&str] = &["p", "q", "r", "s"];

/// Writes statements from a seed, and keeps what they made of the schema.
pub(crate) struct Generator {
    rng: Rng,
    schema: Schema,
    /// The schema when the transaction that is open began.
    saved: Option<Schema>,
    /// How many names it has made.
    made: usize,
    /// The columns the expressions it wrote named, to tell those that name
    /// one, and which.
    named: Vec<String>,
    /// While above 0, integers are small (see [`Known::SumAlongTheWay`]).
    small: usize,
    /// While above 0, integers are small whatever the episode (see
    /// [`Known::InexactReal`]).
    exact: usize,
    /// While above 0, no expression is NULL alone (see
    /// [`Known::UntypedViewColumn`]).
    typed: usize,
    /// Whether the columns of this episode keep integers of any size, so
    /// that it has no SUM or AVG.
    big: bool,
}

impl Generator {
    pub(crate) fn new(seed: u64) -> Generator {
        let mut rng = Rng::new(seed);
        let big = rng.chance(33);
        Generator {
            big,
            rng,
            schema: Schema::default(),
            saved: None,
            made: 0,
            named: Vec::new(),
            small: 0,
            exact: 0,
            typed: 0,
        }
    }

    fn avoids(&self, known: Known) -> bool {
        AVOIDED.contains(&known)
    }

    fn fresh(&mut self, prefix: &str) -> String {
        self.made += 1;
        format!("{prefix}{}", self.made)
    }

    /// The next statement, and what it makes of the schema if both run it.
    pub(crate) fn next_statement(&mut self) -> (Statement, Effect) {
        let action = self.action();
        match action {
            Action::CreateTable => self.create_table(),
            Action::Insert => self.insert(),
            Action::Update => self.update(),
            Action::Delete => self.delete(),
            Action::Select => (Statement::plain(self.query(false).sql), Effect::Nothing),
            Action::CreateIndex => self.create_index(),
            Action::DropIndex => {
                let name = self.rng.pick(&self.schema.indexes).name.clone();
                let sql = format!("DROP INDEX {name}");
                (Statement::plain(sql), Effect::DropIndex(name))
            }
            Action::CreateView => self.create_view(),
            Action::DropView => {
                let names = self.droppable_views();
                let name = self.rng.pick(&names).clone();
                (
                    Statement::plain(format!("DROP VIEW {name}")),
                    Effect::DropView(name),
                )
            }
            Action::DropTable => {
                let names = self.droppable_tables();
                let name = self.rng.pick(&names).clone();
                (
                    Statement::plain(format!("DROP TABLE {name}")),
                    Effect::DropTable(name),
                )
            }
            Action::AlterTable => self.alter(),
            Action::CreateTrigger => self.create_trigger(),
            Action::DropTrigger => {
                let name = self.rng.pick(&self.schema.triggers).name.clone();
                let sql = format!("DROP TRIGGER {name}");
                (Statement::plain(sql), Effect::DropTrigger(name))
            }
            Action::Begin => {
                let sql = *self.rng.pick(&["BEGIN", "BEGIN", "BEGIN TRANSACTION"]);
                (Statement::plain(sql), Effect::Begin)
            }
            Action::Commit => {
                let sql = *self.rng.pick(&["COMMIT", "COMMIT", "COMMIT TRANSACTION"]);
                (Statement::plain(sql), Effect::Commit)
            }
            Action::Rollback => {
                let sql = *self
                    .rng
                    .pick(&["ROLLBACK", "ROLLBACK", "ROLLBACK TRANSACTION"]);
                (Statement::plain(sql), Effect::Rollback)
            }
            Action::Stray => {
                let sql = if self.saved.is_some() {
                    "BEGIN"
                } else {
                    *self.rng.pick(&["COMMIT", "ROLLBACK"])
                };
                (Statement::plain(sql), Effect::Nothing)
            }
        }
    }

    /// Takes in what a statement made of the schema, once both ran it.
    pub(crate) fn ran(&mut self, effect: Effect) {
        let schema = &mut self.schema;
        match effect {
            Effect::Nothing => {}
            Effect::CreateTable(table) => schema.tables.push(table),
            Effect::DropTable(name) => {
                schema.tables.retain(|table| table.name != name);
                schema.indexes.retain(|index| index.table != name);
                schema.triggers.retain(|trigger| trigger.table != name);
            }
            Effect::Alter {
                from,
                table,
                renamed,
            } => {
                for other in &mut schema.tables {
                    for parent in &mut other.parents {
                        if *parent == from {
                            *parent = table.name.clone();
                        }
                    }
                }
                for index in &mut schema.indexes {
                    if index.table != from {
                        continue;
                    }
                    index.table = table.name.clone();
                    if let Some((old, new)) = &renamed {
                        for column in &mut index.columns {
                            if column == old {
                                *column = new.clone();
                            }
                        }
                        for key in &mut index.keys {
                            *key = rename_word(key, old, new);
                        }
                        index.on = index.keys.join(", ");
                    }
                }
                if let Some(place) = schema.tables.iter().position(|t| t.name == from) {
                    schema.tables[place] = table;
                }
            }
            Effect::CreateTrigger(trigger) => schema.triggers.push(trigger),
            Effect::DropTrigger(name) => schema.triggers.retain(|trigger| trigger.name != name),
            Effect::CreateView(view) => schema.views.push(view),
            Effect::DropView(name) => schema.views.retain(|view| view.name != name),
            Effect::CreateIndex(index) => schema.indexes.push(index),
            Effect::DropIndex(name) => schema.indexes.retain(|index| index.name != name),
            Effect::Begin => self.saved = Some(self.schema.clone()),
            Effect::Commit => self.saved = None,
            Effect::Rollback => {
                if let Some(saved) = self.saved.take() {
                    self.schema = saved;
                }
            }
        }
    }

    fn action(&mut self) -> Action {
        let tables = self.schema.tables.len();
        let some = |weight: usize| if tables > 0 { weight } else { 0 };
        let open = self.saved.is_some();
        let weights = [
            (
                Action::CreateTable,
                match tables {
                    0 => 1000,
                    1 | 2 => 8,
                    3..=5 => 2,
                    _ => 0,
                },
            ),
            (Action::Insert, some(26)),
            (Action::Update, some(10)),
            (Action::Delete, some(5)),
            (Action::Select, 34),
            (
                Action::CreateIndex,
                if self.schema.indexes.len() < 8 {
                    some(4)
                } else {
                    0
                },
            ),
            (
                Action::DropIndex,
                usize::from(!self.schema.indexes.is_empty()),
            ),
            (
                Action::CreateView,
                if self.schema.views.len() < 6 {
                    some(4)
                } else {
                    0
                },
            ),
            (
                Action::DropView,
                usize::from(!self.droppable_views().is_empty()),
            ),
            (
                Action::DropTable,
                usize::from(!self.droppable_tables().is_empty()),
            ),
            (
                Action::AlterTable,
                if self.quiet_tables().is_empty() { 0 } else { 3 },
            ),
            (
                Action::CreateTrigger,
                if self.schema.triggers.len() < 6 {
                    some(3)
                } else {
                    0
                },
            ),
            (
                Action::DropTrigger,
                usize::from(!self.schema.triggers.is_empty()),
            ),
            (Action::Begin, if open { 0 } else { 3 }),
            (Action::Commit, if open { 3 } else { 0 }),
            (Action::Rollback, if open { 2 } else { 0 }),
            (Action::Stray, 1),
        ];
        let total: usize = weights.iter().map(|(_, weight)| weight).sum();
        let mut left = self.rng.below(total);
        for (action, weight) in weights {
            if left < weight {
                return action;
            }
            left -= weight;
        }
        unreachable!("the weights add up to the total")
    }

    /// The views that no other view reads.
    fn droppable_views(&self) -> Vec<String> {
        let views = &self.schema.views;
        let read = |name: &String| views.iter().any(|view| view.reads.contains(name));
        let names = views.iter().map(|view| &view.name);
        names.filter(|name| !read(name)).cloned().collect()
    }

    /// The tables that no view reads, no trigger writes and no other table
    /// points to.
    fn droppable_tables(&self) -> Vec<String> {
        let schema = &self.schema;
        let needed = |name: &String| {
            schema.views.iter().any(|view| view.reads.contains(name))
                || schema
                    .triggers
                    .iter()
                    .any(|trigger| trigger.writes == *name)
                || schema
                    .tables
                    .iter()
                    .any(|table| table.name != *name && table.parents.contains(name))
        };
        let names = schema.tables.iter().map(|table| &table.name);
        names.filter(|name| !needed(name)).cloned().collect()
    }

    /// `table`, and the tables it points to through foreign keys, at any
    /// depth, with `added`, a foreign key from a table to another, if given.
    fn ancestry(&self, table: &str, added: Option<(&str, &str)>) -> Vec<String> {
        let mut found = vec![table.to_string()];
        let mut next = 0;
        while next < found.len() {
            let child = found[next].clone();
            next += 1;
            let mut parents: Vec<String> = self
                .schema
                .tables
                .iter()
                .filter(|t| t.name == child)
                .flat_map(|t| t.parents.clone())
                .collect();
            if let Some((_, to)) = added.filter(|(from, _)| *from == child) {
                parents.push(to.to_string());
            }
            for parent in parents {
                if !found.contains(&parent) {
                    found.push(parent);
                }
            }
        }
        found
    }

    /// Whether `table` has a foreign key, or a foreign key points to it (see
    /// [`Known::TriggerForeignKeyCheck`]).
    fn has_foreign_keys(&self, table: &str) -> bool {
        self.schema.tables.iter().any(|t| {
            (t.name == table && !t.parents.is_empty()) || t.parents.iter().any(|p| p == table)
        })
    }

    /// Whether a trigger on `table` that writes `target` is away from what
    /// the statements that fire it change (see
    /// [`Known::TriggersAfterStatement`]), with `added`, a foreign key, if
    /// given.
    fn apart(&self, table: &str, target: &str, added: Option<(&str, &str)>) -> bool {
        if !self.avoids(Known::TriggersAfterStatement) {
            return true;
        }
        let up = self.ancestry(table, added);
        !self
            .ancestry(target, added)
            .iter()
            .any(|name| up.contains(name))
    }

    /// Whether a foreign key from `child` to `parent` keeps every trigger
    /// apart from what fires it.
    fn keeps_triggers_apart(&self, child: &str, parent: &str) -> bool {
        let added = Some((child, parent));
        let triggers = &self.schema.triggers;
        triggers
            .iter()
            .all(|trigger| self.apart(&trigger.table, &trigger.writes, added))
    }

    /// The tables that no view reads and no trigger is on or writes, which
    /// ALTER TABLE can change.
    fn quiet_tables(&self) -> Vec<Table> {
        let schema = &self.schema;
        let named = |name: &String| {
            schema.views.iter().any(|view| view.reads.contains(name))
                || schema
                    .triggers
                    .iter()
                    .any(|trigger| trigger.table == *name || trigger.writes == *name)
        };
        let tables = schema.tables.iter();
        tables
            .filter(|table| !named(&table.name))
            .cloned()
            .collect()
    }
}

fn column(name: &str, ty: Ty, not_null: bool, unique: bool) -> Column {
    Column {
        name: name.to_string(),
        ty,
        not_null,
        unique,
        foreign: false,
        generated: false,
    }
}

/// The columns of `table`, named without it.
fn table_scope(table: &Table) -> Scope {
    table_scope_of(&table.columns)
}

fn table_scope_of(columns: &[Column]) -> Scope {
    Scope {
        columns: columns
            .iter()
            .map(|column| Col {
                sql: column.name.clone(),
                ty: column.ty,
            })
            .collect(),
        grouped: None,
    }
}

/// The columns of the row a trigger fires for, as `prefix.column` names them.
fn row_scope(table: &Table, prefixes: &[&str]) -> Vec<Col> {
    prefixes
        .iter()
        .flat_map(|prefix| {
            table.columns.iter().map(move |column| Col {
                sql: format!("{prefix}.{}", column.name),
                ty: column.ty,
            })
        })
        .collect()
}

/// `sql` with each name `old` that is not in quotes made `new`.
fn rename_word(sql: &str, old: &str, new: &str) -> String {
    let mut renamed = String::new();
    let mut word = String::new();
    let mut quoted = false;
    let flush = |word: &mut String, renamed: &mut String| {
        renamed.push_str(if word == old { new } else { word });
        word.clear();
    };
    for c in sql.chars() {
        if !quoted && (c.is_ascii_alphanumeric() || c == '_') {
            word.push(c);
            continue;
        }
        flush(&mut word, &mut renamed);
        if c == '\'' {
            quoted = !quoted;
        }
        renamed.push(c);
    }
    flush(&mut word, &mut renamed);
    renamed
}

/// `text` as an SQL literal.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// `sql` in brackets, unless it is a name or a single value.
fn wrap(sql: String) -> String {
    if is_simple(&sql) {
        sql
    } else {
        format!("({sql})")
    }
}

fn is_simple(sql: &str) -> bool {
    let word = |text: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    };
    let quoted = |text: &str| {
        text.len() >= 2
            && text.starts_with('\'')
            && text.ends_with('\'')
            && !text[1..text.len() - 1].replace("''", "").contains('\'')
    };
    let negative = sql
        .strip_prefix('-')
        .is_some_and(|number| word(number) && number.starts_with(|c: char| c.is_ascii_digit()));
    word(sql) || negative || quoted(sql) || sql.strip_prefix(['x', 'X']).is_some_and(quoted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_seed_writes_the_same_statements() {
        let statements = |seed| {
            let mut generator = Generator::new(seed);
            (0..200)
                .map(|_| {
                    let (statement, effect) = generator.next_statement();
                    generator.ran(effect);
                    statement.sql()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(statements(3), statements(3));
        assert_ne!(statements(3), statements(4));
    }

    #[test]
    fn a_rename_changes_names_only() {
        assert_eq!(rename_word("lower(a) || 'a'", "a", "p"), "lower(p) || 'a'");
        assert_eq!(rename_word("ab + a", "a", "p"), "ab + p");
    }

    #[test]
    fn only_names_and_single_values_go_without_brackets() {
        for simple in ["a", "x0.b", "12", "-3", "2.25", "'it''s'", "x'00'", "NULL"] {
            assert_eq!(wrap(simple.to_string()), simple);
        }
        for compound in ["a + 1", "'a' || 'b'", "-(a)", "50e-2", "ABS(a)"] {
            assert_eq!(wrap(compound.to_string()), format!("({compound})"));
        }
    }
}
