//! INSERT, UPDATE and DELETE.

use super::*;

impl Generator {
    pub(super) fn insert(&mut self) -> (Statement, Effect) {
        let table = self.rng.pick(&self.schema.tables).clone();
        if table.key.is_none() && self.rng.chance(4) {
            let sql = format!("INSERT INTO {} DEFAULT VALUES", table.name);
            return (Statement::plain(sql), Effect::Nothing);
        }
        let given: Vec<usize> = (0..table.columns.len())
            .filter(|&index| !table.columns[index].generated)
            .collect();
        let all = given.len() == table.columns.len() && self.rng.chance(55);
        let chosen: Vec<usize> = if all {
            given
        } else {
            let mut chosen: Vec<usize> = given
                .iter()
                .copied()
                .filter(|&index| Some(index) == table.key || self.rng.chance(50))
                .collect();
            if chosen.is_empty() {
                chosen.push(*self.rng.pick(&given));
            }
            if self.rng.chance(30) {
                chosen.reverse();
            }
            chosen
        };
        let head = if all {
            format!("INSERT INTO {} VALUES ", table.name)
        } else {
            let names: Vec<&str> = chosen
                .iter()
                .map(|&index| table.columns[index].name.as_str())
                .collect();
            format!("INSERT INTO {} ({}) VALUES ", table.name, names.join(", "))
        };
        let count = if self.rng.chance(10) {
            4 + self.rng.below(3)
        } else {
            1 + self.rng.below(3)
        };
        let rows = (0..count)
            .map(|_| {
                let values: Vec<String> = chosen
                    .iter()
                    .map(|&index| self.small(|generator| generator.value(&table, index)))
                    .collect();
                format!("({})", values.join(", "))
            })
            .collect();
        (Statement { head, rows }, Effect::Nothing)
    }

    /// A value for column `index` of a new row of `table`.
    pub(super) fn value(&mut self, table: &Table, index: usize) -> String {
        let column = &table.columns[index];
        if Some(index) == table.key {
            return self.key(column.ty);
        }
        let nulls = if column.not_null { 2 } else { 10 };
        if self.rng.chance(nulls) {
            return "NULL".to_string();
        }
        if column.foreign && self.rng.chance(70) {
            return self.key(column.ty);
        }
        if self.rng.chance(12) {
            return self.expression(column.ty, 1, &Scope::default());
        }
        if column.ty == Ty::Real && self.rng.chance(20) {
            return self.exact(|generator| generator.integer());
        }
        self.literal(column.ty)
    }

    /// A value of a PRIMARY KEY: few, so that rows find each other.
    pub(super) fn key(&mut self, ty: Ty) -> String {
        match ty {
            Ty::Int => self.rng.below(25).to_string(),
            _ => self.literal(ty),
        }
    }

    pub(super) fn update(&mut self) -> (Statement, Effect) {
        let table = self.rng.pick(&self.schema.tables).clone();
        let scope = table_scope(&table);
        let settable: Vec<usize> = (0..table.columns.len())
            .filter(|&index| !table.columns[index].generated)
            .collect();
        let mut targets = vec![*self.rng.pick(&settable)];
        if settable.len() > 1 && self.rng.chance(30) {
            let other = *self.rng.pick(&settable);
            if other != targets[0] {
                targets.push(other);
            }
        }
        let one_row = self.avoids(Known::UniqueRowByRow)
            && targets.iter().any(|&index| table.is_unique(index));
        if one_row && table.key.is_none() {
            targets.retain(|&index| !table.is_unique(index));
            if targets.is_empty() {
                return self.delete();
            }
        }
        let sets: Vec<String> = targets
            .iter()
            .map(|&index| {
                let column = &table.columns[index];
                let value = self.small(|generator| generator.set_value(&table, index, &scope));
                format!("{} = {value}", column.name)
            })
            .collect();
        let mut sql = format!("UPDATE {} SET {}", table.name, sets.join(", "));
        match table.key {
            Some(key) if one_row => {
                let key_column = &table.columns[key];
                let value = self.key(key_column.ty);
                sql.push_str(&format!(" WHERE {} = {value}", key_column.name));
            }
            _ if self.rng.chance(85) => {
                sql.push_str(&format!(" WHERE {}", self.condition(2, &scope)));
            }
            _ => {}
        }
        (Statement::plain(sql), Effect::Nothing)
    }

    pub(super) fn set_value(&mut self, table: &Table, index: usize, scope: &Scope) -> String {
        let column = &table.columns[index];
        if Some(index) != table.key && self.rng.chance(8) {
            return "NULL".to_string();
        }
        if (Some(index) == table.key || column.foreign) && self.rng.chance(60) {
            return self.key(column.ty);
        }
        if self.rng.chance(20) {
            return self.literal(column.ty);
        }
        if column.ty == Ty::Real && self.rng.chance(15) {
            // A small integer, which a REAL holds exactly (Known::InexactReal).
            return self.exact(|generator| generator.integer());
        }
        let value = self.expression(column.ty, 2, scope);
        if Some(index) == table.key {
            let key = self.key(column.ty);
            return self.never_null(value, key);
        }
        value
    }

    pub(super) fn delete(&mut self) -> (Statement, Effect) {
        let table = self.rng.pick(&self.schema.tables).clone();
        let mut sql = format!("DELETE FROM {}", table.name);
        if self.rng.chance(85) {
            let scope = table_scope(&table);
            sql.push_str(&format!(" WHERE {}", self.condition(2, &scope)));
        }
        (Statement::plain(sql), Effect::Nothing)
    }
}
