# FerrousDB next to SQLite, timed

<!-- Written by compat/tools/bench_page.py, which the Benchmark workflow runs. -->

SQLite 3.54.1 and FerrousDB from this checkout, with files in /home/runner/work/_temp. Each time is the median of 21 runs; the load is the median of 3.

SQLite runs with its defaults, a rollback journal and `synchronous = FULL`, and with foreign keys on. FerrousDB commits through its write-ahead log. What each operation does is in [`compat/src/bench.rs`](../compat/src/bench.rs).

Measured on 2027-01-02 at commit 36460c4, on a GitHub runner: Intel Xeon 6973P-C, 4 cores.

What it printed is in [the run](https://github.com/cleissonbarbosa/ferrousDB/actions/runs/53227933639) that wrote this page.

| Operation | Orders | SQLite | FerrousDB | FerrousDB / SQLite |
|---|---:|---:|---:|---:|
| Load the rows, in one transaction | 1,000 | 2.6 ms | 2.0 ms | 0.8× |
| SELECT one row by its key | 1,000 | 2.6 µs | 0.8 µs | 0.3× |
| SELECT the rows of an indexed value | 1,000 | 5.1 µs | 2.5 µs | 0.5× |
| COUNT the rows in a range | 1,000 | 25 µs | 22 µs | 0.9× |
| ORDER BY, LIMIT 10 | 1,000 | 37 µs | 25 µs | 0.7× |
| GROUP BY | 1,000 | 115 µs | 79 µs | 0.7× |
| JOIN and GROUP BY | 1,000 | 161 µs | 134 µs | 0.8× |
| INSERT one row, outside a transaction | 1,000 | 1.4 ms | 170 µs | 0.1× |
| UPDATE one row by its key, outside a transaction | 1,000 | 1.4 ms | 167 µs | 0.1× |
| DELETE one row by its key, outside a transaction | 1,000 | 1.5 ms | 177 µs | 0.1× |
| Open the file and count the rows | 1,000 | 35 µs | 51 µs | 1.4× |
| Load the rows, in one transaction | 10,000 | 9.7 ms | 7.2 ms | 0.7× |
| SELECT one row by its key | 10,000 | 3.5 µs | 1.8 µs | 0.5× |
| SELECT the rows of an indexed value | 10,000 | 7.3 µs | 5.9 µs | 0.8× |
| COUNT the rows in a range | 10,000 | 223 µs | 205 µs | 0.9× |
| ORDER BY, LIMIT 10 | 10,000 | 279 µs | 187 µs | 0.7× |
| GROUP BY | 10,000 | 1.2 ms | 697 µs | 0.6× |
| JOIN and GROUP BY | 10,000 | 2.4 ms | 1.3 ms | 0.5× |
| INSERT one row, outside a transaction | 10,000 | 1.4 ms | 175 µs | 0.1× |
| UPDATE one row by its key, outside a transaction | 10,000 | 1.5 ms | 154 µs | 0.1× |
| DELETE one row by its key, outside a transaction | 10,000 | 1.4 ms | 172 µs | 0.1× |
| Open the file and count the rows | 10,000 | 43 µs | 50 µs | 1.2× |
| Load the rows, in one transaction | 100,000 | 106.0 ms | 80.7 ms | 0.8× |
| SELECT one row by its key | 100,000 | 5.0 µs | 2.6 µs | 0.5× |
| SELECT the rows of an indexed value | 100,000 | 21 µs | 18 µs | 0.9× |
| COUNT the rows in a range | 100,000 | 2.6 ms | 2.2 ms | 0.8× |
| ORDER BY, LIMIT 10 | 100,000 | 3.1 ms | 1.9 ms | 0.6× |
| GROUP BY | 100,000 | 17.2 ms | 7.3 ms | 0.4× |
| JOIN and GROUP BY | 100,000 | 32.6 ms | 16.2 ms | 0.5× |
| INSERT one row, outside a transaction | 100,000 | 1.7 ms | 196 µs | 0.1× |
| UPDATE one row by its key, outside a transaction | 100,000 | 1.5 ms | 160 µs | 0.1× |
| DELETE one row by its key, outside a transaction | 100,000 | 1.6 ms | 171 µs | 0.1× |
| Open the file and count the rows | 100,000 | 256 µs | 79 µs | 0.3× |

## The other machines

5 machines ran the same program. The times above are those of the one in the middle, by the geometric mean of FerrousDB / SQLite at 100,000 orders. This is that ratio there, and the lowest and the highest of the 5:

| Operation | Above | Lowest | Highest |
|---|---:|---:|---:|
| Load the rows, in one transaction | 0.76× | 0.55× | 0.77× |
| SELECT one row by its key | 0.52× | 0.31× | 0.55× |
| SELECT the rows of an indexed value | 0.86× | 0.67× | 0.88× |
| COUNT the rows in a range | 0.85× | 0.77× | 0.93× |
| ORDER BY, LIMIT 10 | 0.61× | 0.56× | 0.62× |
| GROUP BY | 0.42× | 0.42× | 0.48× |
| JOIN and GROUP BY | 0.50× | 0.46× | 0.54× |
| INSERT one row, outside a transaction | 0.12× | 0.12× | 0.14× |
| UPDATE one row by its key, outside a transaction | 0.11× | 0.11× | 0.13× |
| DELETE one row by its key, outside a transaction | 0.11× | 0.11× | 0.14× |
| Open the file and count the rows | 0.31× | 0.22× | 0.35× |
