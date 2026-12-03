//! Random statements give the same in FerrousDB as in SQLite.
//!
//! The statements are those of `ferrous_compat::random`, in the part of SQL
//! both read the same way, from a fixed seed. A statement that FerrousDB
//! crashes on, runs where SQLite refuses it, refuses where SQLite runs it
//! (other than on purpose: `random::Refusal`), or answers otherwise, in rows,
//! names, counts, tables, indexes, views, triggers or transaction, fails the
//! test, which prints the seed and the fewest statements that still differ.
//!
//! `FERROUS_TEST_SEED=n` picks another sequence, and `FERROUS_TEST_ROUNDS=n`
//! makes it n times longer. `ferrous-compat random` runs it without stopping
//! at the first difference.

use std::{env, time::Duration};

use ferrous_compat::random::{self, Tally};

const SEED: u64 = 1;
/// Runs from two empty databases, each of `LENGTH` statements.
const EPISODES: usize = 40;
const LENGTH: usize = 150;

fn from_env(name: &str) -> Option<u64> {
    let value = env::var(name).ok()?;
    Some(
        value
            .parse()
            .unwrap_or_else(|_| panic!("{name}={value} is not a number")),
    )
}

#[test]
fn random_statements_give_the_same_in_both() {
    let seed = from_env("FERROUS_TEST_SEED").unwrap_or(SEED);
    let rounds = from_env("FERROUS_TEST_ROUNDS").unwrap_or(1);
    let episodes = usize::try_from(rounds)
        .ok()
        .and_then(|rounds| EPISODES.checked_mul(rounds))
        .filter(|&episodes| episodes > 0)
        .expect("FERROUS_TEST_ROUNDS must give a positive number of episodes");
    let mut tally = Tally::default();
    for episode in 0..episodes {
        if let Some(found) = random::episode(seed, episode, LENGTH, &mut tally) {
            let repro = random::reduce(&found, Duration::from_secs(120));
            let rounds = episode / EPISODES + 1;
            panic!(
                "FERROUS_TEST_SEED={seed} FERROUS_TEST_ROUNDS={rounds} runs this episode \
                 again in this test.\n{repro}\nWhat the run gave until then:\n{tally}\n\
                 Is it known? See random::Known in compat/src/random/generate/mod.rs."
            );
        }
    }
    // The generator has to write mostly what both run, or it tests little.
    assert!(
        tally.ran * 10 >= tally.statements * 7,
        "too few statements ran in both:\n{tally}"
    );
}
