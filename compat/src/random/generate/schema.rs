//! Tables, indexes, views, triggers and ALTER TABLE: the statements that
//! change the schema the generator keeps.

use super::*;

impl Generator {
    pub(super) fn create_table(&mut self) -> (Statement, Effect) {
        let name = self.fresh("t");
        let mut columns = Vec::new();
        let mut definitions = Vec::new();
        let mut parents = Vec::new();
        let mut named = Vec::new();
        let strict = self.rng.chance(40) && !(self.big && self.avoids(Known::StrictPartialFailure));
        let key = match self.rng.below(10) {
            0..=6 => {
                definitions.push("id INTEGER PRIMARY KEY".to_string());
                columns.push(column("id", Ty::Int, true, true));
                Some(0)
            }
            7 => {
                definitions.push("k TEXT PRIMARY KEY".to_string());
                columns.push(column("k", Ty::Text, true, true));
                Some(0)
            }
            _ => None,
        };
        let count = 1 + self.rng.below(4);
        for &column_name in &COLUMN_NAMES[..count] {
            let ty = *self
                .rng
                .pick(&[Ty::Int, Ty::Int, Ty::Real, Ty::Text, Ty::Text, Ty::Blob]);
            let not_null = self.rng.chance(15);
            let unique = self.rng.chance(12);
            let mut definition = format!("{column_name} {}", ty.sql());
            if not_null {
                definition.push_str(" NOT NULL");
            }
            if unique {
                definition.push_str(" UNIQUE");
            }
            if self.rng.chance(25) {
                let default = self.small(|generator| generator.default_value(ty, not_null));
                definition.push_str(&format!(" DEFAULT {default}"));
            }
            if self.rng.chance(15) {
                let scope = Scope {
                    columns: vec![Col {
                        sql: column_name.to_string(),
                        ty,
                    }],
                    grouped: None,
                };
                let (check, names) = self.check(&scope);
                definition.push_str(&format!(" CHECK ({check})"));
                named.extend(names);
            }
            let mut foreign = false;
            if self.rng.chance(30) {
                let own = key.map(|key| (name.as_str(), &columns[key]));
                if let Some((parent, parent_column)) = self.parent_for(ty, own) {
                    definition.push_str(&format!(" REFERENCES {parent} ({parent_column})"));
                    let acts = !(parent == name && self.avoids(Known::SelfReferenceActions));
                    match self.rng.below(10) {
                        0..=2 if acts => definition.push_str(" ON DELETE CASCADE"),
                        3 | 4 if acts => definition.push_str(" ON DELETE SET NULL"),
                        _ => {}
                    }
                    match self.rng.below(10) {
                        0..=2 if acts => definition.push_str(" ON UPDATE CASCADE"),
                        3 if acts => definition.push_str(" ON UPDATE SET NULL"),
                        _ => {}
                    }
                    foreign = true;
                    parents.push(parent);
                }
            }
            definitions.push(definition);
            columns.push(Column {
                foreign,
                ..column(column_name, ty, not_null, unique)
            });
        }
        if self.rng.chance(15) {
            let column_name = COLUMN_NAMES[count];
            let ty = *self.rng.pick(&[Ty::Int, Ty::Real, Ty::Text]);
            let scope = table_scope_of(&columns);
            let (expression, names) = self.generated(ty, &scope);
            let form = *self.rng.pick(&["GENERATED ALWAYS AS", "AS"]);
            let mut kept = *self.rng.pick(&["STORED", "VIRTUAL"]);
            if strict && ty == Ty::Real && self.avoids(Known::StrictVirtualReal) {
                kept = "STORED";
            }
            let not_null = self.rng.chance(10);
            let mut definition = format!("{column_name} {} {form} ({expression}) {kept}", ty.sql());
            if not_null {
                definition.push_str(" NOT NULL");
            }
            definitions.push(definition);
            named.extend(names);
            columns.push(Column {
                generated: true,
                ..column(column_name, ty, not_null, false)
            });
        }
        let mut groups = Vec::new();
        if columns.len() >= 2 && self.rng.chance(12) {
            let first = self.rng.below(columns.len());
            let second = (first + 1 + self.rng.below(columns.len() - 1)) % columns.len();
            definitions.push(format!(
                "UNIQUE ({}, {})",
                columns[first].name, columns[second].name
            ));
            groups.push(vec![first, second]);
        }
        if self.rng.chance(12) {
            let scope = Scope {
                columns: columns
                    .iter()
                    .map(|column| Col {
                        sql: column.name.clone(),
                        ty: column.ty,
                    })
                    .collect(),
                grouped: None,
            };
            let (check, names) = self.check(&scope);
            definitions.push(format!("CHECK ({check})"));
            named.extend(names);
        }
        let shown = if strict { " STRICT" } else { "" };
        let sql = format!("CREATE TABLE {name} ({}){shown}", definitions.join(", "));
        let table = Table {
            name,
            columns,
            key,
            groups,
            parents,
            named,
            strict,
        };
        (Statement::plain(sql), Effect::CreateTable(table))
    }

    /// A column that a foreign key of type `ty` can point to: the PRIMARY
    /// KEY or a UNIQUE column of a table made before, or `own`, the key of
    /// the table being made.
    pub(super) fn parent_for(
        &mut self,
        ty: Ty,
        own: Option<(&str, &Column)>,
    ) -> Option<(String, String)> {
        // The INTEGER PRIMARY KEY, which is the rowid, is the only key of its
        // own table that a foreign key points to (Known::SelfKeyNotRowid).
        let own_key = |key: &&Column| key.ty == Ty::Int || !self.avoids(Known::SelfKeyNotRowid);
        if let Some((table, key)) = own.filter(|(_, key)| key.ty == ty && own_key(key)) {
            if self.rng.chance(25) {
                return Some((table.to_string(), key.name.clone()));
            }
        }
        // Not a table a trigger writes (Known::TriggerForeignKeyCheck).
        let avoid = self.avoids(Known::TriggerForeignKeyCheck);
        let schema = &self.schema;
        let written = |name: &str| avoid && schema.triggers.iter().any(|t| t.writes == name);
        let candidates: Vec<(String, String)> = schema
            .tables
            .iter()
            .filter(|table| !written(&table.name))
            .flat_map(|table| {
                let columns = table.columns.iter();
                let fit = columns.filter(|column| column.unique && column.ty == ty);
                fit.map(|column| (table.name.clone(), column.name.clone()))
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        Some(self.rng.pick(&candidates).clone())
    }

    /// A condition of a CHECK, which names a column of `scope`, and the
    /// columns it names.
    pub(super) fn check(&mut self, scope: &Scope) -> (String, Vec<String>) {
        for _ in 0..5 {
            let (check, names) = self.names(|generator| generator.condition(1, scope));
            if !names.is_empty() {
                return (check, names);
            }
        }
        let column = self.rng.pick(&scope.columns).clone();
        let check = format!("{} <> {}", column.sql, self.literal(column.ty));
        (check, vec![column.sql])
    }

    /// The expression of a generated column of type `ty`, which names a
    /// column of `scope`, and the columns it names.
    pub(super) fn generated(&mut self, ty: Ty, scope: &Scope) -> (String, Vec<String>) {
        for _ in 0..5 {
            let (expression, names) =
                self.names(|generator| generator.small(|g| g.expression(ty, 2, scope)));
            if !names.is_empty() {
                return (expression, names);
            }
        }
        // A column of the type, which the generated one is a copy of.
        let fit: Vec<Col> = scope
            .columns
            .iter()
            .filter(|column| column.ty == ty)
            .cloned()
            .collect();
        if fit.is_empty() {
            return (self.literal(ty), Vec::new());
        }
        let column = self.rng.pick(&fit).clone();
        (column.sql.clone(), vec![column.sql])
    }

    pub(super) fn default_value(&mut self, ty: Ty, not_null: bool) -> String {
        match self.rng.below(10) {
            0 if !not_null => "NULL".to_string(),
            1 => format!("({})", self.expression(ty, 1, &Scope::default())),
            _ if ty == Ty::Real && self.rng.chance(20) => self.exact(|g| g.integer()),
            _ => self.literal(ty),
        }
    }

    pub(super) fn create_index(&mut self) -> (Statement, Effect) {
        let table = self.rng.pick(&self.schema.tables).clone();
        let scope = table_scope(&table);
        let count = 1 + usize::from(self.rng.chance(35));
        let mut keys: Vec<String> = Vec::new();
        let mut columns: Vec<String> = Vec::new();
        for _ in 0..count {
            let key = if self.rng.chance(20) {
                let (key, names) = self.names(|generator| {
                    let ty = generator.pick_type(&scope);
                    generator.expression(ty, 1, &scope)
                });
                columns.extend(names.iter().cloned());
                (!names.is_empty()).then_some(key)
            } else {
                let column = self.rng.pick(&scope.columns).sql.clone();
                columns.push(column.clone());
                Some(column)
            };
            // FerrousDB refuses an index on one thing twice.
            if let Some(key) = key.filter(|key| !keys.contains(key)) {
                keys.push(key);
            }
        }
        if keys.is_empty() {
            keys.push(scope.columns[0].sql.clone());
            columns.push(scope.columns[0].sql.clone());
        }
        let on = keys.join(", ");
        // Nor does it make a second index on what one is on.
        let made = |index: &Index| index.table == table.name && index.on == on;
        if self.schema.indexes.iter().any(made) {
            return (Statement::plain(self.query(false).sql), Effect::Nothing);
        }
        let shown: Vec<String> = keys
            .iter()
            .map(|key| {
                if self.rng.chance(20) {
                    format!("{key} DESC")
                } else {
                    key.clone()
                }
            })
            .collect();
        let name = self.fresh("i");
        let mut sql = format!(
            "CREATE INDEX {name} ON {} ({})",
            table.name,
            shown.join(", ")
        );
        if self.rng.chance(20) {
            // FerrousDB refuses a WHERE that names no column.
            let (filter, names) = self.names(|generator| generator.condition(1, &scope));
            let filter = if names.is_empty() {
                columns.push(scope.columns[0].sql.clone());
                format!("{} IS NOT NULL", scope.columns[0].sql)
            } else {
                columns.extend(names);
                filter
            };
            sql.push_str(&format!(" WHERE {filter}"));
        }
        let index = Index {
            name,
            table: table.name,
            on,
            keys,
            columns,
        };
        (Statement::plain(sql), Effect::CreateIndex(index))
    }

    pub(super) fn create_view(&mut self) -> (Statement, Effect) {
        let name = self.fresh("v");
        // No expression of it is NULL alone (Known::UntypedViewColumn).
        let typed = usize::from(self.avoids(Known::UntypedViewColumn));
        self.typed += typed;
        let query = self.query(true);
        self.typed -= typed;
        let view = View {
            name: name.clone(),
            columns: query.columns,
            reads: query.reads,
        };
        let sql = format!("CREATE VIEW {name}{}", query.sql);
        (Statement::plain(sql), Effect::CreateView(view))
    }

    pub(super) fn alter(&mut self) -> (Statement, Effect) {
        let tables = self.quiet_tables();
        let mut table = self.rng.pick(&tables).clone();
        let from = table.name.clone();
        let indexed: Vec<String> = self
            .schema
            .indexes
            .iter()
            .filter(|index| index.table == from)
            .flat_map(|index| index.columns.clone())
            .collect();
        // What both drop: a column that no key, constraint, index or
        // generated column has, that is not the last one.
        let droppable: Vec<usize> = (0..table.columns.len())
            .filter(|&index| {
                let column = &table.columns[index];
                // One that is not generated stays (Known::OnlyGeneratedColumns).
                let kept = (0..table.columns.len())
                    .any(|other| other != index && !table.columns[other].generated);
                (kept || !self.avoids(Known::OnlyGeneratedColumns))
                    && table.columns.len() > 1
                    && Some(index) != table.key
                    && !table.is_unique(index)
                    && !column.foreign
                    && !column.generated
                    && !table.named.contains(&column.name)
                    && !indexed.contains(&column.name)
            })
            .collect();
        let mut renamed = None;
        let sql = match self.rng.below(10) {
            0..=3 => {
                let Some((definition, added, parent)) = self.added_column(&table) else {
                    return (Statement::plain(self.query(false).sql), Effect::Nothing);
                };
                table.columns.push(added);
                table.parents.extend(parent);
                format!("ALTER TABLE {from} ADD COLUMN {definition}")
            }
            4 | 5 => {
                table.name = self.fresh("t");
                format!("ALTER TABLE {from} RENAME TO {}", table.name)
            }
            6 | 7 => {
                let free: Vec<&str> = NEW_NAMES
                    .iter()
                    .copied()
                    .filter(|name| table.columns.iter().all(|column| column.name != *name))
                    .collect();
                if free.is_empty() {
                    return (Statement::plain(self.query(false).sql), Effect::Nothing);
                }
                let new = self.rng.pick(&free).to_string();
                let index = self.rng.below(table.columns.len());
                let old = std::mem::replace(&mut table.columns[index].name, new.clone());
                for named in &mut table.named {
                    if *named == old {
                        *named = new.clone();
                    }
                }
                let column = if self.rng.chance(50) { "COLUMN " } else { "" };
                renamed = Some((old.clone(), new.clone()));
                format!("ALTER TABLE {from} RENAME {column}{old} TO {new}")
            }
            _ if !droppable.is_empty() => {
                let index = *self.rng.pick(&droppable);
                let dropped = table.columns.remove(index);
                for group in &mut table.groups {
                    for column in group.iter_mut() {
                        if *column > index {
                            *column -= 1;
                        }
                    }
                }
                if let Some(key) = &mut table.key {
                    if *key > index {
                        *key -= 1;
                    }
                }
                format!("ALTER TABLE {from} DROP COLUMN {}", dropped.name)
            }
            _ => return (Statement::plain(self.query(false).sql), Effect::Nothing),
        };
        let effect = Effect::Alter {
            from,
            table,
            renamed,
        };
        (Statement::plain(sql), effect)
    }

    /// A column for ALTER TABLE ADD COLUMN, as both can add it to `table`:
    /// with no PRIMARY KEY or UNIQUE, NOT NULL only with a default, a
    /// foreign key only without one, and a generated column only VIRTUAL.
    pub(super) fn added_column(
        &mut self,
        table: &Table,
    ) -> Option<(String, Column, Option<String>)> {
        let name = ADDED_NAMES
            .iter()
            .find(|name| table.columns.iter().all(|column| column.name != **name))?;
        let ty = *self
            .rng
            .pick(&[Ty::Int, Ty::Int, Ty::Real, Ty::Text, Ty::Blob]);
        let mut definition = format!("{name} {}", ty.sql());
        let mut column = column(name, ty, false, false);
        let mut added_parent = None;
        if self.rng.chance(15) {
            // FerrousDB computes a generated column from others only.
            let given: Vec<Column> = table
                .columns
                .iter()
                .filter(|column| !column.generated)
                .cloned()
                .collect();
            let scope = table_scope_of(&given);
            let ty_shown = match ty {
                Ty::Blob => Ty::Text,
                Ty::Real if table.strict && self.avoids(Known::StrictVirtualReal) => Ty::Int,
                ty => ty,
            };
            let (expression, _) = self.generated(ty_shown, &scope);
            definition = format!("{name} {} AS ({expression}) VIRTUAL", ty_shown.sql());
            column.ty = ty_shown;
            column.generated = true;
            return Some((definition, column, None));
        }
        match self.rng.below(10) {
            0 | 1 => {
                let default = self.small(|generator| generator.literal(ty));
                definition.push_str(&format!(" NOT NULL DEFAULT {default}"));
                column.not_null = true;
            }
            2..=4 => {
                let default = self.small(|generator| generator.literal(ty));
                definition.push_str(&format!(" DEFAULT {default}"));
            }
            5 => {
                if let Some((parent, parent_column)) = self.parent_for(ty, None) {
                    // Of its own table, only the INTEGER PRIMARY KEY, which is
                    // the rowid (Known::SelfKeyNotRowid).
                    let rowid = table
                        .key
                        .map(|key| &table.columns[key])
                        .is_some_and(|key| key.ty == Ty::Int && key.name == parent_column);
                    let own = parent == table.name && self.avoids(Known::SelfKeyNotRowid);
                    if !(own && !rowid) && self.keeps_triggers_apart(&table.name, &parent) {
                        definition.push_str(&format!(" REFERENCES {parent} ({parent_column})"));
                        column.foreign = true;
                        added_parent = Some(parent);
                    }
                }
            }
            _ => {}
        }
        if self.rng.chance(15) {
            let scope = Scope {
                columns: vec![Col {
                    sql: name.to_string(),
                    ty,
                }],
                grouped: None,
            };
            let (check, _) = self.check(&scope);
            definition.push_str(&format!(" CHECK ({check})"));
        }
        Some((definition, column, added_parent))
    }

    /// An AFTER trigger on a table that no trigger writes, whose statements
    /// change a table that has no trigger.
    pub(super) fn create_trigger(&mut self) -> (Statement, Effect) {
        let schema = &self.schema;
        let written = |name: &String| schema.triggers.iter().any(|t| t.writes == *name);
        let triggered = |name: &String| schema.triggers.iter().any(|t| t.table == *name);
        let on: Vec<Table> = schema
            .tables
            .iter()
            .filter(|table| !written(&table.name))
            .cloned()
            .collect();
        let targets: Vec<Table> = schema
            .tables
            .iter()
            .filter(|table| !triggered(&table.name))
            .cloned()
            .collect();
        if on.is_empty() {
            return (Statement::plain(self.query(false).sql), Effect::Nothing);
        }
        let table = self.rng.pick(&on).clone();
        let targets: Vec<&Table> = targets
            .iter()
            .filter(|t| {
                t.name != table.name
                    && self.apart(&table.name, &t.name, None)
                    && !(self.has_foreign_keys(&t.name)
                        && self.avoids(Known::TriggerForeignKeyCheck))
            })
            .collect();
        if targets.is_empty() {
            return (Statement::plain(self.query(false).sql), Effect::Nothing);
        }
        let target = (*self.rng.pick(&targets)).clone();
        let (mut event, rows): (String, &[&str]) = match self.rng.below(4) {
            0 => ("INSERT".to_string(), &["NEW"]),
            1 => ("DELETE".to_string(), &["OLD"]),
            2 => ("UPDATE".to_string(), &["NEW", "OLD"]),
            _ => {
                let column = &self.rng.pick(&table.columns).name;
                (format!("UPDATE OF {column}"), &["NEW", "OLD"])
            }
        };
        let kind: &'static str = match event.as_str() {
            "INSERT" => "INSERT",
            "DELETE" => "DELETE",
            _ => "UPDATE",
        };
        let taken = self
            .schema
            .triggers
            .iter()
            .any(|trigger| trigger.table == table.name && trigger.event == kind);
        if taken && self.avoids(Known::TriggerOrder) {
            return (Statement::plain(self.query(false).sql), Effect::Nothing);
        }
        if self.rng.chance(15) && kind == "UPDATE" && table.columns.len() > 1 {
            // Two columns in UPDATE OF.
            let first = &table.columns[0].name;
            let last = &table.columns[table.columns.len() - 1].name;
            event = format!("UPDATE OF {first}, {last}");
        }
        let row = Scope {
            columns: row_scope(&table, rows),
            grouped: None,
        };
        let name = self.fresh("g");
        let mut sql = format!("CREATE TRIGGER {name} AFTER {event} ON {}", table.name);
        if self.rng.chance(40) {
            sql.push_str(" FOR EACH ROW");
        }
        if self.rng.chance(30) {
            sql.push_str(&format!(" WHEN {}", self.condition(1, &row)));
        }
        sql.push_str(" BEGIN ");
        for _ in 0..1 + usize::from(self.rng.chance(35)) {
            let only_insert = kind != "INSERT" && self.avoids(Known::TriggerRowOrder);
            let statement = self.small(|generator| generator.triggered(&target, &row, only_insert));
            sql.push_str(&statement);
            sql.push_str("; ");
        }
        sql.push_str("END");
        let trigger = Trigger {
            name,
            table: table.name,
            writes: target.name,
            event: kind,
        };
        (Statement::plain(sql), Effect::CreateTrigger(trigger))
    }

    /// A statement of a trigger, which changes `target` with what `row` has:
    /// an INSERT if `only_insert`.
    pub(super) fn triggered(&mut self, target: &Table, row: &Scope, only_insert: bool) -> String {
        let mut both = table_scope(target);
        both.columns.extend(row.columns.iter().cloned());
        let given: Vec<usize> = (0..target.columns.len())
            .filter(|&index| !target.columns[index].generated)
            .collect();
        let statement = if only_insert { 0 } else { self.rng.below(4) };
        match statement {
            0 | 1 => {
                let chosen: Vec<usize> = given
                    .iter()
                    .copied()
                    .filter(|&index| Some(index) == target.key || self.rng.chance(60))
                    .collect();
                let chosen = if chosen.is_empty() { given } else { chosen };
                let names: Vec<&str> = chosen
                    .iter()
                    .map(|&index| target.columns[index].name.as_str())
                    .collect();
                let values: Vec<String> = chosen
                    .iter()
                    .map(|&index| {
                        let column = &target.columns[index];
                        let value = match self.rng.below(10) {
                            0..=5 => self.expression(column.ty, 1, row),
                            6..=8 => self.value(target, index),
                            _ => "NULL".to_string(),
                        };
                        if Some(index) == target.key {
                            let key = self.key(column.ty);
                            self.never_null(value, key)
                        } else {
                            value
                        }
                    })
                    .collect();
                format!(
                    "INSERT INTO {} ({}) VALUES ({})",
                    target.name,
                    names.join(", "),
                    values.join(", ")
                )
            }
            2 => {
                let index = *self.rng.pick(&given);
                let column = &target.columns[index];
                let mut value = self.expression(column.ty, 1, &both);
                if Some(index) == target.key {
                    let key = self.key(column.ty);
                    value = self.never_null(value, key);
                }
                let mut sql = format!("UPDATE {} SET {} = {value}", target.name, column.name);
                let one_row = self.avoids(Known::UniqueRowByRow) && target.is_unique(index);
                match target.key {
                    Some(key) if one_row => {
                        let key = &target.columns[key];
                        let value = self.expression(key.ty, 1, row);
                        sql.push_str(&format!(" WHERE {} = {value}", key.name));
                    }
                    None if one_row => {
                        let value = self.literal(column.ty);
                        sql = format!("UPDATE {} SET {} = NULL", target.name, column.name);
                        sql.push_str(&format!(" WHERE {} = {value}", column.name));
                    }
                    _ => sql.push_str(&format!(" WHERE {}", self.condition(1, &both))),
                }
                sql
            }
            _ => format!(
                "DELETE FROM {} WHERE {}",
                target.name,
                self.condition(1, &both)
            ),
        }
    }
}
