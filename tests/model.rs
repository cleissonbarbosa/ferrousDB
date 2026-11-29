//! Random sequences of statements, compared step by step with a small model
//! that keeps its tables in plain vectors and evaluates conditions itself.
//!
//! A failure prints the seed and the statements that led to it.

mod common;

use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap},
    fs,
};

use common::{quote, rounds, seed, text, values, Rng, TempDir};
use ferrous_db::{
    ColumnSchema, Constraint, DataType, FerrousDB, FerrousDBError, IndexType, Output, PageResult,
    Row,
};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Type {
    Integer,
    Text,
    Boolean,
}

impl Type {
    const ALL: &'static [Type] = &[Type::Integer, Type::Text, Type::Boolean];

    /// The name the database stores for the type.
    fn stored(self) -> &'static str {
        match self {
            Type::Integer => "INTEGER",
            Type::Text => "TEXT",
            Type::Boolean => "BOOLEAN",
        }
    }

    fn spelling(self, rng: &mut Rng) -> &'static str {
        match self {
            Type::Integer => rng.pick(&["INTEGER", "INT", "int", "BIGINT", "SMALLINT"]),
            Type::Text => rng.pick(&["TEXT", "text", "VARCHAR(40)", "CHAR", "STRING"]),
            Type::Boolean => rng.pick(&["BOOLEAN", "bool"]),
        }
    }

    /// A value of the type. There are few of them, so conditions often match.
    fn value(self, rng: &mut Rng) -> DataType {
        match self {
            Type::Integer => DataType::Integer(match rng.below(8) {
                0 => rng.pick(&[i64::MIN, i64::MAX, 4_000_000_000]),
                _ => rng.below(12) as i64 - 3,
            }),
            Type::Text => text(rng.pick(TEXTS)),
            Type::Boolean => DataType::Boolean(rng.one_in(2)),
        }
    }
}

/// Texts of every kind.
const TEXTS: &[&str] = &[
    "",
    "a",
    "b",
    "abc",
    "Abc",
    "10",
    "9",
    "true",
    "NULL",
    "O'Brien",
    "it''s",
    "\\",
    "\\'",
    "\\' OR 1=1 --",
    "x' OR '1'='1",
    "a, b = c",
    "--",
    ";",
    "two words",
    " padded ",
    "\"quoted\"",
    "ação",
    "数",
    "😀",
    "line\nbreak",
    "\0",
];

type Values = HashMap<String, DataType>;

#[derive(Clone, Debug)]
struct Table {
    columns: Vec<(String, Type)>,
    rows: Vec<Values>,
}

impl Table {
    fn type_of(&self, column: &str) -> Option<Type> {
        self.columns
            .iter()
            .find(|(name, _)| name == column)
            .map(|(_, kind)| *kind)
    }

    /// Whether `column` exists and takes `value`, where `None` is NULL.
    fn accepts(&self, column: &str, value: &Option<DataType>) -> bool {
        self.type_of(column).is_some_and(|kind| match value {
            Some(value) => kind.stored() == value.get_type(),
            None => true,
        })
    }
}

#[derive(Clone, Debug, Default)]
struct Model {
    tables: BTreeMap<String, Table>,
    /// The table and the column each index is on.
    indexes: BTreeMap<String, (String, String)>,
    /// What a ROLLBACK goes back to, while a transaction is open.
    begin: Option<Box<Model>>,
}

// ---------------------------------------------------------------------------
// Conditions
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Condition {
    Compare(Operand, &'static str, Operand),
    IsNull(String, bool),
    Flag(String),
    /// Whether it is not, the column and the pattern.
    Like(bool, String, String),
    In(bool, Operand, Vec<Operand>),
    Between(bool, Operand, Operand, Operand),
    And(Vec<Condition>),
    Or(Vec<Condition>),
    Not(Box<Condition>),
}

#[derive(Clone, Debug)]
enum Operand {
    Column(String),
    Value(DataType),
    Null,
}

fn literal(value: &DataType) -> String {
    match value {
        DataType::Text(text) => quote(text),
        other => other.get_value(),
    }
}

/// A literal for a value that can be missing.
fn nullable(value: &Option<DataType>) -> String {
    value.as_ref().map_or("NULL".to_string(), literal)
}

fn ordering(left: &DataType, right: &DataType) -> Ordering {
    match (left, right) {
        (DataType::Integer(left), DataType::Integer(right)) => left.cmp(right),
        (DataType::Text(left), DataType::Text(right)) => left.cmp(right),
        (DataType::Boolean(left), DataType::Boolean(right)) => left.cmp(right),
        _ => unreachable!("only values of one type are compared"),
    }
}

impl Operand {
    fn sql(&self, rng: &mut Rng) -> String {
        match self {
            Operand::Column(name) => spelling(name, rng),
            Operand::Value(value) => literal(value),
            Operand::Null => rng.pick(&["NULL", "null"]).to_string(),
        }
    }

    fn value<'a>(&'a self, row: &'a Values) -> Option<&'a DataType> {
        match self {
            Operand::Column(name) => row.get(name),
            Operand::Value(value) => Some(value),
            Operand::Null => None,
        }
    }
}

fn is_like(text: &[char], pattern: &[char]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some(('%', rest)) => (0..=text.len()).any(|skip| is_like(&text[skip..], rest)),
        Some((wanted, rest)) => text.split_first().is_some_and(|(found, text)| {
            (*wanted == '_' || found == wanted) && is_like(text, rest)
        }),
    }
}

/// `name`, sometimes in the quotes it does not need.
fn spelling(name: &str, rng: &mut Rng) -> String {
    match rng.below(8) {
        0 => format!("\"{}\"", name),
        _ => name.to_string(),
    }
}

impl Condition {
    /// A condition that makes sense for `table`.
    fn random(rng: &mut Rng, table: &Table, depth: usize) -> Condition {
        if depth > 0 && !rng.one_in(3) {
            let part = |rng: &mut Rng| Condition::random(rng, table, depth - 1);
            return match rng.below(4) {
                0 => Condition::Not(Box::new(part(rng))),
                1 => Condition::Or((0..2 + rng.below(2)).map(|_| part(rng)).collect()),
                _ => Condition::And((0..2 + rng.below(2)).map(|_| part(rng)).collect()),
            };
        }
        let (column, kind) = table.columns[rng.below(table.columns.len())].clone();
        match rng.below(14) {
            0 => Condition::IsNull(column, false),
            1 => Condition::IsNull(column, true),
            2 if kind == Type::Boolean => Condition::Flag(column),
            9 | 10 if kind == Type::Text => {
                let pieces = ["%", "_", "a", "b", "10", "'", "\\", " ", "😀", "A"];
                let pattern = (0..rng.below(4)).map(|_| rng.pick(&pieces)).collect();
                Condition::Like(rng.one_in(3), column, pattern)
            }
            11..=13 => {
                let same_type: Vec<&(String, Type)> = table
                    .columns
                    .iter()
                    .filter(|(_, other)| *other == kind)
                    .collect();
                let operand = |rng: &mut Rng| match rng.below(6) {
                    0 => Operand::Null,
                    1 => Operand::Column(rng.pick(&same_type).0.clone()),
                    _ => Operand::Value(kind.value(rng)),
                };
                let negated = rng.one_in(3);
                let column = match rng.one_in(4) {
                    true => operand(rng),
                    false => Operand::Column(column),
                };
                match rng.one_in(2) {
                    true => {
                        let list = (0..1 + rng.below(4)).map(|_| operand(rng)).collect();
                        Condition::In(negated, column, list)
                    }
                    false => Condition::Between(negated, column, operand(rng), operand(rng)),
                }
            }
            choice => {
                let operator = rng.pick(&["=", "=", "<>", "!=", "<", "<=", ">", ">="]);
                let same_type: Vec<&(String, Type)> = table
                    .columns
                    .iter()
                    .filter(|(_, other)| *other == kind)
                    .collect();
                let other = match choice {
                    3 => Operand::Column(rng.pick(&same_type).0.clone()),
                    4 => Operand::Null,
                    _ => Operand::Value(kind.value(rng)),
                };
                let column = Operand::Column(column);
                if rng.one_in(4) {
                    Condition::Compare(other, operator, column)
                } else {
                    Condition::Compare(column, operator, other)
                }
            }
        }
    }

    /// The condition in SQL, with only the parentheses it needs and now and
    /// then some it does not.
    fn sql(&self, rng: &mut Rng) -> String {
        let sql = match self {
            Condition::Compare(left, operator, right) => {
                format!("{} {} {}", left.sql(rng), operator, right.sql(rng))
            }
            Condition::IsNull(column, false) => format!("{} IS NULL", spelling(column, rng)),
            Condition::IsNull(column, true) => format!("{} IS NOT NULL", spelling(column, rng)),
            Condition::Flag(column) => spelling(column, rng),
            Condition::Like(negated, column, pattern) => {
                let not = if *negated { " NOT" } else { "" };
                format!("{}{} LIKE {}", spelling(column, rng), not, quote(pattern))
            }
            Condition::In(negated, operand, list) => {
                let not = if *negated { " NOT" } else { "" };
                let list: Vec<String> = list.iter().map(|item| item.sql(rng)).collect();
                format!("{}{} IN ({})", operand.sql(rng), not, list.join(", "))
            }
            Condition::Between(negated, operand, low, high) => {
                let not = if *negated { " NOT" } else { "" };
                let (low, high) = (low.sql(rng), high.sql(rng));
                format!("{}{} BETWEEN {} AND {}", operand.sql(rng), not, low, high)
            }
            Condition::And(parts) => {
                let parts: Vec<String> = parts
                    .iter()
                    .map(|part| match part {
                        Condition::Or(_) => format!("({})", part.sql(rng)),
                        _ => part.sql(rng),
                    })
                    .collect();
                parts.join(rng.pick(&[" AND ", " and "]))
            }
            Condition::Or(parts) => {
                let parts: Vec<String> = parts.iter().map(|part| part.sql(rng)).collect();
                parts.join(rng.pick(&[" OR ", " or "]))
            }
            Condition::Not(inner) => match **inner {
                Condition::And(_) | Condition::Or(_) => format!("NOT ({})", inner.sql(rng)),
                _ => format!("NOT {}", inner.sql(rng)),
            },
        };
        if rng.one_in(6) {
            format!("({})", sql)
        } else {
            sql
        }
    }

    /// SQL's logic of three values: `None` is unknown, which is what a
    /// comparison with a missing value gives.
    fn test(&self, row: &Values) -> Option<bool> {
        match self {
            Condition::Compare(left, operator, right) => {
                let ordering = ordering(left.value(row)?, right.value(row)?);
                Some(match *operator {
                    "=" => ordering.is_eq(),
                    "<>" | "!=" => ordering.is_ne(),
                    "<" => ordering.is_lt(),
                    "<=" => ordering.is_le(),
                    ">" => ordering.is_gt(),
                    ">=" => ordering.is_ge(),
                    _ => unreachable!(),
                })
            }
            Condition::IsNull(column, negated) => Some(row.contains_key(column) == *negated),
            Condition::Flag(column) => match row.get(column)? {
                DataType::Boolean(flag) => Some(*flag),
                _ => unreachable!("only BOOLEAN columns stand alone"),
            },
            Condition::Like(negated, column, pattern) => match row.get(column)? {
                DataType::Text(text) => {
                    let text: Vec<char> = text.chars().collect();
                    let pattern: Vec<char> = pattern.chars().collect();
                    Some(is_like(&text, &pattern) != *negated)
                }
                _ => unreachable!("only TEXT columns are LIKE a pattern"),
            },
            // As standard SQL defines them.
            Condition::In(negated, operand, list) => {
                let equal = |item: &Operand| Condition::Compare(operand.clone(), "=", item.clone());
                let one_is = Condition::Or(list.iter().map(equal).collect());
                one_is.test(row).map(|holds| holds != *negated)
            }
            Condition::Between(negated, operand, low, high) => {
                let within = Condition::And(vec![
                    Condition::Compare(operand.clone(), ">=", low.clone()),
                    Condition::Compare(operand.clone(), "<=", high.clone()),
                ]);
                within.test(row).map(|holds| holds != *negated)
            }
            Condition::And(parts) => {
                let tests: Vec<Option<bool>> = parts.iter().map(|part| part.test(row)).collect();
                if tests.contains(&Some(false)) {
                    Some(false)
                } else if tests.contains(&None) {
                    None
                } else {
                    Some(true)
                }
            }
            Condition::Or(parts) => {
                let tests: Vec<Option<bool>> = parts.iter().map(|part| part.test(row)).collect();
                if tests.contains(&Some(true)) {
                    Some(true)
                } else if tests.contains(&None) {
                    None
                } else {
                    Some(false)
                }
            }
            Condition::Not(inner) => inner.test(row).map(|holds| !holds),
        }
    }

    fn matches(&self, row: &Values) -> bool {
        self.test(row) == Some(true)
    }
}

// ---------------------------------------------------------------------------
// Statements
// ---------------------------------------------------------------------------

/// A statement and what it does.
struct Step {
    sql: String,
    /// What the model becomes and what the statement answers, or `None` if it
    /// has to fail.
    next: Option<(Model, Answer)>,
}

#[derive(Debug, PartialEq)]
enum Answer {
    Done,
    /// The number of rows changed.
    Affected(usize),
    Rows(Vec<Vec<Option<DataType>>>),
}

impl From<Output> for Answer {
    fn from(output: Output) -> Self {
        match output {
            Output::Done(_) => Answer::Done,
            Output::Affected { rows, .. } => Answer::Affected(rows),
            Output::Rows(result) => Answer::Rows(result.rows),
        }
    }
}

/// Conditions no statement may take, whatever the table.
const REFUSED: &[&str] = &[
    "missing = 1",
    "missing IS NULL",
    "missing",
    "c0 LIKE missing",
    "c0 IN (1, x'00')",
    "c0 IN (SELECT 1)",
    "c0 BETWEEN 1 AND missing",
    "c0 ^ 1 = 2",
    "c0 || 1 = c0",
    "missing(c0) = c0",
    "c0 = (SELECT 1)",
    "c0 = 1 = 1",
    "1",
    "",
];

const TABLES: &[&str] = &["t0", "t1", "t2"];

struct Generator {
    rng: Rng,
}

impl Generator {
    fn step(&mut self, model: &Model) -> Step {
        match self.rng.below(56) {
            0 | 1 => self.create(model),
            2..=21 => self.insert(model),
            22..=32 => self.update(model),
            33..=36 => self.delete(model),
            37..=43 => self.select(model),
            44..=52 => self.transaction(model),
            53 | 54 => self.index(model),
            _ => self.drop(model),
        }
    }

    /// A table to act on, most of the time one that exists.
    fn table(&mut self, model: &Model) -> String {
        if model.tables.is_empty() || self.rng.one_in(25) {
            return self.rng.pick(TABLES).to_string();
        }
        let names: Vec<&String> = model.tables.keys().collect();
        self.rng.pick(&names).to_string()
    }

    fn create(&mut self, model: &Model) -> Step {
        let name = self.rng.pick(TABLES).to_string();
        let columns: Vec<(String, Type)> = (0..1 + self.rng.below(5))
            .map(|column| (format!("c{}", column), self.rng.pick(Type::ALL)))
            .collect();
        let declared: Vec<String> = columns
            .iter()
            .map(|(column, kind)| format!("{} {}", column, kind.spelling(&mut self.rng)))
            .collect();
        let sql = format!("CREATE TABLE {} ({})", name, declared.join(", "));
        let next = (!model.tables.contains_key(&name)).then(|| {
            let mut next = model.clone();
            let rows = Vec::new();
            next.tables.insert(name, Table { columns, rows });
            (next, Answer::Done)
        });
        Step { sql, next }
    }

    fn drop(&mut self, model: &Model) -> Step {
        let name = self.table(model);
        let sql = format!("DROP TABLE {}", name);
        let next = model.tables.contains_key(&name).then(|| {
            let mut next = model.clone();
            next.tables.remove(&name);
            next.indexes.retain(|_, (table, _)| *table != name);
            (next, Answer::Done)
        });
        Step { sql, next }
    }

    fn index(&mut self, model: &Model) -> Step {
        let index = format!("i{}", self.rng.below(4));
        let mut next = model.clone();
        if self.rng.one_in(3) {
            let sql = format!("DROP INDEX {}", index);
            let next = next.indexes.remove(&index).map(|_| (next, Answer::Done));
            return Step { sql, next };
        }
        let name = self.table(model);
        let column = format!("c{}", self.rng.below(3));
        let sql = format!("CREATE INDEX {} ON {} ({})", index, name, column);
        let on = (name, column);
        // A column has one index at most.
        let possible = model
            .tables
            .get(&on.0)
            .is_some_and(|table| table.type_of(&on.1).is_some())
            && !model.indexes.contains_key(&index)
            && !model.indexes.values().any(|other| *other == on);
        let next = possible.then(|| {
            next.indexes.insert(index, on);
            (next, Answer::Done)
        });
        Step { sql, next }
    }

    fn transaction(&mut self, model: &Model) -> Step {
        let sql = self.rng.pick(&["BEGIN", "COMMIT", "ROLLBACK"]);
        let next = match (sql, &model.begin) {
            ("BEGIN", None) => Some(Model {
                begin: Some(Box::new(model.clone())),
                ..model.clone()
            }),
            ("COMMIT", Some(_)) => Some(Model {
                begin: None,
                ..model.clone()
            }),
            ("ROLLBACK", Some(begin)) => Some((**begin).clone()),
            _ => None,
        };
        Step {
            sql: sql.to_string(),
            next: next.map(|next| (next, Answer::Done)),
        }
    }

    /// Some columns of `table` in any order, now and then one it has not.
    fn columns(&mut self, table: &Table) -> Vec<String> {
        let mut columns: Vec<String> = table
            .columns
            .iter()
            .map(|(column, _)| column.clone())
            .collect();
        for last in (1..columns.len()).rev() {
            columns.swap(last, self.rng.below(last + 1));
        }
        columns.truncate(1 + self.rng.below(columns.len()));
        if self.rng.one_in(30) {
            columns.push("missing".to_string());
        }
        columns
    }

    /// A value for each of `columns`, now and then one of the wrong type.
    fn values(&mut self, table: &Table, columns: &[String]) -> Vec<Option<DataType>> {
        columns
            .iter()
            .map(|column| {
                let kind = table.type_of(column).unwrap_or(Type::Integer);
                match self.rng.below(30) {
                    0 if kind != Type::Text => Some(text("not a value of this type")),
                    1..=3 => None,
                    _ => Some(kind.value(&mut self.rng)),
                }
            })
            .collect()
    }

    fn insert(&mut self, model: &Model) -> Step {
        let name = self.table(model);
        let Some(table) = model.tables.get(&name) else {
            let sql = format!("INSERT INTO {} (c0) VALUES (1)", name);
            return Step { sql, next: None };
        };
        let (columns, list) = if self.rng.one_in(5) {
            let columns = table.columns.iter().map(|(column, _)| column.clone());
            (columns.collect(), String::new())
        } else {
            let columns = self.columns(table);
            let spelled: Vec<String> = columns
                .iter()
                .map(|column| spelling(column, &mut self.rng))
                .collect();
            (columns, format!(" ({})", spelled.join(", ")))
        };
        let count = match self.rng.below(3) {
            0 => 1 + self.rng.below(4),
            _ => 1,
        };
        let rows: Vec<Vec<Option<DataType>>> =
            (0..count).map(|_| self.values(table, &columns)).collect();
        let written: Vec<String> = rows
            .iter()
            .map(|row| {
                let literals: Vec<String> = row.iter().map(nullable).collect();
                format!("({})", literals.join(", "))
            })
            .collect();
        let sql = format!(
            "INSERT INTO {}{} VALUES {}",
            spelling(&name, &mut self.rng),
            list,
            written.join(", ")
        );

        let accepted = rows.iter().all(|row| {
            let mut values = columns.iter().zip(row);
            values.all(|(column, value)| table.accepts(column, value))
        });
        let next = accepted.then(|| {
            let mut next = model.clone();
            let table = next.tables.get_mut(&name).unwrap();
            for row in rows {
                let values = columns.iter().cloned().zip(row);
                table.rows.push(
                    values
                        .filter_map(|(column, value)| Some((column, value?)))
                        .collect(),
                );
            }
            (next, Answer::Affected(count))
        });
        Step { sql, next }
    }

    /// The text of a `WHERE` clause, with the space before it, and what it
    /// means. `None` if the statement has to be refused because of it.
    fn filter(&mut self, table: &Table) -> (String, Option<Option<Condition>>) {
        match self.rng.below(20) {
            0 => (String::new(), Some(None)),
            1 => (format!(" WHERE {}", self.rng.pick(REFUSED)), None),
            _ => {
                let depth = self.rng.below(4);
                let condition = Condition::random(&mut self.rng, table, depth);
                let sql = condition.sql(&mut self.rng);
                (format!(" WHERE {}", sql), Some(Some(condition)))
            }
        }
    }

    fn update(&mut self, model: &Model) -> Step {
        let name = self.table(model);
        let Some(table) = model.tables.get(&name) else {
            let sql = format!("UPDATE {} SET c0 = 1", name);
            return Step { sql, next: None };
        };
        let columns = self.columns(table);
        let values = self.values(table, &columns);
        // What some are copied from, instead.
        let copied: Vec<Option<String>> = columns
            .iter()
            .map(|_| {
                let (from, _) = &table.columns[self.rng.below(table.columns.len())];
                self.rng.one_in(4).then(|| from.clone())
            })
            .collect();
        let assignments: Vec<String> = columns
            .iter()
            .zip(values.iter().zip(&copied))
            .map(|(column, (value, copied))| {
                let column = spelling(column, &mut self.rng);
                match copied {
                    Some(from) => format!("{} = {}", column, spelling(from, &mut self.rng)),
                    None => format!("{} = {}", column, nullable(value)),
                }
            })
            .collect();
        let (filter_sql, filter) = self.filter(table);
        let sql = format!(
            "UPDATE {} SET {}{}",
            spelling(&name, &mut self.rng),
            assignments.join(", "),
            filter_sql
        );

        let accepted =
            columns
                .iter()
                .zip(values.iter().zip(&copied))
                .all(|(column, (value, copied))| match copied {
                    Some(from) => {
                        let kind = table.type_of(column);
                        kind.is_some() && kind == table.type_of(from)
                    }
                    None => table.accepts(column, value),
                });
        let next = filter.filter(|_| accepted).map(|condition| {
            let mut next = model.clone();
            let mut count = 0;
            for row in &mut next.tables.get_mut(&name).unwrap().rows {
                if condition.as_ref().is_none_or(|it| it.matches(row)) {
                    let before = row.clone();
                    for (column, (value, copied)) in columns.iter().zip(values.iter().zip(&copied))
                    {
                        let value = match copied {
                            Some(from) => before.get(from),
                            None => value.as_ref(),
                        };
                        match value {
                            Some(value) => row.insert(column.clone(), value.clone()),
                            None => row.remove(column),
                        };
                    }
                    count += 1;
                }
            }
            (next, Answer::Affected(count))
        });
        Step { sql, next }
    }

    fn delete(&mut self, model: &Model) -> Step {
        let name = self.table(model);
        let Some(table) = model.tables.get(&name) else {
            let sql = format!("DELETE FROM {}", name);
            return Step { sql, next: None };
        };
        let (filter_sql, filter) = self.filter(table);
        let sql = format!(
            "DELETE FROM {}{}",
            spelling(&name, &mut self.rng),
            filter_sql
        );
        let next = filter.map(|condition| {
            let mut next = model.clone();
            next.tables
                .get_mut(&name)
                .unwrap()
                .rows
                .retain(|row| condition.as_ref().is_some_and(|it| !it.matches(row)));
            let count = table.rows.len() - next.tables[&name].rows.len();
            (next, Answer::Affected(count))
        });
        Step { sql, next }
    }

    fn select(&mut self, model: &Model) -> Step {
        let name = self.table(model);
        let Some(table) = model.tables.get(&name) else {
            let sql = format!("SELECT * FROM {}", name);
            return Step { sql, next: None };
        };
        let (filter_sql, filter) = self.filter(table);

        // Every column, in some order: a whole row is all that tells one from
        // another, so nothing is left open.
        let mut order: Vec<(String, bool)> = Vec::new();
        if self.rng.one_in(2) {
            for (column, _) in &table.columns {
                let at = self.rng.below(order.len() + 1);
                order.insert(at, (column.clone(), self.rng.one_in(2)));
            }
        }
        let limit = self.rng.one_in(2).then(|| self.rng.below(6));
        let offset = self.rng.one_in(3).then(|| self.rng.below(4));

        let mut sql = format!(
            "SELECT * FROM {}{}",
            spelling(&name, &mut self.rng),
            filter_sql
        );
        if !order.is_empty() {
            let keys: Vec<String> = order
                .iter()
                .map(|(column, ascending)| {
                    let column = spelling(column, &mut self.rng);
                    match ascending {
                        true => column + self.rng.pick(&["", " ASC", " asc"]),
                        false => column + " DESC",
                    }
                })
                .collect();
            sql += &format!(" ORDER BY {}", keys.join(", "));
        }
        if let Some(limit) = limit {
            sql += &format!(" LIMIT {}", limit);
        }
        if let Some(offset) = offset {
            sql += &format!(" OFFSET {}", offset);
        }

        let next = filter.map(|condition| {
            let mut rows: Vec<&Values> = table
                .rows
                .iter()
                .filter(|row| condition.as_ref().is_none_or(|it| it.matches(row)))
                .collect();
            rows.sort_by(|left, right| compare(left, right, &order));
            let rows = rows
                .into_iter()
                .skip(offset.unwrap_or(0))
                .take(limit.unwrap_or(usize::MAX))
                .map(|row| {
                    let columns = table.columns.iter();
                    columns
                        .map(|(column, _)| row.get(column).cloned())
                        .collect()
                })
                .collect();
            (model.clone(), Answer::Rows(rows))
        });
        Step { sql, next }
    }
}

/// Orders two rows by each column in turn. A missing value is the smallest.
fn compare(left: &Values, right: &Values, order: &[(String, bool)]) -> Ordering {
    order
        .iter()
        .map(|(column, ascending)| {
            let ordering = match (left.get(column), right.get(column)) {
                (Some(left), Some(right)) => ordering(left, right),
                (left, right) => left.is_some().cmp(&right.is_some()),
            };
            match ascending {
                true => ordering,
                false => ordering.reverse(),
            }
        })
        .find(|ordering| ordering.is_ne())
        .unwrap_or(Ordering::Equal)
}

// ---------------------------------------------------------------------------
// Comparison
// ---------------------------------------------------------------------------

fn same(db: &FerrousDB, model: &Model) -> Result<(), String> {
    let mut names: Vec<&String> = db.tables.keys().collect();
    names.sort();
    let expected: Vec<&String> = model.tables.keys().collect();
    if names != expected {
        return Err(format!("tables {:?}, expected {:?}", names, expected));
    }
    for (name, expected) in &model.tables {
        let table = &db.tables[name];
        let columns: Vec<(&str, &str)> = table
            .schema
            .iter()
            .map(|column| (column.name.as_str(), column.data_type.as_str()))
            .collect();
        let expected_columns: Vec<(&str, &str)> = expected
            .columns
            .iter()
            .map(|(column, kind)| (column.as_str(), kind.stored()))
            .collect();
        if table.name != *name || columns != expected_columns {
            return Err(format!(
                "{} has the columns {:?}, expected {:?}",
                name, columns, expected_columns
            ));
        }
        let rows: Vec<Values> = table.rows.iter().map(|row| table.named(row)).collect();
        if rows != expected.rows {
            return Err(format!(
                "{} has the rows {:#?}, expected {:#?}",
                name, table.rows, expected.rows
            ));
        }
    }
    check_indexes(db, model)
}

/// Every row `get_page_where` gives, asking for `size` rows at a time.
fn pages(
    db: &FerrousDB,
    table: &str,
    condition: Option<&str>,
    size: usize,
) -> Result<Vec<Values>, String> {
    let mut found = Vec::new();
    for number in 1.. {
        match db.get_page_where(table, condition, number, size, None, None) {
            Ok(PageResult::Page(rows)) if rows.is_empty() => break,
            Ok(PageResult::Page(rows)) => {
                if rows.len() > size {
                    return Err(format!("a page of {} has {} rows", size, rows.len()));
                }
                let table = &db.tables[table];
                found.extend(rows.into_iter().map(|row: &Row| table.named(row)));
            }
            Ok(PageResult::PageOutOfRange) => break,
            Ok(PageResult::TableNotFound) => return Err(format!("{} not found", table)),
            Err(err) => return Err(err.to_string()),
        }
    }
    Ok(found)
}

/// Every value [`Type::value`] can give.
fn every_value() -> Vec<DataType> {
    let integers = (-3..9).chain([i64::MIN, i64::MAX, 4_000_000_000]);
    integers
        .map(DataType::Integer)
        .chain(TEXTS.iter().map(|value| text(value)))
        .chain([true, false].map(DataType::Boolean))
        .collect()
}

/// Checks the indexes against the rows.
fn check_indexes(db: &FerrousDB, model: &Model) -> Result<(), String> {
    let mut names: Vec<&String> = db.indexes.keys().collect();
    names.sort();
    let expected: Vec<&String> = model.indexes.keys().collect();
    if names != expected {
        return Err(format!("indexes {:?}, expected {:?}", names, expected));
    }
    for (name, (table, column)) in &model.indexes {
        let mut positions: HashMap<&DataType, Vec<usize>> = HashMap::new();
        for (position, row) in model.tables[table].rows.iter().enumerate() {
            if let Some(value) = row.get(column) {
                positions.entry(value).or_default().push(position);
            }
        }
        let index = &db.indexes[name];
        for value in every_value() {
            let mut found = index.find(&value).cloned().unwrap_or_default();
            found.sort_unstable();
            let expected = positions.get(&value).cloned().unwrap_or_default();
            if found != expected {
                return Err(format!(
                    "{} on {}.{} finds {:?} at {:?}, expected {:?}",
                    name, table, column, value, found, expected
                ));
            }
        }
    }
    Ok(())
}

/// Runs `count` random statements on a database and on the model. With a
/// directory, the database is kept in a file there and reopened now and then.
fn run(seed: u64, count: usize, dir: Option<&TempDir>) {
    let mut generator = Generator {
        rng: Rng::new(seed),
    };
    // Apart from the generator's, so checks do not change the statements.
    let mut rng = Rng::new(seed ^ 0xffff);
    let mut model = Model::default();
    let mut history: Vec<String> = Vec::new();
    let open = || match dir {
        Some(dir) => FerrousDB::open(dir.db_file()).unwrap(),
        None => FerrousDB::in_memory(),
    };
    let mut db = open();
    for _ in 0..count {
        let step = generator.step(&model);
        history.push(step.sql.clone());
        // Now and then nothing can be saved, which is one more reason to fail.
        let failing_disk = dir.filter(|_| rng.one_in(6));
        if let Some(dir) = failing_disk {
            history.push("(with a directory that cannot be written)".to_string());
            common::allow_changes(dir, false);
        }
        let before = db.clone();
        let result = db.execute(&step.sql).map(Answer::from);
        let unchanged = db == before;
        drop(before);
        if let Some(dir) = failing_disk {
            common::allow_changes(dir, true);
        }
        let fail = |problem: String| -> ! {
            panic!(
                "seed {}: {}\nafter:\n{}",
                seed,
                problem,
                history.join(";\n")
            )
        };
        match (&result, step.next) {
            (Ok(answer), Some((next, expected))) => {
                if *answer != expected {
                    fail(format!("answered {:?}, expected {:?}", answer, expected));
                }
                model = next;
            }
            (Err(_), _) if !unchanged => fail("an error changed the database".to_string()),
            (Err(_), None) => {}
            (Err(FerrousDBError::IoError(_)), Some(_)) if failing_disk.is_some() => {}
            (Ok(answer), None) => fail(format!("accepted, answering {:?}", answer)),
            (Err(err), Some(_)) => fail(format!("refused: {}", err)),
        }
        same(&db, &model).unwrap_or_else(|problem| fail(problem));
        if db.in_transaction() != model.begin.is_some() {
            fail("a transaction is open in only one of them".to_string());
        }

        // Read back a random selection, page by page.
        if let Some((name, table)) = model.tables.iter().nth(rng.below(TABLES.len())) {
            let condition = Condition::random(&mut rng, table, 2);
            let sql = condition.sql(&mut rng);
            let expected: Vec<Values> = table
                .rows
                .iter()
                .filter(|row| condition.matches(row))
                .cloned()
                .collect();
            let size = 1 + rng.below(7);
            match pages(&db, name, Some(&sql), size) {
                Ok(found) if found == expected => {}
                Ok(found) => fail(format!(
                    "{} WHERE {} selects {:#?}, expected {:#?}",
                    name, sql, found, expected
                )),
                Err(problem) => fail(format!("{} WHERE {}: {}", name, sql, problem)),
            }
            if pages(&db, name, None, size).as_ref() != Ok(&table.rows) {
                fail(format!("the pages of {} are not its rows", name));
            }
        }

        let Some(dir) = dir else { continue };
        // The file has what was committed, and nothing else.
        let committed = model.begin.as_deref().unwrap_or(&model);
        if dir.db_file().exists() {
            let copy = dir.path().join("copy.ferrous");
            fs::copy(dir.db_file(), &copy).unwrap();
            same(&FerrousDB::open(copy).unwrap(), committed)
                .unwrap_or_else(|problem| fail(format!("in the file: {}", problem)));
        }
        if rng.one_in(12) {
            model = committed.clone();
            // Nothing of it may be alive when the file is opened again.
            drop(db);
            db = open();
            history.push("(reopened)".to_string());
            same(&db, &model).unwrap_or_else(|problem| {
                panic!(
                    "seed {}: {}\nafter:\n{}",
                    seed,
                    problem,
                    history.join(";\n")
                )
            });
        }
    }
}

#[test]
fn statements_do_what_the_model_does_in_memory() {
    let seed = seed(0xab1e);
    for round in 0..rounds(60) as u64 {
        run(seed + round, 120, None);
    }
}

#[test]
fn statements_do_what_the_model_does_in_a_file() {
    let seed = seed(0xf1e1d);
    for round in 0..rounds(16) as u64 {
        run(seed + round, 150, Some(&TempDir::in_memory()));
    }
}

// ---------------------------------------------------------------------------
// Ordering and grouping
// ---------------------------------------------------------------------------

fn table_of_integers(values: &[i64]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    db.execute_sql("CREATE TABLE t (a INT, n TEXT)").unwrap();
    for value in values {
        db.execute_sql(&format!(
            "INSERT INTO t (a, n) VALUES ({}, '{:03}')",
            value,
            value + 500
        ))
        .unwrap();
    }
    db
}

/// The integers of the rows of one page.
fn integers(result: PageResult) -> Vec<i64> {
    match result {
        PageResult::Page(rows) => rows
            .iter()
            .map(|row| row.get(0).unwrap().get_value().parse().unwrap())
            .collect(),
        PageResult::PageOutOfRange => Vec::new(),
        PageResult::TableNotFound => panic!("no table"),
    }
}

#[test]
fn order_by_a_text_column_sorts_it_and_keeps_ties_in_place() {
    let db = table_of_integers(&[30, 10, 30, 20, 10, 40]);
    let order = |ascending| Some(("n".to_string(), ascending));
    assert_eq!(
        integers(db.get_page("t", 1, 10, None, order(true))),
        [10, 10, 20, 30, 30, 40]
    );
    assert_eq!(
        integers(db.get_page("t", 1, 10, None, order(false))),
        [40, 30, 30, 20, 10, 10]
    );
    assert_eq!(
        integers(db.get_page("t", 2, 4, None, order(true))),
        [30, 40]
    );
}

#[test]
fn order_by_an_integer_column_sorts_numbers() {
    let db = table_of_integers(&[9, 10, -1, -10, 100, 2, 0]);
    let order = |ascending| Some(("a".to_string(), ascending));
    assert_eq!(
        integers(db.get_page("t", 1, 10, None, order(true))),
        [-10, -1, 0, 2, 9, 10, 100]
    );
    assert_eq!(
        integers(db.get_page("t", 1, 10, None, order(false))),
        [100, 10, 9, 2, 0, -1, -10]
    );
}

#[test]
fn the_pages_of_a_group_by_hold_each_group_once() {
    let values: Vec<i64> = (0..60).map(|n| n % 30).collect();
    let db = table_of_integers(&values);
    let mut groups = Vec::new();
    for page in 1..=10 {
        groups.extend(integers(db.get_page(
            "t",
            page,
            3,
            Some("a".to_string()),
            None,
        )));
    }
    groups.sort_unstable();
    assert_eq!(groups, (0..30).collect::<Vec<i64>>());
}

// ---------------------------------------------------------------------------
// Indexes and constraints
// ---------------------------------------------------------------------------

#[test]
fn indexes_of_different_tables_are_kept_apart() {
    let mut db = FerrousDB::in_memory();
    common::run_all(
        &mut db,
        &[
            "CREATE TABLE a_b (c INT)",
            "CREATE TABLE a (b_c INT)",
            "INSERT INTO a_b (c) VALUES (1)",
            "INSERT INTO a (b_c) VALUES (2)",
        ],
    );
    for (table, column) in [("a_b", "c"), ("a", "b_c")] {
        db.create_index(table, column, IndexType::Hash).unwrap();
    }
    assert_eq!(db.indexes.len(), 2);
    db.execute_sql("INSERT INTO a_b (c) VALUES (7)").unwrap();
    for index in db.indexes.values() {
        let found = index.find(&DataType::Integer(7));
        assert_eq!(found.is_some(), index.table_name() == "a_b");
    }
}

/// `id` PRIMARY KEY, `u` UNIQUE, `r` NOT NULL and a plain `p`.
fn constrained() -> FerrousDB {
    let column = |name: &str, constraints| {
        ColumnSchema::with_constraints(name.to_string(), "INTEGER".to_string(), constraints)
    };
    let mut db = FerrousDB::in_memory();
    db.create_table(
        "t",
        vec![
            column("id", vec![Constraint::PrimaryKey]),
            column("u", vec![Constraint::Unique]),
            column("r", vec![Constraint::NotNull]),
            column("p", Vec::new()),
        ],
    )
    .unwrap();
    db
}

/// Whether `rows` satisfy the constraints of [`constrained`].
fn satisfied(rows: &[Values]) -> bool {
    let unique = |column: &str| {
        let mut seen: Vec<&DataType> = rows.iter().filter_map(|row| row.get(column)).collect();
        let count = seen.len();
        seen.sort_by_key(|value| value.get_value());
        seen.dedup();
        seen.len() == count
    };
    let present = |column: &str| rows.iter().all(|row| row.contains_key(column));
    unique("id") && present("id") && unique("u") && present("r")
}

/// What is accepted leaves every constraint satisfied, and what would leave
/// them satisfied is accepted.
#[test]
fn constraints_hold_after_every_accepted_change() {
    let seed = seed(0xc057);
    for round in 0..rounds(40) as u64 {
        let mut rng = Rng::new(seed + round);
        let mut db = constrained();
        let mut rows: Vec<Values> = Vec::new();
        let mut history: Vec<String> = Vec::new();
        for _ in 0..60 {
            let mut change = Values::new();
            for column in ["id", "u", "r", "p"] {
                if !rng.one_in(4) {
                    let value = DataType::Integer(rng.below(8) as i64);
                    change.insert(column.to_string(), value);
                }
            }
            if change.is_empty() {
                continue;
            }
            let id = DataType::Integer(rng.below(8) as i64);
            let condition = format!("id = {}", id.get_value());
            let chosen = |row: &Values| row.get("id") == Some(&id);

            let mut next = rows.clone();
            let accepted = match rng.below(6) {
                0 => {
                    history.push(format!("DELETE WHERE {}", condition));
                    next.retain(|row| !chosen(row));
                    db.delete_from("t", Some(condition)).is_ok()
                }
                1 | 2 => {
                    let everything = rng.one_in(6);
                    for row in &mut next {
                        if everything || chosen(row) {
                            row.extend(change.clone());
                        }
                    }
                    let condition = (!everything).then_some(condition);
                    history.push(format!("UPDATE {:?} WHERE {:?}", change, condition));
                    db.update("t", change, condition).is_ok()
                }
                _ => {
                    history.push(format!("INSERT {:?}", change));
                    next.push(change.clone());
                    db.insert_into("t", change).is_ok()
                }
            };
            assert_eq!(
                accepted,
                satisfied(&next),
                "seed {}:\n{}\non {:?}",
                seed + round,
                history.join("\n"),
                rows
            );
            if accepted {
                rows = next;
            }
            let table = &db.tables["t"];
            let stored: Vec<Values> = table.rows.iter().map(|row| table.named(row)).collect();
            assert!(stored == rows, "{}", history.join("\n"));
        }
    }
}

#[test]
fn a_row_that_is_referred_to_stays() {
    let mut db = FerrousDB::in_memory();
    let column = |name: &str, constraints| {
        ColumnSchema::with_constraints(name.to_string(), "INTEGER".to_string(), constraints)
    };
    db.create_table("parent", vec![column("id", vec![Constraint::PrimaryKey])])
        .unwrap();
    let reference = Constraint::ForeignKey {
        ref_table: "parent".to_string(),
        ref_column: "id".to_string(),
    };
    db.create_table("child", vec![column("parent", vec![reference])])
        .unwrap();
    let id = |n| DataType::Integer(n);
    db.insert_into("parent", values(&[("id", id(1))])).unwrap();
    db.insert_into("child", values(&[("parent", id(1))]))
        .unwrap();
    assert!(db
        .insert_into("child", values(&[("parent", id(2))]))
        .is_err());

    assert!(db.delete_from("parent", None).is_err());
    assert!(db.update("parent", values(&[("id", id(2))]), None).is_err());
    // Without the reference there is nothing in the way.
    db.delete_from("child", None).unwrap();
    db.delete_from("parent", None).unwrap();
}

#[test]
fn a_check_is_enforced_or_refused() {
    let mut db = FerrousDB::in_memory();
    let checked = ColumnSchema::with_constraints(
        "a".to_string(),
        "INTEGER".to_string(),
        vec![Constraint::Check("a > 0".to_string())],
    );
    if db.create_table("t", vec![checked]).is_ok() {
        db.insert_into("t", values(&[("a", DataType::Integer(1))]))
            .unwrap();
        assert!(db
            .insert_into("t", values(&[("a", DataType::Integer(-1))]))
            .is_err());
    }
}
