//! Deleting nearly all of a range of a large table leaves its tree with parts
//! of different heights: what is left has to be all there, and once.

use ferrous_db::{DataType, Database};

const ROWS: i64 = 120_000;

fn numbers(conn: &ferrous_db::Connection, sql: &str) -> Vec<i64> {
    let number = |row: &Vec<Option<DataType>>| match row[0] {
        Some(DataType::Integer(n)) => n,
        ref other => panic!("{other:?} is not a number"),
    };
    conn.query(sql).unwrap().rows.iter().map(number).collect()
}

#[test]
fn what_a_sparse_delete_leaves_is_all_there() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    let table = "CREATE TABLE log (id INTEGER PRIMARY KEY, day INTEGER NOT NULL, line TEXT)";
    conn.execute(table).unwrap();
    conn.execute("CREATE INDEX log_day ON log (day)").unwrap();
    conn.execute("BEGIN").unwrap();
    for first in (1..=ROWS).step_by(500) {
        let row = |id: i64| format!("({id}, {}, 'line {id}')", id + ROWS);
        let rows: Vec<String> = (first..first + 500).map(row).collect();
        conn.execute(&format!("INSERT INTO log VALUES {}", rows.join(", ")))
            .unwrap();
    }
    conn.execute("COMMIT").unwrap();

    let mut left: Vec<i64> = (1..=ROWS).collect();
    let mut delete = |condition: &str, goes: &dyn Fn(i64) -> bool| {
        conn.execute(&format!("DELETE FROM log WHERE {condition}"))
            .unwrap();
        left.retain(|&id| !goes(id));
        for order in ["id", "day"] {
            let found = numbers(&conn, &format!("SELECT id FROM log ORDER BY {order}"));
            assert!(
                found == left,
                "after {condition}, by {order}: {} rows of {}",
                found.len(),
                left.len()
            );
        }
    };
    delete("id BETWEEN 40000 AND 100000 AND id % 20000 > 5", &|id| {
        (40_000..=100_000).contains(&id) && id % 20_000 > 5
    });
    // The first of these once took the last page of rows before it as well.
    for id in [60_000, 60_005, 80_000] {
        delete(&format!("id = {id}"), &|other| other == id);
    }
}
