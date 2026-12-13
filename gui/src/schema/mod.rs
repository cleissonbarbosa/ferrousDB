//! The definition of a table, and how the person wants it to be.

pub mod diagram;
pub mod sql;
pub mod trial;

use std::collections::{HashMap, HashSet};

use ferrous_db::{
    rename_in_condition, rename_in_expression, Action, ColumnSchema, Constraint, FerrousDB,
    IndexType, TableConstraint, Trigger,
};

use crate::pending::ValueKind;

/// The definition of a table, as it is stored.
#[derive(Debug, Clone, PartialEq)]
pub struct Definition {
    pub name: String,
    pub columns: Vec<ColumnSchema>,
    /// Those that are kept in none of the columns. They are only shown.
    pub constraints: Vec<TableConstraint>,
    /// Those on one column, in the order of their names.
    pub indexes: Vec<IndexDef>,
    /// The other ones, in the order of their names. They are only shown.
    pub other_indexes: Vec<OtherIndex>,
    /// In the order of their names. They are only shown.
    pub triggers: Vec<Trigger>,
}

/// An index on more than a column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherIndex {
    pub name: String,
    /// What it is on, as it is written in SQL.
    pub on: String,
    /// The statement that creates it.
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDef {
    pub name: String,
    pub column: String,
    /// Whether it only answers about equality.
    pub hash: bool,
    /// Whether no two rows may have the same in it.
    pub unique: bool,
}

impl Definition {
    pub fn of(db: &FerrousDB, name: &str) -> Option<Self> {
        let table = db.tables.get(name)?;
        let mut indexes = Vec::new();
        let mut other_indexes = Vec::new();
        for (key, index) in &db.indexes {
            if index.table_name() != name {
                continue;
            }
            match index.column_name() {
                Some(column) if !index.keys()[0].descending => indexes.push(IndexDef {
                    name: key.clone(),
                    column: column.to_string(),
                    hash: *index.index_type() == IndexType::Hash,
                    unique: index.is_unique(),
                }),
                _ => other_indexes.push(OtherIndex {
                    name: key.clone(),
                    on: index.on_sql(),
                    sql: index.to_sql(key),
                }),
            }
        }
        indexes.sort_by(|a, b| a.name.cmp(&b.name));
        other_indexes.sort_by(|a, b| a.name.cmp(&b.name));
        let triggers = db.triggers.values().filter(|one| one.table == name);
        let mut triggers: Vec<Trigger> = triggers.cloned().collect();
        triggers.sort_by(|a, b| a.name.cmp(&b.name));
        Some(Definition {
            name: name.to_string(),
            columns: table.schema.clone(),
            constraints: table.constraints.clone(),
            indexes,
            other_indexes,
            triggers,
        })
    }
}

/// A column of some table that points to a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Use {
    pub table: String,
    pub column: String,
    /// The column it points to.
    pub to: String,
}

/// The columns of other tables that point to one.
pub fn uses_of(db: &FerrousDB, name: &str) -> Vec<Use> {
    let mut uses = Vec::new();
    for (table, other) in db.tables.iter().filter(|(table, _)| *table != name) {
        let keys = other.foreign_keys().filter(|key| key.to.table == name);
        uses.extend(keys.map(|key| Use {
            table: table.clone(),
            column: key.column.to_string(),
            to: key.to.column.clone(),
        }));
    }
    uses.sort_by(|a, b| (&a.table, &a.column).cmp(&(&b.table, &b.column)));
    uses
}

/// Where a foreign key points to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reference {
    /// A column of the same table, whatever it is called.
    Own(u64),
    Other {
        table: String,
        column: String,
    },
}

/// A column as the person wants it.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDraft {
    /// Does not change when columns are moved.
    pub id: u64,
    /// Position among the stored columns, unless it is a new one.
    pub origin: Option<usize>,
    pub name: String,
    /// The name the conditions know it by, which follows the other once that
    /// one is a name.
    known: String,
    pub kind: ValueKind,
    pub primary: bool,
    pub not_null: bool,
    pub unique: bool,
    pub references: Vec<Reference>,
    /// What each of the stored ones does when the row it points to is deleted
    /// and when it gets another key, which is kept as it is.
    actions: Vec<(Reference, Action, Action)>,
    /// What rows that leave it out have in it, which is kept as it is: a value,
    /// or an expression that computes it for each of them.
    pub default: Option<Constraint>,
    /// The expression its values are computed from, if the database computes
    /// them. It is kept as it is, but for the names of columns, which it
    /// follows.
    pub generated: Option<String>,
    /// Whether what is computed is not in the file, which is kept too.
    pub is_virtual: bool,
    /// The conditions it has, as they are stored.
    checks: Vec<String>,
    /// The conditions as they are written in the field.
    pub check: String,
    pub dropped: bool,
}

impl ColumnDraft {
    /// The conditions it is to have.
    pub fn conditions(&self) -> Vec<String> {
        let written = self.check.trim();
        if written == joined(&self.checks) {
            self.checks.clone()
        } else if written.is_empty() {
            Vec::new()
        } else {
            vec![written.to_string()]
        }
    }

    /// What one of its references does when the row it points to is deleted and
    /// when it gets another key.
    pub fn actions_of(&self, reference: &Reference) -> (Action, Action) {
        let found = self.actions.iter().find(|(to, ..)| to == reference);
        found.map_or_else(Default::default, |(_, on_delete, on_update)| {
            (*on_delete, *on_update)
        })
    }

    /// Whether a foreign key can point to it.
    pub fn is_key(&self) -> bool {
        self.primary || self.unique
    }
}

/// Several conditions as one.
fn joined(checks: &[String]) -> String {
    match checks {
        [one] => one.clone(),
        many => {
            let parts: Vec<String> = many.iter().map(|one| format!("({one})")).collect();
            parts.join(" AND ")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDraft {
    pub id: u64,
    /// Position among the stored indexes, unless it is a new one.
    pub origin: Option<usize>,
    /// Empty to have one picked.
    pub name: String,
    /// The column it is on, by its id.
    pub column: u64,
    pub hash: bool,
    pub dropped: bool,
}

/// A table as the person wants it.
#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub name: String,
    pub columns: Vec<ColumnDraft>,
    pub indexes: Vec<IndexDraft>,
    next: u64,
}

/// What a column has that is not as it is stored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Changed {
    pub name: bool,
    pub kind: bool,
    pub primary: bool,
    pub not_null: bool,
    pub unique: bool,
    pub references: bool,
    pub check: bool,
    pub place: bool,
}

impl Changed {
    /// Whether the column needs another definition.
    pub fn definition(self) -> bool {
        self.kind || self.primary || self.not_null || self.unique || self.references || self.check
    }

    pub fn any(self) -> bool {
        self.definition() || self.name || self.place
    }
}

impl Draft {
    /// A table that is not there yet. Nearly all tables start with a key.
    pub fn new_table() -> Self {
        let mut draft = Draft {
            name: String::new(),
            columns: Vec::new(),
            indexes: Vec::new(),
            next: 1,
        };
        let id = draft.add_column(None);
        let key = draft.column_mut(id).expect("it was just added");
        key.name = "id".to_string();
        key.known = "id".to_string();
        key.kind = ValueKind::Integer;
        key.primary = true;
        draft
    }

    pub fn of(definition: &Definition) -> Self {
        let id_of = |name: &str| {
            let at = definition.columns.iter().position(|one| one.name == name);
            at.map(|at| at as u64 + 1)
        };
        let columns: Vec<ColumnDraft> = (definition.columns.iter().enumerate())
            .map(|(at, column)| {
                let has = |wanted: &Constraint| column.constraints.contains(wanted);
                let checks: Vec<String> = (column.constraints.iter())
                    .filter_map(|constraint| match constraint {
                        Constraint::Check(text) => Some(text.clone()),
                        _ => None,
                    })
                    .collect();
                let actions: Vec<(Reference, Action, Action)> = (column.constraints.iter())
                    .filter_map(|constraint| match constraint {
                        Constraint::ForeignKey(to) => {
                            let own = id_of(&to.column).filter(|_| to.table == definition.name);
                            let reference = own.map_or_else(
                                || Reference::Other {
                                    table: to.table.clone(),
                                    column: to.column.clone(),
                                },
                                Reference::Own,
                            );
                            Some((reference, to.on_delete, to.on_update))
                        }
                        _ => None,
                    })
                    .collect();
                let references = actions.iter().map(|(to, ..)| to.clone()).collect();
                ColumnDraft {
                    id: at as u64 + 1,
                    origin: Some(at),
                    name: column.name.clone(),
                    known: column.name.clone(),
                    kind: ValueKind::of(&column.data_type),
                    primary: has(&Constraint::PrimaryKey),
                    not_null: has(&Constraint::NotNull),
                    unique: has(&Constraint::Unique),
                    references,
                    actions,
                    default: (column.constraints.iter())
                        .find(|one| {
                            matches!(
                                one,
                                Constraint::Default(_) | Constraint::DefaultExpression(_)
                            )
                        })
                        .cloned(),
                    generated: column.generated().map(String::from),
                    is_virtual: column.is_virtual(),
                    check: joined(&checks),
                    checks,
                    dropped: false,
                }
            })
            .collect();
        let mut next = columns.len() as u64 + 1;
        let mut indexes = Vec::new();
        for (at, index) in definition.indexes.iter().enumerate() {
            let Some(column) = id_of(&index.column) else {
                continue;
            };
            indexes.push(IndexDraft {
                id: next,
                origin: Some(at),
                name: index.name.clone(),
                column,
                hash: index.hash,
                dropped: false,
            });
            next += 1;
        }
        Draft {
            name: definition.name.clone(),
            columns,
            indexes,
            next,
        }
    }

    fn fresh_id(&mut self) -> u64 {
        self.next += 1;
        self.next - 1
    }

    pub fn column(&self, id: u64) -> Option<&ColumnDraft> {
        self.columns.iter().find(|column| column.id == id)
    }

    pub fn column_mut(&mut self, id: u64) -> Option<&mut ColumnDraft> {
        self.columns.iter_mut().find(|column| column.id == id)
    }

    pub fn position(&self, id: u64) -> Option<usize> {
        self.columns.iter().position(|column| column.id == id)
    }

    /// The columns the table is to have.
    pub fn kept(&self) -> impl Iterator<Item = &ColumnDraft> {
        self.columns.iter().filter(|column| !column.dropped)
    }

    /// Adds a column after another one, or at the end.
    pub fn add_column(&mut self, after: Option<u64>) -> u64 {
        let id = self.fresh_id();
        let at = after.and_then(|after| self.position(after));
        let at = at.map_or(self.columns.len(), |at| at + 1);
        self.columns.insert(
            at,
            ColumnDraft {
                id,
                origin: None,
                name: String::new(),
                known: String::new(),
                kind: ValueKind::Text,
                primary: false,
                not_null: false,
                unique: false,
                references: Vec::new(),
                default: None,
                actions: Vec::new(),
                is_virtual: false,
                generated: None,
                checks: Vec::new(),
                check: String::new(),
                dropped: false,
            },
        );
        id
    }

    /// Drops a column, or keeps one that was to be dropped. A new one is just
    /// taken out.
    pub fn toggle_drop(&mut self, id: u64) {
        let Some(at) = self.position(id) else {
            return;
        };
        if self.columns[at].origin.is_none() {
            self.columns.remove(at);
            self.indexes.retain(|index| index.column != id);
            for column in &mut self.columns {
                let to_it = |reference: &Reference| *reference == Reference::Own(id);
                column.references.retain(|reference| !to_it(reference));
            }
        } else {
            self.columns[at].dropped = !self.columns[at].dropped;
        }
    }

    /// Moves a column one place. Returns whether there was where to.
    pub fn move_column(&mut self, id: u64, up: bool) -> bool {
        let Some(at) = self.position(id) else {
            return false;
        };
        let to = if up { at.checked_sub(1) } else { Some(at + 1) };
        match to.filter(|&to| to < self.columns.len()) {
            Some(to) => {
                self.columns.swap(at, to);
                true
            }
            None => false,
        }
    }

    /// Makes a column the primary key, which only one can be, or not one.
    pub fn set_primary(&mut self, id: u64, primary: bool) {
        for column in &mut self.columns {
            if column.id == id {
                column.primary = primary;
            } else if primary && !column.dropped {
                column.primary = false;
            }
        }
    }

    /// Points a column to another, or not anymore.
    pub fn toggle_reference(&mut self, id: u64, reference: &Reference) {
        if let Some(column) = self.column_mut(id) {
            match column.references.iter().position(|one| one == reference) {
                Some(at) => {
                    column.references.remove(at);
                }
                None => column.references.push(reference.clone()),
            }
        }
    }

    /// The columns without an index that is to stay.
    pub fn unindexed(&self) -> impl Iterator<Item = &ColumnDraft> {
        let has = |id| (self.indexes.iter()).any(|index| index.column == id && !index.dropped);
        self.kept().filter(move |column| !has(column.id))
    }

    /// Adds an index on the first column without one. Returns its id.
    pub fn add_index(&mut self) -> Option<u64> {
        let free = self.unindexed();
        // The key is seldom the one.
        let column = free.min_by_key(|column| column.primary)?.id;
        let id = self.fresh_id();
        self.indexes.push(IndexDraft {
            id,
            origin: None,
            name: String::new(),
            column,
            hash: false,
            dropped: false,
        });
        Some(id)
    }

    /// Whether the column of an index stays. The index goes with the column.
    pub fn has_column(&self, index: &IndexDraft) -> bool {
        (self.column(index.column)).is_some_and(|column| !column.dropped)
    }

    pub fn index_mut(&mut self, id: u64) -> Option<&mut IndexDraft> {
        self.indexes.iter_mut().find(|index| index.id == id)
    }

    pub fn toggle_drop_index(&mut self, id: u64) {
        let Some(at) = self.indexes.iter().position(|index| index.id == id) else {
            return;
        };
        if self.indexes[at].origin.is_none() {
            self.indexes.remove(at);
        } else {
            self.indexes[at].dropped = !self.indexes[at].dropped;
        }
    }

    /// The names the conditions know columns by that are not the ones they
    /// are to have.
    fn renamed(&self) -> HashMap<String, String> {
        self.kept()
            .filter(|column| !column.name.is_empty() && !column.known.is_empty())
            .filter(|column| column.name != column.known)
            .map(|column| (column.known.clone(), column.name.clone()))
            .collect()
    }

    /// Makes the conditions follow the names that were given to columns. A
    /// name that another column has waits until it is the only one.
    pub fn settle_names(&mut self) {
        let mut seen = HashSet::new();
        let unique = self.kept().all(|column| seen.insert(column.name.as_str()));
        if !unique || self.kept().any(|column| column.name.is_empty()) {
            return;
        }
        let names = self.renamed();
        for column in &mut self.columns {
            if !names.is_empty() {
                let untouched = column.check.trim() == joined(&column.checks);
                for check in &mut column.checks {
                    *check = with_names(check, &names);
                }
                column.check = if untouched {
                    joined(&column.checks)
                } else {
                    with_names(&column.check, &names)
                };
                if let Some(expression) = &mut column.generated {
                    *expression = expression_with_names(expression, &names);
                }
            }
            if !column.dropped {
                column.known.clone_from(&column.name);
            }
        }
    }

    /// The stored columns that have to be moved: as few as can be.
    pub fn moved(&self) -> HashSet<u64> {
        let columns: Vec<(u64, usize)> = (self.kept())
            .filter_map(|column| Some((column.id, column.origin?)))
            .collect();
        // The longest run of columns that are in their order already: how long
        // the one that ends in each column is, and the column before it.
        let mut best: Vec<(usize, Option<usize>)> = Vec::with_capacity(columns.len());
        for (at, (_, origin)) in columns.iter().enumerate() {
            let before = (0..at)
                .filter(|&other| columns[other].1 < *origin)
                .max_by_key(|&other| best[other].0);
            best.push((before.map_or(1, |other| best[other].0 + 1), before));
        }
        let mut stay = HashSet::new();
        let mut at = (0..best.len()).max_by_key(|&at| best[at].0);
        while let Some(index) = at {
            stay.insert(columns[index].0);
            at = best[index].1;
        }
        let ids = columns.into_iter().map(|(id, _)| id);
        ids.filter(|id| !stay.contains(id)).collect()
    }

    /// The name of where a foreign key points to.
    pub fn reference_name(&self, reference: &Reference) -> String {
        match reference {
            Reference::Own(id) => {
                let column = self.column(*id).map_or("?", |column| column.name.as_str());
                format!("{}.{column}", self.name)
            }
            Reference::Other { table, column } => format!("{table}.{column}"),
        }
    }
}

/// What a draft has that is not as it is stored.
pub struct Diff<'a> {
    base: &'a Definition,
    draft: &'a Draft,
    /// What is stored, as a draft.
    was: Draft,
    /// The names the columns are to have, by those the conditions know.
    names: HashMap<String, String>,
    /// The same of those that are renamed, by the stored ones.
    stored_names: HashMap<String, String>,
    moved: HashSet<u64>,
}

impl<'a> Diff<'a> {
    pub fn new(base: &'a Definition, draft: &'a Draft) -> Self {
        let stored_names = (draft.kept())
            .filter(|column| !column.name.is_empty())
            .filter_map(|column| {
                let stored = base.columns.get(column.origin?)?;
                let renamed = stored.name != column.name;
                renamed.then(|| (stored.name.clone(), column.name.clone()))
            })
            .collect();
        Diff {
            base,
            draft,
            was: Draft::of(base),
            names: draft.renamed(),
            stored_names,
            moved: draft.moved(),
        }
    }

    /// The stored column that one is, unless it is a new one.
    pub fn stored(&self, column: &ColumnDraft) -> Option<&'a ColumnSchema> {
        self.base.columns.get(column.origin?)
    }

    pub fn is_moved(&self, column: &ColumnDraft) -> bool {
        self.moved.contains(&column.id)
    }

    /// What a column has that is not as it is stored. Nothing, for a new one.
    pub fn changed(&self, column: &ColumnDraft) -> Changed {
        let was = column.origin.and_then(|at| self.was.columns.get(at));
        let Some(was) = was else {
            return Changed::default();
        };
        let conditions = |checks: &[String], names: &HashMap<String, String>| {
            let mut checks: Vec<String> = checks.iter().map(|one| with_names(one, names)).collect();
            checks.sort();
            checks.dedup();
            checks
        };
        let same = |a: &[Reference], b: &[Reference]| {
            a.iter().all(|one| b.contains(one)) && b.iter().all(|one| a.contains(one))
        };
        // Most are as they were, which is told without reading them.
        let now = column.conditions();
        let may_change = |checks: &[String], names: &HashMap<String, String>| {
            let mut pairs = checks
                .iter()
                .flat_map(|one| names.keys().map(move |name| (one, name)));
            pairs.any(|(check, name)| name.contains('"') || check.contains(name.as_str()))
        };
        let untouched = now == was.checks
            && !may_change(&now, &self.names)
            && !may_change(&now, &self.stored_names);
        Changed {
            name: column.name != was.name,
            kind: column.kind != was.kind,
            primary: column.primary != was.primary,
            not_null: column.not_null != was.not_null,
            unique: column.unique != was.unique,
            references: !same(&column.references, &was.references),
            check: !untouched
                && conditions(&now, &self.names) != conditions(&was.checks, &self.stored_names),
            place: self.is_moved(column),
        }
    }

    /// How many things are to change.
    pub fn count(&self) -> usize {
        let draft = self.draft;
        let is_changed = |column: &&ColumnDraft| {
            column.dropped || column.origin.is_none() || self.changed(column).any()
        };
        let columns = draft.columns.iter().filter(is_changed).count();
        let indexes = (draft.indexes.iter())
            .filter(|index| index.origin.is_none() || index.dropped)
            .filter(|index| draft.has_column(index))
            .count();
        columns + indexes + usize::from(draft.name != self.base.name)
    }
}

/// A condition with other names for its columns, or as it is if it cannot be
/// read.
fn with_names(check: &str, names: &HashMap<String, String>) -> String {
    rename_in_condition(check, names).unwrap_or_else(|_| check.trim().to_string())
}

/// The expression of a column that is computed with other names for the
/// columns it is made from, or as it is if it cannot be read.
fn expression_with_names(expression: &str, names: &HashMap<String, String>) -> String {
    rename_in_expression(expression, names).unwrap_or_else(|_| expression.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition(statements: &[&str], table: &str) -> Definition {
        let mut db = FerrousDB::in_memory();
        for statement in statements {
            db.execute(statement).unwrap();
        }
        Definition::of(&db, table).unwrap()
    }

    fn people() -> Definition {
        definition(
            &[
                "CREATE TABLE cidades (id INT PRIMARY KEY)",
                "CREATE TABLE pessoas (id INT PRIMARY KEY, nome TEXT NOT NULL, idade INT CHECK (idade >= 0) CHECK (idade < 200), cidade INT REFERENCES cidades (id), chefe INT REFERENCES pessoas (id))",
                "CREATE INDEX por_nome ON pessoas USING HASH (nome)",
            ],
            "pessoas",
        )
    }

    fn changed(base: &Definition, draft: &Draft, at: usize) -> Changed {
        Diff::new(base, draft).changed(&draft.columns[at])
    }

    #[test]
    fn a_draft_starts_as_what_is_stored() {
        let base = people();
        let draft = Draft::of(&base);
        let names: Vec<&str> = draft.kept().map(|column| column.name.as_str()).collect();
        assert_eq!(names, ["id", "nome", "idade", "cidade", "chefe"]);
        assert!(draft.columns[0].primary && draft.columns[1].not_null);
        assert_eq!(draft.columns[2].check, "(idade >= 0) AND (idade < 200)");
        assert_eq!(draft.columns[2].conditions().len(), 2);
        assert_eq!(draft.columns[4].references, [Reference::Own(1)]);
        assert_eq!(draft.reference_name(&Reference::Own(1)), "pessoas.id");
        assert!(draft.indexes[0].hash);
        assert_eq!(draft.indexes[0].column, 2);
        let diff = Diff::new(&base, &draft);
        for column in &draft.columns {
            assert_eq!(diff.changed(column), Changed::default());
        }
        assert_eq!(diff.count(), 0);
    }

    #[test]
    fn conditions_follow_the_names() {
        let base = people();
        let mut draft = Draft::of(&base);
        draft.columns[2].name = "anos".to_string();
        assert!(!changed(&base, &draft, 2).check, "not yet");
        draft.settle_names();
        assert_eq!(draft.columns[2].check, "(anos >= 0) AND (anos < 200)");
        assert_eq!(draft.columns[2].conditions().len(), 2);
        let changed = changed(&base, &draft, 2);
        assert!(changed.name && !changed.check && !changed.definition());

        // What is being written follows too.
        draft.columns[2].check = "anos > 1 AND nome <> 'anos'".to_string();
        draft.columns[2].name = "idade".to_string();
        draft.settle_names();
        assert_eq!(draft.columns[2].check, "idade > 1 AND nome <> 'anos'");
        draft.columns[2].check = "idade >".to_string();
        draft.columns[2].name = "x".to_string();
        draft.settle_names();
        assert_eq!(draft.columns[2].check, "idade >", "not a condition yet");
    }

    #[test]
    fn a_name_that_is_taken_waits_for_the_other_to_change() {
        let base = definition(&["CREATE TABLE t (a INT, b INT, CHECK (a < b))"], "t");
        let mut draft = Draft::of(&base);
        draft.columns[0].name = "b".to_string();
        draft.settle_names();
        assert_eq!(draft.columns[0].check, "a < b");
        draft.columns[1].name = String::new();
        draft.settle_names();
        assert_eq!(draft.columns[0].check, "a < b");
        draft.columns[1].name = "a".to_string();
        draft.settle_names();
        assert_eq!(draft.columns[0].check, "b < a");
        assert!(!changed(&base, &draft, 0).check);
    }

    /// The same words can say something else after names were exchanged.
    #[test]
    fn a_condition_written_as_before_about_other_columns_is_a_change() {
        let base = definition(&["CREATE TABLE t (a INT, b INT, CHECK (a < b))"], "t");
        let mut draft = Draft::of(&base);
        draft.columns[0].name = "b".to_string();
        draft.columns[1].name = "a".to_string();
        draft.settle_names();
        assert_eq!(draft.columns[0].check, "b < a");
        draft.columns[0].check = "a < b".to_string();
        assert!(changed(&base, &draft, 0).check);
    }

    #[test]
    fn conditions_are_compared_by_what_they_say() {
        let base = people();
        let mut draft = Draft::of(&base);
        draft.columns[2].check = "  (idade >= 0) AND (idade < 200) ".to_string();
        assert!(!changed(&base, &draft, 2).check);
        draft.columns[2].check = "idade>=0".to_string();
        assert!(changed(&base, &draft, 2).check);
        draft.columns[2].check = String::new();
        assert_eq!(draft.columns[2].conditions(), Vec::<String>::new());
        assert!(changed(&base, &draft, 2).check);
    }

    #[test]
    fn only_one_column_is_the_key() {
        let mut draft = Draft::of(&people());
        draft.set_primary(2, true);
        let keys: Vec<u64> = (draft.columns.iter())
            .filter(|column| column.primary)
            .map(|column| column.id)
            .collect();
        assert_eq!(keys, [2]);
        draft.set_primary(2, false);
        assert!(draft.columns.iter().all(|column| !column.primary));
        // One that goes away is kept as it was, in case it stays.
        let mut draft = Draft::of(&people());
        draft.toggle_drop(1);
        draft.set_primary(2, true);
        assert!(draft.columns[0].primary);
    }

    #[test]
    fn a_new_column_that_is_not_wanted_leaves_nothing() {
        let mut draft = Draft::of(&people());
        let id = draft.add_column(Some(1));
        assert_eq!(draft.position(id), Some(1));
        draft.toggle_reference(3, &Reference::Own(id));
        let index = draft.add_index().unwrap();
        draft.index_mut(index).unwrap().column = id;
        draft.toggle_drop(id);
        assert_eq!(draft, {
            let mut same = Draft::of(&people());
            same.next = draft.next;
            same
        });
        draft.toggle_drop(1);
        assert!(draft.columns[0].dropped);
        draft.toggle_drop(1);
        assert!(!draft.columns[0].dropped);
    }

    #[test]
    fn columns_move_and_stop_at_the_ends() {
        let mut draft = Draft::of(&people());
        assert!(!draft.move_column(1, true));
        assert!(draft.move_column(1, false));
        assert_eq!(draft.position(1), Some(1));
        assert!(!draft.move_column(5, false));
        assert!(!draft.move_column(99, true));
    }

    #[test]
    fn an_index_goes_on_a_column_without_one() {
        let mut draft = Draft::of(&people());
        let columns: Vec<u64> = std::iter::from_fn(|| {
            let id = draft.add_index()?;
            Some(draft.index_mut(id).unwrap().column)
        })
        .collect();
        assert_eq!(columns, [3, 4, 5, 1], "the key comes last, 2 has one");
        draft.toggle_drop_index(draft.indexes[0].id);
        assert!(draft.indexes[0].dropped, "a stored one stays in sight");
        assert_eq!(draft.unindexed().count(), 1);
    }

    #[test]
    fn as_few_columns_as_can_be_are_moved() {
        let base = people();
        for (order, moved) in [
            ([1, 2, 3, 4, 5], vec![]),
            ([5, 1, 2, 3, 4], vec![5]),
            ([2, 3, 4, 5, 1], vec![1]),
            ([1, 4, 3, 2, 5], vec![2, 3]),
        ] {
            let mut draft = Draft::of(&base);
            (draft.columns).sort_by_key(|column| order.iter().position(|&id| id == column.id));
            let mut found: Vec<u64> = draft.moved().into_iter().collect();
            found.sort();
            assert_eq!(found.len(), moved.len(), "{order:?}: {found:?}");
        }
        // A column that goes away moves none of the others.
        let mut draft = Draft::of(&base);
        draft.toggle_drop(2);
        assert!(draft.moved().is_empty());
        assert_eq!(Diff::new(&base, &draft).count(), 1);
        draft.add_index();
        draft.name = "gente".to_string();
        assert_eq!(Diff::new(&base, &draft).count(), 3);
    }

    #[test]
    fn what_points_to_a_table_is_found() {
        let mut db = FerrousDB::in_memory();
        for statement in [
            "CREATE TABLE a (id INT PRIMARY KEY, a INT REFERENCES a (id))",
            "CREATE TABLE c (x INT REFERENCES a (id))",
            "CREATE TABLE b (z INT REFERENCES a (id), y INT REFERENCES a (id))",
        ] {
            db.execute(statement).unwrap();
        }
        let uses: Vec<String> = uses_of(&db, "a")
            .iter()
            .map(|one| format!("{}.{} {}", one.table, one.column, one.to))
            .collect();
        assert_eq!(uses, ["b.y id", "b.z id", "c.x id"]);
    }
}
