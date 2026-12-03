//! A script written for SQLite, which has to run as it is, and to do what it
//! does there. What is expected of it was compared with SQLite 3.51.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

use ferrous_db::{DataType, FerrousDB, IndexedValue};

const SCRIPT: &str = include_str!("../../../tests/sql/cloud_resources.sql");

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ferrous_cli-cloud-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn db_file(&self) -> PathBuf {
        self.0.join("data.ferrous")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_all(db: &mut FerrousDB, statements: &[&str]) {
    for sql in statements {
        db.execute(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    }
}

/// What the shell prints when the script is given to it, in three ways.
fn shell(dir: &TempDir, arguments: &[&str], input: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .current_dir(dir.path())
        .arg("data.ferrous")
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    String::from_utf8(output.stdout).unwrap()
}

/// A database that the script was run on.
fn made(dir: &TempDir) -> FerrousDB {
    shell(dir, &[], SCRIPT);
    FerrousDB::open(dir.db_file()).unwrap()
}

/// The rows of a query as text, the values of each with a bar between them.
fn rows(db: &FerrousDB, sql: &str) -> Vec<String> {
    let result = db.query(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    let text = |value: &Option<DataType>| match value {
        Some(value) => value.get_value(),
        None => "NULL".to_string(),
    };
    let rows = result.rows.iter();
    rows.map(|row| row.iter().map(text).collect::<Vec<_>>().join("|"))
        .collect()
}

fn refused(db: &mut FerrousDB, sql: &str, words: &str) {
    let before = db.clone();
    match db.execute(sql) {
        Ok(output) => panic!("{sql} was accepted: {output}"),
        Err(err) => assert!(err.to_string().contains(words), "{sql}: {err}"),
    }
    assert!(*db == before, "{sql}");
}

/// An INSERT of a resource with what it cannot do without.
fn insert(external: &str, columns: &str, values: &str) -> String {
    format!(
        "INSERT INTO cloud_resources (tenant_id, external_id, name, provider, resource_type, region, \
         account_id{columns}) VALUES ('t', '{external}', 'web', 'AWS', 'vm', 'us', '1'{values})"
    )
}

#[test]
fn the_script_runs_however_it_is_given() {
    let expected = "Foreign keys are always enforced\n\
        Table 'cloud_resources' created successfully\n\
        Index 'idx_resources_tenant_provider' created on cloud_resources (tenant_id, provider, region)\n\
        Index 'idx_resources_critical' created on cloud_resources (tenant_id, risk_score DESC) WHERE \
        risk_score >= 90 AND deleted_at IS NULL\n\
        Index 'idx_resources_name_lower' created on cloud_resources (LOWER(name))\n\
        Index 'idx_resources_metadata_type' created on cloud_resources (JSON_EXTRACT(metadata, '$.type'))\n\
        Index 'idx_resources_owner' created on cloud_resources.owner\n\
        Index 'idx_resources_created_at' created on cloud_resources (created_at DESC)\n\
        Trigger 'trg_resources_update' created\n";
    let mut made = Vec::new();
    for (arguments, input) in [
        (&[][..], SCRIPT),
        (&[], ".read script.sql\n"),
        (&["-c", SCRIPT], ""),
    ] {
        let dir = TempDir::new();
        fs::write(dir.path().join("script.sql"), SCRIPT).unwrap();
        assert_eq!(shell(&dir, arguments, input), expected);
        // The second time, all of it is there already.
        let again = shell(&dir, arguments, input);
        assert_eq!(again.matches("already exists").count(), 8, "{again}");
        made.push(fs::read(dir.db_file()).unwrap());

        // What is written back makes the same database.
        let schema = shell(&dir, &["-c", ".schema"], "");
        let other = TempDir::new();
        shell(&other, &[], &schema);
        assert_eq!(shell(&other, &["-c", ".schema"], ""), schema);
    }
    assert!(made.iter().all(|one| *one == made[0]));
}

#[test]
fn what_is_left_out_is_filled_in() {
    let dir = TempDir::new();
    let mut db = made(&dir);
    run_all(
        &mut db,
        &[
            &insert("a", "", ""),
            &insert("b", ", risk_score, tags", ", 95, '{\"owner\": \"ann\"}'"),
            &insert(
                "c",
                ", risk_score, tags",
                ", 70, '{\"owner\": {\"team\": [1, 2]}}'",
            ),
            &insert("d", ", risk_score, tags", ", 40, '{\"owner\": null}'"),
        ],
    );
    assert_eq!(
        rows(
            &db,
            "SELECT external_id, risk_level, owner, environment, status, is_public, currency, tags, permissions, \
             version, monthly_cost_cents FROM cloud_resources"
        ),
        [
            "a|low|NULL|development|active|0|USD|{}|[]|1|0",
            "b|critical|ann|development|active|0|USD|{\"owner\": \"ann\"}|[]|1|0",
            "c|high|{\"team\":[1,2]}|development|active|0|USD|{\"owner\": {\"team\": [1, 2]}}|[]|1|0",
            "d|medium|NULL|development|active|0|USD|{\"owner\": null}|[]|1|0",
        ]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT COUNT(DISTINCT id), MIN(LENGTH(id)), MAX(LENGTH(id)) FROM cloud_resources \
             WHERE created_at = updated_at AND LENGTH(created_at) = 19"
        ),
        ["4|32|32"]
    );
    drop(db);
    // What is not in the file is computed when it is opened.
    let db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(
        rows(&db, "SELECT owner FROM cloud_resources"),
        ["NULL", "ann", "{\"team\":[1,2]}", "NULL"]
    );
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn what_the_constraints_refuse_is_refused() {
    let dir = TempDir::new();
    let mut db = made(&dir);
    run_all(&mut db, &[&insert("a", ", id", ", 'one'")]);
    for (columns, values, words) in [
        ("", "", "UNIQUE constraint failed: uq_cloud_resource (tenant_id, provider, account_id, external_id)"),
        (", id", ", 'one'", "PRIMARY KEY constraint failed: id"),
        (", environment", ", 'test'", "CHECK constraint failed: environment IN"),
        (", status", ", 'gone'", "CHECK constraint failed: status IN"),
        (", status", ", 'deleted'", "chk_deletion_status"),
        (", deleted_at", ", '2020-01-01 00:00:00'", "chk_deletion_status"),
        (", is_public", ", 2", "CHECK constraint failed: is_public IN (0, 1)"),
        (", risk_score", ", 101", "CHECK constraint failed: risk_score BETWEEN 0 AND 100"),
        (", risk_score", ", NULL", "NOT NULL constraint failed: risk_score"),
        (", risk_level", ", 'low'", "Column 'risk_level' is generated"),
        (", owner", ", 'x'", "Column 'owner' is generated"),
        (", monthly_cost_cents", ", -1", "monthly_cost_cents >= 0"),
        (", currency", ", 'REAL'", "LENGTH(currency) = 3"),
        (", tags", ", '[]'", "JSON_TYPE(tags) = 'object'"),
        // Told of the column that is made from it, as SQLite does.
        (", tags", ", 'nope'", "JSON_EXTRACT takes JSON, and 'nope' is not"),
        (", metadata", ", 'nope'", "JSON_VALID(metadata)"),
        (", permissions", ", '{}'", "JSON_TYPE(permissions) = 'array'"),
        (", version", ", 0", "version > 0"),
        (", version", ", 'x'", "Type mismatch for column 'version'"),
        (", checksum", ", 'x'", "Type mismatch for column 'checksum'"),
        (", updated_at", ", '2000-01-01 00:00:00'", "chk_updated_at"),
        (", id, parent_resource_id", ", 'x', 'x'", "chk_self_reference"),
        (", parent_resource_id", ", 'nobody'", "FOREIGN KEY constraint failed: fk_parent_resource"),
    ] {
        let external = if columns.is_empty() { "a" } else { "z" };
        refused(&mut db, &insert(external, columns, values), words);
    }
    let name = insert("z", "", "").replace("'web'", "'   '");
    refused(
        &mut db,
        &name,
        "chk_name (LENGTH(TRIM(name)) BETWEEN 1 AND 150)",
    );
    let provider = insert("z", "", "").replace("'AWS'", "'IBM'");
    refused(
        &mut db,
        &provider,
        "provider IN ('AWS', 'AZURE', 'GCP', 'OCI')",
    );
}

#[test]
fn resources_follow_their_parent() {
    let dir = TempDir::new();
    let mut db = made(&dir);
    run_all(
        &mut db,
        &[
            &insert("p", ", id", ", 'p'"),
            &insert("c", ", id, parent_resource_id", ", 'c', 'p'"),
            "UPDATE cloud_resources SET id = 'p2' WHERE id = 'p'",
        ],
    );
    let shown = "SELECT id, parent_resource_id, version FROM cloud_resources";
    // The child was changed too, so its trigger was fired.
    assert_eq!(rows(&db, shown), ["p2|NULL|2", "c|p2|2"]);
    refused(
        &mut db,
        "UPDATE cloud_resources SET parent_resource_id = id",
        "chk_self_reference",
    );
    run_all(&mut db, &["DELETE FROM cloud_resources WHERE id = 'p2'"]);
    assert_eq!(rows(&db, shown), ["c|NULL|3"]);
}

#[test]
fn every_change_is_another_version() {
    let dir = TempDir::new();
    let mut db = made(&dir);
    run_all(
        &mut db,
        &[
            &insert(
                "a",
                ", id, created_at, updated_at",
                ", 'a', '2000-01-01 00:00:00', '2000-01-01 00:00:00'",
            ),
            &insert(
                "b",
                ", id, created_at, updated_at",
                ", 'b', '2000-01-01 00:00:00', '2000-01-01 00:00:00'",
            ),
            "UPDATE cloud_resources SET name = 'x' WHERE id = 'a'",
        ],
    );
    let shown = "SELECT id, version, updated_at > '2020' FROM cloud_resources";
    assert_eq!(rows(&db, shown), ["a|2|true", "b|1|false"]);
    run_all(&mut db, &["UPDATE cloud_resources SET region = 'eu'"]);
    assert_eq!(rows(&db, shown), ["a|3|true", "b|2|true"]);
    // A version that is given is the one it has.
    run_all(
        &mut db,
        &["UPDATE cloud_resources SET version = 9 WHERE id = 'b'"],
    );
    assert_eq!(rows(&db, shown), ["a|3|true", "b|9|true"]);
    refused(
        &mut db,
        "UPDATE cloud_resources SET created_at = '9999-01-01 00:00:00'",
        "chk_updated_at",
    );
    run_all(
        &mut db,
        &["UPDATE cloud_resources SET status = 'deleted', deleted_at = CURRENT_TIMESTAMP WHERE id = 'a'"],
    );
    assert_eq!(rows(&db, shown), ["a|4|true", "b|9|true"]);
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn the_indexes_have_the_rows_they_are_of() {
    let dir = TempDir::new();
    let mut db = made(&dir);
    run_all(
        &mut db,
        &[
            &insert(
                "a",
                ", risk_score, metadata, tags",
                ", 95, '{\"type\":\"vm\"}', '{\"owner\":\"ann\"}'",
            ),
            &insert("b", ", risk_score, metadata", ", 10, '{\"type\":\"vm\"}'"),
            &insert(
                "c",
                ", risk_score, status, deleted_at",
                ", 99, 'deleted', CURRENT_TIMESTAMP",
            ),
            "UPDATE cloud_resources SET name = 'WEB 2' WHERE external_id = 'b'",
        ],
    );
    let text = |value: &str| Some(DataType::Text(value.to_string()));
    let number = |value| Some(DataType::Integer(value));
    let found = |index: &str, values: &[Option<DataType>]| {
        let found = db.indexes[index].find_all(values);
        found.cloned().unwrap_or_default()
    };
    assert_eq!(
        found(
            "idx_resources_tenant_provider",
            &[text("t"), text("AWS"), text("us")]
        ),
        [0, 1, 2]
    );
    assert_eq!(
        found("idx_resources_critical", &[text("t"), number(95)]),
        [0]
    );
    assert_eq!(
        found("idx_resources_critical", &[text("t"), number(99)]),
        [0; 0]
    );
    assert_eq!(found("idx_resources_name_lower", &[text("web 2")]), [1]);
    assert_eq!(found("idx_resources_metadata_type", &[text("vm")]), [0, 1]);
    assert_eq!(found("idx_resources_owner", &[text("ann")]), [0]);
    let keys = db.indexes["idx_resources_created_at"].keys();
    assert!(keys[0].descending);
    assert_eq!(keys[0].on, IndexedValue::Column("created_at".to_string()));
    for index in db.indexes.values() {
        let mut fresh = index.emptied();
        fresh.rebuild(&db.tables["cloud_resources"]);
        assert!(fresh == *index);
    }
}
