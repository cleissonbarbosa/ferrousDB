//! SELECT, and what it reads.

use super::*;

impl Generator {
    /// A SELECT. For a view, it is ` AS SELECT ...` or ` (c0, ...) AS SELECT
    /// ...`, its items are never conditions, and it is ordered only with a
    /// LIMIT.
    pub(super) fn query(&mut self, for_view: bool) -> Query {
        let sources = self.sources();
        let single = sources.len() == 1;
        let mut columns = Vec::new();
        for (index, source) in sources.iter().enumerate() {
            for (name, ty) in &source.columns {
                let sql = if single {
                    name.clone()
                } else {
                    format!("x{index}.{name}")
                };
                columns.push(Col { sql, ty: *ty });
            }
        }
        let scope = Scope {
            columns,
            grouped: None,
        };
        let (from, mut joined) = self.from(&sources);
        let filters = if sources.is_empty() { 15 } else { 65 };
        if self.rng.chance(filters) {
            let condition = self.condition(2, &scope);
            match joined.as_slice() {
                [] => joined.push(condition),
                // Before what says how the tables go together, or after it.
                more => {
                    let at = self.rng.below(more.len() + 1);
                    joined.insert(at, format!("({condition})"));
                }
            }
        }
        let filter = match joined.as_slice() {
            [] => String::new(),
            parts => format!(" WHERE {}", parts.join(" AND ")),
        };

        // The items, each with its type, and GROUP BY and HAVING.
        let mut items: Vec<(String, Ty)> = Vec::new();
        let mut star = false;
        let mut grouping = String::new();
        let mut one_row = false;
        let shape = if sources.is_empty() {
            100
        } else {
            self.rng.below(100)
        };
        match shape {
            0..=21 => {
                let mut keys = Vec::new();
                for _ in 0..1 + usize::from(self.rng.chance(35)) {
                    let key = if self.rng.chance(70) {
                        Some(self.rng.pick(&scope.columns).clone())
                    } else {
                        let ty = self.pick_type(&scope);
                        self.naming(|generator| generator.expression(ty, 1, &scope))
                            .map(|sql| Col { sql, ty })
                    };
                    if let Some(key) = key {
                        if keys.iter().all(|other: &Col| other.sql != key.sql) {
                            keys.push(key);
                        }
                    }
                }
                if keys.is_empty() {
                    keys.push(scope.columns[0].clone());
                }
                let grouped = Scope {
                    columns: scope.columns.clone(),
                    grouped: Some(keys.clone()),
                };
                for _ in 0..1 + self.rng.below(3) {
                    if self.rng.chance(45) {
                        let key = self.rng.pick(&keys).clone();
                        items.push((key.sql, key.ty));
                    } else {
                        let ty = self.pick_type(&grouped);
                        items.push((self.item(ty, 1, &grouped), ty));
                    }
                }
                // A key that is an item can be named by its place.
                let keys: Vec<String> = keys
                    .iter()
                    .map(
                        |key| match items.iter().position(|(sql, _)| *sql == key.sql) {
                            Some(place) if self.rng.chance(20) => (place + 1).to_string(),
                            _ => key.sql.clone(),
                        },
                    )
                    .collect();
                grouping = format!(" GROUP BY {}", keys.join(", "));
                if self.rng.chance(40) {
                    grouping.push_str(&format!(" HAVING {}", self.condition(1, &grouped)));
                }
            }
            22..=31 => {
                one_row = true;
                let aggregates = Scope {
                    columns: scope.columns.clone(),
                    grouped: Some(Vec::new()),
                };
                for _ in 0..1 + self.rng.below(3) {
                    let ty = self.pick_type(&aggregates);
                    items.push((self.item(ty, 1, &aggregates), ty));
                }
            }
            _ if single && self.rng.chance(10) => {
                star = true;
                items = sources[0].columns.clone();
            }
            _ => {
                for _ in 0..1 + self.rng.below(4) {
                    if !for_view && self.rng.chance(8) {
                        // A condition is a BOOLEAN in FerrousDB, which no
                        // other value compares with: never in a view.
                        items.push((format!("({})", self.condition(1, &scope)), Ty::Int));
                    } else {
                        let ty = self.pick_type(&scope);
                        let depth = if sources.is_empty() { 3 } else { 2 };
                        items.push((self.item(ty, depth, &scope), ty));
                    }
                }
            }
        }

        let names: Vec<String> = if star {
            items.iter().map(|(name, _)| name.clone()).collect()
        } else {
            (0..items.len()).map(|index| format!("c{index}")).collect()
        };
        let listed = for_view && !star && self.rng.chance(25);
        let list = if star {
            "*".to_string()
        } else if listed {
            let exprs: Vec<&str> = items.iter().map(|(sql, _)| sql.as_str()).collect();
            exprs.join(", ")
        } else {
            let named: Vec<String> = items
                .iter()
                .zip(&names)
                .map(|((sql, _), name)| format!("{sql} AS {name}"))
                .collect();
            named.join(", ")
        };
        let distinct = if self.rng.chance(12) { "DISTINCT " } else { "" };

        let ordered = !one_row && self.rng.chance(if for_view { 10 } else { 65 });
        let mut order = String::new();
        if ordered {
            let mut places: Vec<usize> = (1..=names.len()).collect();
            for index in (1..places.len()).rev() {
                places.swap(index, self.rng.below(index + 1));
            }
            let keys: Vec<String> = places
                .iter()
                .map(|place| {
                    // Without AS, a name is not the item's (see OrderByOwnName).
                    let aliased = !star && !(listed && self.avoids(Known::OrderByOwnName));
                    let mut key = if aliased && self.rng.chance(25) {
                        names[place - 1].clone()
                    } else {
                        place.to_string()
                    };
                    key.push_str(self.rng.pick::<&str>(&["", "", " ASC", " DESC", " DESC"]));
                    if self.rng.chance(15) {
                        key.push_str(self.rng.pick::<&str>(&[" NULLS FIRST", " NULLS LAST"]));
                    }
                    key
                })
                .collect();
            order = format!(" ORDER BY {}", keys.join(", "));
        }
        let limited =
            (ordered && (for_view || self.rng.chance(35))) || (one_row && self.rng.chance(15));
        if limited {
            order.push_str(&format!(" LIMIT {}", self.rng.below(6)));
            if self.rng.chance(40) {
                order.push_str(&format!(" OFFSET {}", self.rng.below(4)));
            }
        }

        let select = format!("SELECT {distinct}{list}{from}{filter}{grouping}{order}");
        let sql = if !for_view {
            select
        } else if listed {
            format!(" ({}) AS {select}", names.join(", "))
        } else {
            format!(" AS {select}")
        };
        Query {
            sql,
            columns: names
                .into_iter()
                .zip(items.iter().map(|(_, ty)| *ty))
                .collect(),
            reads: sources.into_iter().map(|source| source.name).collect(),
        }
    }

    /// An item of a SELECT: an expression that is not only NULL, whose type
    /// both would not know.
    pub(super) fn item(&mut self, ty: Ty, depth: u32, scope: &Scope) -> String {
        for _ in 0..5 {
            let item = self.expression(ty, depth, scope);
            if item != "NULL" {
                return item;
            }
        }
        self.literal(ty)
    }

    /// What a FROM reads: no table, or up to three tables and views.
    pub(super) fn sources(&mut self) -> Vec<Source> {
        if self.schema.tables.is_empty() {
            return Vec::new();
        }
        let count = match self.rng.below(100) {
            0..=4 => 0,
            5..=64 => 1,
            65..=91 => 2,
            _ => 3,
        };
        (0..count)
            .map(|_| {
                if !self.schema.views.is_empty() && self.rng.chance(25) {
                    let view = self.rng.pick(&self.schema.views);
                    Source {
                        name: view.name.clone(),
                        columns: view.columns.clone(),
                    }
                } else {
                    let table = self.rng.pick(&self.schema.tables);
                    Source {
                        name: table.name.clone(),
                        columns: table
                            .columns
                            .iter()
                            .map(|column| (column.name.clone(), column.ty))
                            .collect(),
                    }
                }
            })
            .collect()
    }

    /// The FROM, and what the WHERE has to say of the tables that have a comma
    /// before them, which is what an ON would.
    pub(super) fn from(&mut self, sources: &[Source]) -> (String, Vec<String>) {
        let mut conditions = Vec::new();
        let from = match sources {
            [] => String::new(),
            [only] => format!(" FROM {}", only.name),
            [first, rest @ ..] => {
                let mut from = format!("{} AS x0", first.name);
                for (offset, source) in rest.iter().enumerate() {
                    let joined = offset + 1;
                    if self.rng.chance(35) {
                        from.push_str(&format!(", {} AS x{joined}", source.name));
                        if self.rng.chance(85) {
                            conditions.push(format!("({})", self.on(sources, joined)));
                        }
                        continue;
                    }
                    if self.rng.chance(10) {
                        from.push_str(&format!(" CROSS JOIN {} AS x{joined}", source.name));
                        continue;
                    }
                    let join = if self.rng.chance(45) {
                        "LEFT JOIN"
                    } else {
                        "JOIN"
                    };
                    let on = self.on(sources, joined);
                    from.push_str(&format!(" {join} {} AS x{joined} ON {on}", source.name));
                }
                // Brackets around all of it change nothing.
                match !from.contains(", ") && self.rng.chance(10) {
                    true => format!(" FROM ({from})"),
                    false => format!(" FROM {from}"),
                }
            }
        };
        (from, conditions)
    }

    /// The condition that joins `sources[joined]` to those before it: mostly
    /// that a column of it is equal to one of them.
    pub(super) fn on(&mut self, sources: &[Source], joined: usize) -> String {
        let visible = Scope {
            columns: sources[..=joined]
                .iter()
                .enumerate()
                .flat_map(|(index, source)| {
                    source.columns.iter().map(move |(name, ty)| Col {
                        sql: format!("x{index}.{name}"),
                        ty: *ty,
                    })
                })
                .collect(),
            grouped: None,
        };
        let mut pairs = Vec::new();
        for (name, ty) in &sources[joined].columns {
            for (index, source) in sources[..joined].iter().enumerate() {
                for (other, other_ty) in &source.columns {
                    if ty.compares_with(*other_ty) {
                        pairs.push(format!("x{joined}.{name} = x{index}.{other}"));
                    }
                }
            }
        }
        if pairs.is_empty() || self.rng.chance(20) {
            return self.condition(1, &visible);
        }
        let equal = self.rng.pick(&pairs).clone();
        if self.rng.chance(30) {
            format!("({equal}) AND ({})", self.condition(1, &visible))
        } else {
            equal
        }
    }
}
