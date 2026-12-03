//! Expressions and conditions, each of a type both read the same way.

use super::*;

impl Generator {
    /// What `write` gives, if it names a column.
    pub(super) fn naming(&mut self, write: impl FnOnce(&mut Self) -> String) -> Option<String> {
        let (sql, names) = self.names(write);
        (!names.is_empty()).then_some(sql)
    }

    /// What `write` gives, and the columns it names.
    pub(super) fn names(
        &mut self,
        write: impl FnOnce(&mut Self) -> String,
    ) -> (String, Vec<String>) {
        let before = self.named.len();
        let sql = write(self);
        let names = self.named.split_off(before);
        (sql, names)
    }

    /// The type of something in `scope`, mostly.
    pub(super) fn pick_type(&mut self, scope: &Scope) -> Ty {
        let mut types: Vec<Ty> = match &scope.grouped {
            Some(keys) => keys
                .iter()
                .map(|key| key.ty)
                .chain([Ty::Int, Ty::Int, Ty::Real])
                .collect(),
            None => scope.columns.iter().map(|column| column.ty).collect(),
        };
        if types.is_empty() || self.rng.chance(10) {
            types = Ty::ALL.to_vec();
        }
        *self.rng.pick(&types)
    }

    pub(super) fn literal(&mut self, ty: Ty) -> String {
        match ty {
            Ty::Int => self.integer(),
            Ty::Real => {
                let quarters = self.rng.below(81) as i64 - 40;
                if self.rng.chance(5) {
                    format!("{}e-2", quarters * 25)
                } else {
                    format!("{:?}", quarters as f64 / 4.0)
                }
            }
            Ty::Text => quote(self.rng.pick::<&str>(TEXTS)),
            Ty::Blob => self.rng.pick(BLOBS).to_string(),
        }
    }

    /// What `write` gives, with small integers only, while
    /// [`Known::SumAlongTheWay`] is avoided.
    pub(super) fn small(&mut self, write: impl FnOnce(&mut Self) -> String) -> String {
        let small = usize::from(self.avoids(Known::SumAlongTheWay) && !self.big);
        self.small += small;
        let sql = write(self);
        self.small -= small;
        sql
    }

    /// What `write` gives, with small integers only, in any episode, while
    /// [`Known::InexactReal`] is avoided: integers for REAL columns.
    pub(super) fn exact(&mut self, write: impl FnOnce(&mut Self) -> String) -> String {
        let exact = usize::from(self.avoids(Known::InexactReal));
        self.exact += exact;
        let sql = write(self);
        self.exact -= exact;
        sql
    }

    /// A value for a key that is never NULL, while [`Known::NullKey`] is
    /// avoided: what `write` gives, or `key` where that is NULL.
    pub(super) fn never_null(&mut self, value: String, key: String) -> String {
        if !self.avoids(Known::NullKey) {
            return value;
        }
        if value == "NULL" {
            return key;
        }
        let name = self.function("COALESCE");
        format!("{name}({value}, {key})")
    }

    pub(super) fn integer(&mut self) -> String {
        if self.small == 0 && self.exact == 0 && self.rng.chance(4) {
            let big = *self.rng.pick(BIG_INTEGERS);
            if big == SMALLEST && self.avoids(Known::FailureOrder) {
                return (-i64::MAX).to_string();
            }
            big.to_string()
        } else {
            (self.rng.below(26) as i64 - 5).to_string()
        }
    }

    /// A function's name, in capitals or not.
    pub(super) fn function(&mut self, name: &str) -> String {
        if self.rng.chance(30) {
            name.to_lowercase()
        } else {
            name.to_string()
        }
    }

    pub(super) fn leaf(&mut self, ty: Ty, scope: &Scope) -> String {
        if self.typed == 0 && self.rng.chance(4) {
            return "NULL".to_string();
        }
        match &scope.grouped {
            Some(keys) => {
                let keys: Vec<&Col> = keys.iter().filter(|key| key.ty == ty).collect();
                if !keys.is_empty() && self.rng.chance(40) {
                    let key = self.rng.pick(&keys).sql.clone();
                    self.named.push(key.clone());
                    return key;
                }
                if !scope.columns.is_empty() && self.rng.chance(75) {
                    return self.aggregate(ty, scope);
                }
                self.literal(ty)
            }
            None => {
                let columns: Vec<&Col> = scope.columns.iter().filter(|c| c.ty == ty).collect();
                if !columns.is_empty() && self.rng.chance(70) {
                    let column = self.rng.pick(&columns).sql.clone();
                    self.named.push(column.clone());
                    return column;
                }
                self.literal(ty)
            }
        }
    }

    /// An aggregate of type `ty`, of the rows of `scope`.
    pub(super) fn aggregate(&mut self, ty: Ty, scope: &Scope) -> String {
        let rows = scope.rows();
        let distinct = |generator: &mut Self| {
            if generator.rng.chance(15) {
                "DISTINCT "
            } else {
                ""
            }
        };
        let extreme = *self.rng.pick(&["MIN", "MAX"]);
        // No SUM or AVG where columns keep integers of any size.
        let sums = !(self.big && self.avoids(Known::SumAlongTheWay));
        match ty {
            Ty::Int => match self.rng.below(6) {
                0 => self.function("COUNT(*)"),
                1 | 2 => {
                    let counted = self.pick_type(&rows);
                    let distinct = distinct(self);
                    let name = self.function("COUNT");
                    format!("{name}({distinct}{})", self.expression(counted, 1, &rows))
                }
                3 if sums => {
                    let distinct = distinct(self);
                    let name = self.function("SUM");
                    let added = self.small(|generator| generator.expression(Ty::Int, 1, &rows));
                    format!("{name}({distinct}{added})")
                }
                _ => {
                    let name = self.function(extreme);
                    format!("{name}({})", self.expression(Ty::Int, 1, &rows))
                }
            },
            Ty::Real => match self.rng.below(3) {
                0 if sums => {
                    let distinct = distinct(self);
                    let name = self.function("SUM");
                    let added = self.small(|generator| generator.expression(Ty::Real, 1, &rows));
                    format!("{name}({distinct}{added})")
                }
                1 if sums => {
                    let averaged = *self.rng.pick(&[Ty::Int, Ty::Real]);
                    let distinct = distinct(self);
                    let name = self.function("AVG");
                    format!("{name}({distinct}{})", self.expression(averaged, 1, &rows))
                }
                _ => {
                    let name = self.function(extreme);
                    format!("{name}({})", self.expression(Ty::Real, 1, &rows))
                }
            },
            Ty::Text | Ty::Blob => {
                let name = self.function(extreme);
                format!("{name}({})", self.expression(ty, 1, &rows))
            }
        }
    }

    /// An expression of type `ty`, `depth` operators deep at most.
    pub(super) fn expression(&mut self, ty: Ty, depth: u32, scope: &Scope) -> String {
        if depth == 0 || self.rng.chance(45) {
            return self.leaf(ty, scope);
        }
        let below = depth - 1;
        match ty {
            Ty::Int => match self.rng.below(12) {
                0..=3 => {
                    let op = *self.rng.pick(&["+", "-", "*"]);
                    let left = self.expression(Ty::Int, below, scope);
                    let right = self.expression(Ty::Int, below, scope);
                    format!("{} {op} {}", wrap(left), wrap(right))
                }
                4 | 5 => {
                    let op = if self.rng.chance(50) { "/" } else { "%" };
                    let left = self.expression(Ty::Int, below, scope);
                    format!("{} {op} {}", wrap(left), self.rng.pick(INTEGER_DIVISORS))
                }
                6 => format!("-({})", self.expression(Ty::Int, below, scope)),
                7 => {
                    let name = self.function("ABS");
                    format!("{name}({})", self.expression(Ty::Int, below, scope))
                }
                8 => {
                    let measured = *self.rng.pick(&[Ty::Text, Ty::Text, Ty::Blob]);
                    let name = self.function("LENGTH");
                    format!("{name}({})", self.expression(measured, below, scope))
                }
                9 => self.choice(Ty::Int, below, scope),
                10 => self.cast(Ty::Int, below, scope),
                _ => self.leaf(ty, scope),
            },
            Ty::Real => match self.rng.below(10) {
                0..=3 => {
                    let op = *self.rng.pick(&["+", "-", "*"]);
                    let (left, right) = match self.rng.below(3) {
                        0 => (Ty::Real, Ty::Real),
                        1 => (Ty::Real, Ty::Int),
                        _ => (Ty::Int, Ty::Real),
                    };
                    let left = self.expression(left, below, scope);
                    let right = self.expression(right, below, scope);
                    format!("{} {op} {}", wrap(left), wrap(right))
                }
                4 => {
                    let divided = *self.rng.pick(&[Ty::Real, Ty::Int]);
                    let left = self.expression(divided, below, scope);
                    format!("{} / {}", wrap(left), self.rng.pick(REAL_DIVISORS))
                }
                5 => format!("-({})", self.expression(Ty::Real, below, scope)),
                6 => {
                    let name = self.function("ABS");
                    format!("{name}({})", self.expression(Ty::Real, below, scope))
                }
                7 => self.choice(Ty::Real, below, scope),
                8 => self.cast(Ty::Real, below, scope),
                _ if !self.avoids(Known::RealRemainder) => {
                    let left = self.expression(Ty::Real, below, scope);
                    format!("{} % {}", wrap(left), self.rng.pick(INTEGER_DIVISORS))
                }
                _ => self.leaf(ty, scope),
            },
            Ty::Text => match self.rng.below(10) {
                0 | 1 => {
                    let left = self.expression(Ty::Text, below, scope);
                    let right = self.expression(Ty::Text, below, scope);
                    format!("{} || {}", wrap(left), wrap(right))
                }
                2 => {
                    let name = *self.rng.pick(&["LOWER", "UPPER", "TRIM"]);
                    let name = self.function(name);
                    format!("{name}({})", self.expression(Ty::Text, below, scope))
                }
                3 => {
                    let text = self.expression(Ty::Text, below, scope);
                    let start = *self.rng.pick(&["1", "2", "3", "5", "-1", "-2", "-3"]);
                    let name = *self.rng.pick(&["SUBSTR", "SUBSTRING"]);
                    let name = self.function(name);
                    if self.rng.chance(60) {
                        let count = *self.rng.pick(&["0", "1", "2", "3", "8"]);
                        format!("{name}({text}, {start}, {count})")
                    } else {
                        format!("{name}({text}, {start})")
                    }
                }
                4 => {
                    let text = self.expression(Ty::Text, below, scope);
                    let from = quote(self.rng.pick::<&str>(TEXTS));
                    let to = quote(self.rng.pick::<&str>(TEXTS));
                    let name = self.function("REPLACE");
                    format!("{name}({text}, {from}, {to})")
                }
                5 => {
                    let shown = *self.rng.pick(&[Ty::Text, Ty::Blob]);
                    let mut value = self.expression(shown, below, scope);
                    if self.avoids(Known::HexOfNull) {
                        let otherwise = self.literal(shown);
                        let coalesce = self.function("COALESCE");
                        value = format!("{coalesce}({value}, {otherwise})");
                    }
                    let name = self.function("HEX");
                    format!("{name}({value})")
                }
                6 => self.choice(Ty::Text, below, scope),
                7 => self.cast(Ty::Text, below, scope),
                _ => self.leaf(ty, scope),
            },
            Ty::Blob => match self.rng.below(4) {
                0 => self.choice(Ty::Blob, below, scope),
                _ => self.leaf(ty, scope),
            },
        }
    }

    /// COALESCE, NULLIF or CASE, of values of type `ty`.
    pub(super) fn choice(&mut self, ty: Ty, depth: u32, scope: &Scope) -> String {
        // The type of one of the values: an INTEGER among REALs only when
        // MixedNumbers is not avoided.
        let value = |generator: &mut Self| {
            let ty = if ty == Ty::Real
                && !generator.avoids(Known::MixedNumbers)
                && generator.rng.chance(30)
            {
                Ty::Int
            } else {
                ty
            };
            generator.expression(ty, depth, scope)
        };
        match self.rng.below(4) {
            0 => {
                let count = 2 + usize::from(self.rng.chance(30));
                let values: Vec<String> = (0..count).map(|_| value(self)).collect();
                let name = self.function("COALESCE");
                format!("{name}({})", values.join(", "))
            }
            1 => {
                let first = value(self);
                // NULLIF gives its first value, of its own type, in both.
                let second = match ty {
                    Ty::Real if self.rng.chance(30) => self.expression(Ty::Int, depth, scope),
                    Ty::Int if self.rng.chance(30) => self.expression(Ty::Real, depth, scope),
                    _ => value(self),
                };
                let name = self.function("NULLIF");
                format!("{name}({first}, {second})")
            }
            2 => {
                let mut case = "CASE".to_string();
                for _ in 0..1 + usize::from(self.rng.chance(40)) {
                    let when = self.condition(1, scope);
                    case.push_str(&format!(" WHEN {when} THEN {}", value(self)));
                }
                if self.rng.chance(60) {
                    case.push_str(&format!(" ELSE {}", value(self)));
                }
                case.push_str(" END");
                case
            }
            _ => {
                let tested = self.pick_type(scope);
                let mut case = format!("CASE {}", wrap(self.expression(tested, 1, scope)));
                for _ in 0..1 + usize::from(self.rng.chance(40)) {
                    let when = self.literal(tested);
                    case.push_str(&format!(" WHEN {when} THEN {}", value(self)));
                }
                if self.rng.chance(60) {
                    case.push_str(&format!(" ELSE {}", value(self)));
                }
                case.push_str(" END");
                case
            }
        }
    }

    /// A CAST to `ty`, of what both read the same way.
    pub(super) fn cast(&mut self, ty: Ty, depth: u32, scope: &Scope) -> String {
        let integer = *self.rng.pick(&["INTEGER", "INT"]);
        match ty {
            Ty::Int => match self.rng.below(3) {
                0 => format!(
                    "CAST({} AS {integer})",
                    quote(self.rng.pick::<&str>(NUMBER_TEXTS))
                ),
                // A REAL with a fraction is refused, on purpose (CAST does
                // not round): only whole ones are written.
                1 => {
                    let whole = self.rng.below(21) as i64 - 10;
                    format!("CAST({whole}.0 AS {integer})")
                }
                _ => format!(
                    "CAST({} AS {integer})",
                    self.expression(Ty::Int, depth, scope)
                ),
            },
            Ty::Real => match self.rng.below(2) {
                0 => format!("CAST({} AS REAL)", self.expression(Ty::Int, depth, scope)),
                _ => format!(
                    "CAST({} AS REAL)",
                    quote(self.rng.pick::<&str>(NUMBER_TEXTS))
                ),
            },
            Ty::Text => {
                let cast = match self.rng.below(2) {
                    0 => self.expression(Ty::Int, depth, scope),
                    _ if self.avoids(Known::RealAsText) => self.literal(Ty::Real),
                    _ => self.expression(Ty::Real, depth, scope),
                };
                format!("CAST({cast} AS TEXT)")
            }
            Ty::Blob => self.leaf(ty, scope),
        }
    }

    /// A condition, `depth` of AND, OR and NOT deep at most.
    pub(super) fn condition(&mut self, depth: u32, scope: &Scope) -> String {
        if depth == 0 || self.rng.chance(55) {
            return self.test(scope);
        }
        let below = depth - 1;
        match self.rng.below(5) {
            0 | 1 => {
                let left = self.condition(below, scope);
                let right = self.condition(below, scope);
                format!("({left}) AND ({right})")
            }
            2 | 3 => {
                let left = self.condition(below, scope);
                let right = self.condition(below, scope);
                format!("({left}) OR ({right})")
            }
            _ => format!("NOT ({})", self.condition(below, scope)),
        }
    }

    /// A condition without AND, OR or NOT: mostly a column compared with a
    /// value, which an index can answer.
    pub(super) fn test(&mut self, scope: &Scope) -> String {
        let ty = self.pick_type(scope);
        let columns: Vec<Col> = scope
            .columns
            .iter()
            .filter(|column| column.ty == ty)
            .cloned()
            .collect();
        let left = if scope.grouped.is_none() && !columns.is_empty() && self.rng.chance(45) {
            let column = self.rng.pick(&columns).sql.clone();
            self.named.push(column.clone());
            column
        } else if self.rng.chance(40) {
            self.leaf(ty, scope)
        } else {
            self.expression(ty, 1, scope)
        };
        let not = if self.rng.chance(25) { "NOT " } else { "" };
        // A number of the other type, a fourth of the time.
        let other = |generator: &mut Self| match ty {
            Ty::Int if generator.rng.chance(25) => Ty::Real,
            Ty::Real if generator.rng.chance(25) => Ty::Int,
            ty => ty,
        };
        match self.rng.below(12) {
            0..=5 => {
                let ty = other(self);
                let right = if self.rng.chance(60) {
                    self.literal(ty)
                } else {
                    self.expression(ty, 1, scope)
                };
                let op = *self.rng.pick(COMPARISONS);
                format!("{} {op} {}", wrap(left), wrap(right))
            }
            6 | 7 => format!("{} IS {not}NULL", wrap(left)),
            8 | 9 => {
                let values: Vec<String> = (0..1 + self.rng.below(4))
                    .map(|_| match self.rng.below(10) {
                        0 => "NULL".to_string(),
                        1 => {
                            let ty = other(self);
                            self.leaf(ty, scope)
                        }
                        _ => {
                            let ty = other(self);
                            self.literal(ty)
                        }
                    })
                    .collect();
                format!("{} {not}IN ({})", wrap(left), values.join(", "))
            }
            10 => {
                let low = other(self);
                let low = self.literal(low);
                let high = other(self);
                let high = self.literal(high);
                format!("{} {not}BETWEEN {low} AND {high}", wrap(left))
            }
            _ => {
                let right = self.literal(ty);
                let op = *self.rng.pick(COMPARISONS);
                format!("({} {op} {right}) IS {not}NULL", wrap(left))
            }
        }
    }
}
