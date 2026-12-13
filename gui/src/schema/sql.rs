//! The statements that make a table as the person wants it.

use std::collections::HashSet;

use ferrous_db::{
    columns_in_condition, sql_name, Alteration, ColumnSchema, Constraint, Place, TableConstraint,
};

use super::{expression_with_names, with_names, ColumnDraft, Definition, Diff, Draft, Reference};

/// Longest statement that is written on one line.
const LINE: usize = 72;

/// The statements that make a table as it is stored, with all there is on it.
pub fn definition(definition: &Definition) -> Vec<String> {
    let mut statements = vec![table(definition)];
    statements.extend(indexes(definition));
    statements.extend(triggers(definition));
    statements
}

/// The statement that makes a table alone.
pub fn table(definition: &Definition) -> String {
    let constraints = definition.constraints.iter();
    let constraints: Vec<String> = constraints.map(TableConstraint::to_sql).collect();
    create_table(&definition.name, &definition.columns, &constraints)
}

/// The statements that make the indexes of a table.
pub fn indexes(definition: &Definition) -> Vec<String> {
    let plain = definition.indexes.iter();
    let plain = plain.map(|index| {
        let (name, column) = (&index.name, &index.column);
        let table = &definition.name;
        create_index(name, table, column, index.hash, index.unique)
    });
    let others = definition.other_indexes.iter();
    plain
        .chain(others.map(|index| format!("{};", index.sql)))
        .collect()
}

/// The statements that make the triggers of a table. They come after its rows,
/// or they would be fired by them.
pub fn triggers(definition: &Definition) -> Vec<String> {
    (definition.triggers.iter())
        .map(|trigger| {
            let body = trigger.body.join(";\n    ");
            format!("{}\nBEGIN\n    {body};\nEND;", trigger.header())
        })
        .collect()
}

/// The statements that lead from `base`, or from nothing, to the draft. None
/// when there is nothing to do.
pub fn statements(base: Option<&Definition>, draft: &Draft) -> Vec<String> {
    match base {
        None => {
            let columns: Vec<ColumnSchema> = (draft.kept())
                .map(|column| schema_of(draft, column, &draft.name))
                .collect();
            let mut statements = vec![create_table(&draft.name, &columns, &[])];
            statements.extend(new_indexes(draft));
            statements
        }
        Some(base) => {
            let mut statements: Vec<String> = (draft.indexes.iter())
                .filter(|index| index.dropped && draft.has_column(index))
                .map(|index| format!("DROP INDEX {};", sql_name(&index.name)))
                .collect();
            let changes = alterations(base, draft);
            if !changes.is_empty() {
                statements.push(alter_table(&base.name, &changes));
            }
            statements.extend(new_indexes(draft));
            statements
        }
    }
}

fn new_indexes(draft: &Draft) -> impl Iterator<Item = String> + '_ {
    (draft.indexes.iter())
        .filter(|index| index.origin.is_none() && draft.has_column(index))
        .filter_map(|index| {
            let column = draft.column(index.column)?;
            Some(create_index(
                index.name.trim(),
                &draft.name,
                &column.name,
                index.hash,
                false,
            ))
        })
}

fn create_index(name: &str, table: &str, column: &str, hash: bool, unique: bool) -> String {
    let name = match name {
        "" => String::new(),
        name => format!("{} ", sql_name(name)),
    };
    let method = if hash { "USING HASH " } else { "" };
    let kind = if unique { "UNIQUE INDEX" } else { "INDEX" };
    format!(
        "CREATE {kind} {name}ON {} {method}({});",
        sql_name(table),
        sql_name(column)
    )
}

/// `constraints` are those that are kept in none of the columns, as SQL.
pub fn create_table(name: &str, columns: &[ColumnSchema], constraints: &[String]) -> String {
    let columns = columns.iter().map(ColumnSchema::to_sql);
    let parts: Vec<String> = columns.chain(constraints.iter().cloned()).collect();
    let name = sql_name(name);
    format!("CREATE TABLE {name} (\n    {}\n);", parts.join(",\n    "))
}

fn alter_table(name: &str, changes: &[Alteration]) -> String {
    let changes: Vec<String> = changes.iter().map(Alteration::to_string).collect();
    let name = sql_name(name);
    let line = format!("ALTER TABLE {name} {};", changes.join(", "));
    if changes.len() == 1 && line.chars().count() <= LINE {
        return line;
    }
    format!("ALTER TABLE {name}\n    {};", changes.join(",\n    "))
}

/// The definition a column is to have, in a table called `table`.
fn schema_of(draft: &Draft, column: &ColumnDraft, table: &str) -> ColumnSchema {
    let names = draft.renamed();
    let mut constraints = Vec::new();
    for (has, constraint) in [
        (column.primary, Constraint::PrimaryKey),
        (column.not_null, Constraint::NotNull),
        (column.unique, Constraint::Unique),
    ] {
        if has {
            constraints.push(constraint);
        }
    }
    constraints.extend(column.default.clone());
    if let Some(expression) = &column.generated {
        let expression = expression_with_names(expression, &names);
        constraints.push(match column.is_virtual {
            true => Constraint::Virtual(expression),
            false => Constraint::Generated(expression),
        });
    }
    for condition in column.conditions() {
        constraints.push(Constraint::Check(with_names(&condition, &names)));
    }
    for reference in &column.references {
        let (ref_table, ref_column) = match reference {
            Reference::Own(id) => {
                let to = draft.column(*id).map_or("", |column| column.name.as_str());
                (table.to_string(), to.to_string())
            }
            Reference::Other { table, column } => (table.clone(), column.clone()),
        };
        let (on_delete, on_update) = column.actions_of(reference);
        constraints.push(Constraint::ForeignKey(ferrous_db::Reference {
            table: ref_table,
            column: ref_column,
            on_delete,
            on_update,
        }));
    }
    ColumnSchema::with_constraints(
        column.name.clone(),
        column.kind.name().to_string(),
        constraints,
    )
}

/// The changes that lead from `base` to the draft, in an order in which each
/// finds the names it needs.
pub fn alterations(base: &Definition, draft: &Draft) -> Vec<Alteration> {
    let mut changes = Vec::new();
    let diff = Diff::new(base, draft);
    for column in draft.columns.iter().filter(|column| column.dropped) {
        let Some(stored) = diff.stored(column) else {
            continue;
        };
        // A condition kept in it that is about others too would stop it.
        if has_shared_condition(stored) {
            changes.push(Alteration::ModifyColumn {
                column: without_conditions(stored),
                place: None,
            });
        }
        changes.push(Alteration::DropColumn(stored.name.clone()));
    }
    changes.extend(renames(base, draft));

    // The columns as they are by now, to tell what each one is after.
    let mut order: Vec<u64> = {
        let is_stored = |column: &&ColumnDraft| diff.stored(column).is_some();
        let mut kept: Vec<&ColumnDraft> = draft.kept().filter(is_stored).collect();
        kept.sort_by_key(|column| column.origin);
        kept.iter().map(|column| column.id).collect()
    };
    let mut previous: Option<&ColumnDraft> = None;
    for column in draft.kept() {
        let is_new = diff.stored(column).is_none();
        let is_moved = diff.is_moved(column);
        let mut place = None;
        if is_new || is_moved {
            order.retain(|id| *id != column.id);
            let at = previous.map_or(0, |previous| {
                let before = order.iter().position(|id| *id == previous.id);
                before.map_or(order.len(), |before| before + 1)
            });
            // A new one goes to the end by itself.
            if is_moved || at < order.len() {
                place = Some(match previous {
                    None => Place::First,
                    Some(previous) => Place::After(previous.name.clone()),
                });
            }
            order.insert(at, column.id);
        }
        let schema = || schema_of(draft, column, &base.name);
        if is_new {
            changes.push(Alteration::AddColumn {
                column: schema(),
                place,
            });
        } else if is_moved || diff.changed(column).definition() {
            changes.push(Alteration::ModifyColumn {
                column: schema(),
                place,
            });
        }
        previous = Some(column);
    }
    if draft.name != base.name {
        changes.push(Alteration::RenameTable(draft.name.clone()));
    }
    changes
}

/// Whether a column keeps a condition that names another one.
fn has_shared_condition(column: &ColumnSchema) -> bool {
    column.constraints.iter().any(|constraint| {
        let Constraint::Check(text) = constraint else {
            return false;
        };
        let columns = columns_in_condition(text);
        columns.iter().any(|name| *name != column.name)
    })
}

fn without_conditions(column: &ColumnSchema) -> ColumnSchema {
    let mut column = column.clone();
    (column.constraints).retain(|constraint| !matches!(constraint, Constraint::Check(_)));
    column
}

/// The columns that are given other names. One that another column still has
/// is given after that one changes.
fn renames(base: &Definition, draft: &Draft) -> Vec<Alteration> {
    let mut waiting: Vec<(String, String)> = (draft.kept())
        .filter_map(|column| {
            let stored = base.columns.get(column.origin?)?;
            (stored.name != column.name).then(|| (stored.name.clone(), column.name.clone()))
        })
        .collect();
    let mut taken: HashSet<String> = (draft.kept())
        .filter_map(|column| Some(base.columns.get(column.origin?)?.name.clone()))
        .collect();
    let wanted: HashSet<&str> = draft.kept().map(|column| column.name.as_str()).collect();
    let mut changes = Vec::new();
    while !waiting.is_empty() {
        let free = waiting.iter().position(|(_, to)| !taken.contains(to));
        let (from, to) = match free {
            Some(at) => waiting.remove(at),
            None => {
                let (from, to) = waiting.remove(0);
                // Only one that will change its name can be waited for.
                if !waiting.iter().any(|(other, _)| *other == to) {
                    changes.push(Alteration::RenameColumn { from, to });
                    continue;
                }
                let aside = (1..)
                    .map(|n| format!("{to}_{n}"))
                    .find(|name| !taken.contains(name) && !wanted.contains(name.as_str()))
                    .expect("there is always another number");
                waiting.push((aside.clone(), to));
                (from, aside)
            }
        };
        taken.remove(&from);
        taken.insert(to.clone());
        changes.push(Alteration::RenameColumn { from, to });
    }
    changes
}

#[cfg(test)]
mod tests {
    use crate::pending::ValueKind;
    use ferrous_db::FerrousDB;

    use super::*;
    use crate::schema::{IndexDef, IndexDraft};

    fn db(statements: &[&str]) -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        for statement in statements {
            db.execute(statement).unwrap();
        }
        db
    }

    fn people() -> FerrousDB {
        db(&[
            "CREATE TABLE cidades (id INT PRIMARY KEY)",
            "CREATE TABLE pessoas (id INT PRIMARY KEY, nome TEXT NOT NULL, idade INT CHECK (idade >= 0), cidade INT REFERENCES cidades (id), chefe INT REFERENCES pessoas (id))",
            "CREATE INDEX por_nome ON pessoas USING HASH (nome)",
        ])
    }

    #[test]
    fn a_unique_index_is_written_as_one() {
        let statements = [
            "CREATE TABLE t (a INTEGER, b INTEGER);",
            "CREATE UNIQUE INDEX um ON t (a);",
            "CREATE UNIQUE INDEX outro ON t USING HASH (b);",
            "CREATE UNIQUE INDEX par ON t (a, b DESC) WHERE b > 0;",
        ];
        let db = db(&statements);
        let base = Definition::of(&db, "t").unwrap();
        let mut written = indexes(&base);
        written.sort();
        let mut expected = statements[1..].to_vec();
        expected.sort();
        assert_eq!(written, expected);
        // What is done to the table does not touch them.
        assert!(changed(&db, "t", |_| {}).is_empty());
    }

    /// The statements for a change to a table.
    fn changed(db: &FerrousDB, table: &str, change: impl FnOnce(&mut Draft)) -> Vec<String> {
        let base = Definition::of(db, table).unwrap();
        let mut draft = Draft::of(&base);
        change(&mut draft);
        statements(Some(&base), &draft)
    }

    #[test]
    fn a_default_is_kept_whatever_changes() {
        let mut db = db(&[
            "CREATE TABLE t (id INT PRIMARY KEY, n INT DEFAULT 7 NOT NULL, s TEXT DEFAULT 'it''s')",
            "INSERT INTO t (id) VALUES (1)",
        ]);
        assert!(changed(&db, "t", |_| {}).is_empty());
        let statements = changed(&db, "t", |draft| {
            draft.columns[1].unique = true;
            draft.columns[2].name = "texto".to_string();
            draft.columns[2].not_null = true;
        });
        for statement in &statements {
            db.execute(statement.trim_end_matches(';')).unwrap();
        }
        let columns: Vec<String> = (db.tables["t"].schema.iter())
            .map(ColumnSchema::to_sql)
            .collect();
        assert_eq!(
            columns[1..],
            [
                "n INTEGER NOT NULL UNIQUE DEFAULT 7",
                "texto TEXT NOT NULL DEFAULT 'it''s'"
            ]
        );
    }

    /// Nothing of what the form has no field for is lost when it writes a
    /// column again.
    #[test]
    fn what_has_no_field_is_kept_whatever_changes() {
        let mut db = db(&[
            "CREATE TABLE p (id INT PRIMARY KEY)",
            "CREATE TABLE t (id TEXT PRIMARY KEY DEFAULT (LOWER(HEX(RANDOMBLOB(4)))), n INT, \
             feito TEXT DEFAULT CURRENT_TIMESTAMP, dobro INT AS (n * 2) VIRTUAL, \
             pai INT REFERENCES p (id) ON DELETE SET NULL ON UPDATE CASCADE, \
             CONSTRAINT par UNIQUE (id, n), CONSTRAINT chave FOREIGN KEY (n) REFERENCES p (id) ON DELETE CASCADE)",
            "CREATE INDEX dois ON t (id, n DESC) WHERE n > 1",
            "CREATE INDEX baixo ON t (feito DESC)",
            "CREATE TRIGGER g AFTER DELETE ON t WHEN OLD.n > 1 BEGIN DELETE FROM p WHERE id = OLD.n; END",
            "INSERT INTO p VALUES (1)",
            "INSERT INTO t (n, pai) VALUES (1, 1)",
        ]);
        let before = Definition::of(&db, "t").unwrap();
        let written = changed(&db, "t", |draft| {
            for column in &mut draft.columns {
                column.not_null = true;
            }
        });
        for statement in &written {
            db.execute(statement.trim_end_matches(';')).unwrap();
        }
        let after = Definition::of(&db, "t").unwrap();
        for (one, other) in before.columns.iter().zip(&after.columns) {
            let mut other = other.clone();
            other.constraints.retain(|one| *one != Constraint::NotNull);
            let sorted = |column: &ColumnSchema| {
                let constraints = column.constraints.iter();
                let mut constraints: Vec<String> = constraints.map(Constraint::to_sql).collect();
                constraints.sort();
                constraints
            };
            assert_eq!(sorted(one), sorted(&other), "{}", one.name);
            assert!(after
                .columns
                .iter()
                .all(|column| column.constraints.contains(&Constraint::NotNull)));
        }
        assert_eq!(before.constraints, after.constraints);
        assert_eq!(before.other_indexes, after.other_indexes);
        assert_eq!(before.triggers, after.triggers);

        // What is shown of it makes it again.
        let mut copy = self::db(&["CREATE TABLE p (id INT PRIMARY KEY)"]);
        for statement in definition(&after) {
            copy.execute(&statement).unwrap();
        }
        assert_eq!(Definition::of(&copy, "t"), Some(after));
    }

    /// What a column is computed from is kept through the other changes, and
    /// follows the names of the columns.
    #[test]
    fn what_a_column_is_computed_from_is_kept_whatever_changes() {
        let mut db = db(&[
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, soma INT GENERATED ALWAYS AS (a + b) STORED, \
             nota TEXT AS (CASE WHEN a > b THEN 'maior' ELSE 'menor' END) STORED NOT NULL)",
            "INSERT INTO t (id, a, b) VALUES (1, 2, 3)",
        ]);
        let base = Definition::of(&db, "t").unwrap();
        let draft = Draft::of(&base);
        assert_eq!(draft.columns[3].generated.as_deref(), Some("a + b"));
        assert_eq!(draft.columns[1].generated, None);
        assert_eq!(
            definition(&base)[0],
            "CREATE TABLE t (\n    id INTEGER PRIMARY KEY,\n    a INTEGER,\n    b INTEGER,\n    soma INTEGER GENERATED ALWAYS AS (a + b) STORED,\n    nota TEXT GENERATED ALWAYS AS (CASE WHEN a > b THEN 'maior' ELSE 'menor' END) STORED NOT NULL\n);"
        );
        assert!(changed(&db, "t", |_| {}).is_empty());

        // The one that is computed is changed, with a column it is made from.
        let statements = changed(&db, "t", |draft| {
            draft.columns[1].name = "primeiro".to_string();
            draft.columns[3].unique = true;
            draft.columns[4].name = "qual".to_string();
            draft.settle_names();
            assert_eq!(draft.columns[3].generated.as_deref(), Some("primeiro + b"));
        });
        assert_eq!(
            statements,
            ["ALTER TABLE t\n    RENAME COLUMN a TO primeiro,\n    RENAME COLUMN nota TO qual,\n    MODIFY COLUMN soma INTEGER UNIQUE GENERATED ALWAYS AS (primeiro + b) STORED;"]
        );
        // Before the names are settled, they are followed all the same.
        let unsettled = changed(&db, "t", |draft| {
            draft.columns[1].name = "primeiro".to_string();
            draft.columns[3].unique = true;
            draft.columns[4].name = "qual".to_string();
        });
        assert_eq!(unsettled, statements);
        for statement in &statements {
            db.execute(statement.trim_end_matches(';')).unwrap();
        }
        db.execute("INSERT INTO t (id, primeiro, b) VALUES (2, 9, 1)")
            .unwrap();
        let columns: Vec<String> = (db.tables["t"].schema.iter())
            .map(ColumnSchema::to_sql)
            .collect();
        assert_eq!(
            columns[3..],
            [
                "soma INTEGER UNIQUE GENERATED ALWAYS AS (primeiro + b) STORED",
                "qual TEXT GENERATED ALWAYS AS (CASE WHEN primeiro > b THEN 'maior' ELSE 'menor' END) STORED NOT NULL",
            ]
        );
        let rows = db.query("SELECT soma, qual FROM t").unwrap().rows;
        let row = |sum, which: &str| {
            vec![
                Some(ferrous_db::DataType::Integer(sum)),
                Some(ferrous_db::DataType::Text(which.to_string())),
            ]
        };
        assert_eq!(rows, [row(5, "menor"), row(10, "maior")]);

        // One that goes away takes with it the ones that are made from it.
        let dropped = changed(&db, "t", |draft| {
            draft.toggle_drop(2);
            draft.toggle_drop(4);
            draft.toggle_drop(5);
        });
        assert_eq!(
            dropped,
            ["ALTER TABLE t\n    DROP COLUMN primeiro,\n    DROP COLUMN soma,\n    DROP COLUMN qual;"]
        );
        db.execute(dropped[0].trim_end_matches(';')).unwrap();
    }

    #[test]
    fn a_stored_table_is_written_as_it_is() {
        let db = people();
        let base = Definition::of(&db, "pessoas").unwrap();
        assert_eq!(
            definition(&base),
            [
                "CREATE TABLE pessoas (\n    id INTEGER PRIMARY KEY,\n    nome TEXT NOT NULL,\n    idade INTEGER CHECK (idade >= 0),\n    cidade INTEGER REFERENCES cidades (id),\n    chefe INTEGER REFERENCES pessoas (id)\n);",
                "CREATE INDEX por_nome ON pessoas USING HASH (nome);",
            ]
        );
        assert!(changed(&db, "pessoas", |_| {}).is_empty());
    }

    #[test]
    fn a_new_table_is_created_with_its_indexes() {
        let mut draft = Draft::new_table();
        draft.name = "minhas notas".to_string();
        let up = draft.add_column(None);
        let column = draft.column_mut(up).unwrap();
        column.name = "acima".to_string();
        column.kind = ValueKind::Integer;
        column.references.push(Reference::Own(1));
        draft.add_index();
        let written = statements(None, &draft);
        assert_eq!(
            written,
            [
                "CREATE TABLE \"minhas notas\" (\n    id INTEGER PRIMARY KEY,\n    acima INTEGER REFERENCES \"minhas notas\" (id)\n);",
                "CREATE INDEX ON \"minhas notas\" (acima);",
            ]
        );
        let mut db = FerrousDB::in_memory();
        for statement in written {
            db.execute(&statement).unwrap();
        }
    }

    #[test]
    fn one_change_is_one_line() {
        let db = people();
        assert_eq!(
            changed(&db, "pessoas", |draft| draft.name = "gente".to_string()),
            ["ALTER TABLE pessoas RENAME TO gente;"]
        );
        assert_eq!(
            changed(&db, "pessoas", |draft| draft.toggle_drop(4)),
            ["ALTER TABLE pessoas DROP COLUMN cidade;"]
        );
        assert_eq!(
            changed(&db, "pessoas", |draft| draft.columns[1].not_null = false),
            ["ALTER TABLE pessoas MODIFY COLUMN nome TEXT;"]
        );
        assert_eq!(
            changed(&db, "pessoas", |draft| {
                draft.columns[2].name = "anos".to_string();
                draft.settle_names();
            }),
            ["ALTER TABLE pessoas RENAME COLUMN idade TO anos;"]
        );
        assert_eq!(
            changed(&db, "pessoas", |draft| {
                draft.move_column(5, true);
            }),
            ["ALTER TABLE pessoas\n    MODIFY COLUMN chefe INTEGER REFERENCES pessoas (id) AFTER idade;"]
        );
    }

    #[test]
    fn many_changes_are_one_statement() {
        let db = people();
        let written = changed(&db, "pessoas", |draft| {
            draft.name = "gente".to_string();
            draft.toggle_drop(4);
            draft.columns[0].name = "codigo".to_string();
            draft.columns[2].check = "idade < 200".to_string();
            let id = draft.add_column(Some(1));
            draft.column_mut(id).unwrap().name = "email".to_string();
            let id = draft.add_column(None);
            draft.column_mut(id).unwrap().name = "fim".to_string();
            let index = draft.indexes[0].id;
            draft.toggle_drop_index(index);
            draft.add_index();
        });
        assert_eq!(
            written,
            [
                "DROP INDEX por_nome;",
                "ALTER TABLE pessoas\n    DROP COLUMN cidade,\n    RENAME COLUMN id TO codigo,\n    ADD COLUMN email TEXT AFTER codigo,\n    MODIFY COLUMN idade INTEGER CHECK (idade < 200),\n    ADD COLUMN fim TEXT,\n    RENAME TO gente;",
                "CREATE INDEX ON gente (email);",
            ]
        );
        let mut db = db;
        for statement in written {
            db.execute(&statement).unwrap();
        }
    }

    #[test]
    fn exchanged_names_go_through_a_third_one() {
        let db = db(&["CREATE TABLE t (a INT, b INT, a_1 INT, c INT)"]);
        let written = changed(&db, "t", |draft| {
            for (at, name) in ["b", "a", "a_1", "d"].into_iter().enumerate() {
                draft.columns[at].name = name.to_string();
            }
        });
        assert_eq!(
            written,
            ["ALTER TABLE t\n    RENAME COLUMN c TO d,\n    RENAME COLUMN a TO b_1,\n    RENAME COLUMN b TO a,\n    RENAME COLUMN b_1 TO b;"]
        );
        let mut db = db;
        db.execute(&written[0]).unwrap();
    }

    /// What has no need of a place has none.
    #[test]
    fn places_are_told_only_when_they_matter() {
        let three = db(&["CREATE TABLE t (a INT, b INT, c INT)"]);
        let add = |draft: &mut Draft, after: u64| {
            let id = draft.add_column(Some(after));
            draft.column_mut(id).unwrap().name = "d".to_string();
        };
        let written = changed(&three, "t", |draft| {
            draft.move_column(1, false);
            draft.move_column(1, false);
            add(draft, 1);
        });
        assert_eq!(
            written,
            ["ALTER TABLE t\n    MODIFY COLUMN a INTEGER AFTER c,\n    ADD COLUMN d TEXT;"]
        );
        let two = db(&["CREATE TABLE t (a INT, b INT, c INT)"]);
        let written = changed(&two, "t", |draft| {
            // The last one by now is c, as a is yet to be moved.
            draft.move_column(1, false);
            draft.move_column(1, false);
            add(draft, 3);
        });
        assert_eq!(
            written,
            ["ALTER TABLE t\n    ADD COLUMN d TEXT,\n    MODIFY COLUMN a INTEGER AFTER d;"]
        );
    }

    #[test]
    fn an_index_goes_with_its_column() {
        let db = people();
        let written = changed(&db, "pessoas", |draft| {
            let index = draft.indexes[0].id;
            draft.toggle_drop_index(index);
            draft.toggle_drop(2);
        });
        assert_eq!(written, ["ALTER TABLE pessoas DROP COLUMN nome;"]);
    }

    #[test]
    fn a_condition_about_others_is_taken_from_a_column_first() {
        let db = db(&["CREATE TABLE t (a INT, b INT, c INT CHECK (c > 0), CHECK (a < b))"]);
        let written = changed(&db, "t", |draft| {
            draft.toggle_drop(1);
            draft.toggle_drop(3);
        });
        assert_eq!(
            written,
            ["ALTER TABLE t\n    MODIFY COLUMN a INTEGER,\n    DROP COLUMN a,\n    DROP COLUMN c;"]
        );
        let mut db = db;
        db.execute(&written[0]).unwrap();
    }

    /// Numbers that look random and are the same every time.
    struct Random(u64);

    impl Random {
        fn below(&mut self, most: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % most as u64) as usize
        }

        fn one_in(&mut self, n: usize) -> bool {
            self.below(n) == 0
        }
    }

    const NAMES: [&str; 7] = ["a", "b", "c", "d e", "primary", "ç", "f"];

    fn random_database(random: &mut Random) -> FerrousDB {
        let mut db = db(&["CREATE TABLE outra (id INT PRIMARY KEY, nome TEXT UNIQUE)"]);
        let count = 1 + random.below(5);
        let columns: Vec<String> = (0..count)
            .map(|at| {
                let name = sql_name(NAMES[at]);
                let kind = ValueKind::ALL[random.below(5)].name();
                let mut column = format!("{name} {kind}");
                if at == 0 && random.one_in(2) {
                    column += " PRIMARY KEY";
                }
                if random.one_in(3) {
                    column += " NOT NULL";
                }
                if random.one_in(4) {
                    column += " UNIQUE";
                }
                if random.one_in(3) {
                    column += &format!(" CHECK ({name} IS NULL OR NOT ({name} IS NULL))");
                }
                if kind == "INTEGER" && random.one_in(3) {
                    column += " REFERENCES outra (id)";
                }
                column
            })
            .collect();
        db.execute(&format!("CREATE TABLE t ({})", columns.join(", ")))
            .unwrap();
        for column in NAMES.iter().take(count) {
            if random.one_in(3) {
                db.execute(&format!("CREATE INDEX ON t ({})", sql_name(column)))
                    .unwrap();
            }
        }
        db
    }

    fn random_change(random: &mut Random, draft: &mut Draft) {
        let at = random.below(draft.columns.len());
        let id = draft.columns[at].id;
        match random.below(13) {
            0 | 1 => {
                draft.columns[at].name = NAMES[random.below(7)].to_string();
                draft.settle_names();
            }
            2 => draft.toggle_drop(id),
            3 | 4 => {
                let new = draft.add_column(Some(id));
                let column = draft.column_mut(new).unwrap();
                column.name = NAMES[random.below(7)].to_string();
                column.kind = ValueKind::ALL[random.below(5)];
            }
            5 | 6 => {
                draft.move_column(id, random.one_in(2));
            }
            7 => draft.columns[at].kind = ValueKind::ALL[random.below(5)],
            8 => draft.columns[at].not_null = !draft.columns[at].not_null,
            9 => draft.columns[at].unique = !draft.columns[at].unique,
            10 => draft.set_primary(id, random.one_in(2)),
            11 => {
                let name = sql_name(&draft.columns[random.below(draft.columns.len())].name);
                draft.columns[at].check = match random.below(3) {
                    0 => String::new(),
                    _ => format!("{name} IS NOT NULL or {name} IS NULL"),
                };
            }
            _ => {
                let to = draft.columns[random.below(draft.columns.len())].id;
                draft.toggle_reference(id, &Reference::Own(to));
            }
        }
        if random.one_in(6) {
            draft.add_index();
        }
        if let Some(index) = draft.indexes.first().filter(|_| random.one_in(6)) {
            draft.toggle_drop_index(index.id);
        }
        if random.one_in(8) {
            draft.name = if random.one_in(2) { "t" } else { "nova t" }.to_string();
        }
        if draft.columns.is_empty() {
            draft.add_column(None);
        }
    }

    /// A table as text, to be compared: in the order of its columns, with
    /// their constraints in any order.
    fn described(definition: &Definition) -> Vec<String> {
        let mut lines = vec![definition.name.clone()];
        lines.extend((definition.columns.iter()).map(|column| {
            let mut constraints: Vec<String> = (column.constraints.iter())
                .map(|one| one.to_sql())
                .collect();
            constraints.sort();
            constraints.dedup();
            format!("{} {} {constraints:?}", column.name, column.data_type)
        }));
        let mut indexes: Vec<String> = (definition.indexes.iter())
            .map(|index| format!("índice em {} {}", index.column, index.hash))
            .collect();
        indexes.sort();
        lines.extend(indexes);
        lines
    }

    /// The table a draft describes, whatever the way to it.
    fn wanted(draft: &Draft) -> Vec<String> {
        let columns = (draft.kept())
            .map(|column| schema_of(draft, column, &draft.name))
            .collect();
        let kept = |index: &&IndexDraft| !index.dropped && draft.has_column(index);
        let indexes = (draft.indexes.iter().filter(kept))
            .map(|index| IndexDef {
                name: String::new(),
                column: draft.column(index.column).unwrap().name.clone(),
                hash: index.hash,
                unique: false,
            })
            .collect();
        described(&Definition {
            name: draft.name.clone(),
            columns,
            constraints: Vec::new(),
            indexes,
            other_indexes: Vec::new(),
            triggers: Vec::new(),
        })
    }

    /// Whatever is done to a draft, the statements make the table it
    /// describes, or the engine refuses them and nothing changes. The trial
    /// without rows always says the same as the engine.
    #[test]
    fn statements_make_the_table_of_the_draft() {
        let (mut done, mut refused) = (0, 0);
        for seed in 1..=3_000_u64 {
            let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let mut db = random_database(&mut random);
            let base = Definition::of(&db, "t").unwrap();
            let mut draft = Draft::of(&base);
            for _ in 0..1 + random.below(8) {
                random_change(&mut random, &mut draft);
            }
            let written = statements(Some(&base), &draft);
            let count = Diff::new(&base, &draft).count();
            assert_eq!(count == 0, written.is_empty(), "{seed}: {written:#?}");

            let empty = crate::schema::trial::without_rows(&db);
            let trial = crate::schema::trial::check(empty, &written);
            let before = db.clone();
            let result = db.transaction(|db| {
                for statement in &written {
                    db.execute(statement)?;
                }
                Ok(())
            });
            assert_eq!(result.is_ok(), trial.is_ok(), "{seed}: {written:#?}");
            match result {
                Ok(()) => {
                    done += 1;
                    let now = Definition::of(&db, &draft.name).unwrap();
                    assert_eq!(described(&now), wanted(&draft), "{seed}: {written:#?}");
                    // Nothing is left to do.
                    let again = Draft::of(&now);
                    assert!(statements(Some(&now), &again).is_empty(), "{seed}");
                }
                Err(_) => {
                    refused += 1;
                    assert!(db == before, "{seed}: {written:#?}");
                }
            }
        }
        assert!(
            done > 800 && refused > 300,
            "{done} made, {refused} refused"
        );
    }
}
