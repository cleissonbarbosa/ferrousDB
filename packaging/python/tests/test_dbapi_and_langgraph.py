import tempfile
import unittest
from pathlib import Path

import ferrousdb
from ferrousdb import (
    ExecutionLimits,
    FerrousSaver,
    IntegrityError,
    OperationalError,
    ProgrammingError,
    connect,
)


class DbApiAndLangGraphTests(unittest.TestCase):
    def test_pep249_dbapi_crud_params_transactions_and_errors(self) -> None:
        self.assertEqual(ferrousdb.apilevel, "2.0")
        self.assertEqual(ferrousdb.paramstyle, "qmark")

        with connect(":memory:") as conn:
            cur = conn.cursor()
            cur.execute(
                "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE, score REAL)"
            )
            cur.executemany(
                "INSERT INTO users (name, score) VALUES (?, ?)",
                [("Ada", 9.5), ("Bob", 8.0), ("O'Brien", 7.25)],
            )
            self.assertEqual(cur.rowcount, 3)

            cur.execute("SELECT id, name, score FROM users WHERE score >= ? ORDER BY id", (8.0,))
            self.assertEqual([d[0] for d in cur.description], ["id", "name", "score"])
            self.assertEqual(cur.fetchone(), (1, "Ada", 9.5))
            self.assertEqual(cur.fetchall(), [(2, "Bob", 8.0)])

            # IntegrityError on duplicate UNIQUE
            with self.assertRaises(IntegrityError) as ctx:
                cur.execute("INSERT INTO users (name, score) VALUES (?, ?)", ("Ada", 1.0))
            self.assertIsNotNone(ctx.exception.diagnostic)

            # ProgrammingError on syntax / unknown table
            with self.assertRaises(ProgrammingError):
                cur.execute("SELECT * FROM nonexistent_table")

            # Engine-enforced limits surface as OperationalError
            conn.set_limits(ExecutionLimits(allow_unfiltered_write=False))
            with self.assertRaises(OperationalError):
                cur.execute("DELETE FROM users")

            # Preview dry-run works via DB-API connection
            prev = conn.preview("UPDATE users SET score = 10.0 WHERE id = ?", (1,))
            self.assertEqual(len(prev["changes"]), 1)

    def test_langgraph_ferrous_saver_checkpoint_and_restore(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            db_path = str(Path(tmp) / "agent.ferrous")
            saver = FerrousSaver.from_conn_string(db_path)
            cfg1 = {"configurable": {"thread_id": "t1", "checkpoint_ns": ""}}
            saved1 = saver.put(
                cfg1,
                {"id": "cp-001", "channel_values": {"messages": ["hello"]}},
                {"step": 1},
            )
            saver.put_writes(saved1, [("messages", "thinking...")], task_id="task-1")
            saver.save_restore_point("before_step2")

            saved2 = saver.put(
                saved1,
                {"id": "cp-002", "channel_values": {"messages": ["hello", "world"]}},
                {"step": 2},
            )
            latest = saver.get_tuple(cfg1)
            self.assertIsNotNone(latest)
            self.assertEqual(latest.checkpoint["id"], "cp-002")
            self.assertEqual(latest.parent_config["configurable"]["checkpoint_id"], "cp-001")

            all_cps = list(saver.list(cfg1))
            self.assertEqual([c.checkpoint["id"] for c in all_cps], ["cp-002", "cp-001"])

            # Instant database-level rollback back to before step 2!
            saver.undo_to_restore_point("before_step2")
            rolled = saver.get_tuple(cfg1)
            self.assertIsNotNone(rolled)
            self.assertEqual(rolled.checkpoint["id"], "cp-001")
            self.assertEqual(rolled.pending_writes, [("task-1", "messages", "thinking...")])

            saver.delete_thread("t1")
            self.assertIsNone(saver.get_tuple(cfg1))
            saver.conn.close()


if __name__ == "__main__":
    unittest.main()
