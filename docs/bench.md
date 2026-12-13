# FerrousDB next to SQLite, timed

<!-- Written by compat/tools/bench_page.py, which the Benchmark workflow runs. -->

SQLite 3.54.1 and FerrousDB from this checkout, with files in /home/runner/work/_temp. Each time is the median of 21 runs; the load is the median of 3.

SQLite runs with its defaults, a rollback journal and `synchronous = FULL`, and with foreign keys on. FerrousDB commits through its write-ahead log. What each operation does is in [`compat/src/bench.rs`](../compat/src/bench.rs).

Measured on 2026-12-13 at commit 14ea87f, on a GitHub runner: INTEL XEON PLATINUM 8573C, 4 cores.

What it printed is in [the run](https://github.com/cleissonbarbosa/ferrousDB/actions/runs/49127564766) that wrote this page.

| Operation | Orders | SQLite | FerrousDB | FerrousDB / SQLite |
|---|---:|---:|---:|---:|
| Load the rows, in one transaction | 1,000 | 3.3 ms | 3.2 ms | 1.0× |
| SELECT one row by its key | 1,000 | 3.9 µs | 1.2 µs | 0.3× |
| SELECT the rows of an indexed value | 1,000 | 7.4 µs | 3.7 µs | 0.5× |
| COUNT the rows in a range | 1,000 | 35 µs | 30 µs | 0.9× |
| ORDER BY, LIMIT 10 | 1,000 | 55 µs | 37 µs | 0.7× |
| GROUP BY | 1,000 | 180 µs | 118 µs | 0.7× |
| JOIN and GROUP BY | 1,000 | 259 µs | 195 µs | 0.8× |
| INSERT one row, outside a transaction | 1,000 | 1.4 ms | 180 µs | 0.1× |
| UPDATE one row by its key, outside a transaction | 1,000 | 1.4 ms | 159 µs | 0.1× |
| DELETE one row by its key, outside a transaction | 1,000 | 1.4 ms | 170 µs | 0.1× |
| Open the file and count the rows | 1,000 | 53 µs | 71 µs | 1.3× |
| Load the rows, in one transaction | 10,000 | 13.9 ms | 8.9 ms | 0.6× |
| SELECT one row by its key | 10,000 | 4.5 µs | 2.2 µs | 0.5× |
| SELECT the rows of an indexed value | 10,000 | 10 µs | 6.8 µs | 0.7× |
| COUNT the rows in a range | 10,000 | 299 µs | 281 µs | 0.9× |
| ORDER BY, LIMIT 10 | 10,000 | 414 µs | 267 µs | 0.6× |
| GROUP BY | 10,000 | 1.9 ms | 1.1 ms | 0.6× |
| JOIN and GROUP BY | 10,000 | 3.5 ms | 1.8 ms | 0.5× |
| INSERT one row, outside a transaction | 10,000 | 1.4 ms | 173 µs | 0.1× |
| UPDATE one row by its key, outside a transaction | 10,000 | 1.3 ms | 157 µs | 0.1× |
| DELETE one row by its key, outside a transaction | 10,000 | 1.4 ms | 172 µs | 0.1× |
| Open the file and count the rows | 10,000 | 61 µs | 68 µs | 1.1× |
| Load the rows, in one transaction | 100,000 | 138.9 ms | 88.6 ms | 0.6× |
| SELECT one row by its key | 100,000 | 5.3 µs | 2.8 µs | 0.5× |
| SELECT the rows of an indexed value | 100,000 | 22 µs | 20 µs | 0.9× |
| COUNT the rows in a range | 100,000 | 3.5 ms | 3.0 ms | 0.8× |
| ORDER BY, LIMIT 10 | 100,000 | 4.6 ms | 2.6 ms | 0.6× |
| GROUP BY | 100,000 | 25.3 ms | 10.8 ms | 0.4× |
| JOIN and GROUP BY | 100,000 | 47.3 ms | 22.1 ms | 0.5× |
| INSERT one row, outside a transaction | 100,000 | 1.4 ms | 179 µs | 0.1× |
| UPDATE one row by its key, outside a transaction | 100,000 | 1.4 ms | 165 µs | 0.1× |
| DELETE one row by its key, outside a transaction | 100,000 | 1.4 ms | 184 µs | 0.1× |
| Open the file and count the rows | 100,000 | 289 µs | 90 µs | 0.3× |

## The other machines

5 machines ran the same program. The times above are those of the one in the middle, by the geometric mean of FerrousDB / SQLite at 100,000 orders. This is that ratio there, and the lowest and the highest of the 5:

| Operation | Above | Lowest | Highest |
|---|---:|---:|---:|
| Load the rows, in one transaction | 0.64× | 0.55× | 0.84× |
| SELECT one row by its key | 0.53× | 0.31× | 0.54× |
| SELECT the rows of an indexed value | 0.91× | 0.64× | 0.96× |
| COUNT the rows in a range | 0.86× | 0.82× | 0.86× |
| ORDER BY, LIMIT 10 | 0.57× | 0.57× | 0.62× |
| GROUP BY | 0.43× | 0.42× | 0.48× |
| JOIN and GROUP BY | 0.47× | 0.47× | 0.49× |
| INSERT one row, outside a transaction | 0.13× | 0.13× | 0.13× |
| UPDATE one row by its key, outside a transaction | 0.12× | 0.11× | 0.13× |
| DELETE one row by its key, outside a transaction | 0.13× | 0.13× | 0.14× |
| Open the file and count the rows | 0.31× | 0.23× | 0.32× |
