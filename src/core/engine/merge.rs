//! Three-way merge of a branch into the active one.
//!
//! What each branch did is told by the snapshot taken when the source branch
//! was made: what only one of them changed is taken from it, and what both
//! changed, each in its way, is a conflict. This module says it of the schema,
//! and [`merge_rows`](super::merge_rows) of the rows.
//!
//! A merge is worked out whole before it changes anything. Its changes of the
//! schema are tried first on a copy of the active branch without any rows: one
//! that cannot be made there is a conflict too, and the copy finds in which
//! order the others can be made.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fs,
};

use crate::core::{
    advanced_sql::query_words,
    alter::{Alteration, Place},
    clock,
    db::FerrousDB,
    engine::{
        branch::{
            branches_dir_for, ensure_current_recorded, head_file, load_branch_state,
            load_file_state, merge_base_file, require_file_path, LoadedBranch, MergeConflict,
            MergeReport, MergeStrategy, RawRows,
        },
        database::Connection,
        merge_rows::{Between, MergedTable, RowsToMerge, Side, Sides, Unique},
        safety::{validate_safe_name, RowChange},
    },
    error_handling::FerrousDBError,
    index::Reader,
    lock::DatabaseLock,
    names::sql_name,
    paged::{IndexSchema, TableSchema},
    table::Table,
};

pub(crate) fn merge_branch(
    conn: &mut Connection,
    source: &str,
    strategy: MergeStrategy,
    preview: bool,
) -> Result<MergeReport, FerrousDBError> {
    if conn.in_transaction() {
        return Err(FerrousDBError::ParseError(
            "Cannot merge a branch while a transaction is open; COMMIT or ROLLBACK first"
                .to_string(),
        ));
    }
    validate_safe_name("branch", source)?;
    let db_path = require_file_path(conn)?;
    let dir = branches_dir_for(&db_path);
    fs::create_dir_all(&dir)?;
    let _metadata = DatabaseLock::acquire(&head_file(&dir))?;
    let target = ensure_current_recorded(conn, &db_path, &dir)?;

    if source == target {
        return Err(FerrousDBError::ParseError(format!(
            "Cannot merge branch '{source}' into itself"
        )));
    }

    // What is worked out and what is then done are of the same moment.
    let _running = clock::start();
    let theirs = load_branch_state(conn, &dir, &target, source)?;
    let base_file = merge_base_file(&dir, source, &target)?;
    let base = match base_file.exists() {
        true => Some(load_file_state(conn, &base_file)?),
        // A legacy branch, created without a `.base.ferrous` ancestor.
        false => None,
    };
    let between = Between {
        target: &target,
        source,
        strategy,
    };
    let merge = |conn: &mut Connection| {
        let ours = conn.branch_state()?;
        let states = States {
            base: base.as_ref().unwrap_or(&ours),
            ours: &ours,
            theirs: &theirs,
            between,
        };
        let mut plan = states.plan()?;
        let applied = !preview && plan.settled;
        if applied {
            plan.check_limits(conn)?;
            let quiet: Vec<String> = theirs.schema.triggers.keys().cloned().collect();
            plan.make(conn, between, &quiet)?;
        }
        Ok(MergeReport {
            source: source.to_string(),
            target: target.clone(),
            strategy,
            preview,
            applied,
            schema_changes: [plan.before, plan.after].concat(),
            row_changes: plan.row_changes,
            conflicts: plan.conflicts,
        })
    };
    if preview {
        return merge(conn);
    }

    // The transaction is open before the active branch is read: nobody else
    // changes it between that and the merge.
    conn.begin()?;
    let merged = merge(conn);
    let changes = |report: &MergeReport| {
        report.applied && !(report.schema_changes.is_empty() && report.row_changes.is_empty())
    };
    let ended = match merged.as_ref().is_ok_and(changes) {
        true => conn.commit(),
        false => conn.rollback(),
    };
    if conn.in_transaction() {
        let _ = conn.rollback();
    }
    let report = merged?;
    ended?;
    Ok(report)
}

/// What a merge does, worked out before it does any of it.
struct Plan {
    /// Whether nothing is in conflict, or the strategy says what to do with
    /// all that is.
    settled: bool,
    /// The statements before the rows are merged, and those after it.
    before: Vec<String>,
    after: Vec<String>,
    rows: Vec<RowsToMerge>,
    row_changes: Vec<RowChange>,
    conflicts: Vec<MergeConflict>,
}

impl Plan {
    /// Enforces the limits of the connection before anything is changed.
    fn check_limits(&self, conn: &Connection) -> Result<(), FerrousDBError> {
        let limits = conn.limits();
        let refuse = |what: &str| {
            Err(FerrousDBError::LimitExceeded(format!(
                "{what} during branch merge are disallowed by connection limits"
            )))
        };
        let mut schema_changes = self.before.iter().chain(&self.after);
        if !limits.allow_schema && schema_changes.clone().next().is_some() {
            return refuse("schema changes");
        }
        if !limits.allow_drop && schema_changes.any(|sql| sql.starts_with("DROP ")) {
            return refuse("DROP statements");
        }
        let rows = self.row_changes.len();
        if !limits.allow_write && rows > 0 {
            return refuse("write statements");
        }
        match limits.max_rows_affected {
            Some(max_rows) if rows > max_rows => Err(FerrousDBError::LimitExceeded(format!(
                "branch merge would modify {rows} rows, exceeding max_rows_affected ({max_rows})"
            ))),
            _ => Ok(()),
        }
    }

    /// Makes the merge, in the transaction that is open. The triggers in
    /// `quiet` do not fire for the rows that it brings.
    fn make(
        &mut self,
        conn: &mut Connection,
        between: Between<'_>,
        quiet: &[String],
    ) -> Result<(), FerrousDBError> {
        for sql in &self.before {
            conn.execute(sql)?;
        }
        if !self.row_changes.is_empty() {
            let Between { target, source, .. } = between;
            let told = format!("-- rows of branch '{source}' merged into '{target}'");
            conn.merge_rows(&told, std::mem::take(&mut self.rows), quiet)?;
        }
        for sql in &self.after {
            conn.execute(sql)?;
        }
        Ok(())
    }
}

/// What a schema is made of.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Table,
    View,
    Index,
    /// A full-text or a vector one.
    SpecialIndex,
    Trigger,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::Table => "table",
            Kind::View => "view",
            Kind::Index | Kind::SpecialIndex => "index",
            Kind::Trigger => "trigger",
        }
    }

    /// The statement that drops one.
    fn drop_sql(self, name: &str) -> String {
        let word = self.word().to_ascii_uppercase();
        format!("DROP {word} {}", sql_name(name))
    }
}

type Named = (Kind, String);

/// An index, a view or a trigger.
struct Object {
    /// The table that it goes with, which a view does not have.
    table: Option<String>,
    /// The statement that creates it.
    sql: String,
}

/// What a merge does with a table.
enum Fate {
    /// It stays as the active branch has it, and so do its rows, its indexes
    /// and its triggers, whatever the source branch did to them.
    LeftOut,
    Drop,
    /// Only the source branch has it.
    Make,
    /// It is dropped, and made again as the source branch has it.
    Replace,
    /// Both have it: its rows are merged, once it has these columns too.
    Merge(Vec<Alteration>),
}

/// A change of the schema that a merge makes.
struct Step {
    /// What it is a part of merging, which is not done without it.
    of: Named,
    /// The table that it is about, or the view.
    about: String,
    sql: String,
    action: Action,
}

/// How a step is tried without any rows.
enum Action {
    /// As a statement.
    Run,
    /// The copy is of the engine in memory, which has no special indexes and
    /// refuses a second one on a column.
    MakeIndex(String),
    MakeSpecial(String),
    DropIndex(String),
}

impl Step {
    fn new(of: Named, about: &str, sql: String) -> Self {
        Step {
            of,
            about: about.to_string(),
            sql,
            action: Action::Run,
        }
    }

    fn of_object(kind: Kind, name: &str, object: &Object, drops: bool) -> Self {
        let about = object.table.as_deref().unwrap_or(name);
        let sql = match drops {
            true => kind.drop_sql(name),
            false => object.sql.clone(),
        };
        let mut step = Step::new((kind, name.to_string()), about, sql);
        step.action = match (kind, drops) {
            (Kind::Index | Kind::SpecialIndex, true) => Action::DropIndex(name.to_string()),
            (Kind::Index, false) => Action::MakeIndex(name.to_string()),
            (Kind::SpecialIndex, false) => Action::MakeSpecial(name.to_string()),
            _ => Action::Run,
        };
        step
    }
}

type Refused = (Step, FerrousDBError);

/// The active branch without its rows, where the changes of the schema are
/// tried.
struct Trial<'a> {
    schema: FerrousDB,
    /// The names of the special indexes.
    special: BTreeSet<String>,
    theirs: &'a LoadedBranch,
}

impl Trial<'_> {
    fn run_one(&mut self, step: &Step) -> Result<(), FerrousDBError> {
        match &step.action {
            Action::Run => {
                self.schema.execute(&step.sql)?;
            }
            Action::DropIndex(name) => {
                self.schema.indexes.remove(name);
                self.special.remove(name);
            }
            Action::MakeIndex(name) => {
                self.check_free_index(name)?;
                let index = self.theirs.schema.indexes[name].empty_index();
                Reader::of(&index, self.table_of(&step.about)?)?;
                self.schema.indexes.insert(name.clone(), index);
            }
            Action::MakeSpecial(name) => {
                self.check_free_index(name)?;
                self.table_of(&step.about)?;
                self.schema.execute(&step.sql)?;
                self.special.insert(name.clone());
            }
        }
        Ok(())
    }

    fn check_free_index(&self, name: &str) -> Result<(), FerrousDBError> {
        match self.special.contains(name) || self.schema.indexes.contains_key(name) {
            true => Err(FerrousDBError::ParseError(format!(
                "Index '{name}' already exists"
            ))),
            false => Ok(()),
        }
    }

    fn table_of(&self, name: &str) -> Result<&Table, FerrousDBError> {
        let table = self.schema.tables.get(name);
        table.ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))
    }

    /// The steps of each group, in an order in which they can be made: the one
    /// they have, but for those that need a later one. Fails with those that
    /// cannot be made.
    fn run(&mut self, groups: Vec<Vec<Step>>) -> Result<Vec<Step>, Vec<Refused>> {
        let mut made = Vec::new();
        for mut left in groups {
            while !left.is_empty() {
                let count = left.len();
                let mut refused = Vec::new();
                for step in left {
                    match self.run_one(&step) {
                        Ok(()) => made.push(step),
                        Err(err) => refused.push((step, err)),
                    }
                }
                if refused.len() == count {
                    return Err(refused);
                }
                left = refused.into_iter().map(|(step, _)| step).collect();
            }
        }
        Ok(made)
    }

    fn table(&self, name: &str) -> Result<TableSchema, FerrousDBError> {
        let table = self.table_of(name)?;
        Ok(TableSchema {
            name: name.to_string(),
            columns: table.schema.clone(),
            constraints: table.constraints.clone(),
            row_count: 0,
            next_id: 1,
        })
    }
}

/// The steps of a merge. Each group is done after the one before it.
#[derive(Default)]
struct Steps {
    before: Vec<Vec<Step>>,
    after: Vec<Vec<Step>>,
}

/// The conflicts of a merge, and whether the strategy settles them.
#[derive(Default)]
struct Told {
    conflicts: Vec<MergeConflict>,
    /// Whether there is one of which the source branch has no version that
    /// would do.
    beyond_theirs: bool,
}

impl Told {
    fn push(&mut self, about: &str, kind: impl Into<String>, detail: String) {
        self.conflicts.push(MergeConflict {
            table: about.to_string(),
            kind: kind.into(),
            row_id: None,
            detail,
            ours: None,
            theirs: None,
        });
    }

    fn push_beyond_theirs(&mut self, about: &str, kind: &str, detail: String) {
        self.push(about, kind, detail);
        self.beyond_theirs = true;
    }
}

impl LoadedBranch {
    fn side(&self, table: &str) -> Option<Side<'_>> {
        Some(Side {
            schema: self.schema.tables.get(table)?,
            rows: self.raw_tables.get(table)?,
        })
    }

    fn objects(&self, kind: Kind) -> BTreeMap<&str, Object> {
        let schema = &self.schema;
        match kind {
            Kind::Table => BTreeMap::new(),
            Kind::View => {
                let object = |view: &crate::View| Object {
                    table: None,
                    sql: view.to_sql(),
                };
                let views = schema.views.iter();
                views.map(|(name, one)| (&**name, object(one))).collect()
            }
            Kind::Index => {
                let object = |index: &IndexSchema| Object {
                    table: Some(index.table.clone()),
                    sql: index.to_sql(),
                };
                let indexes = schema.indexes.iter();
                indexes.map(|(name, one)| (&**name, object(one))).collect()
            }
            Kind::SpecialIndex => {
                let object = |(table, sql): &(String, String)| Object {
                    table: Some(table.clone()),
                    sql: sql.clone(),
                };
                let indexes = self.special_indexes.iter();
                indexes.map(|(name, one)| (&**name, object(one))).collect()
            }
            Kind::Trigger => {
                let object = |trigger: &crate::Trigger| Object {
                    table: Some(trigger.table.clone()),
                    sql: trigger.to_sql(),
                };
                let triggers = schema.triggers.iter();
                triggers.map(|(name, one)| (&**name, object(one))).collect()
            }
        }
    }
}

/// What a merge is worked out from.
#[derive(Clone, Copy)]
struct States<'a> {
    base: &'a LoadedBranch,
    ours: &'a LoadedBranch,
    theirs: &'a LoadedBranch,
    between: Between<'a>,
}

impl<'a> States<'a> {
    fn plan(&self) -> Result<Plan, FerrousDBError> {
        // What was found that cannot be merged. Each time there is more of it
        // the rest is worked out again, as what is left may need it.
        let mut left_out: BTreeSet<Named> = BTreeSet::new();
        let mut refused = Told::default();
        let mut repeated = Told::default();
        loop {
            let mut told = Told::default();
            let fates = self.fates(&left_out, &mut told)?;
            let steps = self.steps(&fates, &left_out, &mut told);
            let mut trial = Trial {
                schema: self.ours.empty.clone(),
                special: self.ours.special_indexes.keys().cloned().collect(),
                theirs: self.theirs,
            };
            let tried =
                (trial.run(steps.before)).and_then(|before| Ok((before, trial.run(steps.after)?)));
            let (before, after) = match tried {
                Ok(steps) => steps,
                Err(steps) => {
                    for (step, err) in steps {
                        if left_out.insert(step.of.clone()) {
                            self.refuse(&step, &err, &mut refused);
                        }
                    }
                    continue;
                }
            };

            // The rows of each table, by the columns that it has by then.
            let mut schemas: BTreeMap<&str, TableSchema> = BTreeMap::new();
            for (name, fate) in &fates {
                if matches!(fate, Fate::Make | Fate::Replace | Fate::Merge(_)) {
                    schemas.insert(name, trial.table(name)?);
                }
            }
            let mut unreadable = false;
            let mut read: BTreeMap<&str, ReadSides<'a>> = BTreeMap::new();
            for (name, schema) in &schemas {
                let both = matches!(fates[*name], Fate::Merge(_));
                match self.read(name, schema, both) {
                    Ok(sides) => {
                        read.insert(name, sides);
                    }
                    Err(column) => {
                        self.refuse_values(name, &column, &mut refused);
                        left_out.insert((Kind::Table, name.to_string()));
                        unreadable = true;
                    }
                }
            }
            if unreadable {
                continue;
            }

            let mut of_rows = Told::default();
            let mut merged: BTreeMap<&str, MergedTable<'_>> = BTreeMap::new();
            for (name, sides) in &read {
                let schema = &schemas[name];
                let (mut table, conflicts) = MergedTable::new(schema, sides.sides(), self.between)?;
                of_rows.conflicts.extend(conflicts);
                if sides.ours.is_some() {
                    let stays = |index: &&IndexSchema| {
                        let dropped = Kind::Index.drop_sql(&index.name);
                        index.table == **name && !before.iter().any(|step| step.sql == dropped)
                    };
                    let indexes = self.ours.schema.indexes.values().filter(stays);
                    let uniques = Unique::of(schema, indexes);
                    let settled = table.settle(&uniques, &mut of_rows.conflicts)?;
                    of_rows.beyond_theirs |= !settled;
                }
                merged.insert(name, table);
            }

            // The unique indexes are made once the rows are merged: those may
            // be what leaves no value repeated in one.
            let mut repeats = false;
            for step in &after {
                let index = match &step.of {
                    (Kind::Index, name) => self.theirs.schema.indexes.get(name),
                    _ => None,
                };
                let index = index.filter(|index| index.unique);
                let Some((index, table)) = index.zip(merged.get(step.about.as_str())) else {
                    continue;
                };
                match repeated_in(index, &table.with_rows()?) {
                    Ok(None) => continue,
                    Ok(Some(found)) => self.refuse_repeated(index, found, &mut repeated),
                    Err(err) => self.refuse(step, &err, &mut repeated),
                }
                left_out.insert(step.of.clone());
                repeats = true;
            }
            if repeats {
                continue;
            }

            let mut rows = Vec::new();
            let mut row_changes = Vec::new();
            for table in merged.values() {
                let (changed, changes) = table.changes()?;
                rows.push(changed);
                row_changes.extend(changes);
            }
            for more in [refused, of_rows, repeated] {
                told.conflicts.extend(more.conflicts);
                told.beyond_theirs |= more.beyond_theirs;
            }
            return Ok(Plan {
                settled: match self.between.strategy {
                    MergeStrategy::Fail => told.conflicts.is_empty(),
                    MergeStrategy::Ours => true,
                    MergeStrategy::Theirs => !told.beyond_theirs,
                },
                before: before.into_iter().map(|step| step.sql).collect(),
                after: after.into_iter().map(|step| step.sql).collect(),
                rows,
                row_changes,
                conflicts: told.conflicts,
            });
        }
    }

    /// What becomes of each table. Those that only the active branch has, and
    /// those that it dropped and the source branch did not change, have none.
    fn fates(
        &self,
        left_out: &BTreeSet<Named>,
        told: &mut Told,
    ) -> Result<BTreeMap<&'a str, Fate>, FerrousDBError> {
        let Between {
            target,
            source,
            strategy,
        } = self.between;
        let theirs_wins = strategy == MergeStrategy::Theirs;
        let mut names: BTreeSet<&'a str> = BTreeSet::new();
        for state in [self.base, self.ours, self.theirs] {
            names.extend(state.schema.tables.keys().map(String::as_str));
        }

        let mut fates = BTreeMap::new();
        for name in names {
            let sides = [self.base, self.ours, self.theirs].map(|state| state.side(name));
            let changed = |base: Side<'a>, side: Side<'a>| {
                base.rows != side.rows || base.schema.to_sql() != side.schema.to_sql()
            };
            let fate = match sides {
                [_, None, None] | [None, Some(_), None] => continue,
                [None, None, Some(_)] => Fate::Make,
                [None, Some(ours), Some(theirs)] => {
                    if ours.schema.to_sql() == theirs.schema.to_sql() {
                        Fate::Merge(Vec::new())
                    } else {
                        let detail = format!(
                            "Table '{name}' was added on both '{target}' and '{source}' with \
                             different definitions"
                        );
                        told.push(name, "schema_add_conflict", detail);
                        match theirs_wins {
                            true => Fate::Replace,
                            false => Fate::LeftOut,
                        }
                    }
                }
                [Some(base), Some(ours), None] => {
                    let conflict = changed(base, ours);
                    if conflict {
                        let detail = format!(
                            "Table '{name}' was dropped on '{source}' but modified on '{target}'"
                        );
                        told.push(name, "schema_drop_conflict", detail);
                    }
                    match conflict && !theirs_wins {
                        true => Fate::LeftOut,
                        false => Fate::Drop,
                    }
                }
                [Some(base), None, Some(theirs)] => {
                    if !changed(base, theirs) {
                        continue;
                    }
                    let detail = format!(
                        "Table '{name}' was dropped on '{target}' but modified on '{source}'"
                    );
                    told.push(name, "schema_drop_conflict", detail);
                    match theirs_wins {
                        true => Fate::Make,
                        false => Fate::LeftOut,
                    }
                }
                [Some(base), Some(ours), Some(theirs)] => {
                    self.fate_of_both(name, base, ours, theirs, told)?
                }
            };
            let refused = left_out.contains(&(Kind::Table, name.to_string()));
            fates.insert(name, if refused { Fate::LeftOut } else { fate });
        }
        Ok(fates)
    }

    /// What becomes of a table that the snapshot and both branches have.
    fn fate_of_both(
        &self,
        name: &str,
        base: Side<'a>,
        ours: Side<'a>,
        theirs: Side<'a>,
        told: &mut Told,
    ) -> Result<Fate, FerrousDBError> {
        let Between { target, source, .. } = self.between;
        let [was, our, their] = [base, ours, theirs].map(|side| side.schema.to_sql());
        if their == was {
            // Their rows are read by the columns that it has on the active
            // branch. What they have in one that it dropped is not brought.
            let has = |name: &str| ours.schema.columns.iter().any(|one| one.name == name);
            for column in &base.schema.columns {
                if !has(&column.name) && theirs.gives(base, &column.name)? {
                    let detail = format!(
                        "Column '{}' of '{name}' was dropped on '{target}', and rows were given \
                         other values in it on '{source}'. The strategy 'ours' merges those rows \
                         without it",
                        column.name
                    );
                    told.push_beyond_theirs(name, "schema_modify_conflict", detail);
                }
            }
            return Ok(Fate::Merge(Vec::new()));
        }
        if their == our {
            return Ok(Fate::Merge(Vec::new()));
        }
        let stays = format!(
            "The strategy 'ours' leaves the table as it is on '{target}', without the rows, the \
             indexes and the triggers that '{source}' changed in it"
        );
        if our != was {
            let detail = format!(
                "Table '{name}' schema was modified on both '{target}' and '{source}'. {stays}"
            );
            told.push_beyond_theirs(name, "schema_modify_conflict", detail);
            return Ok(Fate::LeftOut);
        }
        Ok(match columns_added(base.schema, theirs.schema) {
            Some(added) => Fate::Merge(added),
            None => {
                let detail = format!(
                    "Table '{name}' had non-additive schema changes on '{source}' that require \
                     manual migration: a merge only adds columns. {stays}"
                );
                told.push_beyond_theirs(name, "schema_alter_unsupported", detail);
                Fate::LeftOut
            }
        })
    }

    /// The changes of the schema, in groups.
    fn steps(
        &self,
        fates: &BTreeMap<&'a str, Fate>,
        left_out: &BTreeSet<Named>,
        told: &mut Told,
    ) -> Steps {
        let mut dropped_tables = Vec::new();
        let mut tables = Vec::new();
        // What is dropped and made again, with what that is a part of.
        let mut replaced: BTreeMap<String, Named> = BTreeMap::new();
        for (&name, fate) in fates {
            let of = (Kind::Table, name.to_string());
            if matches!(fate, Fate::Drop | Fate::Replace) {
                let sql = Kind::Table.drop_sql(name);
                dropped_tables.push(Step::new(of.clone(), name, sql));
            }
            match fate {
                Fate::Make | Fate::Replace => {
                    let sql = self.theirs.schema.tables[name].to_sql();
                    tables.push(Step::new(of.clone(), name, sql));
                }
                Fate::Merge(added) if !added.is_empty() => {
                    let added: Vec<String> = added.iter().map(Alteration::to_string).collect();
                    let sql = format!("ALTER TABLE {} {}", sql_name(name), added.join(", "));
                    tables.push(Step::new(of.clone(), name, sql));
                }
                _ => {}
            }
            if matches!(fate, Fate::Replace) {
                replaced.insert(name.to_string(), of);
            }
        }

        let mut of_kind = |kind| self.object_steps(kind, fates, left_out, told);
        let mut indexes = of_kind(Kind::Index);
        let special = of_kind(Kind::SpecialIndex);
        indexes.drops.extend(special.drops);
        indexes.makes.extend(special.makes);
        let mut views = of_kind(Kind::View);
        let mut triggers = of_kind(Kind::Trigger);

        // A table or a view that others of the active branch read cannot be
        // dropped, so they are made again after it.
        let replaced_tables = replaced.clone();
        replaced.extend(views.replaced.iter().map(|name| {
            let of = (Kind::View, name.clone());
            (name.clone(), of)
        }));
        let ours = &self.ours.schema;
        loop {
            let mut found = BTreeMap::new();
            for (name, view) in &ours.views {
                if views.drops.iter().any(|step| step.about == *name) {
                    continue;
                }
                let mut reads = view.referenced_names().into_iter();
                if let Some(of) = reads.find_map(|name| replaced.get(&name)) {
                    found.insert(name.clone(), of.clone());
                }
            }
            if found.is_empty() {
                break;
            }
            for (name, of) in &found {
                let view = &ours.views[name];
                let drops = Step::new(of.clone(), name, Kind::View.drop_sql(name));
                views.drops.push(drops);
                let makes = Step::new(of.clone(), name, view.to_sql());
                views.makes.push(makes);
            }
            replaced.extend(found);
        }
        let mut triggers_again = Vec::new();
        let mut own: Vec<&crate::Trigger> = ours.triggers.values().collect();
        own.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        for trigger in own {
            let changed = triggers
                .drops
                .iter()
                .any(|step| matches!(&step.of, (Kind::Trigger, name) if *name == trigger.name));
            let goes = matches!(
                fates.get(trigger.table.as_str()),
                Some(Fate::Drop | Fate::Replace)
            );
            if changed || goes {
                continue;
            }
            let sql = trigger.to_sql();
            let mut names = query_words(&sql).into_iter();
            if let Some(of) = names.find_map(|name| replaced_tables.get(&name)) {
                let drops = Kind::Trigger.drop_sql(&trigger.name);
                let drops = Step::new(of.clone(), &trigger.table, drops);
                triggers.drops.push(drops);
                triggers_again.push(Step::new(of.clone(), &trigger.table, sql));
            }
        }

        Steps {
            before: vec![
                triggers.drops,
                views.drops,
                indexes.drops,
                dropped_tables,
                tables,
                views.makes,
                triggers_again,
            ],
            after: vec![indexes.makes, triggers.makes],
        }
    }

    /// What is done with the views, the indexes or the triggers.
    fn object_steps(
        &self,
        kind: Kind,
        fates: &BTreeMap<&'a str, Fate>,
        left_out: &BTreeSet<Named>,
        told: &mut Told,
    ) -> ObjectSteps {
        let Between {
            target,
            source,
            strategy,
        } = self.between;
        let [mut base, mut ours, theirs] =
            [self.base, self.ours, self.theirs].map(|state| state.objects(kind));
        let fate = |object: &Object| fates.get(object.table.as_deref()?);
        // One goes with its table, and what there was on a table that the
        // merge makes says nothing.
        ours.retain(|_, one| !matches!(fate(one), Some(Fate::Drop | Fate::Replace)));
        base.retain(|_, one| {
            let fate = fate(one);
            !matches!(fate, Some(Fate::Drop | Fate::Replace | Fate::Make))
        });

        let mut steps = ObjectSteps::default();
        let names: BTreeSet<&str> = [&base, &ours, &theirs]
            .into_iter()
            .flat_map(|objects| objects.keys().copied())
            .collect();
        for name in names {
            let [base, our, their] = [&base, &ours, &theirs].map(|objects| objects.get(name));
            let on_left_out =
                |object: Option<&Object>| matches!(object.and_then(fate), Some(Fate::LeftOut));
            let [was, is, gives] = [base, our, their].map(|one| one.map(|one| one.sql.as_str()));
            if gives == was || gives == is || on_left_out(our) || on_left_out(their) {
                continue;
            }
            let mut takes = !left_out.contains(&(kind, name.to_string()));
            if is != was {
                let word = kind.word();
                let mut title = word.to_string();
                title[..1].make_ascii_uppercase();
                let (what, detail) = match (is, gives) {
                    (Some(is), Some(gives)) if was.is_none() => (
                        "add",
                        format!(
                            "was added on both '{target}' and '{source}' with different \
                             definitions: {is} on '{target}', {gives} on '{source}'"
                        ),
                    ),
                    (Some(is), Some(gives)) => (
                        "modify",
                        format!(
                            "was changed on both '{target}' and '{source}': {is} on '{target}', \
                             {gives} on '{source}'"
                        ),
                    ),
                    (Some(is), None) => (
                        "drop",
                        format!(
                            "was dropped on '{source}' but changed on '{target}': {is} on \
                             '{target}'"
                        ),
                    ),
                    (None, gives) => (
                        "drop",
                        format!(
                            "was dropped on '{target}' but changed on '{source}': {} on '{source}'",
                            gives.unwrap_or_default()
                        ),
                    ),
                };
                let object = their.or(our).and_then(|object| object.table.as_deref());
                told.push(
                    object.unwrap_or(name),
                    format!("{word}_{what}_conflict"),
                    format!("{title} '{name}' {detail}"),
                );
                takes &= strategy == MergeStrategy::Theirs;
            }
            if !takes {
                continue;
            }
            if let Some(our) = our {
                steps.drops.push(Step::of_object(kind, name, our, true));
            }
            if let Some(their) = their {
                steps.makes.push(Step::of_object(kind, name, their, false));
            }
            if our.is_some() && their.is_some() {
                steps.replaced.push(name.to_string());
            }
        }
        steps
    }

    /// The rows of a table with values of the types that it has by then, on
    /// each side that the merge looks at. Fails with a column in which one of
    /// the source branch cannot be read as such.
    fn read(&self, name: &str, schema: &TableSchema, both: bool) -> Result<ReadSides<'a>, String> {
        let side = |state: &'a LoadedBranch| state.side(name).filter(|_| both);
        let read = |side: Side<'a>, whole| -> Result<ReadSide<'a>, String> {
            Ok((side.schema, side.read_as(schema, whole)?))
        };
        Ok(ReadSides {
            base: side(self.base).map(|one| read(one, false)).transpose()?,
            ours: side(self.ours).map(|one| read(one, false)).transpose()?,
            theirs: (self.theirs.side(name))
                .map(|one| read(one, true))
                .transpose()?,
        })
    }

    fn refuse(&self, step: &Step, err: &FerrousDBError, told: &mut Told) {
        let Between { target, source, .. } = self.between;
        let (kind, name) = &step.of;
        let detail = format!(
            "The change that '{source}' made in {} '{name}' cannot be made on '{target}'. {err}: \
             {}. The strategy 'ours' merges without it",
            kind.word(),
            step.sql
        );
        told.push_beyond_theirs(&step.about, "schema_change_refused", detail);
    }

    fn refuse_values(&self, table: &str, column: &str, told: &mut Told) {
        let Between { target, source, .. } = self.between;
        let detail = format!(
            "Column '{column}' of '{table}' is of another type on '{target}', and rows of \
             '{source}' have values in it that are not of that one. The strategy 'ours' leaves \
             the table as it is on '{target}', without the rows, the indexes and the triggers \
             that '{source}' changed in it"
        );
        told.push_beyond_theirs(table, "schema_modify_conflict", detail);
    }

    fn refuse_repeated(&self, index: &IndexSchema, found: (i64, i64, usize), told: &mut Told) {
        let Between { target, source, .. } = self.between;
        let (a, b, values) = found;
        let more = match values {
            1 => String::new(),
            _ => format!(", and {values} values repeat in all"),
        };
        let detail = format!(
            "Index '{}' is unique on '{source}', but rows {a} and {b} of '{}' would have the same \
             in it on '{target}'{more}. Change or delete the rows that repeat, or merge without \
             the index with the strategy 'ours'",
            index.name, index.table
        );
        told.push_beyond_theirs(&index.table, "unique_index_conflict", detail);
    }
}

#[derive(Default)]
struct ObjectSteps {
    drops: Vec<Step>,
    makes: Vec<Step>,
    /// The names of those that are dropped and made again.
    replaced: Vec<String>,
}

type ReadSide<'a> = (&'a TableSchema, Cow<'a, RawRows>);

struct ReadSides<'a> {
    base: Option<ReadSide<'a>>,
    ours: Option<ReadSide<'a>>,
    theirs: Option<ReadSide<'a>>,
}

impl ReadSides<'_> {
    fn sides(&self) -> Sides<'_> {
        fn side<'b>(read: &'b Option<ReadSide<'_>>) -> Option<Side<'b>> {
            let (schema, rows) = read.as_ref()?;
            Some(Side { schema, rows })
        }
        Sides {
            base: side(&self.base),
            ours: side(&self.ours),
            theirs: side(&self.theirs),
        }
    }
}

/// The columns that `now` has and `was` does not, if it is not different in
/// anything else.
fn columns_added(was: &TableSchema, now: &TableSchema) -> Option<Vec<Alteration>> {
    let had = |name: &str| was.columns.iter().any(|column| column.name == name);
    let mut without = now.clone();
    without.columns.retain(|column| had(&column.name));
    if without.to_sql() != was.to_sql() {
        return None;
    }
    let mut added = Vec::new();
    for (at, column) in now.columns.iter().enumerate() {
        if had(&column.name) {
            continue;
        }
        let last = now.columns[at..].iter().all(|column| !had(&column.name));
        let place = match (last, at) {
            (true, _) => None,
            (false, 0) => Some(Place::First),
            (false, _) => Some(Place::After(now.columns[at - 1].name.clone())),
        };
        added.push(Alteration::AddColumn {
            column: column.clone(),
            place,
        });
    }
    Some(added)
}

/// What the rows of `table` repeat in a unique index: the ids of two that have
/// the same, and how many values more than one row has.
fn repeated_in(
    index: &IndexSchema,
    table: &Table,
) -> Result<Option<(i64, i64, usize)>, FerrousDBError> {
    let mut entries = index.empty_index();
    entries.try_rebuild(table)?;
    let mut repeated = entries.repeated();
    let first = repeated.next().map(|rows| (rows[0], rows[1]));
    Ok(first.map(|(a, b)| (table.rows[a].id, table.rows[b].id, 1 + repeated.count())))
}
