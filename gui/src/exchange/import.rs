//! Taking the rows of a file into a table.

use std::collections::{HashMap, HashSet};

use ferrous_db::{
    ColumnSchema, Constraint, DataType, EditError, EditedRow, FerrousDB, FerrousDBError, RowEdits,
};

use super::Sheet;
use crate::{explain, pending::ValueKind, schema::sql::type_name};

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
            Some(line) => write!(f, "Linha {line}: {}", self.message),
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
    let mut kinds = [true, true];
    let mut any = false;
    for row in sheet.rows.iter().take(SEEN) {
        let Some(text) = &row.cells[column] else {
            continue;
        };
        any = true;
        let written = |number: i64| number.to_string() == *text;
        kinds[0] &= text.parse().is_ok_and(written);
        kinds[1] &= matches!(text.to_lowercase().as_str(), "true" | "false");
        if kinds == [false, false] {
            break;
        }
    }
    match kinds {
        [true, _] if any => ValueKind::Integer,
        [_, true] if any => ValueKind::Boolean,
        _ => ValueKind::Text,
    }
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

    /// The columns of a table that have the names of those of the file.
    pub fn into_table(sheet: &Sheet, name: &str, schema: &[ColumnSchema]) -> Self {
        let mut taken = HashSet::new();
        let plain = |name: &str| name.trim().to_lowercase();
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
            return Some("Escolha pelo menos uma coluna para importar.".to_string());
        }
        if mapped.iter().any(|name| name.is_empty()) {
            return Some("Há uma coluna sem nome.".to_string());
        }
        let mut seen = HashSet::new();
        if let Some(name) = mapped.iter().find(|name| !seen.insert(**name)) {
            return Some(format!("Duas colunas do arquivo vão para {name}."));
        }
        match &self.target {
            Target::New(name) if name.trim().is_empty() => {
                Some("Dê um nome à tabela nova.".to_string())
            }
            Target::New(name) if db.tables.contains_key(name.trim()) => {
                Some(format!("Já existe uma tabela chamada {}.", name.trim()))
            }
            Target::New(_) => None,
            Target::Table(name) => {
                let Some(table) = db.tables.get(name) else {
                    return Some(format!("A tabela {name} não existe mais."));
                };
                let is_needed = |column: &&ColumnSchema| {
                    (column.constraints.iter())
                        .any(|one| matches!(one, Constraint::NotNull | Constraint::PrimaryKey))
                };
                let missing = (table.schema.iter().filter(is_needed))
                    .find(|column| !seen.contains(&column.name.as_str()));
                missing.map(|column| {
                    format!("A coluna {} é obrigatória e não recebe nada.", column.name)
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
    fn rows(&self, sheet: &Sheet) -> Result<Vec<HashMap<String, DataType>>, ImportError> {
        let mut rows = Vec::with_capacity(sheet.rows.len());
        for row in &sheet.rows {
            let mut data = HashMap::with_capacity(self.columns.len());
            for (mapping, cell) in self.columns.iter().zip(&row.cells) {
                let (Some(to), Some(text)) = (&mapping.to, cell) else {
                    continue;
                };
                match value(text, mapping.kind) {
                    Ok(Some(value)) => {
                        data.insert(self.place(to).to_string(), value);
                    }
                    Ok(None) => {}
                    Err(Misfit) => {
                        return Err(ImportError {
                            line: Some(row.line),
                            message: format!(
                                "{} não é um valor do tipo {}, o de {to}.",
                                short(text),
                                type_name(mapping.kind)
                            ),
                        })
                    }
                }
            }
            rows.push(data);
        }
        Ok(rows)
    }
}

/// A value as it is told in a message.
pub fn short(text: &str) -> String {
    let seen: String = text.chars().take(40).collect();
    let seen = seen.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().nth(40).is_some() {
        format!("{seen}…")
    } else if seen.is_empty() {
        "um espaço".to_string()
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
                    Some(ColumnSchema::new(to, type_name(mapping.kind).to_string()))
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
    rows: &[HashMap<String, DataType>],
) -> Option<ImportError> {
    let table = db.tables.get(name)?;
    let is_once = |column: &&ColumnSchema| {
        (column.constraints.iter())
            .any(|one| matches!(one, Constraint::Unique | Constraint::PrimaryKey))
    };
    let mut first: Option<(usize, String)> = None;
    for column in table.schema.iter().filter(is_once) {
        let stored = table
            .rows
            .iter()
            .filter_map(|row| row.data.get(&column.name));
        let mut seen: HashMap<&DataType, Option<usize>> = stored.map(|one| (one, None)).collect();
        for (at, row) in rows.iter().enumerate() {
            let Some(value) = row.get(&column.name) else {
                continue;
            };
            let line = sheet.rows.get(at).map_or(0, |row| row.line);
            let Some(before) = seen.insert(value, Some(line)) else {
                continue;
            };
            let place = match before {
                Some(before) => format!("na linha {before} do arquivo"),
                None => "na tabela".to_string(),
            };
            let value = short(&value.get_value());
            let message = format!(
                "{value} já está {place}, e a coluna {} não aceita repetição.",
                column.name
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
        let odd = sheet("a,b,c,d\n+1,1.5,9223372036854775808,1\n2,2,3, 2\n");
        let plan = Plan::new_table(&odd, "x");
        assert!(
            plan.columns.iter().all(|one| one.kind == Text),
            "as written"
        );
    }

    #[test]
    fn values_are_read_as_the_type_of_the_column() {
        use ValueKind::{Boolean, Integer, Text};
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
        let row = &db.tables["p"].rows[0].data;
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
    fn long_values_are_cut_in_messages() {
        assert_eq!(short("abc"), "abc");
        assert_eq!(short(" \n"), "um espaço");
        assert!(short(&"x".repeat(99)).ends_with('…'));
    }
}
