# FerrousDB next to SQLite, timed

<!-- Written by compat/tools/bench_page.py, which the Benchmark workflow runs. -->

SQLite 3.54.1 and FerrousDB from this checkout, with files in target/bench-files/b. Each time is the median of 21 runs; the load is the median of 3.

SQLite runs with its defaults, a rollback journal and `synchronous = FULL`, and with foreign keys on. FerrousDB commits through its write-ahead log. What each operation does is in [`compat/src/bench.rs`](../compat/src/bench.rs).

Measured on 2026-12-13: AMD Ryzen 5 5600G.

| Operation | Orders | SQLite | FerrousDB | FerrousDB / SQLite |
|---|---:|---:|---:|---:|
| Load the rows, in one transaction | 1,000 | 2.5 ms | 1.9 ms | 0.8× |
| SELECT one row by its key | 1,000 | 8 µs | 2 µs | 0.2× |
| SELECT the rows of an indexed value | 1,000 | 11 µs | 4 µs | 0.4× |
| COUNT the rows in a range | 1,000 | 38 µs | 29 µs | 0.8× |
| ORDER BY, LIMIT 10 | 1,000 | 55 µs | 30 µs | 0.5× |
| GROUP BY | 1,000 | 155 µs | 106 µs | 0.7× |
| JOIN and GROUP BY | 1,000 | 229 µs | 195 µs | 0.9× |
| INSERT one row, outside a transaction | 1,000 | 1.2 ms | 282 µs | 0.2× |
| UPDATE one row by its key, outside a transaction | 1,000 | 1.2 ms | 294 µs | 0.2× |
| DELETE one row by its key, outside a transaction | 1,000 | 1.4 ms | 300 µs | 0.2× |
| Open the file and count the rows | 1,000 | 99 µs | 57 µs | 0.6× |
| Load the rows, in one transaction | 10,000 | 10.7 ms | 8.0 ms | 0.8× |
| SELECT one row by its key | 10,000 | 9 µs | 3 µs | 0.4× |
| SELECT the rows of an indexed value | 10,000 | 17 µs | 14 µs | 0.8× |
| COUNT the rows in a range | 10,000 | 298 µs | 238 µs | 0.8× |
| ORDER BY, LIMIT 10 | 10,000 | 408 µs | 215 µs | 0.5× |
| GROUP BY | 10,000 | 1.6 ms | 951 µs | 0.6× |
| JOIN and GROUP BY | 10,000 | 2.9 ms | 1.7 ms | 0.6× |
| INSERT one row, outside a transaction | 10,000 | 1.5 ms | 322 µs | 0.2× |
| UPDATE one row by its key, outside a transaction | 10,000 | 1.5 ms | 289 µs | 0.2× |
| DELETE one row by its key, outside a transaction | 10,000 | 1.5 ms | 302 µs | 0.2× |
| Open the file and count the rows | 10,000 | 120 µs | 56 µs | 0.5× |
| Load the rows, in one transaction | 100,000 | 117.5 ms | 73.0 ms | 0.6× |
| SELECT one row by its key | 100,000 | 15 µs | 6 µs | 0.4× |
| SELECT the rows of an indexed value | 100,000 | 34 µs | 29 µs | 0.8× |
| COUNT the rows in a range | 100,000 | 3.9 ms | 2.8 ms | 0.7× |
| ORDER BY, LIMIT 10 | 100,000 | 4.8 ms | 2.3 ms | 0.5× |
| GROUP BY | 100,000 | 23.6 ms | 9.7 ms | 0.4× |
| JOIN and GROUP BY | 100,000 | 40.8 ms | 18.6 ms | 0.5× |
| INSERT one row, outside a transaction | 100,000 | 1.5 ms | 280 µs | 0.2× |
| UPDATE one row by its key, outside a transaction | 100,000 | 1.5 ms | 292 µs | 0.2× |
| DELETE one row by its key, outside a transaction | 100,000 | 1.5 ms | 289 µs | 0.2× |
| Open the file and count the rows | 100,000 | 415 µs | 57 µs | 0.1× |
