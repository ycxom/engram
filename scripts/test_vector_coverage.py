"""Offline coverage tests with synthetic records and the real vector triggers."""

from contextlib import redirect_stdout, redirect_stderr
from io import StringIO
import json
from pathlib import Path
import sqlite3
import struct
import tempfile
import unittest

import vector_coverage as coverage


class CoverageTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = Path(folder.name) / 'sample #1.sqlite3'
        self.config = self.path.with_suffix('.json')
        self.config.write_text(json.dumps({'settings': {'vector': {
            'model': 'target-private', 'api_key': 'secret-private', 'enabled': True,
        }}}), encoding='utf-8')
        self.db = sqlite3.connect(self.path)
        self.addCleanup(self.db.close)
        self.db.execute('PRAGMA journal_mode=WAL')
        migration = Path(__file__).resolve().parents[1] / 'src/database/migrations/v18.sql'
        self.db.executescript('''
            CREATE TABLE memories(id INTEGER PRIMARY KEY, namespace DEFAULT 'name-private',
                content DEFAULT 'text-private', mem_type DEFAULT 'factual',
                valid_from, valid_until, superseded_at);
            CREATE TABLE memory_vectors(memory_id, model, dimensions, vector, updated_at,
                PRIMARY KEY(memory_id, model));
            CREATE TABLE history_scope_links(memory_id);
        ''' + migration.read_text(encoding='utf-8'))

    def vector(self, memory_id, model='target-private', values=(0., 1.), dims=None):
        blob = struct.pack(f'<{len(values)}f', *values)
        self.db.execute('INSERT INTO memory_vectors VALUES(?,?,?,?,1)',
                        (memory_id, model, dims or len(values), blob))

    def report(self, *args):
        self.db.commit()
        changes = self.db.execute('PRAGMA data_version').fetchone()
        output = StringIO()
        with redirect_stdout(output):
            coverage.main([str(self.path), '--config', str(self.config), '--as-of', '2030-01-10', *args])
        self.assertNotIn('private', output.getvalue())
        self.assertEqual(changes, self.db.execute('PRAGMA data_version').fetchone())
        return json.loads(output.getvalue())

    def test_wal_duplicates_and_mixed_dimensions(self):
        self.db.executemany('INSERT INTO memories(id) VALUES(?)', [(1,), (2,), (3,), (4,)])
        self.vector(1)
        self.vector(1, 'old-private')
        self.vector(2, 'old-private')
        self.vector(3, values=(1., 2., 3.))
        report = self.report('--dimensions', '2')
        self.assertEqual(report['active_memories'], 4)
        self.assertEqual(report['active_with_vector'], 3)
        self.assertEqual(report['active_same_model'], 2)
        self.assertEqual(report['active_compatible'], 1)
        self.assertEqual(report['compatible_percent'], 25)
        self.assertEqual(report['active_gap'], 3)
        self.assertEqual(len(report['groups']), 3)
        self.assertEqual(len({g['model'] for g in report['groups']}), 2)
        self.assertIsNone(self.report()['active_compatible'])

    def test_validity_and_planned_grace(self):
        self.db.executescript('''
            INSERT INTO memories(id,valid_from) VALUES(1,'2030-01-10'),(2,'2030-01-11');
            INSERT INTO memories(id,valid_until) VALUES(3,'2030-01-10');
            INSERT INTO memories(id,superseded_at) VALUES(4,'2030-01-10');
            INSERT INTO memories(id,mem_type,valid_until) VALUES
                (5,'planned','2030-01-07'), (6,'planned','2030-01-06');
        ''')
        for i in range(1, 7):
            self.vector(i)
        report = self.report('--dimensions', '2')
        self.assertEqual(report['memories'], 6)
        self.assertEqual(report['active_compatible'], 2)
        self.assertEqual(report['groups'][0]['active'], 2)
        self.assertEqual(report['groups'][0]['total'], 6)
        self.config.write_text(json.dumps({'settings': {'lifecycle': {'enabled': False},
            'vector': {'model': 'target-private', 'dimensions': 2}}}), encoding='utf-8')
        self.assertEqual(self.report()['active_compatible'], 1)

    def test_corrupt_payload_and_missing_key(self):
        self.db.executemany('INSERT INTO memories(id) VALUES(?)', [(1,), (2,), (3,), (4,)])
        self.vector(1, values=(1.,), dims=2)
        self.vector(2, values=(float('nan'), 0.))
        self.vector(3, values=(0., 0.))
        self.vector(4)
        self.db.execute('DELETE FROM vector_keys WHERE memory_id=4')
        result = self.report('--dimensions', '2', '--verify-values')
        self.assertEqual(result['active_with_vector'], 4)
        self.assertEqual(result['active_compatible'], 0)
        self.assertEqual(result['groups'][0]['active_usable'], 0)
        self.assertEqual(self.report('--dimensions', '2')['active_compatible'], 2)

    def test_empty_and_missing_database(self):
        report = self.report('--dimensions', '2')
        self.assertEqual(report['groups'], [])
        self.assertIsNone(report['compatible_percent'])
        missing = self.path.with_name('absent.db')
        with redirect_stderr(StringIO()), self.assertRaises(SystemExit):
            coverage.main([str(missing), '--model', 'sample'])
        self.assertFalse(missing.exists())


if __name__ == '__main__':
    unittest.main()
