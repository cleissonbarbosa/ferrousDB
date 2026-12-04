# Inputs that made a fuzz target fail

Each is the smallest input found that still fails, made with
`cargo fuzz tmin --sanitizer none <target> artifacts/<target>/<file>`, and kept in a
directory named after its target. Run one again with
`cargo fuzz run --sanitizer none <target> reproducers/<target>/<file>`.

Each file has a line here: what it shows, and whether the engine was changed so
that it passes.

| Target | File | What it shows | Fixed |
|---|---|---|---|
| `statements` | `returning-that-fails` | An `INSERT` whose `RETURNING` names a column that is not there told its error after the row was written, and the row stayed: `a statement that failed changed the database`. | Yes. `RETURNING` is computed inside the statement, which is undone when it fails (`tests/returning.rs`). |
| `statements` | `table-made-in-a-transaction` | Inside a transaction that made a table, the integrity check failed with `page accounting mismatch: accounted for 2 pages out of 3`: it counted the pages from the catalog written in the file, which a transaction writes when it commits. | Yes. Inside a transaction the pages are counted from the catalog it has (`tests/integrity.rs`). |
| `sealed_file` | `trigger-with-a-huge-count-of-columns` | A file whose sums are right and whose catalog entry of a trigger says it has more columns than a `Vec` can hold: `Database::from_bytes` panicked with `capacity overflow` in `decode_trigger_meta` (`src/core/engine/paged.rs`), which made room for as many as the file said before it read them. The decoders of tables, indexes and views made room the same way. | Yes. A count larger than the bytes left of its catalog entry is refused as a corrupt database before room is made (unit tests in `src/core/engine/paged.rs`). |

A file whose line says `Yes` is also named in `FIXED` in `src/lib.rs`, and
`cargo test --lib` runs it again as the target does. CI runs those tests, and not the targets.
They run every file of `seeds/` too, through what the targets that start from it check.

The two of `statements` were found on 4 December 2026, in the engine of commit `571bed5`,
which is also the one they were minimized with. The second fails on a seed of the target
itself, `seeds/statements/13-transactions-05`. After the two fixes, with `-rss_limit_mb=4096`
and `ulimit -v 8000000`, `statements` ran its corpus and seeds of 4,762 inputs once and then
442,152 more in four minutes, and found nothing.

The one of `sealed_file` was found the same day, and `571bed5` fails on it too. Until then
the files of `seeds/from_bytes` were of format 1, which the engine refuses, so `from_bytes`
and `sealed_file` started from nothing that is read. With the seeds written again
(`cargo run --example seeds`) and the same limits, two minutes of `from_bytes`, 1,092,358
inputs, found nothing, and `sealed_file` found this one after 127,041. After the fix, with
the same limits, four minutes of `sealed_file`, 875,202 inputs, and two of `from_bytes`,
1,108,791, found nothing.

The runs of 2 December 2026, five minutes of each target and fifteen more of
`statements`, with the same limits, found no panic, no assertion that failed, no timeout of
10 seconds and no run out of memory. Nor did those of 3 December, after `statements` began
to check the integrity of the database after each statement and what a `ROLLBACK` gives
back: its whole corpus of 7,192 inputs once, then five minutes of each target.
