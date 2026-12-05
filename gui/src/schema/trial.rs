//! Finding out whether a draft can be, before anything is written.
//!
//! The statements are run by the engine itself on a database with the same
//! tables and no rows, so what it would refuse is told while the person is
//! still writing. What depends on the rows is only found when they are there.

use ferrous_db::{FerrousDB, Table};

use super::Draft;
use crate::explain;

/// A database with what is defined in another one, without rows.
pub fn without_rows(db: &FerrousDB) -> FerrousDB {
    let mut empty = FerrousDB::in_memory();
    for (name, table) in &db.tables {
        let mut without = Table::new(table.name.clone(), table.schema.clone());
        without.constraints.clone_from(&table.constraints);
        empty.tables.insert(name.clone(), without);
    }
    for (name, index) in &db.indexes {
        empty.indexes.insert(name.clone(), index.emptied());
    }
    // The views and the triggers that use a table limit what can be done to it.
    empty.views.clone_from(&db.views);
    empty.triggers.clone_from(&db.triggers);
    empty
}

/// Why the statements cannot be run, if they cannot. `empty` is a database
/// without rows.
pub fn check(mut empty: FerrousDB, statements: &[String]) -> Result<(), String> {
    for statement in statements {
        empty
            .execute(statement)
            .map_err(|err| explain::definition_message(&err))?;
    }
    Ok(())
}

/// Whether something that needs a name has none.
pub fn is_nameless(draft: &Draft) -> bool {
    let unnamed = |column: &super::ColumnDraft| column.name.trim().is_empty();
    draft.name.trim().is_empty() || draft.kept().any(unnamed)
}

/// What the person has to know before the engine is asked.
pub fn missing(draft: &Draft, rows: usize) -> Option<String> {
    if draft.name.trim().is_empty() {
        return Some(tr!("Dê um nome à tabela.", "Give the table a name.").to_string());
    }
    if draft.kept().next().is_none() {
        return Some(
            tr!(
                "A tabela precisa de pelo menos uma coluna.",
                "The table needs at least one column."
            )
            .to_string(),
        );
    }
    if draft.kept().any(|column| column.name.trim().is_empty()) {
        return Some(tr!("Há uma coluna sem nome.", "A column has no name.").to_string());
    }
    let is_new = |column: &super::ColumnDraft| column.origin.is_none();
    let needs_value = (draft.kept())
        .find(|column| is_new(column) && (column.not_null || column.primary))
        .filter(|_| rows > 0);
    needs_value.map(|column| {
        let name = &column.name;
        tr!(
            format!(
                "A tabela já tem linhas, e nelas {name} começa sem valor. Crie a coluna sem marcar Obrigatória nem Chave, preencha os valores e marque depois."
            ),
            format!(
                "The table already has rows, and in them {name} starts with no value. Create the column without checking Required or Key, fill in the values, and check them afterwards."
            )
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{sql, Definition, Reference};

    fn db(statements: &[&str]) -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        for statement in statements {
            db.execute(statement).unwrap();
        }
        db
    }

    fn shop() -> FerrousDB {
        db(&[
            "CREATE TABLE cidades (id INT PRIMARY KEY)",
            "CREATE TABLE pessoas (id INT PRIMARY KEY, nome TEXT, idade INT CHECK (idade >= 0), cidade INT REFERENCES cidades (id))",
            "INSERT INTO cidades VALUES (1)",
            "INSERT INTO pessoas VALUES (1, 'Ana', 30, 1)",
            "CREATE INDEX por_nome ON pessoas (nome)",
        ])
    }

    fn trial(db: &FerrousDB, table: &str, change: impl Fn(&mut Draft)) -> Result<(), String> {
        let base = Definition::of(db, table).unwrap();
        let mut draft = Draft::of(&base);
        change(&mut draft);
        check(without_rows(db), &sql::statements(Some(&base), &draft))
    }

    #[test]
    fn what_the_engine_would_refuse_is_told() {
        let db = shop();
        assert_eq!(trial(&db, "pessoas", |_| {}), Ok(()));
        for (change, told) in [
            (
                (|draft| draft.columns[1].name = "id".to_string()) as fn(&mut Draft),
                "já tem a coluna id",
            ),
            (
                |draft| draft.columns[2].check = "nada > 1".to_string(),
                "nada",
            ),
            (
                |draft| draft.columns[2].check = "idade >".to_string(),
                "Falta",
            ),
            (
                |draft| draft.columns[1].references = vec![Reference::Own(1)],
                "tipos",
            ),
            (
                |draft| {
                    draft.columns[2].references = vec![Reference::Other {
                        table: "cidades".to_string(),
                        column: "x".to_string(),
                    }];
                },
                "cidades.x",
            ),
            (|draft| draft.name = "cidades".to_string(), "cidades"),
        ] {
            let error = trial(&db, "pessoas", change).unwrap_err();
            assert!(error.contains(told), "{error}");
        }
        let error = trial(&db, "cidades", |draft| draft.toggle_drop(1)).unwrap_err();
        assert!(error.contains("pessoas.cidade"), "{error}");
        let error = trial(&db, "cidades", |draft| draft.set_primary(1, false)).unwrap_err();
        assert!(error.contains("pessoas.cidade"), "{error}");
    }

    #[test]
    fn rows_do_not_matter_and_stay() {
        let db = shop();
        let empty = without_rows(&db);
        assert!(empty.tables.values().all(|table| table.rows.is_empty()));
        assert_eq!(db.tables["pessoas"].rows.len(), 1);
        // Only a value could be in the way.
        let result = trial(&db, "pessoas", |draft| draft.columns[1].not_null = true);
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn what_is_missing_is_told_before() {
        let base = Definition::of(&shop(), "pessoas").unwrap();
        let mut draft = Draft::of(&base);
        assert_eq!(missing(&draft, 1), None);
        let id = draft.add_column(None);
        assert!(missing(&draft, 1).unwrap().contains("sem nome"));
        let column = draft.column_mut(id).unwrap();
        column.name = "email".to_string();
        column.not_null = true;
        assert!(missing(&draft, 1).unwrap().contains("email"));
        assert_eq!(missing(&draft, 0), None);
        draft.name = " ".to_string();
        assert!(missing(&draft, 0).unwrap().contains("nome à tabela"));
        draft.name = "x".to_string();
        for id in [1, 2, 3, 4, id] {
            draft.toggle_drop(id);
        }
        assert!(missing(&draft, 0).unwrap().contains("pelo menos uma"));
    }

    #[test]
    fn what_is_missing_is_told_in_english() {
        use crate::i18n::{with, Language};
        let base = Definition::of(&shop(), "pessoas").unwrap();
        let mut draft = Draft::of(&base);
        with(Language::English, || {
            let id = draft.add_column(None);
            assert_eq!(missing(&draft, 1).as_deref(), Some("A column has no name."));
            let column = draft.column_mut(id).unwrap();
            column.name = "email".to_string();
            column.not_null = true;
            assert!(missing(&draft, 1)
                .unwrap()
                .starts_with("The table already has rows, and in them email starts"));
            draft.name = " ".to_string();
            assert_eq!(
                missing(&draft, 0).as_deref(),
                Some("Give the table a name.")
            );
            draft.name = "x".to_string();
            for id in [1, 2, 3, 4, id] {
                draft.toggle_drop(id);
            }
            assert_eq!(
                missing(&draft, 0).as_deref(),
                Some("The table needs at least one column.")
            );
        });
    }
}
