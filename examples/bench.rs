//! Measures the cost of one statement as the database grows.
//!
//! ```text
//! cargo run --release --example bench [-- [--full] [DIRECTORY]]
//! ```
//!
//! Outside a transaction, every statement that changes something writes the
//! whole file again, with an fsync of it and of its directory, so its cost
//! grows with everything that is stored and not with what it changes. The last
//! tables split that cost into its parts, and compare the ways to load rows.
//!
//! The files go to `DIRECTORY`, or to the system's temporary directory. Their
//! file system matters: fsync costs nothing on a tmpfs. `--full` also loads
//! 10,000 rows one at a time into a file, which takes minutes.

use std::{
    collections::HashMap,
    env,
    fs::{self, File},
    hint::black_box,
    io::Write,
    path::{Path, PathBuf},
    process,
    time::{Duration, Instant},
};

use ferrous_db::{ColumnSchema, Constraint, DataType, FerrousDB, PageResult};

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
    // Only what this run creates in it is removed at the end.
    let dir = parent.join(format!("ferrous_db-bench-{}", process::id()));
    fs::create_dir_all(&dir).unwrap();
    println!("Files in {}", dir.display());

    operations(&dir);
    parts(&dir);
    loading(&dir, full);

    fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// Databases
// ---------------------------------------------------------------------------

fn row(id: usize) -> HashMap<String, DataType> {
    HashMap::from([
        ("id".to_string(), DataType::Integer(id as i64)),
        (
            "name".to_string(),
            DataType::Text(format!("user number {}", id)),
        ),
        (
            "email".to_string(),
            DataType::Text(format!("user{}@example.com", id)),
        ),
        ("active".to_string(), DataType::Boolean(id & 1 == 0)),
    ])
}

fn insert_sql(id: usize) -> String {
    format!(
        "INSERT INTO t (id, name, email, active) VALUES ({0}, 'user number {0}', 'user{0}@example.com', {1})",
        id,
        id & 1 == 0
    )
}

/// A database with `rows` rows in a table `t`, in a file if there is a path.
fn database(path: Option<&Path>, rows: usize) -> FerrousDB {
    constrained_database(path, rows, &[])
}

/// The same, with `constraints` on the column `id`.
fn constrained_database(path: Option<&Path>, rows: usize, constraints: &[Constraint]) -> FerrousDB {
    let mut db = match path {
        Some(path) => {
            let _ = fs::remove_file(path);
            FerrousDB::open(path).unwrap()
        }
        None => FerrousDB::in_memory(),
    };
    let mut columns = [
        ("id", "INTEGER"),
        ("name", "TEXT"),
        ("email", "TEXT"),
        ("active", "BOOLEAN"),
    ]
    .map(|(name, kind)| ColumnSchema::new(name.to_string(), kind.to_string()))
    .to_vec();
    columns[0].constraints = constraints.to_vec();
    db.create_table("t", columns).unwrap();
    // Inserting them one by one is what is being measured, and slow.
    let table = db.tables.get_mut("t").unwrap();
    for id in 0..rows {
        let values = table.listed(row(id)).unwrap();
        table.add_row(values).unwrap();
    }
    // Any change saves everything.
    let saved = ColumnSchema::new("a".to_string(), "INTEGER".to_string());
    db.create_table("saved", vec![saved]).unwrap();
    db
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
        format!("{:.1} us", micros)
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
                0 => format!("{:<width$}", cell),
                _ => format!("{:>width$}", cell),
            })
            .collect();
        println!("| {} |", cells.join(" | "));
    };
    println!("\n{}\n", title);
    print(header);
    let rules: Vec<String> = widths.iter().map(|&width| "-".repeat(width)).collect();
    print(&rules);
    for line in lines {
        print(line);
    }
}

fn header(first: &str) -> Vec<String> {
    let mut header = vec![first.to_string()];
    header.extend(SIZES.map(|size| format!("{} rows", size)));
    header
}

// ---------------------------------------------------------------------------
// What is measured
// ---------------------------------------------------------------------------

/// The time of one statement of each kind.
fn operations(dir: &Path) {
    let path = dir.join("operations.ferrous");
    for (place, path) in [("in memory", None), ("in a file", Some(path.as_path()))] {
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
            &format!("One statement, {}", place),
            &header("statement"),
            &lines,
        );
    }
}

fn operations_at(path: Option<&Path>, size: usize) -> Vec<(String, Duration)> {
    let mut results = Vec::new();
    let mut measure = |name: &str, work: &mut dyn FnMut(&mut FerrousDB, usize)| {
        let constraints: &[Constraint] = match name.contains("PRIMARY KEY") {
            true => &[Constraint::PrimaryKey],
            false => &[],
        };
        let mut db = constrained_database(path, size, constraints);
        let time = median(|repeat| work(&mut db, repeat));
        results.push((name.to_string(), time));
    };
    let middle = size / 2;
    let by_id = |id: usize| Some(format!("id = {}", id));

    measure("insert, API", &mut |db, repeat| {
        db.insert_into("t", row(size + repeat)).unwrap();
    });
    measure("insert, API, id PRIMARY KEY", &mut |db, repeat| {
        db.insert_into("t", row(size + repeat)).unwrap();
    });
    measure("insert, SQL", &mut |db, repeat| {
        db.execute_sql(&insert_sql(size + repeat)).unwrap();
    });
    measure("update 1 row by id", &mut |db, repeat| {
        let set = HashMap::from([("active".to_string(), DataType::Boolean(repeat % 2 == 1))]);
        db.update("t", set, by_id(middle)).unwrap();
    });
    measure("update every row", &mut |db, repeat| {
        let set = HashMap::from([("id".to_string(), DataType::Integer(repeat as i64))]);
        db.update("t", set, None).unwrap();
    });
    measure("update that finds no row", &mut |db, _| {
        let set = HashMap::from([("id".to_string(), DataType::Integer(1))]);
        db.update("t", set, by_id(usize::MAX >> 1)).unwrap();
    });
    measure("delete 1 row by id", &mut |db, repeat| {
        db.delete_from("t", by_id(middle + repeat)).unwrap();
    });
    measure("insert that is refused", &mut |db, _| {
        let wrong = HashMap::from([("id".to_string(), DataType::Boolean(true))]);
        assert!(db.insert_into("t", wrong).is_err());
    });
    measure("BEGIN, insert, COMMIT", &mut |db, repeat| {
        db.begin().unwrap();
        db.insert_into("t", row(size + repeat)).unwrap();
        db.commit().unwrap();
    });
    measure("BEGIN, ROLLBACK", &mut |db, _| {
        db.begin().unwrap();
        db.rollback().unwrap();
    });
    measure("select 1 row by id", &mut |db, _| {
        select(db, Some(&format!("id = {}", middle)), None, 1);
    });
    measure("select a page of 50", &mut |db, _| {
        select(db, None, None, 50);
    });
    measure("select a page of 50, ordered", &mut |db, _| {
        select(db, None, Some(("name".to_string(), true)), 50);
    });
    for (name, sql) in [
        (
            "SQL: SELECT 1 row by id",
            format!("SELECT * FROM t WHERE id = {}", middle),
        ),
        ("SQL: SELECT * (every row)", "SELECT * FROM t".to_string()),
        (
            "SQL: ORDER BY name LIMIT 50",
            "SELECT * FROM t ORDER BY name LIMIT 50".to_string(),
        ),
        (
            "SQL: COUNT(*) GROUP BY active",
            "SELECT active, COUNT(*) FROM t GROUP BY active".to_string(),
        ),
    ] {
        measure(name, &mut |db, _| {
            drop(black_box(db.query(&sql).unwrap()));
        });
    }
    if let Some(path) = path {
        drop(database(Some(path), size));
        let time = median(|_| drop(black_box(FerrousDB::open(path).unwrap())));
        results.push(("open".to_string(), time));
    }
    results
}

fn select(db: &FerrousDB, condition: Option<&str>, order: Option<(String, bool)>, rows: usize) {
    match db.get_page_where("t", condition, 1, rows, None, order) {
        Ok(PageResult::Page(found)) => assert_eq!(black_box(found).len(), rows),
        _ => panic!("no page"),
    }
}

/// Where the time of one insert into a file goes. The parts are what saving
/// does, measured from outside.
fn parts(dir: &Path) {
    let path = dir.join("parts.ferrous");
    let tmp = dir.join("parts.ferrous.tmp");
    let mut lines: Vec<Vec<String>> = [
        "change it in memory",
        "encode the database",
        "write it (without fsync)",
        "fsync the file",
        "rename and fsync the directory",
        "sum of the parts",
        "insert, measured",
        "file size",
    ]
    .iter()
    .map(|name| vec![name.to_string()])
    .collect();

    for size in SIZES {
        let mut db = database(Some(&path), size);
        let mut memory = database(None, size);
        let change = median(|repeat| memory.insert_into("t", row(size + repeat)).unwrap());
        let encode = median(|_| drop(black_box(db.to_bytes().unwrap())));
        let bytes = db.to_bytes().unwrap();

        let (mut write, mut sync, mut rename) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..REPEATS {
            let start = Instant::now();
            let mut file = File::create(&tmp).unwrap();
            file.write_all(&bytes).unwrap();
            write.push(start.elapsed());
            let start = Instant::now();
            file.sync_all().unwrap();
            sync.push(start.elapsed());
            let start = Instant::now();
            fs::rename(&tmp, &path).unwrap();
            File::open(dir).unwrap().sync_all().unwrap();
            rename.push(start.elapsed());
        }
        let [write, sync, rename] = [write, sync, rename].map(|mut times| {
            times.sort();
            times[REPEATS / 2]
        });
        let insert = median(|repeat| db.insert_into("t", row(size + repeat)).unwrap());

        let cells = [
            show(change),
            show(encode),
            show(write),
            show(sync),
            show(rename),
            show(change + encode + write + sync + rename),
            show(insert),
            format!("{:.1} KiB", bytes.len() as f64 / 1024.0),
        ];
        for (line, cell) in lines.iter_mut().zip(cells) {
            line.push(cell);
        }
    }
    print_table(
        "Where the time of an insert into a file goes",
        &header("part"),
        &lines,
    );
}

/// Loading a table, in each of the ways there are.
fn loading(dir: &Path, full: bool) {
    let path = dir.join("loading.ferrous");
    let mut lines = Vec::new();
    for (place, path) in [("in memory", None), ("in a file", Some(path.as_path()))] {
        for size in SIZES {
            if size < 10_000 || path.is_none() || full {
                // What is written is measured from outside, by the size of
                // the file after each insert.
                let mut written = 0;
                lines.push(load(place, "one at a time", path, size, |db| {
                    for id in 0..size {
                        db.insert_into("t", row(id)).unwrap();
                        written += path.map_or(0, stored);
                    }
                    written
                }));
            }
            lines.push(load(place, "in a transaction", path, size, |db| {
                db.begin().unwrap();
                for id in 0..size {
                    db.insert_into("t", row(id)).unwrap();
                }
                db.commit().unwrap();
                path.map_or(0, stored)
            }));
            lines.push(load(place, "insert_many", path, size, |db| {
                db.insert_many("t", (0..size).map(row).collect()).unwrap();
                path.map_or(0, stored)
            }));
        }
    }
    let header = [
        "load",
        "total",
        "per row",
        "rows/s",
        "written",
        "written / stored",
    ]
    .map(str::to_string);
    print_table("Loading", &header, &lines);
}

fn stored(path: &Path) -> u64 {
    fs::metadata(path).unwrap().len()
}

/// Times `work`, which loads `size` rows and returns how much it wrote.
fn load(
    place: &str,
    how: &str,
    path: Option<&Path>,
    size: usize,
    work: impl FnOnce(&mut FerrousDB) -> u64,
) -> Vec<String> {
    let mut db = database(path, 0);
    let start = Instant::now();
    let written = work(&mut db);
    let time = start.elapsed();
    let (written, times) = match path {
        Some(path) => (
            format!("{:.1} MiB", written as f64 / (1 << 20) as f64),
            format!("{:.0} x", written as f64 / stored(path) as f64),
        ),
        None => ("-".to_string(), "-".to_string()),
    };
    vec![
        format!("{} rows {}, {}", size, place, how),
        show(time),
        show(time / size as u32),
        format!("{:.0}", size as f64 / time.as_secs_f64()),
        written,
        times,
    ]
}
