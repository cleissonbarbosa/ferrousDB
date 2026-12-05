//! Taking the rows of a file into a table.

use std::collections::{HashMap, HashSet};

use ferrous_db::{
    ColumnSchema, Constraint, DataType, EditError, EditedRow, FerrousDB, FerrousDBError, RowEdits,
};

use super::Sheet;
use crate::{
    explain,
    pending::{bytes, real, ValueKind},
};

/// Rows looked at to tell the types, and to tell what does not fit while the
/// person is choosing. All of them are looked at in the end.
const SEEN: usize = 20_000;

/// Where the rows go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    New(String),
    Table(String),
}

/// What is done with a column of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    /// The column of the table it goes to, if it goes to one.
    pub to: Option<String>,
    pub kind: ValueKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub target: Target,
    /// For each column of the file.
    pub columns: Vec<Mapping>,
}

/// A value of the file that cannot be in its column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadCell {
    pub line: usize,
    pub text: String,
}

/// Why nothing was imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportError {
    pub line: Option<usize>,
    pub message: String,
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(line) => tr!(
                write!(f, "Linha {line}: {}", self.message),
                write!(f, "Line {line}: {}", self.message)
            ),
            None => f.write_str(&self.message),
        }
    }
}

/// What a text is not a value of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Misfit;

/// The value a text is, in a column of a kind.
pub fn value(text: &str, kind: ValueKind) -> Result<Option<DataType>, Misfit> {
    let trimmed = text.trim();
    match kind {
        ValueKind::Text => Ok(Some(DataType::Text(text.to_string()))),
        // A space where there should be nothing.
        _ if trimmed.is_empty() => Ok(None),
        ValueKind::Integer => match trimmed.parse() {
            Ok(number) => Ok(Some(DataType::Integer(number))),
            Err(_) => Err(Misfit),
        },
        ValueKind::Real => match real(trimmed) {
            Some(number) => Ok(Some(DataType::Real(number))),
            None => Err(Misfit),
        },
        ValueKind::Blob => match bytes(trimmed) {
            Some(bytes) => Ok(Some(DataType::Blob(bytes.into()))),
            None => Err(Misfit),
        },
        ValueKind::Boolean => match trimmed.to_lowercase().as_str() {
            "true" | "t" | "1" | "sim" | "s" | "verdadeiro" | "yes" | "y" => {
                Ok(Some(DataType::Boolean(true)))
            }
            "false" | "f" | "0" | "não" | "nao" | "n" | "falso" | "no" => {
                Ok(Some(DataType::Boolean(false)))
            }
            _ => Err(Misfit),
        },
    }
}

/// The kind that all the values of a column of the file are of. A number with
/// zeros before it, such as a postal code, is text.
fn kind_of(sheet: &Sheet, column: usize) -> ValueKind {
    let mut kinds = [true; 4];
    let mut any = false;
    // The sign between the whole part and the rest.
    let mut point = None;
    for row in sheet.rows.iter().take(SEEN) {
        let Some(text) = &row.cells[column] else {
            continue;
        };
        any = true;
        let written = |number: i64| number.to_string() == *text;
        kinds[0] &= text.parse().is_ok_and(written);
        kinds[1] &= matches!(text.to_lowercase().as_str(), "true" | "false");
        kinds[2] = kinds[2] && is_real(text, &mut point);
        // As bytes are exported, and as nothing else is written.
        kinds[3] &= text.starts_with("x'") && bytes(text).is_some();
        if kinds == [false; 4] {
            break;
        }
    }
    match kinds {
        [true, ..] if any => ValueKind::Integer,
        [_, true, ..] if any => ValueKind::Boolean,
        [_, _, true, _] if any => ValueKind::Real,
        [.., true] if any => ValueKind::Blob,
        _ => ValueKind::Text,
    }
}

/// Whether a text is nothing but a number with a fraction, or a whole one
/// among others that have it, which a `REAL` keeps as it is. `point` is what
/// the numbers before had for a point.
fn is_real(text: &str, point: &mut Option<char>) -> bool {
    /// Digits that a double always keeps.
    const KEPT: usize = 15;
    let digits = text.strip_prefix('-').unwrap_or(text);
    let (whole, rest) = match digits.find(['.', ',']) {
        Some(at) => (&digits[..at], Some(&digits[at..])),
        None => (digits, None),
    };
    let is_digits = |text: &str| !text.is_empty() && text.chars().all(|c| c.is_ascii_digit());
    let is_whole = is_digits(whole) && (whole == "0" || !whole.starts_with('0'));
    let Some(rest) = rest else {
        return is_whole && whole.len() <= KEPT;
    };
    let sign = rest.chars().next();
    let is_same = point.is_none() || *point == sign;
    *point = sign;
    let rest = &rest[1..];
    is_whole && is_digits(rest) && is_same && whole.len() + rest.len() <= KEPT
}

impl Plan {
    /// A new table with the columns of the file.
    pub fn new_table(sheet: &Sheet, name: &str) -> Self {
        let columns = (sheet.columns.iter().enumerate())
            .map(|(at, name)| Mapping {
                to: Some(name.clone()),
                kind: kind_of(sheet, at),
            })
            .collect();
        Plan {
            target: Target::New(name.to_string()),
            columns,
        }
    }

    /// The columns of a table that have the names of those of the file. None
    /// goes to a column that the database computes.
    pub fn into_table(sheet: &Sheet, name: &str, schema: &[ColumnSchema]) -> Self {
        let mut taken = HashSet::new();
        let plain = |name: &str| name.trim().to_lowercase();
        let schema: Vec<&ColumnSchema> = (schema.iter())
            .filter(|column| column.generated().is_none())
            .collect();
        let exact: HashSet<&str> = (sheet.columns.iter())
            .map(String::as_str)
            .filter(|name| schema.iter().any(|column| column.name == *name))
            .collect();
        let columns = (sheet.columns.iter())
            .map(|of_file| {
                // The same name comes before one that only looks like it.
                let found = match exact.contains(of_file.as_str()) {
                    true => schema.iter().find(|column| column.name == *of_file),
                    false => (schema.iter())
                        .filter(|column| !exact.contains(column.name.as_str()))
                        .find(|column| plain(&column.name) == plain(of_file)),
                };
                let found = found.filter(|column| taken.insert(column.name.clone()));
                Mapping {
                    to: found.map(|column| column.name.clone()),
                    kind: found.map_or(ValueKind::Text, |one| ValueKind::of(&one.data_type)),
                }
            })
            .collect();
        Plan {
            target: Target::Table(name.to_string()),
            columns,
        }
    }

    /// The first value of a column of the file that does not fit, and how many
    /// do not, among the first rows.
    pub fn misfits(&self, sheet: &Sheet, column: usize) -> Option<(BadCell, usize)> {
        let mapping = self.columns.get(column)?;
        mapping.to.as_ref()?;
        let mut first = None;
        let mut count = 0;
        for row in sheet.rows.iter().take(SEEN) {
            let Some(text) = &row.cells[column] else {
                continue;
            };
            if value(text, mapping.kind).is_err() {
                count += 1;
                first.get_or_insert_with(|| BadCell {
                    line: row.line,
                    text: text.clone(),
                });
            }
        }
        first.map(|cell| (cell, count))
    }

    /// Why it cannot be done as it is, if it cannot.
    pub fn problem(&self, db: &FerrousDB) -> Option<String> {
        let mapped: Vec<&str> = (self.columns.iter())
            .filter_map(|one| one.to.as_ref())
            .map(|name| self.place(name))
            .collect();
        if mapped.is_empty() {
            return Some(
                tr!(
                    "Escolha pelo menos uma coluna para importar.",
                    "Choose at least one column to import."
                )
                .to_string(),
            );
        }
        if mapped.iter().any(|name| name.is_empty()) {
            return Some(tr!("Há uma coluna sem nome.", "A column has no name.").to_string());
        }
        let mut seen = HashSet::new();
        if let Some(name) = mapped.iter().find(|name| !seen.insert(**name)) {
            return Some(tr!(
                format!("Duas colunas do arquivo vão para {name}."),
                format!("Two columns of the file go to {name}.")
            ));
        }
        match &self.target {
            Target::New(name) if name.trim().is_empty() => {
                Some(tr!("Dê um nome à tabela nova.", "Give the new table a name.").to_string())
            }
            Target::New(name) if db.tables.contains_key(name.trim()) => {
                let name = name.trim();
                Some(tr!(
                    format!("Já existe uma tabela chamada {name}."),
                    format!("A table named {name} already exists.")
                ))
            }
            Target::New(name) if db.views.contains_key(name.trim()) => {
                let name = name.trim();
                Some(tr!(
                    format!("Já existe uma view chamada {name}."),
                    format!("A view named {name} already exists.")
                ))
            }
            Target::New(_) => None,
            Target::Table(name) => {
                let Some(table) = db.tables.get(name) else {
                    return Some(tr!(
                        format!("A tabela {name} não existe mais."),
                        format!("Table {name} no longer exists.")
                    ));
                };
                let is_computed = |column: &&ColumnSchema| {
                    column.generated().is_some() && seen.contains(&column.name.as_str())
                };
                if let Some(column) = table.schema.iter().find(is_computed) {
                    let name = &column.name;
                    return Some(tr!(
                        format!(
                            "A coluna {name} é calculada pelo banco e não recebe valores do arquivo."
                        ),
                        format!(
                            "Column {name} is computed by the database and takes no values from the file."
                        )
                    ));
                }
                let is_needed = |column: &&ColumnSchema| {
                    !column.has_default()
                        && column.generated().is_none()
                        && (column.constraints.iter())
                            .any(|one| matches!(one, Constraint::NotNull | Constraint::PrimaryKey))
                };
                let missing = (table.schema.iter().filter(is_needed))
                    .find(|column| !seen.contains(&column.name.as_str()));
                missing.map(|column| {
                    let name = &column.name;
                    tr!(
                        format!("A coluna {name} é obrigatória e não recebe nada."),
                        format!("Column {name} is required, and nothing goes to it.")
                    )
                })
            }
        }
    }

    /// The name of a column of the table. A new one is written by a person.
    fn place<'a>(&self, name: &'a str) -> &'a str {
        match self.target {
            Target::New(_) => name.trim(),
            Target::Table(_) => name,
        }
    }

    /// The rows as values, or the first value that does not fit.
    ///
    /// An empty cell is NULL, and a column that the file does not fill has its
    /// default, or what the database computes for it.
    fn rows(&self, sheet: &Sheet) -> Result<Vec<ImportedRow>, ImportError> {
        let mut rows = Vec::with_capacity(sheet.rows.len());
        for row in &sheet.rows {
            let mut data = HashMap::with_capacity(self.columns.len());
            for (mapping, cell) in self.columns.iter().zip(&row.cells) {
                let Some(to) = &mapping.to else {
                    continue;
                };
                let text = cell.as_deref().unwrap_or_default();
                let read = match cell {
                    Some(text) => value(text, mapping.kind),
                    None => Ok(None),
                };
                match read {
                    Ok(value) => {
                        data.insert(self.place(to).to_string(), value);
                    }
                    Err(Misfit) => {
                        let (text, kind) = (short(text), mapping.kind.name());
                        return Err(ImportError {
                            line: Some(row.line),
                            message: tr!(
                                format!("{text} não é um valor do tipo {kind}, o de {to}."),
                                format!("{text} is not a value of type {kind}, the type of {to}.")
                            ),
                        });
                    }
                }
            }
            rows.push(data);
        }
        Ok(rows)
    }
}

/// The values of a row, by the name of their column, where `None` is NULL.
type ImportedRow = HashMap<String, Option<DataType>>;

/// A value as it is told in a message.
pub fn short(text: &str) -> String {
    let seen: String = text.chars().take(40).collect();
    let seen = seen.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().nth(40).is_some() {
        format!("{seen}…")
    } else if seen.is_empty() {
        tr!("um espaço", "a space").to_string()
    } else {
        seen
    }
}

/// Takes all the rows, or none of them. Returns how many they are.
pub fn run(db: &mut FerrousDB, sheet: &Sheet, plan: &Plan) -> Result<usize, ImportError> {
    let rows = plan.rows(sheet)?;
    let count = rows.len();
    let edits = RowEdits {
        inserts: rows,
        ..Default::default()
    };
    let told = |err: &FerrousDBError| ImportError {
        line: None,
        message: explain::message(err),
    };
    let wrong_row = |err: &EditError| ImportError {
        line: match err.row {
            Some(EditedRow::Insert(at)) => sheet.rows.get(at).map(|row| row.line),
            _ => None,
        },
        message: explain::message(&err.error),
    };
    match &plan.target {
        Target::Table(name) => {
            if let Err(err) = db.edit_rows(&[(name.as_str(), &edits)]) {
                let told = repeated(db, name, sheet, &edits.inserts);
                return Err(told.unwrap_or_else(|| wrong_row(&err)));
            }
        }
        Target::New(name) => {
            let name = name.trim();
            let columns: Vec<ColumnSchema> = (plan.columns.iter())
                .filter_map(|mapping| {
                    let to = mapping.to.as_ref()?.trim().to_string();
                    Some(ColumnSchema::new(to, mapping.kind.name().to_string()))
                })
                .collect();
            let mut failed = None;
            let result = db.transaction(|db| {
                db.create_table(name, columns)?;
                db.edit_rows(&[(name, &edits)]).map_err(|err| {
                    failed = Some(wrong_row(&err));
                    err.error
                })
            });
            if let Err(err) = result {
                return Err(failed.unwrap_or_else(|| told(&err)));
            }
        }
    }
    Ok(count)
}

/// The first value that is already in a column that takes it only once, in a
/// row before it or in the table.
fn repeated(
    db: &FerrousDB,
    name: &str,
    sheet: &Sheet,
    rows: &[ImportedRow],
) -> Option<ImportError> {
    let table = db.tables.get(name)?;
    let is_once = |column: &&ColumnSchema| {
        (column.constraints.iter())
            .any(|one| matches!(one, Constraint::Unique | Constraint::PrimaryKey))
    };
    let mut first: Option<(usize, String)> = None;
    for column in table.schema.iter().filter(is_once) {
        let at = table.position(&column.name);
        let stored = table.rows.iter().filter_map(|row| row.get(at?));
        let mut seen: HashMap<&DataType, Option<usize>> = stored.map(|one| (one, None)).collect();
        for (at, row) in rows.iter().enumerate() {
            let Some(Some(value)) = row.get(&column.name) else {
                continue;
            };
            let line = sheet.rows.get(at).map_or(0, |row| row.line);
            let Some(before) = seen.insert(value, Some(line)) else {
                continue;
            };
            let place = match before {
                Some(before) => tr!(
                    format!("na linha {before} do arquivo"),
                    format!("on line {before} of the file")
                ),
                None => tr!("na tabela", "in the table").to_string(),
            };
            let (value, name) = (short(&value.get_value()), &column.name);
            let message = tr!(
                format!("{value} já está {place}, e a coluna {name} não aceita repetição."),
                format!(
                    "{value} is already {place}, and column {name} does not take repeated values."
                )
            );
            if first.as_ref().is_none_or(|(other, _)| at < *other) {
                first = Some((at, message));
            }
            break;
        }
    }
    first.map(|(at, message)| ImportError {
        line: sheet.rows.get(at).map(|row| row.line),
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::csv;

    fn sheet(text: &str) -> Sheet {
        csv::read(text, ',', true).unwrap()
    }

    fn people() -> Sheet {
        sheet("id,nome,ativa,cep,vazia\n1,Ana,true,01310,\n2,,FALSE,90010,\n3,\"\",,,\n")
    }

    #[test]
    fn types_are_told_from_the_values() {
        use ValueKind::{Boolean, Integer, Text};
        let plan = Plan::new_table(&people(), "pessoas");
        let kinds: Vec<ValueKind> = plan.columns.iter().map(|one| one.kind).collect();
        assert_eq!(kinds, [Integer, Text, Boolean, Text, Text]);
        let odd = sheet("a,b,c,d\n+1,1.50.0,9223372036854775808,1\n2,2,3, 2\n");
        let plan = Plan::new_table(&odd, "x");
        assert!(
            plan.columns.iter().all(|one| one.kind == Text),
            "as written"
        );
    }

    /// What is exported is taken for what it was, whatever it looks like.
    #[test]
    fn every_type_goes_to_a_file_and_comes_back() {
        use crate::exchange::export::{self, Format, Options};
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE t (b BLOB, r REAL, i INTEGER, f BOOLEAN, s TEXT)",
            "INSERT INTO t VALUES (x'12', 2.5, 7, true, 'x''12'), (x'3456', 10, -1, false, '1.50x')",
            "INSERT INTO t VALUES (x'', -0.25, NULL, NULL, 'x'), (NULL, NULL, 3, true, NULL)",
        ] {
            db.execute(sql).unwrap();
        }
        for format in [Format::Csv, Format::Json] {
            let options = Options {
                format,
                ..Options::default()
            };
            let mut file = Vec::new();
            export::table(&mut file, &db, "t", None, options).unwrap();
            let text = String::from_utf8(file).unwrap();
            let sheet = match format {
                Format::Json => crate::exchange::json::read(&text).unwrap(),
                _ => sheet(&text),
            };
            let mut other = FerrousDB::in_memory();
            let plan = Plan::new_table(&sheet, "t");
            assert_eq!(run(&mut other, &sheet, &plan), Ok(4), "{text}");
            assert!(other.tables["t"] == db.tables["t"], "{text}");
        }
    }

    #[test]
    fn numbers_with_a_fraction_are_told_from_what_looks_like_them() {
        let kind = |cells: &str| {
            let rows: Vec<String> = cells.split(' ').map(|one| format!("\"{one}\"")).collect();
            let sheet = sheet(&format!("a\n{}\n", rows.join("\n")));
            Plan::new_table(&sheet, "x").columns[0].kind
        };
        for (cells, expected) in [
            ("1.5 2.25 -3", ValueKind::Real),
            ("10,50 -0,5 7", ValueKind::Real),
            ("1.5 2,5", ValueKind::Text),
            ("1.2.3 1.5", ValueKind::Text),
            ("01.5 1.5", ValueKind::Text),
            ("1. 1.5", ValueKind::Text),
            (".5 1.5", ValueKind::Text),
            ("1e5 1.5", ValueKind::Text),
            ("1.5 x", ValueKind::Text),
            ("1234567890.123456", ValueKind::Text),
            ("1234567890.12345", ValueKind::Real),
            ("1 2 3", ValueKind::Integer),
            ("1.234,5 1", ValueKind::Text),
            ("x'0A' x''", ValueKind::Blob),
            ("x'0A' x'0", ValueKind::Text),
            ("x'0A' texto", ValueKind::Text),
            ("0A FF", ValueKind::Text),
        ] {
            assert_eq!(kind(cells), expected, "{cells}");
        }
    }

    #[test]
    fn values_are_read_as_the_type_of_the_column() {
        use ValueKind::{Blob, Boolean, Integer, Real, Text};
        let real = |n: f64| Ok(Some(DataType::Real(ferrous_db::Real::new(n).unwrap())));
        let blob = |bytes: &[u8]| Ok(Some(DataType::Blob(bytes.into())));
        let int = |n| Ok(Some(DataType::Integer(n)));
        let flag = |b| Ok(Some(DataType::Boolean(b)));
        for (text, kind, expected) in [
            (" 12 ", Integer, int(12)),
            ("-007", Integer, int(-7)),
            ("1,5", Integer, Err(Misfit)),
            ("", Integer, Ok(None)),
            ("  ", Boolean, Ok(None)),
            ("Sim", Boolean, flag(true)),
            ("NÃO", Boolean, flag(false)),
            ("0", Boolean, flag(false)),
            ("talvez", Boolean, Err(Misfit)),
            (" 1,5 ", Real, real(1.5)),
            ("7", Real, real(7.0)),
            ("1.5e3", Real, real(1500.0)),
            ("1e999", Real, Err(Misfit)),
            ("x", Real, Err(Misfit)),
            ("", Real, Ok(None)),
            ("00ff", Blob, blob(&[0, 255])),
            ("x'0A'", Blob, blob(&[10])),
            ("0", Blob, Err(Misfit)),
            ("", Blob, Ok(None)),
            (" x ", Text, Ok(Some(DataType::Text(" x ".into())))),
            ("", Text, Ok(Some(DataType::Text(String::new())))),
        ] {
            assert_eq!(value(text, kind), expected, "{text:?} {kind:?}");
        }
    }

    #[test]
    fn a_new_table_is_made_with_the_rows_of_the_file() {
        let mut db = FerrousDB::in_memory();
        let mut plan = Plan::new_table(&people(), " pessoas ");
        plan.columns[4].to = None;
        assert_eq!(plan.problem(&db), None);
        assert_eq!(run(&mut db, &people(), &plan), Ok(3));
        let columns: Vec<String> = (db.tables["pessoas"].schema.iter())
            .map(ColumnSchema::to_sql)
            .collect();
        assert_eq!(
            columns,
            ["id INTEGER", "nome TEXT", "ativa BOOLEAN", "cep TEXT"]
        );
        let rows = db.query("SELECT nome, cep FROM pessoas").unwrap().rows;
        let text = |text: &str| Some(DataType::Text(text.to_string()));
        assert_eq!(
            rows,
            [
                vec![text("Ana"), text("01310")],
                vec![None, text("90010")],
                vec![text(""), None]
            ]
        );
        assert!(plan.problem(&db).unwrap().contains("Já existe"));
        db.execute("CREATE VIEW nomes AS SELECT nome FROM pessoas")
            .unwrap();
        assert_eq!(
            Plan::new_table(&people(), " nomes ")
                .problem(&db)
                .as_deref(),
            Some("Já existe uma view chamada nomes.")
        );
    }

    #[test]
    fn rows_go_to_the_columns_of_the_same_name() {
        let mut db = FerrousDB::in_memory();
        db.execute("CREATE TABLE p (Nome TEXT NOT NULL, ID INT PRIMARY KEY, extra TEXT)")
            .unwrap();
        db.execute("INSERT INTO p VALUES ('x', 9, 'fica')").unwrap();
        let file = sheet("id,nome,outra\n1,Ana,a\n2,Ivo,b\n");
        let schema = db.tables["p"].schema.clone();
        let plan = Plan::into_table(&file, "p", &schema);
        let to: Vec<Option<&str>> = plan.columns.iter().map(|one| one.to.as_deref()).collect();
        assert_eq!(to, [Some("ID"), Some("Nome"), None]);
        assert_eq!(plan.problem(&db), None);
        assert_eq!(run(&mut db, &file, &plan), Ok(2));
        assert_eq!(db.tables["p"].rows.len(), 3);

        let mut less = plan.clone();
        less.columns[1].to = None;
        assert!(less.problem(&db).unwrap().contains("Nome é obrigatória"));
        less.columns[1].to = Some("ID".to_string());
        assert!(less.problem(&db).unwrap().contains("Duas colunas"));
        less.columns.iter_mut().for_each(|one| one.to = None);
        assert!(less.problem(&db).unwrap().contains("pelo menos uma"));
        less.target = Target::Table("nada".to_string());
        less.columns[0].to = Some("x".to_string());
        assert!(less.problem(&db).unwrap().contains("não existe mais"));
    }

    /// An empty cell is NULL, and what the file does not have is the default.
    #[test]
    fn a_column_the_file_does_not_fill_has_its_default() {
        let mut db = FerrousDB::in_memory();
        db.execute(
            "CREATE TABLE p (id INT, nome TEXT DEFAULT 'ninguém', n INT NOT NULL DEFAULT 7)",
        )
        .unwrap();
        let file = sheet("id,nome\n1,Ana\n2,\n");
        let schema = db.tables["p"].schema.clone();
        let plan = Plan::into_table(&file, "p", &schema);
        assert_eq!(plan.problem(&db), None);
        assert_eq!(run(&mut db, &file, &plan), Ok(2));
        let rows = db.query("SELECT nome, n FROM p").unwrap().rows;
        let seven = Some(DataType::Integer(7));
        assert_eq!(
            rows,
            [
                vec![Some(DataType::Text("Ana".to_string())), seven.clone()],
                vec![None, seven]
            ]
        );
    }

    /// A column that the database computes is not filled by the file, even by
    /// one that was made from the table.
    #[test]
    fn a_column_the_database_computes_is_not_filled_by_the_file() {
        let mut db = FerrousDB::in_memory();
        db.execute(
            "CREATE TABLE p (id INT, dobro INT GENERATED ALWAYS AS (id * 2) STORED NOT NULL, \
             nome TEXT)",
        )
        .unwrap();
        let file = sheet("id,dobro,nome\n1,99,Ana\n2,,Ivo\n");
        let schema = db.tables["p"].schema.clone();
        let mut plan = Plan::into_table(&file, "p", &schema);
        let to: Vec<Option<&str>> = (plan.columns.iter()).map(|one| one.to.as_deref()).collect();
        assert_eq!(to, [Some("id"), None, Some("nome")]);
        assert_eq!(plan.problem(&db), None);
        assert_eq!(run(&mut db, &file, &plan), Ok(2));
        let rows = db.query("SELECT id, dobro FROM p").unwrap().rows;
        let int = |value| Some(DataType::Integer(value));
        assert_eq!(rows, [vec![int(1), int(2)], vec![int(2), int(4)]]);

        // Pointed to it by hand, the file is told why it cannot be.
        plan.columns[1].to = Some("dobro".to_string());
        let told = "A coluna dobro é calculada pelo banco e não recebe valores do arquivo.";
        assert_eq!(plan.problem(&db).as_deref(), Some(told));
        let before = db.clone();
        assert!(run(&mut db, &file, &plan).is_err());
        assert!(db == before);
    }

    /// Names that only look alike are told apart.
    #[test]
    fn the_same_name_comes_before_one_that_looks_like_it() {
        let mut db = FerrousDB::in_memory();
        db.execute("CREATE TABLE p (a INT, A INT, \" b \" TEXT)")
            .unwrap();
        let schema = db.tables["p"].schema.clone();
        let to = |text: &str| -> Vec<Option<String>> {
            let plan = Plan::into_table(&sheet(text), "p", &schema);
            plan.columns.into_iter().map(|one| one.to).collect()
        };
        let some = |name: &str| Some(name.to_string());
        assert_eq!(to("A\n1\n"), [some("A")]);
        assert_eq!(to("A,a\n1,2\n"), [some("A"), some("a")]);
        assert_eq!(to("b\nx\n"), [some(" b ")]);
        let file = sheet("A,b\n7,x\n");
        let plan = Plan::into_table(&file, "p", &schema);
        assert_eq!(run(&mut db, &file, &plan), Ok(1));
        let table = &db.tables["p"];
        let row = table.named(&table.rows[0]);
        assert_eq!(row["A"], DataType::Integer(7));
        assert_eq!(row[" b "], DataType::Text("x".into()));
        // Two names that are one once they are written.
        let mut plan = Plan::new_table(&file, "nova");
        plan.columns[0].to = some("x");
        plan.columns[1].to = some("x ");
        assert!(plan.problem(&db).unwrap().contains("Duas colunas"));
    }

    /// What cannot be is told with its line, and nothing is kept.
    #[test]
    fn all_the_rows_are_taken_or_none() {
        let mut db = FerrousDB::in_memory();
        db.execute("CREATE TABLE p (id INT PRIMARY KEY, n INT CHECK (n > 0))")
            .unwrap();
        db.execute("INSERT INTO p VALUES (9, 9)").unwrap();
        let before = db.clone();
        for (text, line, words) in [
            ("id,n\n1,2\n\n3,x\n", 4, "x não é um valor do tipo INTEGER"),
            ("id,n\n1,2\n\n3,-1\n", 4, "não atende à condição"),
            ("id,n\n1,2\n1,3\n", 3, "1 já está na linha 2 do arquivo"),
            ("id,n\n5,2\n9,3\n", 3, "9 já está na tabela"),
            ("id,n\n1,2\n,3\n", 3, "chave primária"),
        ] {
            let file = sheet(text);
            let schema = db.tables["p"].schema.clone();
            let plan = Plan::into_table(&file, "p", &schema);
            let err = run(&mut db, &file, &plan).unwrap_err();
            assert_eq!(err.line, Some(line), "{text}: {err}");
            assert!(err.message.contains(words), "{text}: {err}");
            assert!(db == before, "{text}");
        }
        // The first line that is in the way, whatever the column.
        db.execute("CREATE TABLE q (a INT UNIQUE, b INT UNIQUE)")
            .unwrap();
        let file = sheet("a,b\n1,1\n2,1\n1,3\n");
        let schema = db.tables["q"].schema.clone();
        let err = run(&mut db, &file, &Plan::into_table(&file, "q", &schema)).unwrap_err();
        assert_eq!(err.line, Some(3), "{err}");
        let before = db.clone();
        let file = sheet("a\n1\nx\n");
        let mut plan = Plan::new_table(&file, "nova");
        plan.columns[0].kind = ValueKind::Integer;
        let (cell, count) = plan.misfits(&file, 0).unwrap();
        assert_eq!((cell.line, cell.text.as_str(), count), (3, "x", 1));
        assert!(run(&mut db, &file, &plan).is_err());
        assert!(db == before && !db.in_transaction());
    }

    #[test]
    fn what_cannot_be_imported_is_told_in_english() {
        use crate::i18n::{with, Language};
        with(Language::English, || {
            let mut db = FerrousDB::in_memory();
            db.execute("CREATE TABLE p (id INT PRIMARY KEY, n INT NOT NULL)")
                .unwrap();
            db.execute("INSERT INTO p VALUES (9, 9)").unwrap();
            for (text, said) in [
                (
                    "id,n\n1,2\n\n3,x\n",
                    "Line 4: x is not a value of type INTEGER, the type of n.",
                ),
                (
                    "id,n\n1,2\n1,3\n",
                    "Line 3: 1 is already on line 2 of the file, and column id does not take repeated values.",
                ),
                (
                    "id,n\n5,2\n9,3\n",
                    "Line 3: 9 is already in the table, and column id does not take repeated values.",
                ),
            ] {
                let file = sheet(text);
                let schema = db.tables["p"].schema.clone();
                let plan = Plan::into_table(&file, "p", &schema);
                let err = run(&mut db, &file, &plan).unwrap_err();
                assert_eq!(err.to_string(), said, "{text}");
            }
            let file = sheet("id\n1\n");
            let schema = db.tables["p"].schema.clone();
            let mut plan = Plan::into_table(&file, "p", &schema);
            assert_eq!(
                plan.problem(&db).as_deref(),
                Some("Column n is required, and nothing goes to it.")
            );
            plan.columns[0].to = None;
            assert_eq!(
                plan.problem(&db).as_deref(),
                Some("Choose at least one column to import.")
            );
            let plan = Plan::new_table(&file, "p");
            assert_eq!(
                plan.problem(&db).as_deref(),
                Some("A table named p already exists.")
            );
            assert_eq!(short(" "), "a space");
        });
    }

    #[test]
    fn long_values_are_cut_in_messages() {
        assert_eq!(short("abc"), "abc");
        assert_eq!(short(" \n"), "um espaço");
        assert!(short(&"x".repeat(99)).ends_with('…'));
    }
}
