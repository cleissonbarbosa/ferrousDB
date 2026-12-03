import os
import tempfile
import unittest
from pathlib import Path

from ferrousdb import (
    Database,
    ExecutionLimits,
    FERROUS_ERR_LIMIT,
    FERROUS_ERR_READONLY,
    FerrousError,
)


class SmokeTest(unittest.TestCase):
    def test_in_memory_query_preview_limits_and_undo(self) -> None:
        with Database.in_memory() as db, db.connect() as conn:
            conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
            conn.execute("INSERT INTO users VALUES (1, 'Ada'), (2, 'Bob')")
            conn.create_restore_point("init")

            prev = conn.preview("UPDATE users SET name = 'Grace' WHERE id = 1")
            self.assertEqual(prev["rows_affected"], 1)

            cols, rows = conn.query("SELECT id, name FROM users ORDER BY id")
            self.assertEqual(cols, ["id", "name"])
            self.assertEqual(rows, [[1, "Ada"], [2, "Bob"]])

            conn.set_limits(
                ExecutionLimits(
                    allow_unfiltered_write=False,
                    allow_drop=False,
                    max_rows_affected=1,
                )
            )
            with self.assertRaises(FerrousError) as ctx:
                conn.execute("DELETE FROM users")
            self.assertEqual(ctx.exception.code, FERROUS_ERR_LIMIT)
            self.assertEqual(ctx.exception.diagnostic["code"], "FERROUS_ERR_LIMIT")

            conn.execute("UPDATE users SET name = 'Grace' WHERE id = 1")
            conn.restore_to("init")
            _, rows_after = conn.query("SELECT name FROM users WHERE id = 1")
            self.assertEqual(rows_after, [["Ada"]])

    def test_read_only_on_disk(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            db_path = Path(tmp) / "ro.ferrous"
            with Database.open(str(db_path)) as db, db.connect() as conn:
                conn.execute("CREATE TABLE kv (k TEXT PRIMARY KEY, v INTEGER)")
                conn.execute("INSERT INTO kv VALUES ('a', 1)")

            with Database.open(str(db_path), read_only=True) as ro, ro.connect() as conn:
                _, rows = conn.query("SELECT k, v FROM kv")
                self.assertEqual(rows, [["a", 1]])
                with self.assertRaises(FerrousError) as ctx:
                    conn.execute("INSERT INTO kv VALUES ('b', 2)")
                self.assertEqual(ctx.exception.code, FERROUS_ERR_READONLY)
                self.assertEqual(ctx.exception.diagnostic["code"], "FERROUS_ERR_READONLY")


if __name__ == "__main__":
    unittest.main()
