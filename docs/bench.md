# FerrousDB next to SQLite, timed

<!-- Written by compat/tools/bench_page.py, which the Benchmark workflow runs. -->

SQLite 3.54.1 and FerrousDB from this checkout, with files in /home/runner/work/_temp. Each time is the median of 21 runs; the load is the median of 3.

SQLite runs with its defaults, a rollback journal and `synchronous = FULL`, and with foreign keys on. FerrousDB commits through its write-ahead log. What each operation does is in [`compat/src/bench.rs`](../compat/src/bench.rs).

Measured on 2027-01-02 at commit 78ebdee, on a GitHub runner: AMD EPYC 9V74, 4 cores.

What it printed is in [the run](https://github.com/cleissonbarbosa/ferrousDB/actions/runs/53263411852) that wrote this page.

| Operation | Orders | SQLite | FerrousDB | FerrousDB / SQLite |
|---|---:|---:|---:|---:|
| Load the rows, in one transaction | 1,000 | 2.1 ms | 1.7 ms | 0.8× |
| SELECT one row by its key | 1,000 | 8.0 µs | 1.5 µs | 0.2× |
| SELECT the rows of an indexed value | 1,000 | 11 µs | 3.9 µs | 0.4× |
| COUNT the rows in a range | 1,000 | 37 µs | 28 µs | 0.8× |
| ORDER BY, LIMIT 10 | 1,000 | 54 µs | 33 µs | 0.6× |
| GROUP BY | 1,000 | 143 µs | 78 µs | 0.5× |
| JOIN and GROUP BY | 1,000 | 184 µs | 135 µs | 0.7× |
| INSERT one row, outside a transaction | 1,000 | 835 µs | 118 µs | 0.1× |
| UPDATE one row by its key, outside a transaction | 1,000 | 781 µs | 91 µs | 0.1× |
| DELETE one row by its key, outside a transaction | 1,000 | 777 µs | 105 µs | 0.1× |
| Open the file and count the rows | 1,000 | 72 µs | 76 µs | 1.1× |
| Load the rows, in one transaction | 10,000 | 10.3 ms | 7.0 ms | 0.7× |
| SELECT one row by its key | 10,000 | 9.0 µs | 2.8 µs | 0.3× |
| SELECT the rows of an indexed value | 10,000 | 14 µs | 8.7 µs | 0.6× |
| COUNT the rows in a range | 10,000 | 295 µs | 263 µs | 0.9× |
| ORDER BY, LIMIT 10 | 10,000 | 404 µs | 238 µs | 0.6× |
| GROUP BY | 10,000 | 1.5 ms | 719 µs | 0.5× |
| JOIN and GROUP BY | 10,000 | 2.4 ms | 1.3 ms | 0.5× |
| INSERT one row, outside a transaction | 10,000 | 764 µs | 108 µs | 0.1× |
| UPDATE one row by its key, outside a transaction | 10,000 | 794 µs | 98 µs | 0.1× |
| DELETE one row by its key, outside a transaction | 10,000 | 841 µs | 108 µs | 0.1× |
| Open the file and count the rows | 10,000 | 99 µs | 79 µs | 0.8× |
| Load the rows, in one transaction | 100,000 | 120.8 ms | 86.8 ms | 0.7× |
| SELECT one row by its key | 100,000 | 12 µs | 4.2 µs | 0.4× |
| SELECT the rows of an indexed value | 100,000 | 28 µs | 21 µs | 0.7× |
| COUNT the rows in a range | 100,000 | 3.5 ms | 2.8 ms | 0.8× |
| ORDER BY, LIMIT 10 | 100,000 | 4.4 ms | 2.4 ms | 0.5× |
| GROUP BY | 100,000 | 21.9 ms | 7.3 ms | 0.3× |
| JOIN and GROUP BY | 100,000 | 38.6 ms | 15.6 ms | 0.4× |
| INSERT one row, outside a transaction | 100,000 | 790 µs | 105 µs | 0.1× |
| UPDATE one row by its key, outside a transaction | 100,000 | 782 µs | 99 µs | 0.1× |
| DELETE one row by its key, outside a transaction | 100,000 | 813 µs | 110 µs | 0.1× |
| Open the file and count the rows | 100,000 | 355 µs | 85 µs | 0.2× |

## The other machines

5 machines ran the same program. The times above are those of the one in the middle, by the geometric mean of FerrousDB / SQLite at 100,000 orders. This is that ratio there, and the lowest and the highest of the 5:

| Operation | Above | Lowest | Highest |
|---|---:|---:|---:|
| Load the rows, in one transaction | 0.72× | 0.54× | 0.80× |
| SELECT one row by its key | 0.35× | 0.30× | 0.55× |
| SELECT the rows of an indexed value | 0.75× | 0.67× | 0.94× |
| COUNT the rows in a range | 0.80× | 0.77× | 0.86× |
| ORDER BY, LIMIT 10 | 0.55× | 0.53× | 0.62× |
| GROUP BY | 0.33× | 0.33× | 0.37× |
| JOIN and GROUP BY | 0.40× | 0.30× | 0.47× |
| INSERT one row, outside a transaction | 0.13× | 0.13× | 0.14× |
| UPDATE one row by its key, outside a transaction | 0.13× | 0.12× | 0.13× |
| DELETE one row by its key, outside a transaction | 0.14× | 0.13× | 0.15× |
| Open the file and count the rows | 0.24× | 0.22× | 0.31× |
