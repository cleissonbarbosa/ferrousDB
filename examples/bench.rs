//! Measures the cost of one statement as the database grows using the
//! Format v2 paged B+Tree + WAL storage engine (`Database` + `Connection`).
//!
//! ```text
//! cargo run --release --example bench [-- [--full] [DIRECTORY]]
//! ```
//!
//! The files go to `DIRECTORY`, or to the system's temporary directory. Their
//! file system matters: fsync costs nothing on a tmpfs. `--full` also loads
//! 10,000 rows one at a time into a file.

use std::{
    env, fs,
    hint::black_box,
    path::{Path, PathBuf},
    process,
    time::{Duration, Instant},
};

use ferrous_db::{CheckpointMode, Connection, Database, OpenOptions, SyncMode};

const SIZES: [usize; 3] = [100, 1_000, 10_000];

/// Times each operation is repeated; the median is shown.
const REPEATS: usize = 21;

fn main() {
    let mut full = false;
    let mut parent = env::temp_dir();
    for argument in env::args().skip(1) {
        match argument.as_str() {
            "--full" => full = true,
            directory => parent = PathBuf::from(directory),
        }
    }
    if cfg!(debug_assertions) {
        println!("WARNING: this is a debug build; use --release for numbers that mean something.");
    }
    let dir = parent.join(format!("ferrous_db-bench-{}", process::id()));
    fs::create_dir_all(&dir).unwrap();
    println!("Files in {}", dir.display());

    operations(&dir);
    loading(&dir, full);

    fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// Databases
// ---------------------------------------------------------------------------

fn insert_sql(id: usize) -> String {
    format!(
        "INSERT INTO t (id, name, email, active) VALUES ({0}, 'user number {0}', 'user{0}@example.com', {1})",
        id,
        id & 1 == 0
    )
}

fn remove_db_files(path: &Path) {
    let _ = fs::remove_file(path);
    let mut wal = path.as_os_str().to_owned();
    wal.push(".wal");
    let _ = fs::remove_file(PathBuf::from(wal));
}

fn database(path: Option<&Path>, rows: usize, primary_key: bool) -> (Database, Connection) {
    let db = match path {
        Some(path) => {
            remove_db_files(path);
            Database::open_with(
                path,
                OpenOptions {
                    sync_mode: SyncMode::Full,
                    ..OpenOptions::default()
                },
            )
            .unwrap()
        }
        None => Database::in_memory(),
    };
    let mut conn = db.connect();
    let id_col = if primary_key {
        "id INTEGER PRIMARY KEY"
    } else {
        "id INTEGER"
    };
    conn.execute(&format!(
        "CREATE TABLE t ({id_col}, name TEXT, email TEXT, active BOOLEAN)"
    ))
    .unwrap();
    if rows > 0 {
        conn.begin().unwrap();
        let stmt = conn
            .prepare("INSERT INTO t (id, name, email, active) VALUES (?1, ?2, ?3, ?4)")
            .unwrap();
        for id in 0..rows {
            stmt.execute_on(
                &mut conn,
                [
                    ferrous_db::Param::from(id as i64),
                    ferrous_db::Param::from(format!("user number {id}")),
                    ferrous_db::Param::from(format!("user{id}@example.com")),
                    ferrous_db::Param::from(id & 1 == 0),
                ],
            )
            .unwrap();
        }
        conn.commit().unwrap();
        let _ = db.checkpoint(CheckpointMode::Truncate);
    }
    (db, conn)
}

// ---------------------------------------------------------------------------
// Measuring and printing
// ---------------------------------------------------------------------------

fn median(mut work: impl FnMut(usize)) -> Duration {
    let mut times: Vec<Duration> = (0..REPEATS)
        .map(|repeat| {
            let start = Instant::now();
            work(repeat);
            start.elapsed()
        })
        .collect();
    times.sort();
    times[REPEATS / 2]
}

fn show(time: Duration) -> String {
    let micros = time.as_secs_f64() * 1e6;
    if micros < 1_000.0 {
        format!("{micros:.1} us")
    } else if micros < 1e6 {
        format!("{:.2} ms", micros / 1e3)
    } else {
        format!("{:.1} s", micros / 1e6)
    }
}

fn print_table(title: &str, header: &[String], lines: &[Vec<String>]) {
    let widths: Vec<usize> = (0..header.len())
        .map(|column| {
            lines
                .iter()
                .chain([&header.to_vec()])
                .map(|line| line[column].chars().count())
                .max()
                .unwrap()
        })
        .collect();
    let print = |line: &[String]| {
        let cells: Vec<String> = line
            .iter()
            .zip(&widths)
            .enumerate()
            .map(|(column, (cell, &width))| match column {
                0 => format!("{cell:<width$}"),
                _ => format!("{cell:>width$}"),
            })
            .collect();
        println!("| {} |", cells.join(" | "));
    };
    println!("\n{title}\n");
    print(header);
    let rules: Vec<String> = widths.iter().map(|&width| "-".repeat(width)).collect();
    print(&rules);
    for line in lines {
        print(line);
    }
}

fn header(first: &str) -> Vec<String> {
    let mut header = vec![first.to_string()];
    header.extend(SIZES.map(|size| format!("{size} rows")));
    header
}

// ---------------------------------------------------------------------------
// What is measured
// ---------------------------------------------------------------------------

fn operations(dir: &Path) {
    let path = dir.join("operations.ferrous");
    for (place, path) in [
        ("in memory", None),
        ("in a file (WAL)", Some(path.as_path())),
    ] {
        let mut lines: Vec<Vec<String>> = Vec::new();
        for size in SIZES {
            let results = operations_at(path, size);
            if lines.is_empty() {
                lines = results.iter().map(|(name, _)| vec![name.clone()]).collect();
            }
            for (line, (_, time)) in lines.iter_mut().zip(results) {
                line.push(show(time));
            }
        }
        print_table(
            &format!("One statement, {place}"),
            &header("statement"),
            &lines,
        );
    }
}

fn operations_at(path: Option<&Path>, size: usize) -> Vec<(String, Duration)> {
    let mut results = Vec::new();
    let mut measure = |name: &str, pk: bool, work: &mut dyn FnMut(&mut Connection, usize)| {
        let (_db, mut conn) = database(path, size, pk);
        let time = median(|repeat| work(&mut conn, repeat));
        results.push((name.to_string(), time));
    };
    let middle = size / 2;

    measure("insert, SQL", false, &mut |conn, repeat| {
        conn.execute(&insert_sql(size + repeat)).unwrap();
    });
    measure("insert, SQL, id PRIMARY KEY", true, &mut |conn, repeat| {
        conn.execute(&insert_sql(size + repeat)).unwrap();
    });
    measure(
        "update 1 row by id (PRIMARY KEY)",
        true,
        &mut |conn, repeat| {
            conn.execute(&format!(
                "UPDATE t SET active = {} WHERE id = {middle}",
                repeat % 2 == 1
            ))
            .unwrap();
        },
    );
    measure(
        "delete 1 row by id (PRIMARY KEY)",
        true,
        &mut |conn, repeat| {
            conn.execute(&format!("DELETE FROM t WHERE id = {}", middle + repeat))
                .unwrap();
        },
    );
    measure("BEGIN, insert, COMMIT", true, &mut |conn, repeat| {
        conn.begin().unwrap();
        conn.execute(&insert_sql(size + repeat)).unwrap();
        conn.commit().unwrap();
    });
    measure("BEGIN, ROLLBACK", true, &mut |conn, _| {
        conn.begin().unwrap();
        conn.rollback().unwrap();
    });
    for (name, pk, sql) in [
        (
            "SQL: SELECT 1 row by id (PK)",
            true,
            format!("SELECT * FROM t WHERE id = {middle}"),
        ),
        (
            "SQL: SELECT COUNT(*)",
            true,
            "SELECT COUNT(*) FROM t".to_string(),
        ),
        (
            "SQL: SELECT * (every row)",
            false,
            "SELECT * FROM t".to_string(),
        ),
        (
            "SQL: ORDER BY name LIMIT 50",
            false,
            "SELECT * FROM t ORDER BY name LIMIT 50".to_string(),
        ),
        (
            "SQL: COUNT(*) GROUP BY active",
            false,
            "SELECT active, COUNT(*) FROM t GROUP BY active".to_string(),
        ),
    ] {
        measure(name, pk, &mut |conn, _| {
            drop(black_box(conn.query(&sql).unwrap()));
        });
    }
    if let Some(path) = path {
        drop(database(Some(path), size, true));
        let time = median(|_| drop(black_box(Database::open(path).unwrap())));
        results.push(("open".to_string(), time));
    }
    results
}

fn loading(dir: &Path, full: bool) {
    let path = dir.join("loading.ferrous");
    let mut lines = Vec::new();
    for (place, path) in [
        ("in memory", None),
        ("in a file (WAL)", Some(path.as_path())),
    ] {
        for size in SIZES {
            if size < 1_000 || path.is_none() || full {
                lines.push(load(place, "one at a time", path, size, |conn| {
                    for id in 0..size {
                        conn.execute(&insert_sql(id)).unwrap();
                    }
                }));
            }
            lines.push(load(
                place,
                "in a transaction (prepared)",
                path,
                size,
                |conn| {
                    conn.begin().unwrap();
                    let stmt = conn
                        .prepare("INSERT INTO t (id, name, email, active) VALUES (?1, ?2, ?3, ?4)")
                        .unwrap();
                    for id in 0..size {
                        stmt.execute_on(
                            conn,
                            [
                                ferrous_db::Param::from(id as i64),
                                ferrous_db::Param::from(format!("user number {id}")),
                                ferrous_db::Param::from(format!("user{id}@example.com")),
                                ferrous_db::Param::from(id & 1 == 0),
                            ],
                        )
                        .unwrap();
                    }
                    conn.commit().unwrap();
                },
            ));
        }
    }
    let header = ["load", "total", "per row", "rows/s", "file size"].map(str::to_string);
    print_table("Loading", &header, &lines);
}

fn load(
    place: &str,
    how: &str,
    path: Option<&Path>,
    size: usize,
    work: impl FnOnce(&mut Connection),
) -> Vec<String> {
    let (db, mut conn) = database(path, 0, true);
    let start = Instant::now();
    work(&mut conn);
    let _ = db.checkpoint(CheckpointMode::Truncate);
    let time = start.elapsed();
    let stored = match path {
        Some(p) => format!("{:.1} KiB", fs::metadata(p).unwrap().len() as f64 / 1024.0),
        None => "-".to_string(),
    };
    vec![
        format!("{size} rows {place}, {how}"),
        show(time),
        show(time / size as u32),
        format!("{:.0}", size as f64 / time.as_secs_f64()),
        stored,
    ]
}
