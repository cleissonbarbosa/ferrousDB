# Inputs that made a fuzz target fail

Each is the smallest input found that still fails, made with
`cargo fuzz tmin --sanitizer none <target> artifacts/<target>/<file>`, and kept in a
directory named after its target. Run one again with
`cargo fuzz run --sanitizer none <target> reproducers/<target>/<file>`.

Each file has a line here: what it shows, and whether the engine was changed so
that it passes.

| Target | File | What it shows | Fixed |
|---|---|---|---|

None yet. The runs of 2 December 2026, five minutes of each target and fifteen more of
`statements`, with `-rss_limit_mb=4096` and `ulimit -v 8000000`, found no panic, no
assertion that failed, no timeout of 10 seconds and no run out of memory. Nor did those of
3 December, after `statements` began to check the integrity of the database after each
statement and what a `ROLLBACK` gives back: its whole corpus of 7,192 inputs once, then five
minutes of each target.
