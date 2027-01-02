"""Offline bot history tests using synthetic, isolated SQLite databases."""

from argparse import Namespace
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import link_bot_history as history


GROUP = "example:GroupMessage:12"
ALIAS = "livingmemory:global"
BOT = "800001"
OTHER = "800002"
MESSAGE = (GROUP, "assistant", "aiocqhttp", GROUP, BOT, '{"is_bot_message":true}')
DOC = dict(session_id=ALIAS, source_window={"session_id": GROUP}, source_session_id=GROUP,
           adapter_id="example", status="archived", visibility="public", disclosed=True)
MIGRATION = Path(__file__).resolve().parents[1] / "src/database/migrations/v27.sql"


def query(path, sql, args=()):
    with closing(sqlite3.connect(path)) as db, db:
        return db.execute(sql, args).fetchall()


class BotHistoryTests(unittest.TestCase):
    def setUp(self):
        folder = TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name)
        self.args = Namespace(db=root / "engram.db", backup_root=root, namespace="default", bot_env=None,
                              collection="sample.group_v1", plan=root / "plan.json", command="apply")
        self.messages = root / history.SOURCES[0] / "conversations.db"
        self.backup = root / history.SOURCES[0] / "livingmemory.db"
        with closing(sqlite3.connect(self.args.db)) as db, db:
            db.executescript("""
                CREATE TABLE memories(id INTEGER PRIMARY KEY, namespace, logical_key, kind, revision,
                                      content, valid_from, valid_until, superseded_at);
                CREATE TABLE vector_changes(memory_id);
                CREATE TABLE memory_batches(memory_id, namespace, profile_adapter, multi_author);
            """ + MIGRATION.read_text(encoding="utf-8"))
            for i, source in enumerate(history.SOURCES):
                folder = root / source
                folder.mkdir()
                conversation = folder / "conversations.db"
                memory = folder / "livingmemory.db"
                query(conversation, "CREATE TABLE sessions(session_id, platform)")
                query(conversation, "INSERT INTO sessions VALUES (?, 'aiocqhttp')", (GROUP,))
                query(conversation, "CREATE TABLE messages(session_id, role, platform, group_id, sender_id, metadata)")
                query(conversation, "INSERT INTO messages VALUES (?,?,?,?,?,?)", MESSAGE)
                query(memory, "CREATE TABLE documents(id, text, metadata)")
                doc = DOC if not i else dict(session_id=GROUP, source_window={"session_id": GROUP},
                                             persona_id="legacy-persona")
                query(memory, "INSERT INTO documents VALUES (1,'summary body',?)", (json.dumps(doc),))
                query(memory, """CREATE TABLE memory_atoms(id,content,parent_memory_id,session_id,
                             persona_id,status,expires_at,metadata)""")
                query(memory, "INSERT INTO memory_atoms VALUES (2,'fact body',1,?,?,'active',NULL,'{}')",
                      (doc["session_id"], doc.get("persona_id")))
                for index, category, kind in ((1, "summary", "summary"), (2, "atom", "fact")):
                    db.execute("INSERT INTO memories VALUES (?,'default',?,?,1,?,NULL,NULL,NULL)",
                               (index + 2*i, f"livingmemory/{source}/{category}/{index}", kind, f"{kind} body"))

    def sql(self, statement, args=()):
        return query(self.args.db, statement, args)

    def counts(self):
        self.args.plan = None
        return history.preview(self.args)["counts"][history.SOURCES[0]]

    def set_doc(self, **updates):
        query(self.backup, "UPDATE documents SET metadata=?", (json.dumps(dict(DOC, **updates)),))

    def test_preview_old_snapshot_write_through_v30_and_reject_future_schema(self):
        self.sql("PRAGMA user_version=26")
        self.assertEqual(history.preview(self.args)["records"], 4)
        with self.assertRaisesRegex(ValueError, "v27"):
            history.change(self.args)
        for version in (28, 29):
            self.sql(f"PRAGMA user_version={version}")
            self.assertEqual(history.change(self.args)["changed"], 4)
            with patch.object(self.args, "command", "revert"):
                self.assertEqual(history.change(self.args)["changed"], 4)
        self.sql("PRAGMA user_version=30")
        with patch.object(self.args, "plan", None):
            self.assertEqual(history.preview(self.args)["records"], 4)
        self.assertEqual(history.change(self.args)["changed"], 4)
        self.sql("PRAGMA user_version=31")
        for command in ("apply", "revert"):
            self.args.command = command
            with self.assertRaisesRegex(ValueError, "v30"):
                history.change(self.args)
        with patch.object(self.args, "plan", None), self.assertRaisesRegex(ValueError, "v30"):
            history.preview(self.args)
        self.sql("PRAGMA user_version=30")
        self.args.command = "revert"
        self.assertEqual(history.change(self.args)["changed"], 4)

    def test_both_sources_global_and_direct_replay_without_raw_data(self):
        query(self.messages, "INSERT INTO messages VALUES (?,?,?,?,?,?)",
              (GROUP, "assistant", "example", GROUP, OTHER, MESSAGE[-1]))
        self.set_doc(participant_identities=[{"is_bot": False, "sender_id": "11"},
                                             {"is_bot": False, "sender_id": "13"}])
        before = self.sql("SELECT * FROM memories")
        report = history.preview(self.args)
        self.assertEqual(report["records"], 4)
        output = self.args.plan.read_text(encoding="utf-8") + json.dumps(report)
        for raw in (GROUP, ALIAS, 'summary body', 'fact body', BOT, OTHER, 'legacy-persona'):
            self.assertNotIn(raw, output)
        self.assertEqual(history.change(self.args)["changed"], 4)
        self.assertEqual(history.change(self.args)["changed"], 0)
        self.assertEqual(self.sql("SELECT count(*) FROM history_collections"), [(4,)])
        self.assertEqual(self.sql("SELECT count(*) FROM vector_changes"), [(4,)])
        self.sql("INSERT INTO history_collections VALUES ('other',1,1,NULL)")
        self.args.command = "revert"
        self.assertEqual(history.change(self.args)["changed"], 4)
        self.assertEqual(history.change(self.args)["changed"], 0)
        self.assertEqual(self.sql("SELECT * FROM history_collections"), [("other", 1, 1, None)])
        self.assertEqual(self.sql("SELECT * FROM memories"), before)

    def test_ambiguous_and_placeholder_only_sessions_do_not_authorize(self):
        self.args.bot_env = "TEST_ARCHIVE_BOT"
        with patch.dict(os.environ, {self.args.bot_env: BOT}):
            query(self.messages, "INSERT INTO messages VALUES (?,?,?,?,?,?)", (*MESSAGE[:4], OTHER, MESSAGE[-1]))
            self.assertEqual(self.counts()["unverified_group"], 2)
            for sql in ("platform='example'", "role='user'", "group_id='wrong'", "sender_id='bot'",
                        "sender_id='0'", "metadata='{\"is_bot_message\":false}'"):
                with self.subTest(sql=sql):
                    query(self.messages, "DELETE FROM messages")
                    query(self.messages, "INSERT INTO messages VALUES (?,?,?,?,?,?)", MESSAGE)
                    query(self.messages, "UPDATE messages SET " + sql)
                    self.assertEqual(self.counts()["unverified_group"], 2)
            query(self.messages, "UPDATE messages SET metadata='{}',sender_id=?", (OTHER,))
            self.set_doc(participant_identities=[dict(is_bot=False, sender_id=BOT)])
            self.assertEqual(self.counts()["different_bot"], 2)
        self.args.bot_env = None
        with self.assertRaisesRegex(ValueError, "unique common"):
            self.counts()

    def test_conflicting_or_private_sources_and_hidden_documents(self):
        private = "example:FriendMessage:12"
        for update in (dict(source_window={"session_id": private}, source_session_id=private),
                       dict(session_id=private), dict(adapter_id="foreign"), dict(source_session_id=private),
                       dict(source_windows=[{"session_id": private}]), dict(consolidated_from=[1, 2]),
                       dict(visibility="private"), dict(disclosed=False), dict(status="forgotten"),
                       dict(expires_at=1), dict(source_window=None),
                       dict(participant_identities=[dict(is_bot=False, sender_id=BOT)]),
                       dict(participant_identities=[dict(is_bot=True, sender_id=OTHER, platform="example")])):
            with self.subTest(update=update):
                self.set_doc(**update)
                self.assertEqual(self.counts()["skipped"], 2)

    def test_invalid_atoms_and_inactive_destination(self):
        for statement in ("expires_at=1", "status='expired'", "parent_memory_id=9", "session_id='different'",
                          "persona_id='different'", "metadata='{\"adapter_id\":\"different\"}'",
                          "metadata='{\"source_session_id\":\"different\"}'", "content='edited'"):
            with self.subTest(statement=statement):
                query(self.backup, "UPDATE memory_atoms SET " + statement)
                self.assertEqual(self.counts()["skipped"], 1)
                query(self.backup, """UPDATE memory_atoms SET expires_at=NULL, status='active', parent_memory_id=1,
                      session_id=?, persona_id=NULL, metadata='{}', content='fact body'""", (ALIAS,))
        self.sql("UPDATE memories SET valid_until='2000-01-01' WHERE id=1")
        self.sql("UPDATE memories SET superseded_at='2000-01-01' WHERE id=2")
        self.assertEqual(self.counts()["inactive_target"], 2)

    def test_changed_target_or_source_aborts_whole_plan(self):
        history.preview(self.args)
        for update in ("revision=2", "content='new'", "kind='summary'", "namespace='elsewhere'",
                       "logical_key='unverified'"):
            with self.subTest(update=update):
                self.sql("UPDATE memories SET " + update + " WHERE id=4")
                with self.assertRaisesRegex(ValueError, "changed"):
                    history.change(self.args)
                self.assertEqual(self.sql("SELECT * FROM history_collections"), [])
                self.sql("""UPDATE memories SET revision=1, content='fact body', kind='fact', namespace='default',
                          logical_key=? WHERE id=4""", (f"livingmemory/{history.SOURCES[1]}/atom/2",))
        self.set_doc(source_windows=[{"session_id": GROUP}])
        with self.assertRaisesRegex(ValueError, "changed"):
            history.change(self.args)
        self.assertEqual(self.sql("SELECT * FROM history_collections"), [])

    def test_plan_and_collection_conflicts_never_overwrite_links(self):
        history.preview(self.args)
        with self.assertRaises(FileExistsError):
            history.preview(self.args)
        self.sql("INSERT INTO history_collections VALUES (?,1,8,NULL)", (self.args.collection,))
        with self.assertRaisesRegex(ValueError, "differs"):
            history.change(self.args)
        self.args.command = "revert"
        self.assertEqual(history.change(self.args)["changed"], 0)
        self.assertEqual(self.sql("SELECT memory_revision FROM history_collections"), [(8,)])
        with self.assertRaisesRegex(ValueError, "empty collection"):
            history.preview(self.args)
        data = json.loads(self.args.plan.read_text(encoding="utf-8"))
        data["records"].pop()
        self.args.plan.write_text(json.dumps(data), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "plan mismatch"):
            history.change(self.args)

    @patch.object(history.time, "time", return_value=1000)
    def test_earliest_expiry_rechecked_and_persisted_with_fractions(self, clock):
        self.set_doc(expires_at=1020.25)
        query(self.backup, "UPDATE memory_atoms SET expires_at=1040.125, metadata='{\"expires_at\":1030}'")
        legacy = self.args.backup_root / history.SOURCES[1] / "livingmemory.db"
        query(legacy, "UPDATE memory_atoms SET expires_at=1010.5, metadata='{\"expires_at\":1010.75}'")
        history.preview(self.args)
        expected = [1020.25, 1020.25, None, 1010.5]
        plan = json.loads(self.args.plan.read_text(encoding="utf-8"))
        self.assertEqual([row["expires_at"] for row in plan["records"]], expected)
        clock.return_value = 1010.5
        with self.assertRaisesRegex(ValueError, "changed"):
            history.change(self.args)
        clock.return_value = 1000
        self.assertEqual(history.change(self.args)["changed"], 4)
        self.assertEqual(self.sql("SELECT expires_at FROM history_collections ORDER BY memory_id"),
                         [(v,) for v in expected])
        self.sql("UPDATE history_collections SET expires_at=1010.75 WHERE memory_id=4")
        with self.assertRaisesRegex(ValueError, "differs"):
            history.change(self.args)
        self.args.command = "revert"
        self.assertEqual(history.change(self.args)["changed"], 3)
        self.assertEqual(self.sql("SELECT memory_id FROM history_collections"), [(4,)])

    def test_revert_ignores_cascades_and_keeps_replaced_links(self):
        history.preview(self.args)
        history.change(self.args)
        self.sql("UPDATE memories SET revision=2, content='edited' WHERE id IN (1,3)")
        self.sql("UPDATE history_collections SET memory_revision=2 WHERE memory_id=3")
        with closing(sqlite3.connect(self.args.db)) as db, db:
            db.execute("PRAGMA foreign_keys=ON")
            db.execute("DELETE FROM memories WHERE id=2")
        self.args.command = "revert"
        self.assertEqual(history.change(self.args)["changed"], 2)
        self.assertEqual(history.change(self.args)["changed"], 0)
        self.assertEqual(self.sql("SELECT memory_id, memory_revision FROM history_collections"), [(3, 2)])

    def test_mid_transaction_failure_rolls_back_links_and_trigger_effects(self):
        history.preview(self.args)
        self.sql("""CREATE TRIGGER simulated_failure BEFORE INSERT ON history_collections
                    WHEN new.memory_id=3 BEGIN SELECT raise(ABORT,'write failed'); END""")
        with self.assertRaises(sqlite3.IntegrityError):
            history.change(self.args)
        self.assertEqual(self.sql("SELECT * FROM history_collections"), [])
        self.assertEqual(self.sql("SELECT * FROM vector_changes"), [])


if __name__ == "__main__":
    unittest.main()
