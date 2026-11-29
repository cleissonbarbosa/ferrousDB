//! State of the window and what its buttons do. Nothing here needs a window.

use std::sync::Arc;

use druid::{Data, Lens};
use ferrous_db::{FerrousDB, Row};

use crate::database::Database;
use crate::grid::{Grid, Page};
use crate::snippet_sql::{snippet_sql, Snippet};
use crate::statement::{run_statement, Outcome};
use crate::table_form::{create_table_sql, created_table, TableForm};

#[derive(Clone, Data, Lens)]
pub struct FerrousDBState {
    pub db: Database,
    /// Names of the tables in the database, sorted.
    pub table_names: Arc<Vec<String>>,
    /// A name from `table_names`.
    pub selected_table: Option<String>,
    pub table_page: usize,
    pub sql_command: String,
    pub result: QueryResult,
    pub table_form: TableForm,
}

/// Outcome of the last statement.
#[derive(Clone, Data, Default)]
pub struct QueryResult {
    pub message: String,
    pub failed: bool,
    pub grid: Option<Arc<Grid>>,
    pub page: usize,
}

impl QueryResult {
    /// The page of the rows on screen, if the statement returned any.
    pub fn current_page(&self) -> Option<Page> {
        let grid = self.grid.as_ref()?;
        Some(Page::of(grid.rows.len(), self.page))
    }

    /// The rows on screen.
    pub fn text(&self) -> String {
        match (&self.grid, self.current_page()) {
            (Some(grid), Some(page)) => grid.to_text(page.range()),
            _ => String::new(),
        }
    }
}

impl From<Outcome> for QueryResult {
    fn from(outcome: Outcome) -> Self {
        QueryResult {
            message: outcome.message,
            failed: outcome.failed,
            grid: outcome.grid.map(Arc::new),
            page: 1,
        }
    }
}

impl FerrousDBState {
    pub fn new(db: FerrousDB) -> Self {
        let mut state = FerrousDBState {
            db: Database::new(db),
            table_names: Arc::new(Vec::new()),
            selected_table: None,
            table_page: 1,
            sql_command: String::new(),
            result: QueryResult::default(),
            table_form: TableForm::default(),
        };
        state.refresh_tables();
        state
    }

    /// Runs the statement in the editor.
    pub fn run_sql(&mut self) {
        let sql = self.sql_command.clone();
        self.result = self.run(&sql).into();
    }

    fn run(&mut self, sql: &str) -> Outcome {
        let outcome = self.db.write(|db| run_statement(db, sql));
        self.refresh_tables();
        outcome
    }

    /// Makes the table list and the selection match the database, whatever
    /// the last statement did to it.
    fn refresh_tables(&mut self) {
        let names = self.db.read(table_names);
        if *self.table_names != names {
            self.table_names = Arc::new(names);
        }
        if let Some(selected) = &self.selected_table {
            if !self.table_names.contains(selected) {
                self.selected_table = None;
                self.table_page = 1;
            }
        }
    }

    pub fn select_table(&mut self, name: &str) {
        if self.selected_table.as_deref() != Some(name) {
            self.selected_table = Some(name.to_string());
            self.table_page = 1;
        }
    }

    /// The page of the selected table on screen, if there is one selected.
    pub fn current_table_page(&self) -> Option<Page> {
        let name = self.selected_table.as_ref()?;
        self.db.read(|db| {
            let table = db.tables.get(name)?;
            Some(Page::of(table.rows.len(), self.table_page))
        })
    }

    /// The rows of the selected table on screen.
    pub fn table_text(&self) -> String {
        let Some(name) = &self.selected_table else {
            return "Selecione uma tabela para visualizar os dados".to_string();
        };
        self.db.read(|db| {
            let Some(table) = db.tables.get(name) else {
                return "Tabela não encontrada".to_string();
            };
            let page = Page::of(table.rows.len(), self.table_page);
            let rows: Vec<&Row> = table.rows[page.range()].iter().collect();
            Grid::from_rows(&table.schema, &rows).to_text(0..rows.len())
        })
    }

    /// Writes `snippet` in the editor, over the selected table.
    pub fn use_snippet(&mut self, snippet: Snippet) {
        let table = self.selected_table.as_ref();
        self.sql_command = self.db.read(|db| {
            let table = table.and_then(|name| db.tables.get(name));
            snippet_sql(snippet, table)
        });
    }

    pub fn open_table_form(&mut self) {
        self.table_form.open = true;
        self.table_form.error.clear();
    }

    pub fn cancel_table_form(&mut self) {
        self.table_form = TableForm::default();
    }

    /// Creates the table in the form. On an error the form stays open, with
    /// what was typed and the reason.
    pub fn submit_table_form(&mut self) {
        let sql = match create_table_sql(&self.table_form.name, &self.table_form.columns) {
            Ok(sql) => sql,
            Err(reason) => {
                self.table_form.error = Outcome::error(reason).message;
                return;
            }
        };
        let outcome = self.run(&sql);
        if outcome.failed {
            self.table_form.error = outcome.message;
            return;
        }
        self.result = outcome.into();
        self.table_form = TableForm::default();
        // The name typed may have quotes, which are not part of it.
        if let Some(name) = created_table(&sql) {
            self.select_table(&name);
        }
    }
}

/// Names of the tables of `db`, sorted.
fn table_names(db: &FerrousDB) -> Vec<String> {
    let mut names: Vec<String> = db.tables.keys().cloned().collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::PAGE_SIZE;
    use crate::test_util::TempDir;
    use ferrous_db::{DataType, Row};
    use std::collections::HashMap;

    fn state() -> FerrousDBState {
        FerrousDBState::new(FerrousDB::in_memory())
    }

    /// Runs `sql` as if typed in the editor. It must succeed.
    fn run(state: &mut FerrousDBState, sql: &str) {
        state.sql_command = sql.to_string();
        state.run_sql();
        assert!(!state.result.failed, "{}: {}", sql, state.result.message);
    }

    fn fill_form(state: &mut FerrousDBState, name: &str, columns: &str) {
        state.open_table_form();
        state.table_form.name = name.to_string();
        state.table_form.columns = columns.to_string();
        state.submit_table_form();
    }

    fn add_rows(state: &mut FerrousDBState, table: &str, count: usize) {
        state.db.write(|db| {
            let rows = &mut db.tables.get_mut(table).unwrap().rows;
            for i in 0..count {
                rows.push(Row {
                    data: HashMap::from([("a".to_string(), DataType::Integer(i as i64))]),
                });
            }
        });
    }

    #[test]
    fn the_table_list_is_sorted_and_read_from_the_database() {
        let mut db = FerrousDB::in_memory();
        for name in ["pedidos", "itens", "users", "clientes"] {
            db.execute_sql(&format!("CREATE TABLE {} (a INTEGER)", name))
                .unwrap();
        }
        let mut state = FerrousDBState::new(db);
        assert_eq!(
            *state.table_names,
            ["clientes", "itens", "pedidos", "users"]
        );

        // Any spelling of the statement reaches the list.
        run(&mut state, "create  table\n estoque (a INTEGER)");
        assert_eq!(
            *state.table_names,
            ["clientes", "estoque", "itens", "pedidos", "users"]
        );
    }

    #[test]
    fn a_statement_that_fails_leaves_the_list_alone() {
        let mut state = state();
        run(&mut state, "CREATE TABLE t (a INTEGER)");
        let before = state.table_names.clone();
        state.sql_command = "CREATE TABLE t (b INTEGER)".to_string();
        state.run_sql();
        assert!(state.result.failed);
        assert!(Arc::ptr_eq(&state.table_names, &before));
    }

    #[test]
    fn a_table_that_is_gone_is_no_longer_selected() {
        let mut state = state();
        run(&mut state, "CREATE TABLE t (a INTEGER)");
        run(&mut state, "CREATE TABLE u (a INTEGER)");
        state.select_table("t");
        state.db.write(|db| db.tables.remove("t"));

        run(&mut state, "SELECT * FROM u");

        assert_eq!(*state.table_names, ["u"]);
        assert_eq!(state.selected_table, None);
        assert_eq!(state.current_table_page(), None);
    }

    #[test]
    fn select_rows_reach_the_result_area() {
        let mut state = state();
        run(&mut state, "CREATE TABLE t (a INTEGER, b TEXT)");
        run(&mut state, "INSERT INTO t (b, a) VALUES ('x', 1)");
        assert_eq!(state.result.text(), "");
        assert_eq!(state.result.current_page(), None);

        run(&mut state, "SELECT * FROM t");
        assert_eq!(state.result.message, "1 linha selecionada");
        assert_eq!(state.result.text(), "a | b\n--+--\n1 | x");
    }

    #[test]
    fn an_error_replaces_the_previous_result() {
        let mut state = state();
        run(&mut state, "CREATE TABLE t (a INTEGER)");
        run(&mut state, "SELECT * FROM t");
        state.sql_command = "SELECT * FROM nowhere".to_string();
        state.run_sql();
        assert!(state.result.failed);
        assert!(state.result.message.contains("nowhere"));
        assert_eq!(state.result.text(), "");
    }

    #[test]
    fn a_big_table_is_shown_a_page_at_a_time() {
        let mut state = state();
        run(&mut state, "CREATE TABLE t (a INTEGER)");
        add_rows(&mut state, "t", 2 * PAGE_SIZE + 5);
        state.select_table("t");

        assert_eq!(state.table_text().lines().count(), PAGE_SIZE + 2);
        state.table_page = 3;
        let text = state.table_text();
        assert_eq!(text.lines().count(), 5 + 2);
        assert!(text.ends_with("204"), "{}", text);
    }

    #[test]
    fn a_page_that_no_longer_exists_shows_the_last_one() {
        let mut state = state();
        run(&mut state, "CREATE TABLE t (a INTEGER)");
        add_rows(&mut state, "t", 3 * PAGE_SIZE);
        state.select_table("t");
        state.table_page = 3;

        run(&mut state, "DELETE FROM t");

        assert_eq!(state.current_table_page(), Some(Page::of(0, 1)));
        assert_eq!(state.table_text(), "a\n-");
    }

    #[test]
    fn a_big_result_is_shown_a_page_at_a_time() {
        let mut state = state();
        run(&mut state, "CREATE TABLE t (a INTEGER)");
        add_rows(&mut state, "t", PAGE_SIZE + 1);
        run(&mut state, "SELECT * FROM t");

        assert_eq!(state.result.text().lines().count(), PAGE_SIZE + 2);
        state.result.page = 2;
        assert_eq!(state.result.text(), "a\n---\n100");
        // A new result starts from its first page.
        run(&mut state, "SELECT * FROM t");
        assert_eq!(state.result.page, 1);
    }

    #[test]
    fn choosing_another_table_starts_from_its_first_page() {
        let mut state = state();
        run(&mut state, "CREATE TABLE t (a INTEGER)");
        run(&mut state, "CREATE TABLE u (a INTEGER)");
        state.select_table("t");
        state.table_page = 4;
        state.select_table("t");
        assert_eq!(state.table_page, 4);
        state.select_table("u");
        assert_eq!(state.table_page, 1);
    }

    #[test]
    fn snippets_are_about_the_selected_table() {
        let mut state = state();
        run(&mut state, "CREATE TABLE users (name TEXT)");
        state.use_snippet(Snippet::Select);
        assert_eq!(state.sql_command, "SELECT * FROM tabela;");
        state.select_table("users");
        state.use_snippet(Snippet::Select);
        assert_eq!(state.sql_command, "SELECT * FROM users;");
        state.run_sql();
        assert!(!state.result.failed);
    }

    #[test]
    fn the_form_creates_and_selects_the_table() {
        let mut state = state();
        fill_form(&mut state, "users", "name TEXT, age INTEGER");
        assert_eq!(state.table_form, TableForm::default());
        assert_eq!(*state.table_names, ["users"]);
        assert_eq!(state.selected_table.as_deref(), Some("users"));
        assert_eq!(state.table_text(), "name | age\n-----+----");
    }

    #[test]
    fn a_table_whose_name_needs_quotes_can_be_used() {
        let mut state = state();
        fill_form(&mut state, "\"minha tabela\"", "\"a b\" TEXT, c INTEGER");
        assert_eq!(state.selected_table.as_deref(), Some("minha tabela"));
        for snippet in [
            Snippet::Select,
            Snippet::Insert,
            Snippet::Update,
            Snippet::Delete,
        ] {
            state.use_snippet(snippet);
            state.run_sql();
            assert!(!state.result.failed, "{}", state.result.message);
        }
    }

    #[test]
    fn the_form_says_why_it_failed_and_keeps_what_was_typed() {
        let mut state = state();
        run(&mut state, "CREATE TABLE users (name TEXT)");
        for (name, columns) in [
            ("users", "a INTEGER"),
            ("", "a INTEGER"),
            ("t", ""),
            ("t", "a"),
            ("t", "a DATE"),
        ] {
            fill_form(&mut state, name, columns);
            assert!(state.table_form.open, "{} {}", name, columns);
            assert!(state.table_form.error.starts_with("Erro: "));
            assert_eq!(state.table_form.name, name);
            assert_eq!(state.table_form.columns, columns);
            assert_eq!(*state.table_names, ["users"]);
        }

        // The old error does not outlive a success.
        fill_form(&mut state, "t", "a INTEGER");
        assert_eq!(state.table_form, TableForm::default());
    }

    #[test]
    fn cancelling_the_form_creates_nothing() {
        let mut state = state();
        state.open_table_form();
        state.table_form.name = "t".to_string();
        state.cancel_table_form();
        assert_eq!(state.table_form, TableForm::default());
        assert!(state.table_names.is_empty());
    }

    /// Druid keeps copies of the state, so a write through one of them must
    /// not bring an old database back through another.
    #[test]
    fn copies_of_the_state_do_not_overwrite_each_other_on_disk() {
        let dir = TempDir::new();
        let path = dir.join("data.ferrous");
        let mut first = FerrousDBState::new(FerrousDB::open(&path).unwrap());
        run(&mut first, "CREATE TABLE t (a INTEGER)");
        let mut second = first.clone();

        run(&mut first, "INSERT INTO t (a) VALUES (1)");
        fill_form(&mut second, "u", "b TEXT");
        run(&mut first, "INSERT INTO t (a) VALUES (2)");
        drop((first, second));

        let saved = FerrousDB::open(&path).unwrap();
        assert_eq!(table_names(&saved), ["t", "u"]);
        assert_eq!(saved.tables["t"].rows.len(), 2);
    }

    #[test]
    fn typing_does_not_make_the_database_look_changed() {
        let mut state = state();
        run(&mut state, "CREATE TABLE t (a INTEGER)");
        let before = state.clone();
        state.sql_command.push('x');
        assert!(!state.same(&before));
        assert!(state.db.same(&before.db));
        assert!(state.table_names.same(&before.table_names));
    }

    #[test]
    fn a_statement_changes_the_state_even_when_only_rows_change() {
        let mut state = state();
        run(&mut state, "CREATE TABLE t (a INTEGER)");
        run(&mut state, "INSERT INTO t (a) VALUES (1)");
        let before = state.clone();
        // Same statement, same message: only the database differs.
        run(&mut state, "INSERT INTO t (a) VALUES (1)");
        assert!(!state.same(&before));
    }
}
