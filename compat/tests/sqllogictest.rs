//! `ferrous-compat sqllogictest` on small files, in the format of the real
//! ones, which are too many to have here: `compat/tools/sqllogictest.sh` gets
//! them.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{self, Command, Output},
};

/// A directory that is removed at the end.
struct Files(PathBuf);

impl Files {
    fn new(name: &str, files: &[(&str, &str)]) -> Files {
        let root = env::temp_dir().join(format!("ferrous-slt-{name}-{}", process::id()));
        for (file, text) in files {
            let path = root.join("test").join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        Files(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(files: &Files, options: &[&str]) -> (Output, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_ferrous-compat"))
        .arg("sqllogictest")
        .args(options)
        .arg(files.path())
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    (output, text)
}

const RIGHT: &str = "\
hash-threshold 8

statement ok
CREATE TABLE t(a INTEGER, b REAL)

statement ok
INSERT INTO t VALUES (2, 0.5), (1, NULL)

query IR rowsort
SELECT a, b FROM t
----
1
NULL
2
0.500

onlyif mysql
query I
SELECT a DIV 2 FROM t
----
";

#[test]
fn both_engines_give_what_the_files_say() {
    let files = Files::new("right", &[("random/a.test", RIGHT), ("one.test", RIGHT)]);
    for (options, engine) in [(&["--sqlite"][..], "SQLite"), (&[], "FerrousDB")] {
        let (output, text) = run(&files, options);
        assert_eq!(output.status.code(), Some(0), "{text}");
        let first = format!("{engine} passes 6 of the 6 records of 2 files: 100.00%.");
        assert_eq!(text.lines().next(), Some(first.as_str()));
        assert!(text.contains("| random | 3 | 100.00% |"), "{text}");
        assert!(text.contains("| one | 3 | 100.00% |"), "{text}");
    }
}

#[test]
fn a_failure_is_shown_with_where_it_is_and_what_follows_from_it() {
    let text = "\
statement ok
CREATE TABLE t(a INTEGER)

query I
SELECT count(*) FROM t
----
7

statement ok
INSERT INTO t VALUES ('abc')

query I
SELECT count(*)
FROM t
----
1
";
    let files = Files::new("wrong", &[("a.test", text)]);
    let (output, text) = run(&files, &["--show"]);
    assert_eq!(output.status.code(), Some(1), "{text}");
    let shown: Vec<&str> = text.lines().take(6).collect();
    assert_eq!(
        shown,
        [
            "a.test:4: Wrong answer: '0' instead of '7'",
            "    SELECT count(*) FROM t",
            "a.test:9: Other error: Type mismatch for column 'a'",
            "    INSERT INTO t VALUES ('abc')",
            "a.test:12: Wrong after an error: '0' instead of '1'",
            "    SELECT count(*) FROM t",
        ]
    );
    assert!(text.contains("| a | 4 | 25.00% | 1 | 1 | 1 |"), "{text}");
}

/// The process that runs the file is stopped, and another goes on after the
/// record, with the tables that there were.
#[test]
fn a_record_that_does_not_end_is_left_and_the_rest_is_run() {
    let endless = "\
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n";
    let text = format!(
        "\
statement ok
CREATE TABLE t(a INTEGER)

query I
{endless}
----
1

statement ok
INSERT INTO t VALUES (5)

query I
{endless}
----
1

query I
SELECT a FROM t
----
5
"
    );
    let files = Files::new("endless", &[("a.test", &text)]);
    let (output, text) = run(&files, &["--sqlite", "--limit", "1"]);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("SQLite passes 3 of the 5 records"), "{text}");
    assert!(text.contains("| a | 5 | 60.00% | 2 |"), "{text}");
    assert!(text.contains("| Too slow: more than Ns | 2 |"), "{text}");
}

#[test]
fn what_cannot_be_run_is_an_error() {
    let files = Files::new("unknown", &[("a.test", "statement perhaps\nSELECT 1\n")]);
    let (output, _) = run(&files, &[]);
    assert_eq!(output.status.code(), Some(2));
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("a.test: line 1: what is"), "{said}");

    let empty = Files::new("empty", &[("notes.txt", "")]);
    let (output, _) = run(&empty, &[]);
    assert_eq!(output.status.code(), Some(2));
    let (output, _) = run(&files, &["--jobs", "0"]);
    assert_eq!(output.status.code(), Some(2));
}
