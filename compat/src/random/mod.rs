//! Random statements, run in SQLite and in FerrousDB to find where they part.
//!
//! - [`generate`] writes statements in the part of SQL that both read the same
//!   way, from a seed, and keeps a model of the tables, views and indexes they
//!   make.
//! - [`twin`] runs each statement in both and compares what they give, the
//!   tables after it and whether a transaction is open. What FerrousDB refuses
//!   and SQLite runs is undone in SQLite, so the two go on from the same tables.
//! - [`reduce`] cuts a sequence that differs down to the fewest statements that
//!   still do.
//!
//! A run is a number of episodes, each from two empty databases, so that what
//! one finds is never more than an episode long.

mod generate;
mod reduce;
mod refusal;
mod twin;

use std::{
    collections::BTreeMap,
    fmt,
    panic::{self, AssertUnwindSafe},
};

pub use generate::{Known, Statement, AVOIDED};
pub use reduce::{difference, reduce, Repro};
pub use refusal::Refusal;
pub use twin::{ferrous_schema, sqlite_schema, Step, Twin};

use crate::compare::Kind;

/// Numbers that look random and are the same for the same seed (SplitMix64).
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    pub fn number(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number from 0 to `limit - 1`.
    pub fn below(&mut self, limit: usize) -> usize {
        (self.number() % limit as u64) as usize
    }

    /// True `percent` times in a hundred.
    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// The seed of episode `episode` of a run with `seed`.
pub fn episode_seed(seed: u64, episode: usize) -> u64 {
    Rng::new(seed ^ (episode as u64).wrapping_mul(0x2545_f491_4f6c_dd1d)).number()
}

/// A statement whose verdict is a finding, with those before it in its
/// episode.
#[derive(Debug, Clone)]
pub struct Found {
    pub seed: u64,
    pub episode: usize,
    /// From the first statement of the episode to the one that differs.
    pub statements: Vec<Statement>,
    pub step: Step,
}

/// What a run gave, statement by statement.
#[derive(Debug, Clone, Default)]
pub struct Tally {
    pub statements: usize,
    /// Statements that both ran.
    pub ran: usize,
    /// Statements that both refused.
    pub refused: usize,
    pub kinds: BTreeMap<Kind, usize>,
    /// The findings, by kind.
    pub findings: BTreeMap<Kind, usize>,
    /// The refusals that FerrousDB makes on purpose, which are no findings,
    /// with how many times and a statement that got each.
    pub refusals: BTreeMap<Refusal, (usize, String)>,
    /// What FerrousDB said when it refused what SQLite ran, other than on
    /// purpose, without its numbers and names, with how many times and a
    /// statement that got it. Each is a finding.
    pub stricter: BTreeMap<String, (usize, String)>,
}

impl Tally {
    fn add(&mut self, sql: &str, step: &Step) {
        self.statements += 1;
        *self.kinds.entry(step.kind).or_default() += 1;
        match (step.sqlite.is_error(), step.ferrous.is_error()) {
            (false, false) => self.ran += 1,
            (true, true) => self.refused += 1,
            _ => {}
        }
        if step.is_finding() {
            *self.findings.entry(step.kind).or_default() += 1;
        }
        match (step.kind, step.refusal) {
            (_, Some(refusal)) => {
                let entry = self
                    .refusals
                    .entry(refusal)
                    .or_insert_with(|| (0, sql.to_string()));
                entry.0 += 1;
            }
            (Kind::Stricter | Kind::Unsupported, None) => {
                let entry = self
                    .stricter
                    .entry(shape(&step.ferrous.describe()))
                    .or_insert_with(|| (0, sql.to_string()));
                entry.0 += 1;
            }
            _ => {}
        }
    }
}

impl fmt::Display for Tally {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} statements: {} ran in both, {} refused by both",
            self.statements, self.ran, self.refused
        )?;
        for (kind, count) in &self.kinds {
            writeln!(f, "  {:<14} {count}", kind.label())?;
        }
        let findings: usize = self.findings.values().sum();
        writeln!(f, "{findings} findings")?;
        for (kind, count) in &self.findings {
            writeln!(f, "  {:<14} {count}", kind.label())?;
        }
        if !self.refusals.is_empty() {
            writeln!(f, "What FerrousDB refused on purpose, and SQLite ran:")?;
            for (refusal, (count, example)) in &self.refusals {
                writeln!(f, "  {count:>5}  {refusal}")?;
                writeln!(f, "         {example}")?;
            }
        }
        if !self.stricter.is_empty() {
            writeln!(
                f,
                "What else FerrousDB refused and SQLite ran, each a finding:"
            )?;
            let mut refusals: Vec<_> = self.stricter.iter().collect();
            refusals.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0.cmp(b.0)));
            for (message, (count, example)) in refusals {
                writeln!(f, "  {count:>5}  {message}")?;
                writeln!(f, "         {example}")?;
            }
        }
        Ok(())
    }
}

/// A message without what changes from one statement to the next: numbers
/// and what is in quotes.
pub fn shape(message: &str) -> String {
    let mut shaped = String::new();
    let mut chars = message.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                for inside in chars.by_ref() {
                    if inside == c {
                        break;
                    }
                }
                shaped.push(c);
                shaped.push('…');
                shaped.push(c);
            }
            c if c.is_ascii_digit() => {
                while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
                    chars.next();
                }
                shaped.push('N');
            }
            c => shaped.push(c),
        }
    }
    shaped
}

/// Runs episode `episode` of a run with `seed`: `length` statements from two
/// empty databases, up to the first one that is a finding.
pub fn episode(seed: u64, episode: usize, length: usize, tally: &mut Tally) -> Option<Found> {
    run_episode(seed, episode, length, tally, |_, _| {})
}

/// [`episode`], which calls `each` with every statement and what it gave.
pub fn run_episode(
    seed: u64,
    episode: usize,
    length: usize,
    tally: &mut Tally,
    mut each: impl FnMut(&str, &Step),
) -> Option<Found> {
    let mut generator = generate::Generator::new(episode_seed(seed, episode));
    let mut twin = Twin::new();
    let mut statements = Vec::new();
    for number in 1..=length {
        // A panic of the generator or of SQLite's side is the harness's, and
        // says where to find it again.
        let run = panic::catch_unwind(AssertUnwindSafe(|| {
            let (statement, effect) = generator.next_statement();
            let step = twin.run(&statement.sql());
            (statement, effect, step)
        }));
        let (statement, effect, step) = run.unwrap_or_else(|panic| {
            panic!(
                "the harness panicked at statement {number} of episode {episode} of seed \
                 {seed} (`ferrous-compat random {seed} {} --length {length}`): {}",
                episode + 1,
                panic_message(panic.as_ref())
            )
        });
        let sql = statement.sql();
        tally.add(&sql, &step);
        each(&sql, &step);
        statements.push(statement);
        if step.is_finding() {
            return Some(Found {
                seed,
                episode,
                statements,
                step,
            });
        }
        if !step.sqlite.is_error() && !step.ferrous.is_error() {
            generator.ran(effect);
        }
    }
    None
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        text.to_string()
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text.clone()
    } else {
        "no message".to_string()
    }
}

/// What a cut-down finding is about, in a few words, to tell those that are
/// likely the same: its kind, the statement that differs and what it has, and
/// what came before it.
pub fn fingerprint(repro: &Repro) -> String {
    const FEATURES: &[&str] = &[
        "LEFT JOIN",
        "CROSS JOIN",
        " JOIN ",
        "GROUP BY",
        "HAVING",
        "DISTINCT",
        "ORDER BY",
        "LIMIT",
        "OFFSET",
        "CASE",
        "COALESCE",
        "NULLIF",
        "SUBSTR",
        "REPLACE",
        "CAST",
        "ABS(",
        "LENGTH",
        "HEX",
        "TRIM",
        "LOWER",
        "UPPER",
        " % ",
        " / ",
        "||",
        " IN (",
        "BETWEEN",
        " IS NULL",
        " IS NOT NULL",
        "COUNT",
        "SUM(",
        "AVG(",
        "MIN(",
        "MAX(",
    ];
    let Some((last, before)) = repro.statements.split_last() else {
        return repro.step.kind.label().to_string();
    };
    let sql = last.sql().to_uppercase();
    let first = sql.split_whitespace().next().unwrap_or("").to_string();
    let mut words = vec![repro.step.kind.label().to_string(), first];
    words.extend(
        FEATURES
            .iter()
            .filter(|feature| sql.contains(*feature))
            .map(|feature| feature.trim().to_string()),
    );
    let earlier = before
        .iter()
        .map(|s| s.sql().to_uppercase())
        .collect::<Vec<_>>();
    for (word, shown) in [
        ("CREATE INDEX", "after an index"),
        ("CREATE VIEW", "after a view"),
        ("BEGIN", "in a transaction"),
        ("REFERENCES", "with a foreign key"),
    ] {
        if earlier.iter().any(|s| s.contains(word)) || sql.contains(word) {
            words.push(shown.to_string());
        }
    }
    if repro.step.note.is_some() {
        words.push("note".to_string());
    }
    if !repro.step.tables.is_empty() {
        words.push("tables".to_string());
    }
    words.join(", ")
}
