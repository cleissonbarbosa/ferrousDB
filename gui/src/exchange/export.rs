//! Writing tables, results and the whole database to other files.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
};

use ferrous_db::{
    sql_name, Alteration, ColumnSchema, Constraint, DataType, FerrousDB, Table, TableConstraint,
    TableRule, View,
};
use serde::{Deserialize, Serialize};

use super::{csv, json};
use crate::schema::{sql, Definition};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Csv,
    Json,
    Sql,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Format::Csv => "CSV",
            Format::Json => "JSON",
            Format::Sql => "SQL",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Json => "json",
            Format::Sql => "sql",
        }
    }
}

/// How something is written. It is remembered for the next time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub format: Format,
    pub separator: char,
    pub header: bool,
    pub mark: bool,
    /// Whether SQL has what creates the tables, and whether it has the rows.
    pub create: bool,
    pub rows: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            format: Format::Csv,
            separator: ',',
            header: true,
            mark: false,
            create: true,
            rows: true,
        }
    }
}

impl Options {
    fn style(self) -> csv::Style {
        csv::Style {
            separator: self.separator,
            header: self.header,
            mark: self.mark,
        }
    }
}

/// Most rows and bytes of an INSERT. Each one reads the whole table to check
/// it, so few of them are better.
const MOST_ROWS: usize = 5_000;
const MOST_BYTES: usize = 1_000_000;

/// Writes the rows of a table, all or those at some positions. Returns how
/// many they are.
pub fn table(
    out: impl Write,
    db: &FerrousDB,
    name: &str,
    positions: Option<&[usize]>,
    options: Options,
) -> io::Result<usize> {
    let gone = || {
        let message = tr!("a tabela não existe mais", "the table no longer exists");
        io::Error::new(io::ErrorKind::NotFound, message)
    };
    let table = db.tables.get(name).ok_or_else(gone)?;
    let count = positions.map_or(table.rows.len(), <[usize]>::len);
    if positions.is_some_and(|all| all.iter().any(|at| *at >= table.rows.len())) {
        return Err(io::Error::other(tr!(
            "as linhas mudaram",
            "the rows changed"
        )));
    }
    let rows = (0..count).map(|at| match positions {
        Some(positions) => &table.rows[positions[at]],
        None => &table.rows[at],
    });
    match options.format {
        Format::Csv => {
            let mut writer = csv::Writer::new(out, options.style())?;
            if options.header {
                writer.row(table.schema.iter().map(|column| Some(column.name.as_str())))?;
            }
            for row in rows {
                let cells: Vec<Option<String>> = (0..table.schema.len())
                    .map(|column| row.get(column).map(DataType::get_value))
                    .collect();
                writer.row(cells.iter().map(Option::as_deref))?;
            }
            writer.finish()?;
        }
        Format::Json => {
            let names: Vec<String> = (table.schema.iter())
                .map(|column| column.name.clone())
                .collect();
            let mut writer = json::Writer::new(out, &names)?;
            for row in rows {
                writer.row((0..table.schema.len()).map(|column| row.get(column)))?;
            }
            writer.finish()?;
        }
        Format::Sql => {
            let mut out = out;
            let definition = Definition::of(db, name).filter(|_| options.create);
            if let Some(definition) = &definition {
                let indexes = sql::indexes(definition);
                for statement in [sql::table(definition)].into_iter().chain(indexes) {
                    writeln!(out, "{statement}\n")?;
                }
            }
            insert(&mut out, table, rows)?;
            for trigger in definition.iter().flat_map(sql::triggers) {
                writeln!(out, "{trigger}\n")?;
            }
            out.flush()?;
        }
    }
    Ok(count)
}

/// Writes the rows a query returned.
pub fn result(
    out: impl Write,
    columns: &[String],
    rows: &[Vec<Option<DataType>>],
    options: Options,
) -> io::Result<usize> {
    if options.format == Format::Json {
        let mut writer = json::Writer::new(out, columns)?;
        for row in rows {
            writer.row(row.iter().map(Option::as_ref))?;
        }
        writer.finish()?;
    } else {
        let mut writer = csv::Writer::new(out, options.style())?;
        if options.header {
            writer.row(columns.iter().map(|name| Some(name.as_str())))?;
        }
        for row in rows {
            let cells: Vec<Option<String>> = (row.iter())
                .map(|value| value.as_ref().map(DataType::get_value))
                .collect();
            writer.row(cells.iter().map(Option::as_deref))?;
        }
        writer.finish()?;
    }
    Ok(rows.len())
}

/// Writes the statements that add rows to a table. The columns that the
/// database computes are left out, as it takes no value for them.
fn insert<'a>(
    out: &mut impl Write,
    table: &Table,
    rows: impl Iterator<Item = &'a ferrous_db::Row>,
) -> io::Result<()> {
    let written: Vec<usize> = (0..table.schema.len())
        .filter(|column| table.schema[*column].generated().is_none())
        .collect();
    if written.is_empty() {
        // Every column is computed, so a row brings nothing.
        for _ in rows {
            writeln!(out, "INSERT INTO {} DEFAULT VALUES;", sql_name(&table.name))?;
        }
        return out.write_all(b"\n");
    }
    let names: Vec<String> = (written.iter())
        .map(|column| sql_name(&table.schema[*column].name))
        .collect();
    let start = format!(
        "INSERT INTO {} ({}) VALUES\n",
        sql_name(&table.name),
        names.join(", ")
    );
    let (mut count, mut bytes) = (0, 0);
    for row in rows {
        let values: Vec<String> = (written.iter())
            .map(|column| literal(row.get(*column)))
            .collect();
        let line = format!("({})", values.join(", "));
        if count > 0 && (count >= MOST_ROWS || bytes + line.len() > MOST_BYTES) {
            out.write_all(b";\n\n")?;
            (count, bytes) = (0, 0);
        }
        out.write_all(if count == 0 { start.as_bytes() } else { b",\n" })?;
        out.write_all(line.as_bytes())?;
        count += 1;
        bytes += line.len();
    }
    if count > 0 {
        out.write_all(b";\n\n")?;
    }
    Ok(())
}

/// A value as it is written in a statement.
fn literal(value: Option<&DataType>) -> String {
    match value {
        None => "NULL".to_string(),
        Some(DataType::Text(text)) => format!("'{}'", text.replace('\'', "''")),
        Some(value) => value.get_value(),
    }
}

/// Writes the statements that make the whole database again. Returns how many
/// rows it has.
///
/// A table comes after the ones it points to. Where tables point to one
/// another in a circle, or a table to itself, the foreign keys that cannot be
/// there yet are added when all rows are.
pub fn database(out: impl Write, db: &FerrousDB, options: Options) -> io::Result<usize> {
    let mut out = out;
    let (order, later) = creation_order(db);
    let mut count = 0;
    writeln!(out, "-- Banco do FerrousDB em SQL.\n\nBEGIN;\n")?;
    if options.create {
        for name in &order {
            let waits = |key: &str| later.contains(&(name.as_str(), key));
            let columns = db.tables[name].schema.iter();
            let columns: Vec<ColumnSchema> =
                columns.map(|column| without_keys(column, waits)).collect();
            let constraints = db.tables[name].constraints.iter();
            let constraints: Vec<String> = constraints
                .filter(|one| !key_of(one).is_some_and(waits))
                .map(TableConstraint::to_sql)
                .collect();
            let table = sql::create_table(name, &columns, &constraints);
            writeln!(out, "{table}\n")?;
        }
    }
    if options.rows {
        for name in &order {
            let table = &db.tables[name];
            count += table.rows.len();
            insert(&mut out, table, table.rows.iter())?;
        }
    }
    if options.create {
        for name in &order {
            let columns = db.tables[name].schema.iter();
            let waiting = columns.filter(|column| {
                let keys = foreign_keys(column);
                keys.into_iter()
                    .any(|key| later.contains(&(name.as_str(), key)))
            });
            let waits = |key: &str| later.contains(&(name.as_str(), key));
            let constraints = db.tables[name].constraints.iter();
            let constraints = constraints.filter(|one| key_of(one).is_some_and(waits));
            let constraints = constraints.map(|one| Alteration::AddConstraint(one.clone()));
            let changes: Vec<String> = waiting
                .map(|column| Alteration::ModifyColumn {
                    column: column.clone(),
                    place: None,
                })
                .chain(constraints)
                .map(|change| change.to_string())
                .collect();
            if !changes.is_empty() {
                let changes = changes.join(",\n    ");
                writeln!(out, "ALTER TABLE {}\n    {changes};\n", sql_name(name))?;
            }
        }
        let definitions = order.iter().filter_map(|name| Definition::of(db, name));
        let definitions: Vec<Definition> = definitions.collect();
        for index in definitions.iter().flat_map(sql::indexes) {
            writeln!(out, "{index}\n")?;
        }
        for view in views_in_order(db) {
            writeln!(out, "{};\n", view.to_sql())?;
        }
        // The last ones, so that nothing here fires them.
        for trigger in definitions.iter().flat_map(sql::triggers) {
            writeln!(out, "{trigger}\n")?;
        }
    }
    writeln!(out, "COMMIT;")?;
    out.flush()?;
    Ok(count)
}

/// The views, each after those it is made of. Those that cannot be read are
/// left out, as they could not be created.
pub fn views_in_order(db: &FerrousDB) -> Vec<&View> {
    let mut left: Vec<(&View, Vec<String>)> = (db.views.values())
        .filter(|view| db.view_columns(&view.name).is_ok())
        .map(|view| (view, db.sources_of_view(&view.name)))
        .collect();
    left.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    let mut order: Vec<&View> = Vec::new();
    loop {
        let before = left.len();
        left.retain(|(view, sources)| {
            let are_there = sources.iter().all(|source| {
                db.tables.contains_key(source) || order.iter().any(|other| other.name == *source)
            });
            if are_there {
                order.push(view);
            }
            !are_there
        });
        if left.len() == before {
            return order;
        }
    }
}

/// The tables that a column points to.
fn foreign_keys(column: &ColumnSchema) -> Vec<&str> {
    (column.constraints.iter())
        .filter_map(|constraint| match constraint {
            Constraint::ForeignKey(to) => Some(to.table.as_str()),
            _ => None,
        })
        .collect()
}

/// The table that a constraint which is kept in no column points to.
fn key_of(constraint: &TableConstraint) -> Option<&str> {
    match &constraint.rule {
        TableRule::ForeignKey(_, to) => Some(to.table.as_str()),
        _ => None,
    }
}

/// A column without the keys to some tables.
fn without_keys(column: &ColumnSchema, gone: impl Fn(&str) -> bool) -> ColumnSchema {
    let mut column = column.clone();
    column
        .constraints
        .retain(|one| !matches!(one, Constraint::ForeignKey(to) if gone(&to.table)));
    column
}

/// The tables in an order in which each finds what it points to, and the pairs
/// of tables whose keys have to wait.
fn creation_order(db: &FerrousDB) -> (Vec<String>, HashSet<(&str, &str)>) {
    let mut waiting: Vec<&String> = db.tables.keys().collect();
    waiting.sort_by_key(|name| (name.to_lowercase(), *name));
    let mut points: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut later = HashSet::new();
    for (name, table) in &db.tables {
        for key in table.foreign_keys().map(|key| key.to.table.as_str()) {
            if key == name {
                // The rows can be in any order, and in many statements.
                later.insert((name.as_str(), key));
            } else if db.tables.contains_key(key) {
                points.entry(name.as_str()).or_default().insert(key);
            }
        }
    }
    let mut order: Vec<String> = Vec::new();
    while !waiting.is_empty() {
        let is_ready = |name: &&String| {
            let keys = points.get(name.as_str());
            keys.is_none_or(|keys| !keys.iter().any(|key| waiting.iter().any(|one| one == key)))
        };
        let at = waiting.iter().position(is_ready).unwrap_or_else(|| {
            // A circle is cut at the first of its tables.
            let name = waiting[0].as_str();
            let keys = points.get(name).into_iter().flatten();
            let cut = keys.filter(|key| waiting.iter().any(|one| one == *key));
            later.extend(cut.map(|key| (name, *key)));
            0
        });
        order.push(waiting.remove(at).clone());
    }
    (order, later)
}

/// Where a path leads, through the links it may go by.
fn followed(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    // As many as the system follows.
    for _ in 0..40 {
        let Ok(to) = fs::read_link(&path) else {
            break;
        };
        path = path.parent().map_or(to.clone(), |folder| folder.join(to));
    }
    path
}

/// Writes a file whole or not at all. What was there before stays until it
/// is ready.
pub fn write_file<T>(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> io::Result<T>,
) -> io::Result<T> {
    let path = &followed(path);
    let old = fs::metadata(path).ok().map(|old| old.permissions());
    if old.as_ref().is_some_and(fs::Permissions::readonly) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // A short name, as the other can be as long as names can be.
    let name = format!(".ferrousdb-{}.tmp", std::process::id());
    let tmp: PathBuf = path.with_file_name(name);
    let written = (|| {
        let file = File::create(&tmp)?;
        if let Some(old) = old {
            file.set_permissions(old)?;
        }
        let mut out = BufWriter::with_capacity(1 << 16, file);
        let answer = write(&mut out)?;
        out.flush()?;
        out.get_ref().sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(answer)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{editor::statements::statements, engine};

    fn db(list: &[&str]) -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        for statement in list {
            db.execute(statement)
                .unwrap_or_else(|err| panic!("{statement}: {err}"));
        }
        db
    }

    fn shop() -> FerrousDB {
        db(&[
            "CREATE TABLE z_cidades (id INT PRIMARY KEY, nome TEXT UNIQUE NOT NULL)",
            "CREATE TABLE \"as pessoas\" (id INT PRIMARY KEY, nome TEXT, ativa BOOLEAN, cidade INT REFERENCES z_cidades (id) CHECK (cidade > 0), chefe INT REFERENCES \"as pessoas\" (id))",
            "CREATE TABLE vazia (a TEXT)",
            "CREATE INDEX por_nome ON \"as pessoas\" USING HASH (nome)",
            "INSERT INTO z_cidades VALUES (1, 'D''Oeste'), (-9223372036854775808, 'a\\nb')",
            "INSERT INTO \"as pessoas\" VALUES (1, NULL, true, 1, 3), (2, '', false, NULL, NULL), (3, 'duas\nlinhas; -- e \"mais\"', NULL, 1, 2)",
        ])
    }

    fn text(write: impl FnOnce(&mut Vec<u8>)) -> String {
        let mut out = Vec::new();
        write(&mut out);
        String::from_utf8(out).unwrap()
    }

    fn dump(db: &FerrousDB, options: Options) -> String {
        text(|out| {
            database(out, db, options).unwrap();
        })
    }

    /// Runs a text as the window does.
    fn run(text: &str) -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        let list = statements(text).into_iter().map(|range| engine::Statement {
            start: range.start,
            sql: text[range].to_string(),
        });
        let script = engine::run_script(&mut db, list.collect(), true);
        for step in &script.steps {
            if let Err(failure) = &step.result {
                panic!("{}: {}", step.statement.sql, failure.message);
            }
        }
        assert!(script.is_fine(), "{:?}", script.note);
        db
    }

    fn same(a: &FerrousDB, b: &FerrousDB) {
        assert_eq!(a.tables, b.tables);
        assert_eq!(a.indexes, b.indexes);
    }

    #[test]
    fn a_database_written_in_sql_is_made_again_the_same() {
        let db = shop();
        let written = dump(&db, Options::default());
        same(&run(&written), &db);
        // Only what cannot be there yet waits.
        assert!(
            written.contains("cidade INTEGER REFERENCES z_cidades (id)"),
            "{written}"
        );
        assert_eq!(written.matches("ALTER TABLE").count(), 1);
        assert_eq!(written.matches("MODIFY COLUMN").count(), 1);
        same(
            &run(&dump(&FerrousDB::in_memory(), Options::default())),
            &FerrousDB::in_memory(),
        );
        // Without the rows, and without the tables.
        let options = Options {
            rows: false,
            ..Default::default()
        };
        let empty = run(&dump(&db, options));
        assert!(empty.tables.values().all(|table| table.rows.is_empty()));
        assert_eq!(
            empty.tables["as pessoas"].schema,
            db.tables["as pessoas"].schema
        );
        let options = Options {
            create: false,
            ..Default::default()
        };
        assert!(!dump(&db, options).contains("CREATE"));
    }

    /// What is of no column alone is written too, and no trigger is fired by
    /// the rows that are written.
    #[test]
    fn all_that_a_table_has_is_written() {
        let db = db(&[
            "CREATE TABLE a (id INT PRIMARY KEY, up INT, b INT, CONSTRAINT par UNIQUE (id, up), \
             CONSTRAINT mais CHECK (id > 0), CONSTRAINT self FOREIGN KEY (up) REFERENCES a (id) ON DELETE CASCADE)",
            "CREATE TABLE b (id INT PRIMARY KEY, a INT, dobro INT AS (a * 2) VIRTUAL, feito TEXT DEFAULT \
             CURRENT_TIMESTAMP, CONSTRAINT to_a FOREIGN KEY (a) REFERENCES a (id) ON UPDATE CASCADE)",
            "ALTER TABLE a ADD CONSTRAINT to_b FOREIGN KEY (b) REFERENCES b (id) ON DELETE SET NULL",
            "CREATE INDEX dois ON a (up, id DESC) WHERE up IS NOT NULL",
            "CREATE INDEX conta ON b ((a + 1))",
            "CREATE TRIGGER g AFTER INSERT ON a BEGIN INSERT INTO b (id, a) VALUES (NEW.id + 100, NEW.id); END",
            "CREATE TRIGGER h AFTER UPDATE OF a ON b WHEN NEW.a > 1 BEGIN DELETE FROM b WHERE id = 1; \
             UPDATE b SET feito = 'it''s; END' WHERE id = NEW.id; END",
            // The first points to the second.
            "INSERT INTO a VALUES (1, 2, NULL), (2, NULL, NULL)",
            "UPDATE a SET b = 101 WHERE id = 1",
        ]);
        let made = run(&dump(&db, Options::default()));
        same(&made, &db);
        assert_eq!(made.triggers, db.triggers);
        assert_eq!(made.to_bytes().unwrap(), db.to_bytes().unwrap());
        // One table alone.
        let written = text(|out| {
            let options = Options {
                format: Format::Sql,
                ..Default::default()
            };
            table(out, &db, "b", None, options).unwrap();
        });
        let trigger = written.find("CREATE TRIGGER h").unwrap();
        assert!(
            trigger > written.rfind("INSERT INTO b").unwrap(),
            "{written}"
        );
        assert!(
            written.contains("CREATE INDEX conta ON b ((a + 1));"),
            "{written}"
        );
        assert!(
            written.contains("CONSTRAINT to_a FOREIGN KEY (a)"),
            "{written}"
        );
    }

    #[test]
    fn tables_that_point_to_one_another_are_made_again() {
        let mut db = db(&[
            "CREATE TABLE a (id INT PRIMARY KEY, b INT, c INT)",
            "CREATE TABLE b (id INT PRIMARY KEY, c INT, a INT REFERENCES a (id))",
            "CREATE TABLE c (id INT PRIMARY KEY, a INT REFERENCES a (id))",
            "ALTER TABLE a MODIFY COLUMN b INT REFERENCES b (id), MODIFY COLUMN c INT UNIQUE REFERENCES c (id)",
            "ALTER TABLE b MODIFY COLUMN c INT REFERENCES c (id)",
            "INSERT INTO a VALUES (1, NULL, NULL)",
            "INSERT INTO c VALUES (1, 1)",
            "INSERT INTO b VALUES (1, 1, 1)",
            "UPDATE a SET b = 1, c = 1",
        ]);
        same(&run(&dump(&db, Options::default())), &db);
        db.execute("ALTER TABLE a RENAME TO z").unwrap();
        same(&run(&dump(&db, Options::default())), &db);
    }

    /// What the database computes is not written as a value, so that the
    /// statements can be run again.
    #[test]
    fn a_column_the_database_computes_is_made_again_without_its_values() {
        let db = db(&[
            "CREATE TABLE notas (id INT PRIMARY KEY, a INT, b INT, soma INT GENERATED ALWAYS AS (a + b) STORED UNIQUE, \
             acima INT REFERENCES notas (soma))",
            "INSERT INTO notas (id, a, b, acima) VALUES (1, 2, 3, NULL), (2, 4, 4, 5), (3, NULL, 1, 8)",
            "CREATE TABLE fixa (um INT AS (1) STORED, nome TEXT GENERATED ALWAYS AS ('x') STORED)",
            "INSERT INTO fixa DEFAULT VALUES",
            "INSERT INTO fixa DEFAULT VALUES",
        ]);
        let written = dump(&db, Options::default());
        assert!(
            written.contains("INSERT INTO notas (id, a, b, acima) VALUES\n(1, 2, 3, NULL),"),
            "{written}"
        );
        assert!(
            written.contains("soma INTEGER GENERATED ALWAYS AS (a + b) STORED UNIQUE"),
            "{written}"
        );
        assert_eq!(
            written.matches("INSERT INTO fixa DEFAULT VALUES;").count(),
            2
        );
        same(&run(&written), &db);
    }

    #[test]
    fn many_rows_are_many_statements() {
        let mut db =
            db(&["CREATE TABLE t (id INT PRIMARY KEY, acima INT REFERENCES t (id), nome TEXT)"]);
        let table = db.tables.get_mut("t").unwrap();
        for n in 0..12_000_i64 {
            let values = vec![
                Some(DataType::Integer(n)),
                Some(DataType::Integer(11_999 - n)),
                Some(DataType::Text("x".repeat((n % 300) as usize))),
            ];
            table.add_row(values).unwrap();
        }
        let written = dump(&db, Options::default());
        assert!(written.matches("INSERT INTO").count() >= 3);
        same(&run(&written), &db);
    }

    #[test]
    fn a_table_is_written_in_every_format() {
        let db = shop();
        let write = |format, positions: Option<&[usize]>| {
            let options = Options {
                format,
                ..Default::default()
            };
            text(|out| {
                table(out, &db, "as pessoas", positions, options).unwrap();
            })
        };
        assert_eq!(
            write(Format::Csv, Some(&[1, 0])),
            "id,nome,ativa,cidade,chefe\r\n2,\"\",false,,\r\n1,,true,1,3\r\n"
        );
        assert_eq!(
            write(Format::Json, Some(&[1])),
            "[\n{\"id\": 2, \"nome\": \"\", \"ativa\": false, \"cidade\": null, \"chefe\": null}\n]\n"
        );
        let sql = write(Format::Sql, Some(&[0]));
        assert!(sql.contains("CREATE TABLE \"as pessoas\""), "{sql}");
        assert!(sql.contains("CREATE INDEX por_nome"), "{sql}");
        assert!(sql.ends_with("VALUES\n(1, NULL, true, 1, 3);\n\n"), "{sql}");
        assert!(table(Vec::new(), &db, "nada", None, Options::default()).is_err());
    }

    #[test]
    fn a_result_is_written() {
        let rows = vec![
            vec![Some(DataType::Integer(1)), None],
            vec![None, Some(DataType::Text("a;b".into()))],
        ];
        let columns = ["n", "n"].map(String::from);
        let write = |options| {
            text(|out| {
                result(out, &columns, &rows, options).unwrap();
            })
        };
        let options = Options {
            separator: ';',
            mark: true,
            ..Default::default()
        };
        assert_eq!(write(options), "\u{feff}n;n\r\n1;\r\n;\"a;b\"\r\n");
        let options = Options {
            format: Format::Json,
            ..Default::default()
        };
        let json = write(options);
        assert!(json.contains("{\"n\": 1, \"n_2\": null}"), "{json}");
    }

    #[test]
    fn a_file_is_whole_or_is_as_it_was() {
        let folder =
            std::env::temp_dir().join(format!("ferrous-gui-export-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("a.csv");
        write_file(&path, |out| out.write_all(b"antes")).unwrap();
        let failed = write_file(&path, |out| {
            out.write_all(b"pela metade")?;
            Err::<(), _>(io::Error::other("acabou"))
        });
        assert!(failed.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"antes");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1, "nothing is left");
        write_file(&path, |out| out.write_all(b"depois")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"depois");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        assert!(write_file(&folder.join("nada/a.csv"), |_| Ok(())).is_err());
        let long = folder.join(format!("{}.csv", "x".repeat(250)));
        write_file(&long, |out| out.write_all(b"a")).unwrap();
        // One that is not to be written is left alone.
        let free = fs::metadata(&path).unwrap().permissions();
        let mut locked = free.clone();
        locked.set_readonly(true);
        fs::set_permissions(&path, locked).unwrap();
        assert!(write_file(&path, |out| out.write_all(b"nunca")).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"depois");
        fs::set_permissions(&path, free).unwrap();
        #[cfg(unix)]
        {
            let (link, real) = (folder.join("l.csv"), folder.join("real.csv"));
            std::os::unix::fs::symlink("real.csv", &link).unwrap();
            write_file(&link, |out| out.write_all(b"a")).unwrap();
            write_file(&link, |out| out.write_all(b"b")).unwrap();
            assert_eq!(fs::read(&real).unwrap(), b"b");
            assert!(link.is_symlink(), "the link is still one");
        }
        fs::remove_dir_all(&folder).unwrap();
    }
}
