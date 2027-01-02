"""Run with python -B scripts/test_import_graph.py. Uses only temporary fixtures."""

from contextlib import closing, redirect_stderr, redirect_stdout
import io
import json
from pathlib import Path
import sqlite3
import tempfile
import time
import unittest
from unittest.mock import patch

if __package__:
    from . import import_graph as graph
else:
    import import_graph as graph


CURRENT, LEGACY = graph.SOURCES
SRC = Path(__file__).resolve().parents[1] / "src"
BODY = "private atom body"
SUMMARY = "private summary containing " + BODY
SESSION = "private merged session"
PERSONA = "private persona"
ROOM = "private original room"


def create_backup(path, source):
    path.parent.mkdir()
    with closing(sqlite3.connect(path)) as db, db:
        db.executescript("""
            CREATE TABLE documents(id INTEGER PRIMARY KEY, text, metadata);
            CREATE TABLE memory_atoms(id INTEGER PRIMARY KEY, parent_memory_id, content,
                                      session_id, persona_id, status, expires_at);
            CREATE TABLE graph_nodes(id INTEGER PRIMARY KEY, node_type, node_value);
            CREATE TABLE graph_edges(id INTEGER PRIMARY KEY, source_memory_id, source_node_id, target_node_id,
                                     relation_type, status, metadata, weight, confidence);
            CREATE TABLE graph_entries(edge_id, source_memory_id, session_id, persona_id,
                                       entry_type, relation_type, metadata);
        """)
        meta = dict(session_id=SESSION, persona_id=PERSONA, source_session_id=ROOM,
                    source_window={"session_id": ROOM}, key_facts=[BODY], canonical_summary=SUMMARY)
        if source == CURRENT:
            meta["status"] = "active"
        db.execute("INSERT INTO documents VALUES (1,?,?)", (SUMMARY, json.dumps(meta)))
        db.execute("INSERT INTO memory_atoms VALUES (11,1,?,?,?,'active',?)",
                   (BODY, SESSION, PERSONA, time.time() + 86400))
        db.executemany("INSERT INTO graph_nodes VALUES (?,?,?)", [
            (1, "person", "Person A"), (2, "person", "Person B"), (3, "topic", "Topic"), (4, "fact", BODY)])
        for i, src, dst, relation in [(1, 1, 4, "mentioned_in"), (2, 3, 4, "describes"), (3, 1, 2, "co_occurs_with")]:
            entry = {"atom_id": 11} if source == CURRENT and dst == 4 else {}
            edge = {"atom_content": BODY} if dst == 4 else {"summary": SUMMARY}
            db.execute("INSERT INTO graph_edges VALUES (?,1,?,?,?,'active',?,1.6,0.8)",
                       (i, src, dst, relation, json.dumps(edge)))
            db.execute("INSERT INTO graph_entries VALUES (?,1,?,?,'edge',?,?)",
                       (i, SESSION, PERSONA, relation, json.dumps(entry)))


def create_target(path, start=0):
    with closing(sqlite3.connect(path)) as db, db:
        db.executescript("""
            CREATE TABLE memories(id INTEGER PRIMARY KEY, namespace TEXT, logical_key TEXT, kind TEXT, content TEXT,
                                  revision INTEGER, valid_from TEXT, valid_until TEXT, superseded_at TEXT,
                                  UNIQUE(namespace, logical_key));
        """)
        for n, source in enumerate(graph.SOURCES):
            for i, (suffix, kind, body) in enumerate((("atom/11", "fact", BODY), ("summary/1", "summary", SUMMARY))):
                db.execute("INSERT INTO memories VALUES (?,'default',?,?,?,3,NULL,NULL,NULL)",
                           (start + n * 2 + i + 1, f"livingmemory/{source}/{suffix}", kind, body))
        for version in (8, 9, 10):
            db.executescript((SRC / 'database' / 'migrations' / 'legacy' / f'v{version:02}.sql').read_text(encoding='utf-8'))


class TestImport(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.db = self.root / "engram.sqlite3"
        self.package = self.root / "graph.json"
        self.sources = {s: self.root / s / "livingmemory.db" for s in graph.SOURCES}
        for source, path in self.sources.items():
            create_backup(path, source)
        create_target(self.db)

    def cli(self, *options, package=False, reject=False):
        inputs = ["--from-package", str(self.package)] if package else ["--backup-root", str(self.root)]
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            argv = ["--db", str(self.db), *inputs, *map(str, options)]
            if reject:
                with self.assertRaises(SystemExit) as failure:
                    graph.main(argv)
                self.assertEqual(failure.exception.code, 1)
                self.assertNotIn(BODY, err.getvalue())
                return err.getvalue()
            graph.main(argv)
        self.assertNotIn(BODY, out.getvalue())
        return json.loads(out.getvalue())

    def query(self, sql, params=(), path=None):
        with closing(sqlite3.connect(path or self.db)) as db, db:
            return db.execute(sql, params).fetchall()

    def assert_empty(self):
        self.assertEqual(self.query("SELECT count(*) FROM graph_edges"), [(0,)])
        self.assertEqual(self.query("SELECT count(*) FROM graph_nodes WHERE memory_id IS NULL"), [(0,)])

    def test_private_preview_relocatable_package_and_idempotent_merge(self):
        before = {p: p.read_bytes() for p in [self.db, *self.sources.values()]}
        preview = self.cli("--export-package", self.package)
        self.assertEqual((preview["mode"], preview["edges"], preview["entities"]), ("dry-run", 6, 6))
        self.assertEqual(preview["sources"][CURRENT]["atom_id"], 2)
        self.assertEqual(preview["sources"][LEGACY]["atom_body"], 2)
        for p, data in before.items():
            self.assertEqual(p.read_bytes(), data)
        package = self.package.read_text(encoding="utf-8")
        for private in (SESSION, PERSONA, ROOM, BODY, SUMMARY):
            self.assertNotIn(private, package)
        self.cli("--export-package", self.package, reject=True)
        self.assertEqual(self.package.read_text(encoding="utf-8"), package)
        self.db = self.root / "offline.sqlite3"
        create_target(self.db, start=100)
        self.cli(package=True)
        self.assert_empty()
        first = self.cli("--apply", package=True)
        self.assertEqual(first["sources"][CURRENT]["changed_edges"], 3)
        rows = self.query("SELECT * FROM graph_edges ORDER BY id")
        self.assertEqual(len(rows), 6)
        self.assertEqual(self.cli("--apply", package=True)["sources"][CURRENT]["changed_edges"], 0)
        self.cli("--apply")
        self.assertEqual(self.query("SELECT * FROM graph_edges ORDER BY id"), rows)
        self.assertEqual(self.query("SELECT DISTINCT origin,revision,weight,confidence FROM graph_edges"),
                         [("livingmemory", 3, 1.6, 0.8)])
        self.assertEqual(self.query("SELECT DISTINCT memory_id FROM graph_edges ORDER BY memory_id"),
                         [(101,), (102,), (103,), (104,)])
        self.assertEqual(self.query("SELECT count(*) FROM graph_nodes WHERE memory_id IS NOT NULL"), [(4,)])
        self.assertEqual(self.query("PRAGMA foreign_key_check"), [])
        self.query("UPDATE graph_edges SET weight=2.5 WHERE id=1", path=self.sources[CURRENT])
        self.assertEqual(self.cli("--apply")["sources"][CURRENT]["changed_edges"], 1)
        self.assertEqual(self.query("SELECT count(*) FROM graph_edges WHERE weight=2.5"), [(1,)])

    def test_earliest_evidence_expiry_survives_package_and_null_safe_updates(self):
        source = self.sources[CURRENT]
        earliest = time.time() + 3600.125
        self.query("UPDATE graph_entries SET metadata=? WHERE edge_id=2",
                   (json.dumps({"atom_id": 11, "expires_at": earliest}),), source)
        self.cli("--export-package", self.package)
        self.cli("--apply", package=True)
        self.assertEqual(self.query("SELECT expires_at FROM graph_edges WHERE memory_id=1"), [(earliest,)] * 2)
        self.assertEqual(self.query("SELECT expires_at FROM graph_edges WHERE memory_id=2"), [(None,)])
        self.query("UPDATE memory_atoms SET expires_at=NULL", path=source)
        self.query("UPDATE graph_entries SET metadata='{\"atom_id\":11}' WHERE edge_id=2", path=source)
        self.assertEqual(self.cli("--apply")["sources"][CURRENT]["changed_edges"], 2)
        self.assertEqual(self.query("SELECT expires_at FROM graph_edges WHERE memory_id=1"), [(None,)] * 2)
        self.assertEqual(self.cli("--apply")["sources"][CURRENT]["changed_edges"], 0)
        self.query("UPDATE memory_atoms SET expires_at=?", (earliest - 1,), source)
        self.assertEqual(self.cli("--apply")["sources"][CURRENT]["changed_edges"], 2)
        self.assertEqual(self.query("SELECT expires_at FROM graph_edges WHERE memory_id=1"), [(earliest - 1,)] * 2)

    def test_stale_or_tampered_package_rejects_the_entire_transaction(self):
        self.cli("--export-package", self.package)
        doc = json.loads(self.package.read_text(encoding="utf-8"))
        last_bucket = list(doc["scopes"].values())[-1]
        key = list(last_bucket["records"])[-1]
        for change in ("revision=4", "content='edited'", "namespace='other'", "logical_key='new'",
                       "valid_until=date('now')", "valid_from='2999-01-01'", "superseded_at='2000-01-01'"):
            with self.subTest(change=change):
                self.query(f"UPDATE memories SET {change} WHERE logical_key=?", (key,))
                self.assertIn("stale", self.cli("--apply", package=True, reject=True))
                self.assert_empty()
                self.query("""UPDATE memories SET logical_key=?, namespace='default', revision=3, content=?,
                              valid_from=NULL, valid_until=NULL, superseded_at=NULL WHERE logical_key IN (?, 'new')""",
                           (key, SUMMARY, key))
        with patch.object(graph.time, "time", return_value=time.time() + 2 * 86400):
            self.assertIn("expired", self.cli("--apply", package=True, reject=True))
        self.cli("--apply", "--namespace", "other", package=True, reject=True)
        doc["namespace"] = "tampered"
        self.package.write_text(json.dumps(doc), encoding="utf-8")
        self.assertIn("checksum", self.cli("--apply", package=True, reject=True))
        self.assert_empty()

    def test_only_current_records_can_supply_evidence(self):
        self.query("UPDATE memories SET namespace='other' WHERE id=1")
        self.query("UPDATE memories SET valid_until='2001-01-01' WHERE id=2")
        self.query("UPDATE memories SET content='edited' WHERE id=3")
        self.query("DELETE FROM memories WHERE id=4")
        self.assertEqual(self.cli("--apply")["edges"], 0)
        self.assert_empty()

    def test_unverified_sources_cannot_recover_a_fact(self):
        cases = [
            ("UPDATE memory_atoms SET status='forgotten'", 1),
            ("UPDATE memory_atoms SET status='expired'", 1),
            ("UPDATE memory_atoms SET expires_at=1", 1),
            ("UPDATE memory_atoms SET session_id='another'", 1),
            ("UPDATE memory_atoms SET persona_id='another'", 1),
            ("UPDATE memory_atoms SET parent_memory_id=2", 1),
            ("UPDATE memory_atoms SET content='other'", 1),
            ("DELETE FROM memory_atoms", 1),
            ("UPDATE graph_entries SET metadata='{\"atom_id\":99}' WHERE edge_id<>3", 1),
            ("UPDATE graph_entries SET persona_id='other'", 0),
            ("UPDATE graph_entries SET metadata='{\"source_window\":{\"session_id\":\"other\"}}'", 0),
            ("UPDATE graph_edges SET status='inactive'", 0),
            ("UPDATE graph_edges SET confidence=2", 0),
            ("DELETE FROM documents", 0),
            ("UPDATE documents SET metadata=json_set(metadata,'$.status','archived')", 0),
            ("UPDATE documents SET metadata=json_set(metadata,'$.source_window.session_id','other')", 0),
            ("INSERT INTO graph_entries SELECT * FROM graph_entries", 0),
        ]
        for source, path in self.sources.items():
            for sql, expected in cases:
                with self.subTest(source=source, sql=sql), closing(sqlite3.connect(path)) as db:
                    db.row_factory = sqlite3.Row
                    db.execute(sql)
                    with closing(graph.connection(self.db)) as target:
                        counts = graph.collect(db, source, graph.targets(target, "default", time.time()), {}, time.time())
                    self.assertEqual(sum(counts[k] for k in ("atom_id", "atom_body", "summary_fact", "co_occurrence")),
                                     expected)
                    db.rollback()

    def test_summary_only_requires_literal_source_and_no_forgotten_fact(self):
        path = self.sources[LEGACY]
        self.query("DELETE FROM memory_atoms", path=path)
        self.query("UPDATE graph_edges SET metadata=?", (json.dumps({"summary": SUMMARY}),), path)
        self.assertEqual(self.cli()["sources"][LEGACY]["summary_fact"], 2)
        self.query("UPDATE graph_nodes SET node_value='not present' WHERE id=4", path=path)
        self.assertEqual(self.cli()["sources"][LEGACY]["edges"], 1)
        self.query("UPDATE graph_nodes SET node_value=? WHERE id=4", (BODY,), path)
        self.query("INSERT INTO memory_atoms VALUES (20,2,?,?,?,'forgotten',NULL)", (BODY, SESSION, PERSONA), path)
        self.assertEqual(self.cli()["sources"][LEGACY]["edges"], 1)
        self.query("UPDATE memory_atoms SET content='PRIVATE atom'", path=path)
        self.assertEqual(self.cli()["sources"][LEGACY]["edges"], 1)

    def test_distinct_original_rooms_personas_and_sessions_do_not_join(self):
        meta = dict(session_id=SESSION, persona_id=PERSONA, source_session_id=ROOM)
        identities = [graph.document_scope(source, 1, {**meta, **change})[0] for source in graph.SOURCES
                      for change in ({}, {"persona_id": "other"}, {"session_id": "other"},
                                     {"source_session_id": "other"})]
        self.assertEqual(len(set(identities)), 8)

    def test_apply_requires_v10_but_can_preview_earlier_snapshot(self):
        self.query("PRAGMA user_version=8")
        self.assertEqual(self.cli()["edges"], 6)
        self.assertIn("v10", self.cli("--apply", reject=True))
        self.assert_empty()

    def test_apply_accepts_v24_through_v30_and_rejects_unknown_future_schemas(self):
        self.query("PRAGMA user_version=31")
        self.assertIn("v30", self.cli("--export-package", self.package, reject=True))
        self.assertFalse(self.package.exists())
        self.assertIn("v30", self.cli("--apply", reject=True))
        self.assert_empty()
        rows = self.query("SELECT id,namespace,logical_key,kind,content,revision FROM memories")
        self.db = self.root / "upgraded.sqlite3"
        with closing(sqlite3.connect(self.db)) as db:
            db.execute("PRAGMA foreign_keys=OFF")
            db.executescript((SRC / 'database' / 'schema.sql').read_text(encoding='utf-8'))
            for version in range(15, 31):
                db.executescript((SRC / 'database' / 'migrations' / f'v{version}.sql').read_text(encoding='utf-8'))
                if version == 24:
                    db.executemany("INSERT INTO memories(id,namespace,logical_key,kind,content,revision,normalized,terms,importance) "
                                   "VALUES(?,?,?,?,?,?,'','',0.5)", rows)
                    db.commit()
                if version >= 24:
                    result = self.cli("--apply")
                    self.assertEqual((result["schema"], result["edges"]), (version, 6))
        self.assertEqual(self.query("SELECT DISTINCT method,suppressed_weight FROM graph_edges"), [("legacy", None)])
        self.assertEqual(self.query("SELECT * FROM graph_entity_queue"), [])
        self.assertEqual(self.query("SELECT * FROM cognition_events"), [])
        self.assertEqual(self.query("SELECT * FROM reply_activity"), [])
        self.assertEqual(self.query("PRAGMA foreign_key_check"), [])


if __name__ == "__main__":
    unittest.main()
