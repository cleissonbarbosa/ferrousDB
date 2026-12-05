//! The definition of a table being looked at, or changed.

use egui::Id;
use ferrous_db::FerrousDB;

use crate::schema::{
    sql,
    trial::{self, missing},
    uses_of, Changed, Definition, Diff, Draft, Use,
};

/// Steps that can be taken back.
const MOST_STEPS: usize = 200;

pub struct StructureTab {
    /// The table as it is stored, unless it is a new one.
    pub base: Option<Definition>,
    /// How many rows it has.
    pub rows: usize,
    /// What points to it.
    pub uses: Vec<Use>,
    pub draft: Draft,
    undo: Vec<Draft>,
    redo: Vec<Draft>,
    /// The field that is being written, and the draft when the keyboard
    /// entered it.
    writing: Option<(Id, Draft)>,
    /// The column the commands are about.
    pub selected: Option<u64>,
    /// What gets the keyboard.
    pub focus: Option<Focus>,
    /// Whether the selected column has to be brought into view.
    pub reveal: bool,
    /// Why the changes were not made.
    pub failed: Option<String>,
    /// Why they cannot be made anymore.
    pub stale: Option<String>,
    checked: Option<Checked>,
    /// How many things are to change, the last time it was worked out.
    count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Name,
    Column(u64),
    Index(u64),
    /// The button that adds an index.
    AddIndex,
}

/// What follows from a draft.
pub struct Checked {
    draft: Draft,
    /// What would be run. Nothing, while something has no name.
    pub statements: Vec<String>,
    /// Why it cannot be.
    pub problem: Option<String>,
    /// What is not as it is stored in each column.
    pub changes: Vec<Changed>,
    /// How many things would change.
    pub count: usize,
}

impl StructureTab {
    pub fn open(db: &FerrousDB, name: &str) -> Option<Self> {
        let base = Definition::of(db, name)?;
        let draft = Draft::of(&base);
        let mut tab = StructureTab::with(draft);
        tab.rows = db.tables[name].rows.len();
        tab.uses = uses_of(db, name);
        tab.selected = tab.draft.columns.first().map(|column| column.id);
        tab.base = Some(base);
        Some(tab)
    }

    pub fn new_table() -> Self {
        let mut tab = StructureTab::with(Draft::new_table());
        tab.focus = Some(Focus::Name);
        tab.selected = tab.draft.columns.first().map(|column| column.id);
        tab
    }

    fn with(draft: Draft) -> Self {
        StructureTab {
            base: None,
            rows: 0,
            uses: Vec::new(),
            draft,
            undo: Vec::new(),
            redo: Vec::new(),
            writing: None,
            selected: None,
            focus: None,
            reveal: false,
            failed: None,
            stale: None,
            checked: None,
            count: 0,
        }
    }

    /// The table it is about, if it is there.
    pub fn table(&self) -> Option<&str> {
        self.base.as_ref().map(|base| base.name.as_str())
    }

    pub fn title(&self) -> String {
        match &self.base {
            Some(base) => {
                let name = &base.name;
                tr!(
                    format!("Estrutura de {name}"),
                    format!("Structure of {name}")
                )
            }
            None => tr!("Nova tabela", "New table").to_string(),
        }
    }

    /// Whether there is something that closing would lose.
    pub fn is_changed(&self) -> bool {
        match &self.base {
            Some(base) => match &self.checked {
                Some(checked) if checked.draft == self.draft => checked.count > 0,
                _ => Diff::new(base, &self.draft).count() > 0,
            },
            None => {
                let fresh = Draft::new_table();
                self.draft.name != fresh.name
                    || self.draft.columns != fresh.columns
                    || !self.draft.indexes.is_empty()
            }
        }
    }

    /// How many things are to change, as far as it is known.
    pub fn change_count(&self) -> usize {
        self.base.as_ref().map_or(0, |_| self.count)
    }

    /// What follows from the draft as it is now.
    pub fn check(&mut self, db: &FerrousDB) -> &Checked {
        let known = self.checked.as_ref();
        if !known.is_some_and(|checked| checked.draft == self.draft) {
            let checked = self.checked_now(db);
            self.count = checked.count;
            self.checked = Some(checked);
        }
        self.checked.as_ref().expect("it was just worked out")
    }

    /// What is known of the draft, from the last time it was shown.
    pub fn known(&self) -> Option<&Checked> {
        self.checked.as_ref()
    }

    fn checked_now(&self, db: &FerrousDB) -> Checked {
        let statements = sql::statements(self.base.as_ref(), &self.draft);
        let (changes, count) = match &self.base {
            Some(base) => {
                let diff = Diff::new(base, &self.draft);
                let columns = self.draft.columns.iter();
                (
                    columns.map(|column| diff.changed(column)).collect(),
                    diff.count(),
                )
            }
            None => {
                let columns = self.draft.columns.len();
                (vec![Changed::default(); columns], columns)
            }
        };
        let problem = if statements.is_empty() {
            None
        } else {
            let empty = || trial::without_rows(db);
            missing(&self.draft, self.rows).or_else(|| trial::check(empty(), &statements).err())
        };
        let nameless = trial::is_nameless(&self.draft);
        Checked {
            draft: self.draft.clone(),
            statements: if nameless { Vec::new() } else { statements },
            problem,
            changes,
            count,
        }
    }

    /// Looks again at the table after the database changed. Returns whether
    /// the tab is still about something.
    pub fn refresh(&mut self, db: &FerrousDB) -> bool {
        self.checked = None;
        let Some(base) = &self.base else {
            return true;
        };
        let Some(now) = Definition::of(db, &base.name) else {
            if self.is_changed() {
                let told = tr!(
                    "Esta tabela não existe mais. Descarte as mudanças para fechar.",
                    "This table no longer exists. Discard the changes to close it."
                );
                self.stale = Some(told.to_string());
                return true;
            }
            return false;
        };
        self.rows = db.tables[&base.name].rows.len();
        self.uses = uses_of(db, &base.name);
        if now == *base {
            // It may be back as it was.
            self.stale = None;
        } else if self.is_changed() {
            let told = tr!(
                "A tabela mudou depois que esta edição começou. Descarte as mudanças para ver como ela está.",
                "The table changed after this edit began. Discard the changes to see it as it is now."
            );
            self.stale = Some(told.to_string());
        } else {
            self.load(now);
        }
        true
    }

    fn load(&mut self, base: Definition) {
        let name = self
            .selected
            .and_then(|id| self.draft.column(id))
            .map(|column| column.name.clone());
        self.draft = Draft::of(&base);
        let columns = &self.draft.columns;
        let same = columns.iter().find(|one| Some(&one.name) == name.as_ref());
        self.selected = same.or(columns.first()).map(|column| column.id);
        self.base = Some(base);
        self.undo.clear();
        self.redo.clear();
        self.writing = None;
        self.failed = None;
        self.stale = None;
        self.checked = None;
        self.count = 0;
    }

    /// Takes the table as it is after the changes were made.
    pub fn applied(&mut self, db: &FerrousDB, name: &str) {
        if let Some(base) = Definition::of(db, name) {
            self.rows = db.tables[name].rows.len();
            self.uses = uses_of(db, name);
            self.load(base);
        }
    }

    /// Gives the changes up. Returns whether there is still a table.
    pub fn discard(&mut self, db: &FerrousDB) -> bool {
        match self.table().map(String::from) {
            Some(name) => {
                let there = db.tables.contains_key(&name);
                self.applied(db, &name);
                there
            }
            None => {
                let draft = Draft::new_table();
                self.step(|now| *now = draft);
                self.selected = self.draft.columns.first().map(|column| column.id);
                self.failed = None;
                true
            }
        }
    }

    /// Tells in which field the keyboard is, if it is in one that is written
    /// in. `before` is the draft as it was before anything could be written.
    pub fn write_in(&mut self, field: Option<Id>, before: &Draft) {
        let now = self.writing.as_ref().map(|(id, _)| *id);
        if now == field {
            return;
        }
        let left = now.is_some();
        self.leave_field();
        self.writing = field.map(|id| {
            let draft = if left { &self.draft } else { before };
            (id, draft.clone())
        });
    }

    /// Gives up what was written in the field the keyboard is in.
    pub fn give_up_field(&mut self) {
        if let Some((_, before)) = self.writing.take() {
            self.draft = before;
        }
    }

    /// Takes what was written as a step.
    pub fn leave_field(&mut self) {
        self.draft.settle_names();
        if let Some((_, before)) = self.writing.take() {
            self.keep_step(before);
        }
    }

    fn keep_step(&mut self, before: Draft) {
        if before != self.draft {
            self.undo.push(before);
            if self.undo.len() > MOST_STEPS {
                self.undo.remove(0);
            }
            self.redo.clear();
            self.failed = None;
        }
    }

    /// Makes a change that can be taken back.
    pub fn step(&mut self, change: impl FnOnce(&mut Draft)) {
        self.leave_field();
        let before = self.draft.clone();
        change(&mut self.draft);
        self.keep_step(before);
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self) {
        self.leave_field();
        if let Some(before) = self.undo.pop() {
            self.redo.push(std::mem::replace(&mut self.draft, before));
            self.after_history();
        }
    }

    pub fn redo(&mut self) {
        self.leave_field();
        if let Some(after) = self.redo.pop() {
            self.undo.push(std::mem::replace(&mut self.draft, after));
            self.after_history();
        }
    }

    fn after_history(&mut self) {
        self.failed = None;
        let there = |id: &u64| self.draft.column(*id).is_some();
        if !self.selected.as_ref().is_some_and(there) {
            self.selected = self.draft.columns.first().map(|column| column.id);
        }
    }

    pub fn add_column(&mut self) {
        let after = self.selected;
        let mut added = None;
        self.step(|draft| added = Some(draft.add_column(after)));
        self.selected = added;
        self.focus = added.map(Focus::Column);
    }

    pub fn add_index(&mut self) {
        let mut added = None;
        self.step(|draft| added = draft.add_index());
        self.focus = added.map(Focus::Index);
    }

    /// Drops the selected column, or keeps it.
    pub fn toggle_drop(&mut self) {
        let Some(id) = self.selected else {
            return;
        };
        let at = self.draft.position(id);
        self.step(|draft| draft.toggle_drop(id));
        if self.draft.column(id).is_none() {
            // The one that is in its place now.
            let columns = &self.draft.columns;
            let at = at.unwrap_or(0).min(columns.len().saturating_sub(1));
            self.selected = columns.get(at).map(|column| column.id);
        }
        // The field the keyboard was in may be gone.
        self.focus = Some(self.selected.map_or(Focus::Name, Focus::Column));
    }

    pub fn move_selected(&mut self, up: bool) {
        if let Some(id) = self.selected {
            self.step(|draft| {
                draft.move_column(id, up);
            });
            self.reveal = true;
        }
    }

    pub fn can_move(&self, up: bool) -> bool {
        let at = self.selected.and_then(|id| self.draft.position(id));
        at.is_some_and(|at| {
            if up {
                at > 0
            } else {
                at + 1 < self.draft.columns.len()
            }
        })
    }

    pub fn selected_is_dropped(&self) -> bool {
        let column = self.selected.and_then(|id| self.draft.column(id));
        column.is_some_and(|column| column.dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        for statement in [
            "CREATE TABLE t (id INT PRIMARY KEY, nome TEXT, CHECK (nome <> ''))",
            "CREATE TABLE filha (de INT REFERENCES t (id))",
            "INSERT INTO t VALUES (1, 'a')",
        ] {
            db.execute(statement).unwrap();
        }
        db
    }

    /// The keyboard enters a field.
    fn enter(tab: &mut StructureTab, field: &str) {
        let before = tab.draft.clone();
        tab.write_in(Some(Id::unique(field)), &before);
    }

    fn write(tab: &mut StructureTab, at: usize, name: &str) {
        enter(tab, "name");
        tab.draft.columns[at].name = name.to_string();
        let before = tab.draft.clone();
        tab.write_in(None, &before);
    }

    #[test]
    fn steps_are_taken_back_and_made_again() {
        let db = db();
        let mut tab = StructureTab::open(&db, "t").unwrap();
        assert!(!tab.is_changed() && !tab.can_undo());
        assert_eq!((tab.rows, tab.uses.len()), (1, 1));
        write(&mut tab, 1, "titulo");
        assert_eq!(tab.draft.columns[1].check, "titulo <> ''");
        tab.toggle_drop();
        assert!(tab.selected_is_dropped());
        assert_eq!(tab.check(&db).count, 2);
        tab.undo();
        assert_eq!(
            tab.check(&db).statements,
            ["ALTER TABLE t RENAME COLUMN nome TO titulo;"]
        );
        tab.undo();
        assert!(!tab.is_changed() && !tab.can_undo());
        assert_eq!(tab.draft.columns[1].check, "nome <> ''");
        tab.redo();
        tab.redo();
        assert!(!tab.can_redo());
        assert_eq!(tab.check(&db).count, 2);
        tab.undo();
        write(&mut tab, 1, "outro");
        assert!(!tab.can_redo(), "another way was taken");
    }

    #[test]
    fn a_field_that_was_only_looked_at_is_no_step() {
        let mut tab = StructureTab::open(&db(), "t").unwrap();
        enter(&mut tab, "a");
        enter(&mut tab, "b");
        tab.leave_field();
        assert!(!tab.can_undo());
        // What is being written counts as a step of its own.
        enter(&mut tab, "a");
        tab.draft.columns[1].name = "x".to_string();
        tab.move_selected(false);
        tab.undo();
        assert_eq!(tab.draft.columns[1].name, "x");
        tab.undo();
        assert_eq!(tab.draft.columns[1].name, "nome");
    }

    #[test]
    fn a_field_can_be_given_up() {
        let mut tab = StructureTab::open(&db(), "t").unwrap();
        write(&mut tab, 0, "codigo");
        enter(&mut tab, "b");
        tab.draft.columns[1].name = "x".to_string();
        tab.give_up_field();
        assert_eq!(tab.draft.columns[1].name, "nome");
        assert_eq!(tab.draft.columns[0].name, "codigo");
        tab.give_up_field();
        tab.undo();
        assert_eq!(tab.draft.columns[0].name, "id");
        assert!(!tab.can_undo());
    }

    #[test]
    fn each_field_is_a_step() {
        let mut tab = StructureTab::open(&db(), "t").unwrap();
        enter(&mut tab, "a");
        tab.draft.columns[1].name = "x".to_string();
        enter(&mut tab, "a");
        tab.draft.columns[1].name = "xy".to_string();
        enter(&mut tab, "b");
        tab.draft.columns[0].name = "codigo".to_string();
        tab.leave_field();
        assert_eq!(tab.undo.len(), 2);
        tab.undo();
        assert_eq!(tab.draft.columns[0].name, "id");
        assert_eq!(tab.draft.columns[1].name, "xy");
        assert_eq!(tab.draft.columns[1].check, "xy <> ''", "its condition too");
        // What was written in the frame the keyboard arrived counts too.
        let before = tab.draft.clone();
        tab.draft.columns[0].name = "outro".to_string();
        tab.write_in(Some(Id::unique("c")), &before);
        tab.leave_field();
        assert_eq!(tab.undo.len(), 2);
        tab.undo();
        assert_eq!(tab.draft.columns[0].name, "id");
        assert_eq!(tab.draft.columns[1].name, "xy");
    }

    #[test]
    fn changes_are_counted_while_the_tab_is_not_shown() {
        let mut db = db();
        let mut tab = StructureTab::open(&db, "t").unwrap();
        write(&mut tab, 1, "titulo");
        tab.check(&db);
        db.execute("INSERT INTO t (id) VALUES (2)").unwrap();
        assert!(tab.refresh(&db));
        assert_eq!(tab.change_count(), 1);
        tab.discard(&db);
        assert_eq!(tab.change_count(), 0);
    }

    #[test]
    fn a_problem_is_told_with_what_would_be_run() {
        let db = db();
        let mut tab = StructureTab::open(&db, "t").unwrap();
        assert_eq!(tab.check(&db).problem, None);
        tab.toggle_drop();
        let problem = tab.check(&db).problem.clone().unwrap();
        assert!(problem.contains("filha.de"), "{problem}");
        assert_eq!(tab.check(&db).statements, ["ALTER TABLE t DROP COLUMN id;"]);
    }

    #[test]
    fn a_column_goes_after_the_selected_one() {
        let mut tab = StructureTab::open(&db(), "t").unwrap();
        tab.add_column();
        let added = tab.selected.unwrap();
        assert_eq!(tab.draft.position(added), Some(1));
        assert_eq!(tab.focus, Some(Focus::Column(added)));
        assert!(tab.can_move(true) && tab.can_move(false));
        tab.toggle_drop();
        assert_eq!(tab.selected, Some(2), "the one in its place");
        tab.undo();
        assert_eq!(tab.draft.columns.len(), 3);
    }

    #[test]
    fn a_table_that_changes_underneath_is_told() {
        let mut db = db();
        let mut tab = StructureTab::open(&db, "t").unwrap();
        db.execute("ALTER TABLE t ADD COLUMN x INT").unwrap();
        assert!(tab.refresh(&db));
        assert_eq!(tab.draft.columns.len(), 3, "it is shown as it is");

        write(&mut tab, 1, "titulo");
        db.execute("INSERT INTO t (id) VALUES (2)").unwrap();
        assert!(tab.refresh(&db));
        assert_eq!((&tab.stale, tab.rows), (&None, 2));
        db.execute("ALTER TABLE t DROP COLUMN x").unwrap();
        assert!(tab.refresh(&db));
        assert!(tab.stale.is_some());
        assert_eq!(tab.draft.columns[1].name, "titulo", "nothing is lost yet");
        assert!(tab.discard(&db));
        assert!(tab.stale.is_none() && !tab.is_changed());
        assert_eq!(tab.draft.columns.len(), 2);
    }

    #[test]
    fn a_table_that_is_gone_keeps_only_what_was_written() {
        let mut db = db();
        let mut clean = StructureTab::open(&db, "filha").unwrap();
        let mut written = StructureTab::open(&db, "filha").unwrap();
        write(&mut written, 0, "x");
        db.drop_table("filha").unwrap();
        assert!(!clean.refresh(&db));
        assert!(written.refresh(&db) && written.stale.is_some());
        assert!(!written.discard(&db));
    }

    #[test]
    fn the_title_is_in_each_language() {
        let tab = StructureTab::open(&db(), "t").unwrap();
        assert_eq!(tab.title(), "Estrutura de t");
        assert_eq!(StructureTab::new_table().title(), "Nova tabela");
        crate::i18n::with(crate::i18n::Language::English, || {
            assert_eq!(tab.title(), "Structure of t");
            assert_eq!(StructureTab::new_table().title(), "New table");
        });
    }

    #[test]
    fn a_new_table_is_changed_once_something_is_written() {
        let mut db = db();
        let mut tab = StructureTab::new_table();
        assert!(!tab.is_changed());
        assert!(tab
            .check(&db)
            .problem
            .as_ref()
            .unwrap()
            .contains("nome à tabela"));
        enter(&mut tab, "name");
        tab.draft.name = "nova".to_string();
        tab.leave_field();
        assert!(tab.is_changed() && tab.refresh(&db));
        let checked = tab.check(&db);
        assert_eq!(checked.problem, None);
        assert_eq!(
            checked.statements,
            ["CREATE TABLE nova (\n    id INTEGER PRIMARY KEY\n);"]
        );
        db.execute(&checked.statements[0].clone()).unwrap();
        tab.applied(&db, "nova");
        assert_eq!(tab.table(), Some("nova"));
        assert!(!tab.is_changed());

        let mut other = StructureTab::new_table();
        other.add_column();
        assert!(other.discard(&db) && !other.is_changed());
    }
}
