"""Local window and retry state for one plugin instance."""

import hashlib
import json
import sqlite3
import time
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Literal


def digest(value: object) -> str:
    encoded = json.dumps(value, ensure_ascii=True, sort_keys=True).encode("ascii")
    return hashlib.sha256(encoded).hexdigest()


class Spool:
    def __init__(self, path: Path):
        self.db = sqlite3.connect(path)
        self.db.row_factory = sqlite3.Row
        self.db.executescript("""
            CREATE TABLE IF NOT EXISTS turns (
                seq INTEGER PRIMARY KEY, scope TEXT NOT NULL, turn_id TEXT NOT NULL,
                user_text TEXT, assistant_text TEXT, batch_id TEXT,
                received_at INTEGER NOT NULL, profile_group TEXT, private_author INTEGER NOT NULL DEFAULT 0,
                profile_sample INTEGER NOT NULL DEFAULT 0, cognition INTEGER NOT NULL DEFAULT 0,
                UNIQUE(scope, turn_id)
            );
            CREATE INDEX IF NOT EXISTS turns_scope ON turns(scope, batch_id, seq);
            CREATE TABLE IF NOT EXISTS batches (
                id TEXT PRIMARY KEY, scope TEXT NOT NULL UNIQUE, summary TEXT,
                attempts INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS failed_batches (
                batch_id TEXT NOT NULL, scope TEXT NOT NULL, summary TEXT NOT NULL,
                messages TEXT NOT NULL, http_status INTEGER NOT NULL,
                attempts INTEGER NOT NULL, failed_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS queue_metrics (
                name TEXT PRIMARY KEY, count INTEGER NOT NULL
            );
        """)
        # Keep existing scope and deduplication keys. Never infer permissions or
        # missing author data for pending turns from an older queue.
        columns = {row["name"] for row in self.db.execute("PRAGMA table_info(turns)")}
        if "profile_group" not in columns:
            self.db.execute("ALTER TABLE turns ADD COLUMN profile_group TEXT")
        if "private_author" not in columns:
            self.db.execute("ALTER TABLE turns ADD COLUMN private_author INTEGER NOT NULL DEFAULT 0")
        if "profile_sample" not in columns:
            self.db.execute("ALTER TABLE turns ADD COLUMN profile_sample INTEGER NOT NULL DEFAULT 0")
        if "cognition" not in columns:
            self.db.execute("ALTER TABLE turns ADD COLUMN cognition INTEGER NOT NULL DEFAULT 0")

    @contextmanager
    def transaction(self) -> Iterator[None]:
        self.db.execute("BEGIN IMMEDIATE")
        with self.db:
            yield

    def append(self, scope: str, turn_id: str, user: str, assistant: str, *,
               profile_group: str | None = None, private_author: bool = False,
               profile_sample: bool = False, cognition: bool = False) -> Literal["accepted", "duplicate", "full"]:
        now = int(time.time())
        with self.transaction():
            self.db.execute(
                "DELETE FROM turns WHERE user_text IS NULL AND received_at < ?",
                (now - 30 * 86400,),
            )
            if self.db.execute("SELECT 1 FROM turns WHERE scope = ? AND turn_id = ?", (scope, turn_id)).fetchone():
                return "duplicate"
            inserted = self.db.execute("""
                INSERT INTO turns (scope, turn_id, user_text, assistant_text, received_at,
                                   profile_group, private_author, profile_sample, cognition)
                SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?
                WHERE (SELECT COUNT(*) FROM turns WHERE user_text IS NOT NULL) < 4096
                  AND (SELECT COUNT(*) FROM turns WHERE scope = ? AND user_text IS NOT NULL) < 240
                """, (scope, turn_id, user, assistant, now, profile_group, private_author is True,
                      profile_sample is True, cognition is True, scope))
            if inserted.rowcount:
                return "accepted"
            self.db.execute("""
                INSERT INTO queue_metrics (name, count) VALUES ('rejected_full', 1)
                ON CONFLICT(name) DO UPDATE SET count = count + 1
            """)
            return "full"

    def next_batch(self, size: int, idle_seconds: int = 0) -> sqlite3.Row | None:
        with self.transaction():
            now = int(time.time())
            # Reselecting an existing batch never changes its window or ID.
            existing = self.db.execute(
                "SELECT * FROM batches WHERE retry_at <= ? ORDER BY retry_at LIMIT 1", (now,),
            ).fetchone()
            if existing:
                return existing
            row = self.db.execute("""
                SELECT turns.scope FROM turns LEFT JOIN batches ON turns.scope = batches.scope
                WHERE turns.user_text IS NOT NULL AND batches.id IS NULL
                GROUP BY turns.scope
                HAVING COUNT(*) >= ? OR (? > 0 AND MAX(turns.received_at) <= ?)
                ORDER BY MIN(turns.seq) LIMIT 1
                """, (size, idle_seconds, now - idle_seconds)).fetchone()
            if row is None:
                return None
            scope = row["scope"]
            turns = self.db.execute("""
                SELECT seq, turn_id FROM turns WHERE scope = ? AND user_text IS NOT NULL
                ORDER BY seq LIMIT ?
                """, (scope, size)).fetchall()
            batch_id = digest((scope, [turn["turn_id"] for turn in turns]))
            self.db.execute("INSERT INTO batches (id, scope) VALUES (?, ?)", (batch_id, scope))
            self.db.executemany(
                "UPDATE turns SET batch_id = ? WHERE seq = ?",
                [(batch_id, turn["seq"]) for turn in turns],
            )
            return self.db.execute("SELECT * FROM batches WHERE id = ?", (batch_id,)).fetchone()

    def messages(self, batch_id: str) -> list[dict[str, str]]:
        return self.batch_contents(batch_id)[0]

    def batch_permissions(self, batch_id: str) -> tuple[bool, bool, bool]:
        # The private actor and both permissions apply to the entire window.
        private, sample, cognition = self.db.execute(
            "SELECT MIN(private_author), MIN(profile_sample), MIN(cognition) FROM turns WHERE batch_id = ?", (batch_id,),
        ).fetchone()
        return private == 1, sample == 1, cognition == 1

    def batch_contents(self, batch_id: str) -> tuple[list[dict[str, str]], str | None, list[str]]:
        rows = self.db.execute("SELECT * FROM turns WHERE batch_id = ? ORDER BY seq", (batch_id,))
        messages = []
        groups = set()
        user_ids = []
        for row in rows:
            for role, column in (("user", "user_text"), ("assistant", "assistant_text")):
                key = f"{row['turn_id']}:{role}"
                messages.append({"id": key, "role": role, "content": row[column]})
                if role == "user" and row["profile_group"] is not None:
                    groups.add(row["profile_group"])
                    user_ids.append(key)
        # A request can name only one group. Ambiguous windows still archive normally.
        if len(groups) != 1:
            return messages, None, []
        return messages, groups.pop(), user_ids

    def save_summary(self, batch_id: str, summary: str) -> None:
        with self.db:
            self.db.execute("UPDATE batches SET summary = ? WHERE id = ?", (summary, batch_id))

    def retry(self, batch_id: str, attempts: int) -> None:
        retry_at = int(time.time()) + min(300, 5 * 2 ** min(attempts, 6))
        with self.db:
            self.db.execute(
                "UPDATE batches SET attempts = ?, retry_at = ? WHERE id = ?",
                (attempts + 1, retry_at, batch_id),
            )

    def finish(self, batch_id: str, *, failed_status: int | None = None) -> None:
        with self.transaction():
            if failed_status is not None:
                self.db.execute("""
                    INSERT INTO failed_batches (batch_id, scope, summary, messages, http_status, attempts, failed_at)
                    SELECT id, scope, summary, ?, ?, attempts + 1, ? FROM batches WHERE id = ?
                """, (json.dumps(self.messages(batch_id), ensure_ascii=False), failed_status, int(time.time()), batch_id))
            self.db.execute("""
                UPDATE turns SET user_text = NULL, assistant_text = NULL, batch_id = NULL, profile_group = NULL,
                    private_author = 0, profile_sample = 0, cognition = 0, received_at = ? WHERE batch_id = ?
                """, (int(time.time()), batch_id))
            self.db.execute("DELETE FROM batches WHERE id = ?", (batch_id,))
