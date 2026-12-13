//! The same work timed in SQLite and in FerrousDB, on files.
//!
//! Both get the same tables and rows. SQLite runs with its defaults, a
//! rollback journal and `synchronous = FULL`, and with foreign keys on, as
//! FerrousDB always has them. In both the statements are prepared once and
//! kept, as a program would keep them: with `prepare_cached` in SQLite and
//! `FerrousDB::prepare` in FerrousDB.

use std::{
    fmt::Write as _,
    fs,
    hint::black_box,
    path::{Path, PathBuf},
    process,
    time::{Duration, Instant},
};

use ferrous_db::{params, Database};
use rusqlite::{params as sqlite_params, Connection, Params};

pub struct Options {
    /// How many orders; there is a customer for every ten.
    pub sizes: Vec<usize>,
    /// Where the files are made, in a directory of their own that is removed
    /// after.
    pub directory: PathBuf,
    /// How many times each operation runs; the median is shown.
    pub repeats: usize,
}

const SCHEMA: [&str; 3] = [
    "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT NOT NULL)",
    "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER NOT NULL REFERENCES customers (id), \
     total REAL NOT NULL, status TEXT NOT NULL)",
    "CREATE INDEX orders_customer ON orders (customer)",
];
const CUSTOMER: &str = "INSERT INTO customers VALUES (?1, ?2, ?3)";
const ORDER: &str = "INSERT INTO orders VALUES (?1, ?2, ?3, ?4)";
const CITIES: [&str; 6] = [
    "Belém",
    "Curitiba",
    "Fortaleza",
    "Manaus",
    "Recife",
    "Salvador",
];
const STATUSES: [&str; 4] = ["new", "paid", "sent", "done"];

/// How many times the rows are loaded, each time into new files.
const LOADS: usize = 3;

struct Line {
    operation: &'static str,
    size: usize,
    sqlite: Duration,
    ferrous: Duration,
}

/// Times everything, and returns a table of the medians in Markdown.
pub fn run(options: &Options) -> Result<String, String> {
    let mut lines = Vec::new();
    for &size in &options.sizes {
        let directory = options
            .directory
            .join(format!("ferrous-compat-bench-{}-{size}", process::id()));
        fs::create_dir_all(&directory).map_err(|err| format!("{}: {err}", directory.display()))?;
        let timed = time_size(&directory, size, options.repeats, &mut lines);
        // The files are of no use after, whatever happened.
        let _ = fs::remove_dir_all(&directory);
        timed?;
    }

    let mut text = String::new();
    let _ = writeln!(
        text,
        "SQLite {} and FerrousDB from this checkout, with files in {}. Each time is the median \
         of {} runs; the load is the median of {LOADS}.",
        crate::sqlite_version(),
        options.directory.display(),
        options.repeats,
    );
    let _ = writeln!(text);
    let _ = writeln!(
        text,
        "| Operation | Orders | SQLite | FerrousDB | FerrousDB / SQLite |"
    );
    let _ = writeln!(text, "|---|---:|---:|---:|---:|");
    for line in &lines {
        let ratio = line.ferrous.as_secs_f64() / line.sqlite.as_secs_f64().max(1e-9);
        let _ = writeln!(
            text,
            "| {} | {} | {} | {} | {} |",
            line.operation,
            thousands(line.size),
            duration(line.sqlite),
            duration(line.ferrous),
            if ratio >= 10.0 {
                format!("{ratio:.0}×")
            } else {
                format!("{ratio:.1}×")
            }
        );
    }
    Ok(text)
}

fn time_size(
    directory: &Path,
    size: usize,
    repeats: usize,
    lines: &mut Vec<Line>,
) -> Result<(), String> {
    let sqlite_path = directory.join("bench.sqlite");
    let ferrous_path = directory.join("bench.ferrous");
    let error = |err: &dyn std::fmt::Display| err.to_string();

    eprintln!("{} orders: loading", thousands(size));
    let mut sqlite_loads = Vec::new();
    let mut ferrous_loads = Vec::new();
    for _ in 0..LOADS {
        // New files each time, with FerrousDB's log and lock.
        let _ = fs::remove_dir_all(directory);
        fs::create_dir_all(directory).map_err(|err| error(&err))?;
        let started = Instant::now();
        load_sqlite(&sqlite_path, size).map_err(|err| error(&err))?;
        sqlite_loads.push(started.elapsed());

        let started = Instant::now();
        load_ferrous(&ferrous_path, size).map_err(|err| error(&err))?;
        ferrous_loads.push(started.elapsed());
    }
    lines.push(Line {
        operation: "Load the rows, in one transaction",
        size,
        sqlite: median(sqlite_loads),
        ferrous: median(ferrous_loads),
    });

    let sqlite = open_sqlite(&sqlite_path).map_err(|err| error(&err))?;
    let ferrous_db = Database::open(&ferrous_path).map_err(|err| error(&err))?;
    let mut ferrous = ferrous_db.connect();
    let key = |run: usize| ((run * 7_919) % size + 1) as i64;

    eprintln!("{} orders: queries", thousands(size));
    // The values of the parameters of run `run`, for `size` orders.
    type Values = fn(usize, usize) -> Vec<i64>;
    let queries: [(&'static str, &str, Values); 6] = [
        (
            "SELECT one row by its key",
            "SELECT * FROM orders WHERE id = ?1",
            |run, size| vec![((run * 7_919) % size + 1) as i64],
        ),
        (
            "SELECT the rows of an indexed value",
            "SELECT * FROM orders WHERE customer = ?1",
            |run, size| vec![((run * 31) % (size / 10).max(1) + 1) as i64],
        ),
        (
            "COUNT the rows in a range",
            "SELECT count(*) FROM orders WHERE total BETWEEN ?1 AND ?2",
            |run, _| vec![(run % 10 * 100) as i64, (run % 10 * 100 + 100) as i64],
        ),
        (
            "ORDER BY, LIMIT 10",
            "SELECT id, total FROM orders ORDER BY total DESC, id LIMIT 10",
            |_, _| Vec::new(),
        ),
        (
            "GROUP BY",
            "SELECT status, count(*), sum(total) FROM orders GROUP BY status",
            |_, _| Vec::new(),
        ),
        (
            "JOIN and GROUP BY",
            "SELECT c.city, count(*), sum(o.total) FROM orders AS o \
             JOIN customers AS c ON c.id = o.customer GROUP BY c.city",
            |_, _| Vec::new(),
        ),
    ];
    for (operation, sql, values) in queries {
        let mut sqlite_times = Vec::new();
        let mut ferrous_times = Vec::new();
        let prepared = ferrous.prepare(sql).map_err(|err| error(&err))?;
        for run in 0..repeats {
            let values = values(run, size);
            let started = Instant::now();
            let mut statement = sqlite.prepare_cached(sql).map_err(|err| error(&err))?;
            black_box(
                read_all(&mut statement, rusqlite::params_from_iter(&values))
                    .map_err(|err| error(&err))?,
            );
            sqlite_times.push(started.elapsed());

            let started = Instant::now();
            black_box(
                prepared
                    .query_on(&ferrous, values.iter().copied())
                    .map_err(|err| error(&err))?,
            );
            ferrous_times.push(started.elapsed());
        }
        lines.push(Line {
            operation,
            size,
            sqlite: median(sqlite_times),
            ferrous: median(ferrous_times),
        });
    }

    eprintln!("{} orders: changes", thousands(size));
    // New orders after the last, so the DELETE has what to take away.
    let new_id = |run: usize| (size + 1 + run) as i64;
    let changes: [(&'static str, &str); 3] = [
        (
            "INSERT one row, outside a transaction",
            "INSERT INTO orders VALUES (?1, 1, 10.0, 'new')",
        ),
        (
            "UPDATE one row by its key, outside a transaction",
            "UPDATE orders SET total = total + 1 WHERE id = ?1",
        ),
        (
            "DELETE one row by its key, outside a transaction",
            "DELETE FROM orders WHERE id = ?1",
        ),
    ];
    for (index, (operation, sql)) in changes.into_iter().enumerate() {
        let mut sqlite_times = Vec::new();
        let mut ferrous_times = Vec::new();
        let prepared = ferrous.prepare(sql).map_err(|err| error(&err))?;
        for run in 0..repeats {
            let id = if index == 1 { key(run) } else { new_id(run) };
            let started = Instant::now();
            let mut statement = sqlite.prepare_cached(sql).map_err(|err| error(&err))?;
            statement.execute([id]).map_err(|err| error(&err))?;
            sqlite_times.push(started.elapsed());

            let started = Instant::now();
            prepared
                .execute_on(&mut ferrous, params![id])
                .map_err(|err| error(&err))?;
            ferrous_times.push(started.elapsed());
        }
        lines.push(Line {
            operation,
            size,
            sqlite: median(sqlite_times),
            ferrous: median(ferrous_times),
        });
    }
    eprintln!("{} orders: opening", thousands(size));
    drop(sqlite);
    drop(ferrous);
    drop(ferrous_db);
    let count = "SELECT count(*) FROM orders";
    let mut sqlite_times = Vec::new();
    let mut ferrous_times = Vec::new();
    for _ in 0..repeats {
        let started = Instant::now();
        let sqlite = open_sqlite(&sqlite_path).map_err(|err| error(&err))?;
        let rows: i64 = sqlite
            .query_row(count, [], |row| row.get(0))
            .map_err(|err| error(&err))?;
        black_box(rows);
        drop(sqlite);
        sqlite_times.push(started.elapsed());

        let started = Instant::now();
        let db = Database::open(&ferrous_path).map_err(|err| error(&err))?;
        let conn = db.connect();
        black_box(conn.query(count).map_err(|err| error(&err))?);
        drop(conn);
        drop(db);
        ferrous_times.push(started.elapsed());
    }
    lines.push(Line {
        operation: "Open the file and count the rows",
        size,
        sqlite: median(sqlite_times),
        ferrous: median(ferrous_times),
    });
    Ok(())
}

fn open_sqlite(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open(path)?;
    connection.pragma_update(None, "foreign_keys", true)?;
    Ok(connection)
}

/// What customer `index` and order `index` are, the same in both.
fn customer(index: usize) -> (i64, String, &'static str) {
    (
        index as i64,
        format!("customer {index}"),
        CITIES[index % CITIES.len()],
    )
}

fn order(index: usize, customers: usize) -> (i64, i64, f64, &'static str) {
    let customer = (index * 7_919) % customers + 1;
    let total = ((index * 104_729) % 100_000) as f64 / 100.0;
    (
        index as i64,
        customer as i64,
        total,
        STATUSES[index % STATUSES.len()],
    )
}

fn load_sqlite(path: &Path, size: usize) -> rusqlite::Result<()> {
    let mut connection = open_sqlite(path)?;
    let transaction = connection.transaction()?;
    for sql in SCHEMA {
        transaction.execute(sql, [])?;
    }
    let customers = (size / 10).max(1);
    {
        let mut insert = transaction.prepare_cached(CUSTOMER)?;
        for index in 1..=customers {
            let (id, name, city) = customer(index);
            insert.execute(sqlite_params![id, name, city])?;
        }
        let mut insert = transaction.prepare_cached(ORDER)?;
        for index in 1..=size {
            let (id, customer, total, status) = order(index, customers);
            insert.execute(sqlite_params![id, customer, total, status])?;
        }
    }
    transaction.commit()
}

fn load_ferrous(path: &Path, size: usize) -> Result<(), ferrous_db::FerrousDBError> {
    let db = Database::open(path)?;
    let mut conn = db.connect();
    conn.execute("BEGIN")?;
    for sql in SCHEMA {
        conn.execute(sql)?;
    }
    let customers = (size / 10).max(1);
    let insert = conn.prepare(CUSTOMER)?;
    for index in 1..=customers {
        let (id, name, city) = customer(index);
        insert.execute_on(&mut conn, params![id, name, city])?;
    }
    let insert = conn.prepare(ORDER)?;
    for index in 1..=size {
        let (id, customer, total, status) = order(index, customers);
        insert.execute_on(&mut conn, params![id, customer, total, status])?;
    }
    conn.execute("COMMIT")?;
    Ok(())
}

/// Reads every value of every row, as FerrousDB gives them all.
fn read_all(
    statement: &mut rusqlite::Statement<'_>,
    values: impl Params,
) -> rusqlite::Result<usize> {
    let columns = statement.column_count();
    let mut rows = statement.query(values)?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        for index in 0..columns {
            black_box(row.get_ref(index)?);
        }
        count += 1;
    }
    Ok(count)
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn duration(time: Duration) -> String {
    let micros = time.as_secs_f64() * 1e6;
    if micros < 9.95 {
        // How many times faster one is comes from what is printed: "2 µs"
        // may be 1.5 or 2.4.
        format!("{micros:.1} µs")
    } else if micros < 1_000.0 {
        format!("{micros:.0} µs")
    } else if micros < 1_000_000.0 {
        format!("{:.1} ms", micros / 1e3)
    } else {
        format!("{:.2} s", micros / 1e6)
    }
}

fn thousands(number: usize) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_times_are_written_to_be_read() {
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(thousands(100), "100");
        assert_eq!(duration(Duration::from_nanos(1_540)), "1.5 µs");
        assert_eq!(duration(Duration::from_nanos(9_960)), "10 µs");
        assert_eq!(duration(Duration::from_micros(250)), "250 µs");
        assert_eq!(duration(Duration::from_micros(2_500)), "2.5 ms");
        assert_eq!(duration(Duration::from_millis(1_500)), "1.50 s");
    }

    #[test]
    fn a_small_run_gives_a_line_for_each_operation() {
        let directory = std::env::temp_dir();
        let options = Options {
            sizes: vec![50],
            directory,
            repeats: 1,
        };
        let table = run(&options).unwrap();
        // The heading, its rule, the load, six queries, three changes, the opening.
        let lines = table.lines().filter(|line| line.starts_with('|'));
        assert_eq!(lines.count(), 2 + 1 + 6 + 3 + 1, "{table}");
    }
}
