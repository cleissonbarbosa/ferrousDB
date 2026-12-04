"""LangGraph-compatible checkpointer backed by FerrousDB.

Subclasses ``langgraph.checkpoint.base.BaseCheckpointSaver`` automatically when
LangGraph is installed, and works standalone with the identical checkpoint tuple
contract when LangGraph is not installed.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from typing import Any, Dict, Iterator, List, Optional, Sequence, Tuple

from .dbapi import DBAPIConnection, connect

try:
    from langgraph.checkpoint.base import BaseCheckpointSaver, CheckpointTuple  # type: ignore
except ImportError:

    class BaseCheckpointSaver:  # type: ignore[no-redef]
        pass

    @dataclass
    class CheckpointTuple:  # type: ignore[no-redef]
        config: Dict[str, Any]
        checkpoint: Dict[str, Any]
        metadata: Dict[str, Any]
        parent_config: Optional[Dict[str, Any]] = None
        pending_writes: Optional[List[Tuple[str, str, Any]]] = None


class FerrousSaver(BaseCheckpointSaver):
    """Durable LangGraph checkpoint saver using FerrousDB strict tables and restore points."""

    def __init__(self, conn: DBAPIConnection) -> None:
        super().__init__()
        self.conn = conn
        self.setup()

    @classmethod
    def from_conn_string(cls, path: str = ":memory:", **kwargs: Any) -> "FerrousSaver":
        return cls(connect(path, **kwargs))

    def setup(self) -> None:
        self.conn.execute(
            """
            CREATE TABLE IF NOT EXISTS langgraph_checkpoints (
                thread_id TEXT NOT NULL,
                checkpoint_ns TEXT NOT NULL,
                checkpoint_id TEXT NOT NULL,
                parent_checkpoint_id TEXT,
                checkpoint_json TEXT NOT NULL,
                metadata_json TEXT NOT NULL,
                PRIMARY KEY (thread_id, checkpoint_ns, checkpoint_id)
            )
            """
        )
        self.conn.execute(
            """
            CREATE TABLE IF NOT EXISTS langgraph_writes (
                thread_id TEXT NOT NULL,
                checkpoint_ns TEXT NOT NULL,
                checkpoint_id TEXT NOT NULL,
                task_id TEXT NOT NULL,
                idx INTEGER NOT NULL,
                channel TEXT NOT NULL,
                value_json TEXT NOT NULL,
                PRIMARY KEY (thread_id, checkpoint_ns, checkpoint_id, task_id, idx)
            )
            """
        )

    def put(
        self,
        config: Dict[str, Any],
        checkpoint: Dict[str, Any],
        metadata: Dict[str, Any],
        new_versions: Optional[Dict[str, Any]] = None,
    ) -> Dict[str, Any]:
        del new_versions
        cfg = config.get("configurable", {})
        thread_id = str(cfg["thread_id"])
        checkpoint_ns = str(cfg.get("checkpoint_ns", ""))
        checkpoint_id = str(checkpoint["id"])
        parent_id = cfg.get("checkpoint_id")

        self.conn.execute(
            """
            INSERT OR REPLACE INTO langgraph_checkpoints
                (thread_id, checkpoint_ns, checkpoint_id, parent_checkpoint_id, checkpoint_json, metadata_json)
            VALUES (?, ?, ?, ?, ?, ?)
            """,
            (
                thread_id,
                checkpoint_ns,
                checkpoint_id,
                str(parent_id) if parent_id is not None else None,
                json.dumps(checkpoint, sort_keys=True),
                json.dumps(metadata, sort_keys=True),
            ),
        )
        return {
            "configurable": {
                "thread_id": thread_id,
                "checkpoint_ns": checkpoint_ns,
                "checkpoint_id": checkpoint_id,
            }
        }

    def put_writes(
        self,
        config: Dict[str, Any],
        writes: Sequence[Tuple[str, Any]],
        task_id: str,
    ) -> None:
        cfg = config.get("configurable", {})
        thread_id = str(cfg["thread_id"])
        checkpoint_ns = str(cfg.get("checkpoint_ns", ""))
        checkpoint_id = str(cfg["checkpoint_id"])
        for idx, (channel, value) in enumerate(writes):
            self.conn.execute(
                """
                INSERT OR REPLACE INTO langgraph_writes
                    (thread_id, checkpoint_ns, checkpoint_id, task_id, idx, channel, value_json)
                VALUES (?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    thread_id,
                    checkpoint_ns,
                    checkpoint_id,
                    str(task_id),
                    idx,
                    str(channel),
                    json.dumps(value),
                ),
            )

    def get_tuple(self, config: Dict[str, Any]) -> Optional[CheckpointTuple]:
        cfg = config.get("configurable", {})
        thread_id = str(cfg["thread_id"])
        checkpoint_ns = str(cfg.get("checkpoint_ns", ""))
        checkpoint_id = cfg.get("checkpoint_id")

        if checkpoint_id is not None:
            cur = self.conn.execute(
                """
                SELECT checkpoint_id, parent_checkpoint_id, checkpoint_json, metadata_json
                FROM langgraph_checkpoints
                WHERE thread_id = ? AND checkpoint_ns = ? AND checkpoint_id = ?
                """,
                (thread_id, checkpoint_ns, str(checkpoint_id)),
            )
        else:
            cur = self.conn.execute(
                """
                SELECT checkpoint_id, parent_checkpoint_id, checkpoint_json, metadata_json
                FROM langgraph_checkpoints
                WHERE thread_id = ? AND checkpoint_ns = ?
                ORDER BY checkpoint_id DESC
                LIMIT 1
                """,
                (thread_id, checkpoint_ns),
            )
        row = cur.fetchone()
        if row is None:
            return None

        cid, parent_id, cp_json, meta_json = row
        wcur = self.conn.execute(
            """
            SELECT task_id, channel, value_json
            FROM langgraph_writes
            WHERE thread_id = ? AND checkpoint_ns = ? AND checkpoint_id = ?
            ORDER BY idx ASC
            """,
            (thread_id, checkpoint_ns, cid),
        )
        pending_writes = [(t, ch, json.loads(vj)) for (t, ch, vj) in wcur.fetchall()]
        parent_cfg = (
            {
                "configurable": {
                    "thread_id": thread_id,
                    "checkpoint_ns": checkpoint_ns,
                    "checkpoint_id": parent_id,
                }
            }
            if parent_id is not None
            else None
        )
        return CheckpointTuple(
            config={
                "configurable": {
                    "thread_id": thread_id,
                    "checkpoint_ns": checkpoint_ns,
                    "checkpoint_id": cid,
                }
            },
            checkpoint=json.loads(cp_json),
            metadata=json.loads(meta_json),
            parent_config=parent_cfg,
            pending_writes=pending_writes,
        )

    def list(
        self,
        config: Optional[Dict[str, Any]],
        *,
        limit: Optional[int] = None,
    ) -> Iterator[CheckpointTuple]:
        cfg = (config or {}).get("configurable", {})
        thread_id = cfg.get("thread_id")
        checkpoint_ns = cfg.get("checkpoint_ns")
        clauses: List[str] = []
        params: List[Any] = []
        if thread_id is not None:
            clauses.append("thread_id = ?")
            params.append(str(thread_id))
        if checkpoint_ns is not None:
            clauses.append("checkpoint_ns = ?")
            params.append(str(checkpoint_ns))
        where = f"WHERE {' AND '.join(clauses)}" if clauses else ""
        lim = f" LIMIT {int(limit)}" if limit is not None else ""
        cur = self.conn.execute(
            f"""
            SELECT thread_id, checkpoint_ns, checkpoint_id
            FROM langgraph_checkpoints
            {where}
            ORDER BY checkpoint_id DESC{lim}
            """,
            params,
        )
        for tid, ns, cid in cur.fetchall():
            tup = self.get_tuple(
                {"configurable": {"thread_id": tid, "checkpoint_ns": ns, "checkpoint_id": cid}}
            )
            if tup is not None:
                yield tup

    def delete_thread(self, thread_id: str) -> None:
        self.conn.execute("DELETE FROM langgraph_writes WHERE thread_id = ?", (thread_id,))
        self.conn.execute("DELETE FROM langgraph_checkpoints WHERE thread_id = ?", (thread_id,))

    def save_restore_point(self, name: str) -> None:
        """Create a whole-database FerrousDB restore point for instant agent rollback."""
        self.conn.create_restore_point(name)

    def undo_to_restore_point(self, name: str) -> None:
        """Roll back the entire agent checkpoint store to a saved restore point."""
        self.conn.restore_to(name)
