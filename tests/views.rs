//! Views.

mod common;

use common::{run_all, TempDir};
use ferrous_db::{DataType, Database, Fault, FerrousDB, FerrousDBError, Output, View};

fn db(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(&mut db, statements);
    db
}

fn shop() -> FerrousDB {
    db(&[
        "CREATE TABLE clients (id INT PRIMARY KEY, name TEXT, city TEXT, spent REAL)",
        "INSERT INTO clients VALUES (1, 'Ana', 'Recife', 10), (2, 'Ivo', 'Natal', 2.5)",
        "INSERT INTO clients VALUES (3, 'Bia', 'Recife', 7.5), (4, 'Zé', NULL, NULL)",
        "CREATE VIEW of_recife AS SELECT id, name FROM clients WHERE city = 'Recife'",
        "CREATE VIEW by_city (city, people, total, mean) AS \
         SELECT city, COUNT(*), SUM(spent), AVG(spent) FROM clients GROUP BY city",
    ])
}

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

fn refused(db: &mut FerrousDB, statements: &[(&str, &str)]) {
    let before = db.clone();
    for (sql, words) in statements {
        let err = match db.execute(sql) {
            Ok(output) => panic!("{sql} was accepted: {output}"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains(words), "{sql}: {err}");
        assert!(*db == before, "{sql}");
    }
}

#[test]
fn advanced_views_bind_empty_tables_and_work_after_reopening() {
    let dir = TempDir::new();
    let path = dir.db_file();
    {
        let db = Database::open(&path).unwrap();
        let mut conn = db.connect();
        for sql in [
            "CREATE TABLE price (asset_id INTEGER, day INTEGER, amount REAL)",
            "CREATE VIEW latest AS SELECT p.* FROM price p \
             WHERE p.day = (SELECT MAX(p2.day) FROM price p2 WHERE p2.asset_id = p.asset_id)",
            "CREATE VIEW report (id, total) AS WITH recent AS (SELECT * FROM latest) \
             SELECT d.asset_id, d.amount + 1 FROM (SELECT asset_id, amount FROM recent) d",
            "CREATE VIEW totals AS SELECT asset_id, (SELECT SUM(i.amount) FROM price i \
             WHERE i.asset_id = p.asset_id) AS total FROM price p",
        ] {
            conn.execute(sql)
                .unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
        assert!(conn.query("SELECT * FROM report").unwrap().rows.is_empty());
        let columns = conn.view_columns("report").unwrap();
        assert_eq!(
            columns
                .iter()
                .map(|col| col.data_type.as_str())
                .collect::<Vec<_>>(),
            ["INTEGER", "REAL"]
        );
        assert_eq!(conn.sources_of_view("report").unwrap(), ["latest"]);
        assert!(conn.execute("ALTER TABLE price DROP COLUMN day").is_err());
        assert!(conn.execute("DROP VIEW latest").is_err());
        assert!(conn.execute(
            "CREATE VIEW invalid_join AS WITH cte AS (SELECT amount FROM price) SELECT p.asset_id FROM price p JOIN cte ON cte.missing = p.amount"
        ).unwrap_err().to_string().contains("missing"));
        assert!(conn
            .execute(
                "CREATE VIEW broken AS SELECT * FROM price p WHERE p.day = \
            (SELECT MAX(p2.missing) FROM price p2 WHERE p2.asset_id = p.asset_id)"
            )
            .is_err());
        conn.execute("INSERT INTO price VALUES (1, 1, 5.0), (1, 2, 8.0), (2, 1, 11.0)")
            .unwrap();
    }

    let db = Database::open(&path).unwrap();
    let conn = db.connect();
    for sql in [
        "SELECT total FROM report ORDER BY id",
        "WITH data AS (SELECT * FROM report) SELECT total FROM data ORDER BY id",
        "WITH price(asset_id, day, amount) AS (VALUES (1, 0, 100.0)), data AS (SELECT * FROM report) SELECT total FROM data ORDER BY id",
    ] {
        let found = conn.query(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
        assert_eq!(
            found.rows,
            [
                [Some(DataType::Real(9.0.try_into().unwrap()))],
                [Some(DataType::Real(12.0.try_into().unwrap()))]
            ]
        );
    }
    assert_eq!(
        conn.query("SELECT COUNT(*) FROM totals WHERE total = 13.0")
            .unwrap()
            .rows,
        [[Some(DataType::Integer(2))]]
    );
}

#[test]
fn view_types_do_not_depend_on_scalar_subquery_results() {
    let mut db = db(&[
        "CREATE TABLE t (n INTEGER)",
        "CREATE VIEW v AS SELECT (SELECT n FROM t LIMIT 1) AS n",
        "CREATE VIEW nested AS WITH cte AS (SELECT n FROM v) SELECT n + 1 AS next_n FROM cte",
    ]);
    assert_eq!(rows(&db, "SELECT * FROM nested"), ["NULL"]);
    assert_eq!(db.view_columns("nested").unwrap()[0].data_type, "INTEGER");
    db.execute("INSERT INTO t VALUES (41)").unwrap();
    assert_eq!(rows(&db, "SELECT * FROM nested"), ["42"]);
}

#[test]
fn a_view_is_read_as_a_table() {
    let mut db = shop();
    assert_eq!(rows(&db, "SELECT * FROM of_recife"), ["1|Ana", "3|Bia"]);
    assert_eq!(
        rows(&db, "SELECT name FROM of_recife WHERE id > 1 ORDER BY name"),
        ["Bia"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT * FROM by_city WHERE people = 1 ORDER BY city DESC"
        ),
        ["Natal|1|2.5|2.5", "NULL|1|NULL|NULL"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT SUM(people), MAX(total), AVG(mean) FROM by_city"
        ),
        ["4|17.5|5.625"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT c.city FROM by_city c WHERE c.total > 3 AND c.people = 2"
        ),
        ["Recife"]
    );
    assert_eq!(
        db.query("SELECT * FROM by_city").unwrap().columns,
        ["city", "people", "total", "mean"]
    );
    // What it shows is what there is now.
    run_all(
        &mut db,
        &[
            "UPDATE clients SET city = 'Recife' WHERE id = 4",
            "DELETE FROM clients WHERE id = 1",
        ],
    );
    assert_eq!(rows(&db, "SELECT * FROM of_recife"), ["3|Bia", "4|Zé"]);
}

#[test]
fn its_columns_have_the_types_of_what_they_are() {
    let db = shop();
    let table = db.view_table("by_city").unwrap();
    let types: Vec<_> = (table.schema.iter())
        .map(|column| (column.name.as_str(), column.data_type.as_str()))
        .collect();
    assert_eq!(
        types,
        [
            ("city", "TEXT"),
            ("people", "INTEGER"),
            ("total", "REAL"),
            ("mean", "REAL")
        ]
    );
    assert_eq!((table.rows.len(), table.name.as_str()), (3, "by_city"));
    assert_eq!(db.view_columns("by_city").unwrap(), table.schema);
    assert_eq!(db.sources_of_view("by_city"), ["clients"]);
    assert!(db.view_columns("clients").is_err());
    assert!(db.sources_of_view("clients").is_empty());
    assert!(matches!(
        db.view_table("clients"),
        Err(FerrousDBError::ViewNotFound(name)) if name == "clients"
    ));
}

#[test]
fn a_view_can_be_of_another() {
    let mut db = shop();
    run_all(
        &mut db,
        &[
            "CREATE VIEW names (n) AS SELECT name FROM of_recife ORDER BY name DESC LIMIT 1",
            "CREATE VIEW all_of_it AS SELECT * FROM names",
        ],
    );
    assert_eq!(rows(&db, "SELECT n FROM all_of_it"), ["Bia"]);
    refused(
        &mut db,
        &[
            ("DROP VIEW names", "view 'all_of_it' uses it"),
            // The one that is found first, in order.
            ("DROP VIEW of_recife", "view 'all_of_it' uses it"),
            ("CREATE VIEW me AS SELECT * FROM me", "'me' not found"),
        ],
    );
    run_all(
        &mut db,
        &[
            "DROP VIEW all_of_it",
            "DROP VIEW names",
            "DROP VIEW of_recife",
        ],
    );
    assert_eq!(db.views.len(), 1);

    // As many as that.
    run_all(&mut db, &["CREATE VIEW v0 AS SELECT id FROM clients"]);
    for n in 1..32 {
        run_all(
            &mut db,
            &[&format!("CREATE VIEW v{n} AS SELECT id FROM v{}", n - 1)],
        );
    }
    assert_eq!(rows(&db, "SELECT COUNT(*) FROM v31"), ["4"]);
    refused(
        &mut db,
        &[("CREATE VIEW v32 AS SELECT id FROM v31", "more than 32")],
    );
}

#[test]
fn names_are_of_one_thing() {
    let mut db = shop();
    refused(
        &mut db,
        &[
            (
                "CREATE VIEW clients AS SELECT id FROM clients",
                "Table 'clients' already exists",
            ),
            (
                "CREATE VIEW by_city AS SELECT id FROM clients",
                "View 'by_city' already exists",
            ),
            (
                "CREATE VIEW IF NOT EXISTS clients AS SELECT id FROM clients",
                "already exists",
            ),
            (
                "CREATE TABLE by_city (a INT)",
                "View 'by_city' already exists",
            ),
            (
                "CREATE TABLE IF NOT EXISTS by_city (a INT)",
                "View 'by_city' already exists",
            ),
            (
                "ALTER TABLE clients RENAME TO by_city",
                "View 'by_city' already exists",
            ),
            ("CREATE VIEW \"\" AS SELECT id FROM clients", "need a name"),
            (
                "CREATE VIEW v AS SELECT id FROM nothing",
                "'nothing' not found",
            ),
            (
                "CREATE VIEW v AS SELECT nothing FROM clients",
                "'nothing' not found",
            ),
            (
                "CREATE VIEW v AS SELECT id, id FROM clients",
                "listed more than once",
            ),
            (
                "CREATE VIEW v (a, a) AS SELECT id, name FROM clients",
                "listed more than once",
            ),
            (
                "CREATE VIEW v (a) AS SELECT id, name FROM clients",
                "names 1 columns",
            ),
            (
                "CREATE VIEW v AS SELECT SUM(name) FROM clients",
                "Type mismatch",
            ),
            ("DROP VIEW clients", "'clients' is a table, not a view"),
            (
                "DROP VIEW IF EXISTS clients",
                "'clients' is a table, not a view",
            ),
            ("DROP VIEW nothing", "View 'nothing' not found"),
            ("DROP TABLE by_city", "'by_city' is a view, not a table"),
            (
                "DROP TABLE IF EXISTS by_city",
                "'by_city' is a view, not a table",
            ),
            (
                "ALTER VIEW by_city AS SELECT id FROM clients",
                "Unsupported SQL command",
            ),
        ],
    );
    for (sql, told) in [
        (
            "CREATE VIEW IF NOT EXISTS by_city AS SELECT id FROM clients",
            "already exists",
        ),
        ("DROP VIEW IF EXISTS nothing", "does not exist"),
        ("DROP VIEW by_city", "View 'by_city' dropped"),
        (
            "CREATE VIEW \"of the city\" AS SELECT id FROM clients",
            "created",
        ),
    ] {
        let output = db.execute(sql).unwrap();
        assert!(matches!(&output, Output::Done(_)), "{output}");
        assert!(output.to_string().contains(told), "{output}");
    }
    assert_eq!(rows(&db, "SELECT COUNT(*) FROM \"of the city\""), ["4"]);
    // A name is free once its view is gone.
    run_all(&mut db, &["CREATE TABLE by_city (a INT)"]);
}

#[test]
fn the_rows_of_a_view_are_not_changed_through_it() {
    let mut db = shop();
    refused(
        &mut db,
        &[
            (
                "INSERT INTO of_recife VALUES (9, 'x')",
                "is a view, not a table",
            ),
            ("UPDATE of_recife SET name = 'x'", "is a view, not a table"),
            ("DELETE FROM of_recife", "is a view, not a table"),
            ("CREATE INDEX ON of_recife (id)", "is a view, not a table"),
            (
                "ALTER TABLE of_recife ADD COLUMN a INT",
                "is a view, not a table",
            ),
            (
                "CREATE TABLE t (a INT REFERENCES of_recife (id))",
                "not found",
            ),
            // They are rows of no table.
            ("SELECT rowid FROM of_recife", "'rowid' not found"),
            (
                "SELECT id FROM of_recife WHERE rowid = 1",
                "'rowid' not found",
            ),
        ],
    );
    run_all(
        &mut db,
        &["CREATE VIEW ids AS SELECT rowid, name FROM clients WHERE id > 2"],
    );
    assert_eq!(rows(&db, "SELECT rowid FROM ids WHERE rowid > 3"), ["4"]);
}

#[test]
fn what_a_view_needs_is_kept() {
    let mut db = shop();
    refused(
        &mut db,
        &[
            (
                "DROP TABLE clients",
                "cannot be dropped: view 'by_city' uses it",
            ),
            (
                "ALTER TABLE clients RENAME TO people",
                "view 'by_city' uses",
            ),
            (
                "ALTER TABLE clients RENAME COLUMN name TO n",
                "view 'of_recife' uses",
            ),
            (
                "ALTER TABLE clients DROP COLUMN spent",
                "view 'by_city' uses",
            ),
            (
                "ALTER TABLE clients MODIFY spent TEXT",
                "view 'by_city' uses",
            ),
            ("ALTER TABLE clients MODIFY city BOOLEAN", "'city'"),
        ],
    );
    run_all(
        &mut db,
        &[
            "ALTER TABLE clients ADD COLUMN age INT FIRST, MODIFY id TEXT",
            "CREATE VIEW whole AS SELECT * FROM clients",
            "ALTER TABLE clients DROP COLUMN age, ADD COLUMN email TEXT",
            // What it loses in one change it can get back in another.
            "ALTER TABLE clients RENAME COLUMN name TO n, RENAME COLUMN n TO name",
        ],
    );
    assert_eq!(
        db.query("SELECT * FROM whole").unwrap().columns,
        ["id", "name", "city", "spent", "email"]
    );
    run_all(
        &mut db,
        &["CREATE VIEW five (a, b, c, d, e) AS SELECT * FROM clients"],
    );
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE clients ADD COLUMN more INT",
                "view 'five' uses",
            ),
            ("ALTER TABLE clients DROP COLUMN email", "view 'five' uses"),
        ],
    );
}

/// The name is that of a column where there is one, and what a view says
/// would be about another thing from then on.
#[test]
fn the_row_id_of_a_view_does_not_become_a_column() {
    let mut db = shop();
    run_all(
        &mut db,
        &[
            "CREATE VIEW ids AS SELECT rowid AS id, name FROM clients",
            "CREATE VIEW of_ids AS SELECT id FROM ids",
            "CREATE TABLE t (rowid TEXT, a INT)",
            "INSERT INTO t VALUES ('x', 1)",
            "CREATE VIEW named AS SELECT rowid FROM t",
            "CREATE VIEW two (c, d) AS SELECT * FROM t",
        ],
    );
    let before = rows(&db, "SELECT * FROM ids");
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE clients ADD COLUMN rowid INT",
                "view 'ids' uses",
            ),
            (
                "ALTER TABLE clients RENAME COLUMN city TO town, RENAME COLUMN spent TO rowid",
                "view 'ids' uses",
            ),
            (
                "ALTER TABLE t DROP COLUMN rowid, ADD b INT",
                "view 'named' uses",
            ),
            (
                "ALTER TABLE t RENAME COLUMN rowid TO r",
                "view 'named' uses",
            ),
        ],
    );
    assert_eq!(rows(&db, "SELECT * FROM ids"), before);
    // Where it is in no view it can, and so can what leaves it as it was.
    run_all(
        &mut db,
        &[
            "ALTER TABLE t ADD COLUMN b INT, DROP COLUMN b, MODIFY rowid TEXT NOT NULL",
            "DROP VIEW of_ids",
            "DROP VIEW ids",
            "ALTER TABLE clients ADD COLUMN rowid INT",
            "DROP VIEW named",
            "ALTER TABLE t DROP COLUMN rowid, ADD COLUMN b INT",
            "INSERT INTO t VALUES (2, 3)",
        ],
    );
    assert_eq!(rows(&db, "SELECT rowid, a FROM t"), ["1|1", "2|2"]);
    assert_eq!(rows(&db, "SELECT * FROM two"), ["1|NULL", "2|3"]);
}

#[test]
fn views_are_saved_undone_and_copied() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (a INT, \"b c\" TEXT)",
            "INSERT INTO t VALUES (1, 'it''s'), (2, 'x')",
            "CREATE VIEW v (\"the b\") AS SELECT \"b c\" AS x FROM t WHERE \"b c\" <> 'x' ORDER BY 1 DESC NULLS LAST LIMIT 5 OFFSET 0",
            "BEGIN",
            "DROP VIEW v",
            "CREATE VIEW w AS SELECT a FROM t",
            "ROLLBACK",
            "BEGIN",
            "CREATE VIEW u AS SELECT DISTINCT a FROM t",
            "COMMIT",
        ],
    );
    let before = db.views.clone();
    drop(db);
    let db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(db.views, before);
    let mut names: Vec<&str> = db.views.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(names, ["u", "v"]);
    assert_eq!(rows(&db, "SELECT \"the b\" FROM v"), ["it's"]);

    drop(db);
    for (sql, count) in [
        ("CREATE VIEW last AS SELECT a FROM t", 3),
        ("DROP VIEW last", 2),
    ] {
        let mut db = FerrousDB::open(dir.db_file()).unwrap();
        run_all(&mut db, &[sql]);
        drop(db);
        let db = FerrousDB::open(dir.db_file()).unwrap();
        assert_eq!(db.views.len(), count, "{sql}");
    }
    let db = FerrousDB::open(dir.db_file()).unwrap();

    // As a statement it makes the same view.
    let sql = db.views["v"].to_sql();
    let mut other = FerrousDB::in_memory();
    run_all(&mut other, &["CREATE TABLE t (a INT, \"b c\" TEXT)", &sql]);
    assert_eq!(other.views["v"], db.views["v"], "{sql}");
    let log = std::fs::read_to_string(dir.path().join("ferrousdb.log")).unwrap();
    assert!(
        log.contains("CREATE VIEW v (\\\"the b\\\") AS SELECT"),
        "{log}"
    );
    assert!(log.contains("DROP VIEW v"));
}

#[test]
fn the_library_makes_views_without_sql_for_the_rest() {
    let mut db = shop();
    db.create_view(
        "rich",
        vec!["who".into()],
        "SELECT name FROM clients WHERE spent > 5",
    )
    .unwrap();
    assert_eq!(rows(&db, "SELECT * FROM rich"), ["Ana", "Bia"]);
    for query in [
        "DELETE FROM clients",
        "",
        "SELECT name FROM clients; SELECT 1",
    ] {
        assert!(db.create_view("bad", Vec::new(), query).is_err(), "{query}");
    }
    db.drop_view("rich").unwrap();
    assert!(db.drop_view("rich").is_err());
}

/// What only a damaged file, or a program, can leave.
#[test]
fn a_view_that_cannot_be_read_is_told_and_stops_nothing() {
    let mut db = shop();
    for (name, query) in [
        ("loop_a", "SELECT * FROM loop_b"),
        ("loop_b", "SELECT * FROM loop_a"),
        ("lost", "SELECT a FROM nothing"),
        ("not_sql", "SELECT SELECT"),
    ] {
        let view = View {
            name: name.to_string(),
            columns: Vec::new(),
            query: query.to_string(),
        };
        db.views.insert(name.to_string(), view);
    }
    let found = db.check_integrity();
    assert_eq!(found.views, 6);
    let told: Vec<_> = (found.problems.iter())
        .map(|one| (one.table.as_deref().unwrap(), one.fault.clone()))
        .collect();
    assert_eq!(
        told.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        ["loop_a", "loop_b", "lost", "not_sql"]
    );
    assert!((told.iter()).all(|(_, fault)| matches!(fault, Fault::UnreadableView(_))));
    assert!(db.query("SELECT * FROM loop_a").is_err());
    run_all(
        &mut db,
        &[
            "ALTER TABLE clients ADD COLUMN x INT",
            "DROP VIEW lost",
            "DROP VIEW loop_a",
            "DROP VIEW by_city",
            "DROP VIEW of_recife",
            "DROP TABLE clients",
        ],
    );
}
