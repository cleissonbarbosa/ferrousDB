//! What passed of sqllogictest, and why the rest did not.

use std::{collections::BTreeMap, fmt};

use super::{script::Record, Engine, Failure, Kind};
use crate::random::shape;

/// How many reasons the report has.
const REASONS: usize = 25;

/// How many letters of a statement the report has.
const LONGEST: usize = 160;

#[derive(Debug, Clone, Default)]
pub struct Tally {
    pub records: usize,
    pub failed: BTreeMap<Kind, usize>,
}

impl Tally {
    pub fn passed(&self) -> usize {
        self.records - self.failed.values().sum::<usize>()
    }

    /// How many in a hundred passed, rounded down, so that 100 is all.
    pub fn percent(&self) -> String {
        if self.records == 0 {
            return "none".to_string();
        }
        let hundredths = self.passed() as u128 * 10_000 / self.records as u128;
        format!("{}.{:02}%", hundredths / 100, hundredths % 100)
    }

    fn add(&mut self, records: usize, failed: &[(&Record, &Failure)]) {
        self.records += records;
        for (_, failure) in failed {
            *self.failed.entry(failure.kind).or_default() += 1;
        }
    }
}

/// Failures that are likely the same: of a kind, with the same message apart
/// from its names and numbers.
#[derive(Debug, Clone)]
struct Reason {
    count: usize,
    /// The shortest statement that failed so, and where it is.
    sql: String,
    place: String,
}

#[derive(Debug, Clone)]
pub struct Report {
    engine: Engine,
    files: usize,
    pub all: Tally,
    /// By the directory of the files, such as `random/expr`.
    pub groups: BTreeMap<String, Tally>,
    reasons: BTreeMap<(Kind, String), Reason>,
}

impl Report {
    pub fn new(engine: Engine) -> Report {
        Report {
            engine,
            files: 0,
            all: Tally::default(),
            groups: BTreeMap::new(),
            reasons: BTreeMap::new(),
        }
    }

    /// Counts a file that had `records` records.
    pub fn add(&mut self, file: &str, records: usize, failed: &[(&Record, &Failure)]) {
        self.files += 1;
        self.all.add(records, failed);
        let group = self.groups.entry(group(file)).or_default();
        group.add(records, failed);
        for (record, failure) in failed {
            let sql = one_line(&record.sql);
            let place = format!("{file}:{}", record.line);
            let key = (failure.kind, shape(&failure.reason));
            let reason = self.reasons.entry(key).or_insert_with(|| Reason {
                count: 0,
                sql: sql.clone(),
                place: place.clone(),
            });
            reason.count += 1;
            // The order of the files changes from a run to another.
            if (sql.len(), &place) < (reason.sql.len(), &reason.place) {
                reason.sql = sql;
                reason.place = place;
            }
        }
    }

    pub fn is_clean(&self) -> bool {
        self.all.failed.is_empty()
    }
}

/// The first two directories of a file, or its name when it is in none.
fn group(file: &str) -> String {
    let parts: Vec<&str> = file.split('/').collect();
    match parts.as_slice() {
        [directories @ .., _] if !directories.is_empty() => {
            directories[..directories.len().min(2)].join("/")
        }
        _ => file.trim_end_matches(".test").to_string(),
    }
}

/// `sql` in one line, without the spaces it does not need.
pub fn one_line(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(LONGEST) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} passes {} of the {} records of {} files: {}.\n",
            self.engine,
            self.all.passed(),
            self.all.records,
            self.files,
            self.all.percent()
        )?;
        let kinds: Vec<Kind> = Kind::ALL
            .into_iter()
            .filter(|kind| self.all.failed.contains_key(kind))
            .collect();
        for kind in &kinds {
            writeln!(f, "- {}: {}", kind.label(), kind.meaning())?;
        }
        if !kinds.is_empty() {
            writeln!(f)?;
        }
        let names: Vec<&str> = kinds.iter().map(|kind| kind.label()).collect();
        let heading =
            |names: &[&str]| -> String { names.iter().map(|name| format!(" {name} |")).collect() };
        writeln!(f, "| Files | Records | Passed |{}", heading(&names))?;
        writeln!(f, "|---|---:|---:|{}", "---:|".repeat(kinds.len()))?;
        let all = ("**All**".to_string(), &self.all);
        let groups = self
            .groups
            .iter()
            .map(|(name, tally)| (name.clone(), tally));
        for (name, tally) in groups.chain([all]) {
            write!(f, "| {name} | {} | {} |", tally.records, tally.percent())?;
            for kind in &kinds {
                write!(f, " {} |", tally.failed.get(kind).unwrap_or(&0))?;
            }
            writeln!(f)?;
        }
        if self.reasons.is_empty() {
            return Ok(());
        }
        let mut reasons: Vec<_> = self.reasons.iter().collect();
        reasons.sort_by_key(|(key, reason)| (std::cmp::Reverse(reason.count), *key));
        writeln!(f, "\n| Why | Records | The shortest |\n|---|---:|---|")?;
        for ((kind, shape), reason) in reasons.iter().take(REASONS) {
            writeln!(
                f,
                "| {}: {} | {} | `{}`<br>{} |",
                kind.label(),
                escaped(&cut(shape)),
                reason.count,
                escaped(&cut(&reason.sql)),
                reason.place
            )?;
        }
        if let Some(rest) = reasons.get(REASONS..).filter(|rest| !rest.is_empty()) {
            let count: usize = rest.iter().map(|(_, reason)| reason.count).sum();
            writeln!(f, "| {} other reasons | {count} | |", rest.len())?;
        }
        Ok(())
    }
}

/// As a cell of a table takes it.
fn escaped(text: &str) -> String {
    text.replace('|', "\\|")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slt::script::Expected;

    #[test]
    fn files_are_counted_by_their_directory() {
        assert_eq!(group("select1.test"), "select1");
        assert_eq!(group("evidence/in1.test"), "evidence");
        assert_eq!(group("index/between/10/slt_good_0.test"), "index/between");
    }

    #[test]
    fn a_percentage_is_never_rounded_up() {
        let mut tally = Tally {
            records: 100_000,
            ..Tally::default()
        };
        assert_eq!(tally.percent(), "100.00%");
        tally.failed.insert(Kind::Wrong, 1);
        assert_eq!(tally.percent(), "99.99%");
    }

    #[test]
    fn the_same_reason_is_counted_once_with_the_shortest_statement() {
        let record = |line, sql: &str| Record {
            line,
            sql: sql.to_string(),
            expected: Expected::Runs,
        };
        let records = [record(1, "SELECT a\nFROM t1"), record(5, "SELECT b")];
        let failures = ["no 'a' at 8", "no 'b' at 12"].map(|why| Failure::new(Kind::Refused, why));
        let failed: Vec<_> = records.iter().zip(&failures).collect();
        let mut report = Report::new(Engine::Ferrous);
        report.add("index/in/a.test", 4, &failed);
        let text = report.to_string();
        assert!(
            text.contains("passes 2 of the 4 records of 1 files: 50.00%"),
            "{text}"
        );
        assert!(text.contains("| index/in | 4 | 50.00% | 2 |"), "{text}");
        assert!(
            text.contains("| Other error: no '…' at N | 2 | `SELECT b`<br>index/in/a.test:5 |"),
            "{text}"
        );
    }
}
