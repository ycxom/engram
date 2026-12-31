"""Synthetic SQLite fixtures and mocked HTTP only. Never load a real config."""

from contextlib import closing, redirect_stderr, redirect_stdout
from io import StringIO
import json
from pathlib import Path
import sqlite3
import struct
import tempfile
import unittest
from unittest.mock import patch

import backfill_vectors as tool


class BackfillTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.path = root / 'mock #1.db'
        self.config = root / 'mock.json'
        self.before = root / 'before.sqlite3'
        self.options = {'db': self.path.name, 'settings': {'vector': {
            'model': 'new-private', 'enabled': True, 'api_key': 'secret-private',
            'base_url': 'https://example.invalid/v1',
        }}}
        self.config.write_text(json.dumps(self.options), encoding='utf-8')
        directory = Path(__file__).resolve().parents[1] / 'src/database'
        with closing(sqlite3.connect(self.path)) as db:
            db.executescript('PRAGMA journal_mode=WAL;\n' +
                             (directory / 'schema.sql').read_text(encoding='utf-8') +
                             (directory / 'migrations/v18.sql').read_text(encoding='utf-8'))
            for i, (namespace, key) in enumerate([
                ('default', None), ('default', 'normal'),
                ('default', 'livingmemory/sample/key'),
                ('\0engram:["default","a","c","p","s"]', None),
                ('\0engram:["default2","a","c","p","s"]', None),
                ('other', None), ('default', None), ('default', None),
                ('default', 'livingmemory//bad'), ('\0engram:invalid', None),
            ], 1):
                db.execute("""INSERT INTO memories(id, namespace, logical_key, content, normalized,
                           terms, importance, kind) VALUES(?,?,?,?,?,'',0.5,'fact')""",
                           (i, namespace, key, f'private text {i}', str(i)))
            db.execute("UPDATE memories SET valid_until='2001-01-01' WHERE id=7")
            db.execute("UPDATE memories SET superseded_at='2001-01-01' WHERE id=8")
            db.execute("INSERT INTO memory_vectors VALUES(1,'old',3,zeroblob(12),1)")
            db.commit()
        self.apply = ['--apply', '--service-stopped', '--allow-send', '--backup', str(self.before)]
        client = patch('http.client.HTTPSConnection')
        self.client = client.start().return_value
        self.addCleanup(client.stop)
        self.http = self.client.getresponse.return_value
        self.http.status = 200
        self.http.read.return_value = self.response()

    @staticmethod
    def response(values=(0.25, -1.), model='new-private'):
        return json.dumps(dict(model=model, data=[dict(index=0, embedding=values)])).encode()

    def invoke(self, *args, scope='main', failed=False):
        output = StringIO()
        with redirect_stdout(output), redirect_stderr(output):
            argv = ['--config', str(self.config), '--scope', scope, *args]
            if failed:
                with self.assertRaises(SystemExit):
                    tool.main(argv)
            else:
                tool.main(argv)
        self.assertNotIn('private', output.getvalue())
        return output.getvalue()

    def sql(self, query, path=None):
        with closing(sqlite3.connect(path or self.path)) as db:
            result = db.execute(query).fetchall()
            db.commit()
        return result

    def test_preview_and_guards(self):
        for name, count in [('main', 2), ('bot', 1), ('history', 1)]:
            self.assertIn(f'"selected": {count}', self.invoke(scope=name))
        for args in (['--apply'], ['--apply', '--service-stopped'], ['--apply', '--allow-send'],
                     ['--apply', '--allow-send', '--service-stopped'], ['--limit', '0']):
            self.invoke(*args, failed=True)
        self.assertFalse(self.before.exists())
        self.client.request.assert_not_called()

    def test_limit_resume_backup_and_index(self):
        self.invoke(*self.apply, '--limit', '1')
        self.assertEqual(self.sql('SELECT model FROM memory_vectors', self.before), [('old',)])
        self.assertEqual(self.sql('SELECT model, dimensions FROM memory_vectors ORDER BY model'),
                         [('new-private', 2), ('old', 3)])
        self.assertEqual(self.sql("SELECT vector FROM memory_vectors WHERE model='new-private'"),
                         [(struct.pack('<ff', 0.25, -1.),)])
        self.assertEqual(self.sql('SELECT count(*) FROM vector_keys k JOIN vector_changes c '
                                  'ON k.stamp=c.generation AND k.memory_id=c.memory_id'), [(2,)])
        self.invoke(*self.apply, failed=True)  # Never overwrite the existing backup.
        self.apply[-1] += '.sqlite3'
        self.invoke(*self.apply)
        self.invoke(*self.apply)
        self.assertEqual(self.client.request.call_count, 4)
        self.assertEqual([json.loads(c.args[2])['input'] for c in self.client.request.call_args_list[1::2]],
                         [['private text 1'], ['private text 2']])

    def test_export_scope(self):
        for name, i in [('history', 3), ('bot', 4)]:
            self.apply[-1] += '.db'
            self.invoke(*self.apply, scope=name)
            self.assertEqual(json.loads(self.client.request.call_args.args[2])['input'], [f'private text {i}'])

    def test_no_redirect_and_no_export_on_bad_probe(self):
        self.http.status = 307
        self.invoke(*self.apply, failed=True)
        self.client.request.assert_called_once()
        self.http.read.assert_not_called()
        self.http.status = 200
        for raw in [self.response(model='old'), self.response([0, 0]), self.response([True]),
                    self.response([float('nan')]), b'private non-json error']:
            self.apply[-1] += '.db'
            self.http.read.return_value = raw
            self.invoke(*self.apply, failed=True)
        for call in self.client.request.call_args_list:
            self.assertEqual(call.args[:2], ('POST', '/v1/embeddings'))
            self.assertNotIn('private text', json.loads(call.args[2])['input'][0])

    def test_dimension_drift_stops_then_resumes(self):
        self.http.read.side_effect = [self.response(), self.response(), self.response([1, 2, 3])]
        self.invoke(*self.apply, failed=True)
        self.assertEqual(self.sql('SELECT count(*) FROM memory_vectors'), [(2,)])
        self.apply[-1] += '.db'
        self.http.read.side_effect = [self.response([1, 2, 3])]
        self.invoke(*self.apply, failed=True)
        self.assertEqual(self.client.request.call_count, 4)
        self.apply[-1] += '.db'
        self.http.read.side_effect = None
        self.invoke(*self.apply)
        self.assertEqual(self.sql('SELECT count(*) FROM memory_vectors'), [(3,)])

    def test_stored_width_conflict(self):
        self.sql("INSERT INTO memory_vectors VALUES(3,'new-private',3,zeroblob(12),1)")
        self.options['settings']['vector']['dimensions'] = 2
        self.config.write_text(json.dumps(self.options), encoding='utf-8')
        self.invoke(*self.apply, failed=True)
        self.client.request.assert_not_called()

    def test_config_changed_during_request(self):
        def change(_):
            if self.http.read.call_count == 2:
                self.options['settings']['vector']['model'] = 'another'
                self.config.write_text(json.dumps(self.options), encoding='utf-8')
            return self.response()

        self.http.read.side_effect = change
        self.invoke(*self.apply, failed=True)
        self.assertEqual(self.sql('SELECT count(*) FROM memory_vectors'), [(1,)])

    def test_index_failure_rolls_back(self):
        self.sql('DROP TRIGGER vector_insert')
        self.sql('CREATE TRIGGER vector_insert AFTER INSERT ON memory_vectors BEGIN SELECT 1; END')
        self.assertIn('Index update failed', self.invoke(*self.apply, failed=True))
        self.assertEqual(self.sql('SELECT count(*) FROM memory_vectors'), [(1,)])

    def test_stale_pending_revision_never_sent(self):
        self.sql('''CREATE TRIGGER bump_next AFTER INSERT ON memory_vectors BEGIN
                    UPDATE memories SET revision=revision+1 WHERE id=new.memory_id+1; END''')
        self.assertIn('Stale', self.invoke(*self.apply, failed=True))
        self.assertEqual(self.client.request.call_count, 2)  # probe and first memory
        self.assertEqual(self.sql('SELECT count(*) FROM memory_vectors WHERE memory_id=2'), [(0,)])

    def test_writer_lock(self):
        with closing(sqlite3.connect(self.path)) as writer:
            writer.execute('BEGIN IMMEDIATE')
            self.invoke(*self.apply, failed=True)
        self.client.request.assert_not_called()


if __name__ == '__main__':
    unittest.main()
