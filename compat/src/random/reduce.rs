//! A sequence of statements that differs, cut down to the fewest statements,
//! and rows of INSERTs, that still differ the same way: with the same
//! differing values, counts, error or schema, not only the same kind.

use std::{
    fmt,
    time::{Duration, Instant},
};

use super::{shape, twin::SETUP, Found, Statement, Step, Twin};
use crate::{
    compare::{Kind, TableDifference},
    outcome::{Outcome, Rows, Value},
};

/// The fewest statements found that still differ, from two empty databases.
#[derive(Debug, Clone)]
pub struct Repro {
    pub seed: u64,
    pub episode: usize,
    /// How many statements the episode had run when it differed.
    pub found_at: usize,
    pub statements: Vec<Statement>,
    /// What the last one gave.
    pub step: Step,
    /// Whether the time given ran out before nothing more could be cut.
    pub cut_short: bool,
    /// Whether the statements, run again from two empty databases, did not
    /// differ the same way, so that they are those of the episode, uncut.
    pub not_again: bool,
}

impl Repro {
    /// The statements as a script for `ferrous-compat run --twin`, which runs
    /// them as the random runs do. The plain `run` keeps SQLite out of a
    /// savepoint and does not undo there what FerrousDB refused, so it may not
    /// show the same.
    pub fn script(&self) -> String {
        let mut script = format!("{SETUP};\n");
        for statement in &self.statements {
            script.push_str(&format!("{statement};\n"));
        }
        script
    }
}

impl fmt::Display for Repro {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} at statement {} of episode {} of seed {}: run it again with \
             `ferrous-compat random {} {} --length {}`.",
            self.step.kind.label(),
            self.found_at,
            self.episode,
            self.seed,
            self.seed,
            self.episode + 1,
            self.found_at,
        )?;
        let fewest = if self.not_again {
            "It did not differ the same way when run again from two empty databases, \
             so these are all its statements"
        } else if self.cut_short {
            "The fewest statements found in the time given"
        } else {
            "The fewest statements that still differ the same way"
        };
        writeln!(
            f,
            "{fewest}, from two empty databases, for `ferrous-compat run --twin`:\n"
        )?;
        for line in self.script().lines() {
            writeln!(f, "    {line}")?;
        }
        writeln!(f)?;
        writeln!(f, "SQLite:    {}", self.step.sqlite.describe())?;
        writeln!(f, "FerrousDB: {}", self.step.ferrous.describe())?;
        if let Some(note) = &self.step.note {
            writeln!(f, "and {note}")?;
        }
        for table in &self.step.tables {
            writeln!(f, "then {} has", table.name)?;
            writeln!(f, "  in SQLite:    {}", table.sqlite.describe())?;
            writeln!(f, "  in FerrousDB: {}", table.ferrous.describe())?;
        }
        Ok(())
    }
}

/// Cuts what `found` ran down to the fewest statements whose last one is the
/// first finding, with the same [`difference`], and stops cutting after
/// `time`.
pub fn reduce(found: &Found, time: Duration) -> Repro {
    let deadline = Instant::now() + time;
    let target = difference(&found.step);
    let (last, before) = found
        .statements
        .split_last()
        .expect("a finding has a statement");
    let mut cutter = Cutter {
        last: last.clone(),
        target: target.clone(),
        deadline,
        cut_short: false,
    };
    let Some(_) = fails_last(&found.statements, &target) else {
        return Repro {
            seed: found.seed,
            episode: found.episode,
            found_at: found.statements.len(),
            statements: found.statements.clone(),
            step: found.step.clone(),
            cut_short: false,
            not_again: true,
        };
    };
    // A SELECT changes nothing, so those before the last one go first.
    let mut kept: Vec<Statement> = before.to_vec();
    let changes: Vec<Statement> = kept
        .iter()
        .filter(|statement| !statement.head.starts_with("SELECT"))
        .cloned()
        .collect();
    if changes.len() < kept.len() && cutter.differs(&changes).is_some() {
        kept = changes;
    }
    loop {
        let before = kept.len() + kept.iter().map(|s| s.rows.len()).sum::<usize>();
        kept = cutter.fewest(kept);
        kept = cutter.fewer_rows(kept);
        let after = kept.len() + kept.iter().map(|s| s.rows.len()).sum::<usize>();
        if after == before || cutter.cut_short {
            break;
        }
    }
    // The last statement can lose rows too.
    let mut statements = kept;
    statements.push(cutter.last.clone());
    let last_rows = statements.len() - 1;
    for row in (0..statements[last_rows].rows.len()).rev() {
        if statements[last_rows].rows.len() == 1 {
            break;
        }
        let mut candidate = statements.clone();
        candidate[last_rows].rows.remove(row);
        if fails_last(&candidate, &target).is_some() {
            statements = candidate;
        }
    }
    // Every cut was run and kept only if it still differed the same way, and
    // runs are the same each time.
    let step = fails_last(&statements, &target)
        .expect("the statements kept differ the same way when run again");
    Repro {
        seed: found.seed,
        episode: found.episode,
        found_at: found.statements.len(),
        statements,
        step,
        cut_short: cutter.cut_short,
        not_again: false,
    }
}

/// What makes `step` a finding, in words that stay the same while the
/// statements before it are cut, as long as they are what makes it: the
/// error or panic, without its numbers and names; the rows only one of the
/// two gave, or that they came in another order; how many more rows one
/// changed; the rows only one of each table has; and the note.
pub fn difference(step: &Step) -> String {
    let mut parts = vec![step.kind.label().to_string()];
    match step.kind {
        Kind::Crashed | Kind::Stricter | Kind::Unsupported => {
            parts.push(shape(&step.ferrous.describe()));
        }
        Kind::Looser => parts.push(shape(&step.sqlite.describe())),
        _ => {
            let outcomes = outcome_difference(&step.sqlite, &step.ferrous);
            if !outcomes.is_empty() {
                parts.push(outcomes);
            }
        }
    }
    if let Some(note) = &step.note {
        parts.push(note.clone());
    }
    for TableDifference {
        name,
        sqlite,
        ferrous,
    } in &step.tables
    {
        parts.push(format!("{name}: {}", outcome_difference(sqlite, ferrous)));
    }
    parts.join("; ")
}

/// How two outcomes differ, or nothing if they do not.
fn outcome_difference(sqlite: &Outcome, ferrous: &Outcome) -> String {
    match (sqlite, ferrous) {
        (Outcome::Rows(a), Outcome::Rows(b)) => rows_difference(a, b),
        (Outcome::Ran { changed: Some(a) }, Outcome::Ran { changed: Some(b) }) if a != b => {
            format!("FerrousDB changed {:+} rows", *b as i64 - *a as i64)
        }
        (Outcome::Ran { .. }, Outcome::Ran { .. }) => String::new(),
        (Outcome::Error(a), Outcome::Error(b)) => {
            format!("errors: {} / {}", shape(a), shape(b))
        }
        (a, b) => format!("{} / {}", shape(&a.describe()), shape(&b.describe())),
    }
}

/// The column names and rows that differ, or `order` when both have the same
/// rows in another order.
fn rows_difference(sqlite: &Rows, ferrous: &Rows) -> String {
    let names = if sqlite.same_names(ferrous) {
        String::new()
    } else {
        format!("columns: {:?} / {:?}", sqlite.columns, ferrous.columns)
    };
    if sqlite.columns.len() != ferrous.columns.len() {
        return names;
    }
    let same = |a: &Vec<Value>, b: &Vec<Value>| {
        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.same(b))
    };
    let mut only_ferrous: Vec<&Vec<Value>> = ferrous.rows.iter().collect();
    let mut only_sqlite = Vec::new();
    for row in &sqlite.rows {
        match only_ferrous.iter().position(|other| same(row, other)) {
            Some(place) => {
                only_ferrous.remove(place);
            }
            None => only_sqlite.push(row),
        }
    }
    let values = if only_sqlite.is_empty() && only_ferrous.is_empty() {
        if sqlite.same_values(ferrous) {
            String::new()
        } else {
            "order".to_string()
        }
    } else {
        format!("only in SQLite {only_sqlite:?}, only in FerrousDB {only_ferrous:?}")
    };
    match (names.is_empty(), values.is_empty()) {
        (true, _) => values,
        (_, true) => names,
        _ => format!("{names}; {values}"),
    }
}

/// Runs `statements` from two empty databases, and gives the step of the
/// last one if it is the first finding, and differs as `target` says.
fn fails_last(statements: &[Statement], target: &str) -> Option<Step> {
    let mut twin = Twin::new();
    let count = statements.len();
    for (index, statement) in statements.iter().enumerate() {
        let step = twin.run(&statement.sql());
        if step.is_finding() {
            return (index + 1 == count && difference(&step) == target).then_some(step);
        }
    }
    None
}

struct Cutter {
    last: Statement,
    /// The [`difference`] that has to be kept.
    target: String,
    deadline: Instant,
    cut_short: bool,
}

impl Cutter {
    /// Whether `before`, then the last statement, still differ.
    fn differs(&mut self, before: &[Statement]) -> Option<Step> {
        if Instant::now() > self.deadline {
            self.cut_short = true;
            return None;
        }
        let mut statements = before.to_vec();
        statements.push(self.last.clone());
        fails_last(&statements, &self.target)
    }

    /// Delta debugging: drops ever smaller runs of statements while the rest
    /// still differs.
    fn fewest(&mut self, mut kept: Vec<Statement>) -> Vec<Statement> {
        let mut parts = 2;
        while !kept.is_empty() && !self.cut_short {
            let size = kept.len().div_ceil(parts);
            let mut cut = false;
            let mut start = 0;
            while start < kept.len() {
                let end = (start + size).min(kept.len());
                let rest: Vec<Statement> =
                    kept[..start].iter().chain(&kept[end..]).cloned().collect();
                if self.differs(&rest).is_some() {
                    kept = rest;
                    cut = true;
                    break;
                }
                start = end;
            }
            if cut {
                parts = (parts - 1).max(2);
            } else if size == 1 {
                break;
            } else {
                parts = (parts * 2).min(kept.len());
            }
        }
        kept
    }

    /// Drops the rows of INSERTs one by one while the rest still differs.
    fn fewer_rows(&mut self, mut kept: Vec<Statement>) -> Vec<Statement> {
        for index in 0..kept.len() {
            let mut row = kept[index].rows.len();
            while row > 0 && kept[index].rows.len() > 1 && !self.cut_short {
                row -= 1;
                let mut candidate = kept.clone();
                candidate[index].rows.remove(row);
                if self.differs(&candidate).is_some() {
                    kept = candidate;
                }
            }
        }
        kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(sql: &str) -> Statement {
        Statement {
            head: sql.to_string(),
            rows: Vec::new(),
        }
    }

    #[test]
    fn a_difference_is_cut_down_to_what_makes_it() {
        let mut statements = vec![
            plain("CREATE TABLE t (a TEXT, n INTEGER)"),
            plain("CREATE TABLE u (b INTEGER)"),
            Statement {
                head: "INSERT INTO t VALUES ".to_string(),
                rows: vec!["('x', 1)".into(), "('Ab', 2)".into(), "('y', 3)".into()],
            },
            plain("INSERT INTO u VALUES (1)"),
            plain("SELECT n AS c0 FROM t"),
            plain("UPDATE u SET b = 2"),
        ];
        // LIKE ignores case in SQLite, and not in FerrousDB.
        statements.push(plain("SELECT n AS c0 FROM t WHERE a LIKE 'ab'"));
        let mut twin = Twin::new();
        let steps: Vec<Step> = statements.iter().map(|s| twin.run(&s.sql())).collect();
        let found = Found {
            seed: 1,
            episode: 0,
            statements,
            step: steps.last().unwrap().clone(),
        };
        assert_eq!(found.step.kind, Kind::Different);
        let repro = reduce(&found, Duration::from_secs(60));
        let sql: Vec<String> = repro.statements.iter().map(Statement::sql).collect();
        assert_eq!(
            sql,
            [
                "CREATE TABLE t (a TEXT, n INTEGER)",
                "INSERT INTO t VALUES ('Ab', 2)",
                "SELECT n AS c0 FROM t WHERE a LIKE 'ab'",
            ]
        );
        assert!(!repro.cut_short && !repro.not_again);
        assert!(repro
            .to_string()
            .contains("ferrous-compat random 1 1 --length 7"));
    }

    #[test]
    fn two_differences_are_not_cut_down_to_one() {
        // A row for which LIKE differs, and one for which it does not: `%` of a
        // REAL differs for both. Dropping either row would leave a difference
        // of another kind than the one found.
        let statements = vec![
            plain("CREATE TABLE t (a TEXT, n REAL)"),
            plain("CREATE TABLE u (b INTEGER)"),
            Statement {
                head: "INSERT INTO t VALUES ".to_string(),
                rows: vec!["('Ab', 5.5)".into(), "('x', 5.5)".into()],
            },
            plain("SELECT (a LIKE 'ab') AS c0, n % 2 AS c1 FROM t"),
        ];
        let mut twin = Twin::new();
        let steps: Vec<Step> = statements.iter().map(|s| twin.run(&s.sql())).collect();
        let found = Found {
            seed: 1,
            episode: 0,
            statements,
            step: steps.last().unwrap().clone(),
        };
        let repro = reduce(&found, Duration::from_secs(60));
        let sql: Vec<String> = repro.statements.iter().map(Statement::sql).collect();
        assert_eq!(
            sql,
            [
                "CREATE TABLE t (a TEXT, n REAL)",
                "INSERT INTO t VALUES ('Ab', 5.5), ('x', 5.5)",
                "SELECT (a LIKE 'ab') AS c0, n % 2 AS c1 FROM t",
            ]
        );
        assert_eq!(difference(&repro.step), difference(&found.step));
    }

    #[test]
    fn different_result_names_have_different_signatures() {
        let rows = |name: &str| Rows {
            columns: vec![name.to_owned()],
            rows: vec![vec![Value::Integer(1)]],
        };
        let sqlite = rows("id");
        assert_ne!(
            rows_difference(&sqlite, &rows("key")),
            rows_difference(&sqlite, &rows("number"))
        );
    }
}
