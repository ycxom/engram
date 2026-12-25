import json
import sqlite3
import tempfile
import unittest
from contextlib import closing
from pathlib import Path

from import_graph import FORMAT, SOURCES, digest, encode
from resolve_history_person import links


class HistoryPeopleTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.scopes = {}
        for index, source in enumerate(SOURCES):
            (self.root / source).mkdir()
            with closing(sqlite3.connect(self.path(source))) as db:
                db.execute('CREATE TABLE graph_nodes(id INTEGER PRIMARY KEY,node_type,node_value,metadata)')
            self.scopes[str(index) * 64] = dict(source=source, entities={})

    def path(self, source):
        return self.root / source / 'livingmemory.db'

    def add(self, index, ident, account, name='same', **fields):
        metadata = dict(platform='aiocqhttp', identity_key='aiocqhttp:' + account,
                        sender_id=account, is_bot=False)
        metadata.update(fields)
        with closing(sqlite3.connect(self.path(SOURCES[index]))) as db:
            db.execute("INSERT INTO graph_nodes VALUES(?,'person',?,?)", (ident, name, json.dumps(metadata)))
            db.commit()
        self.scopes[str(index) * 64]['entities'][str(ident)] = ['person', name]

    def package(self):
        package = dict(format=FORMAT, namespace='default', scopes=self.scopes)
        package['checksum'] = digest(encode(package))
        return package

    def test_source_scoped_ids_and_aliases(self):
        self.add(0, 1, '123')
        self.add(1, 1, '456')
        self.add(0, 2, '789', 'old')
        self.add(1, 2, '789', 'other')
        self.scopes['a' * 64] = dict(source=SOURCES[0], entities={'1': ['person', 'same']})
        package = self.package()
        self.assertEqual({x['actor']['alias'] for x in links(self.root, package)}, {'same', 'old', 'other'})
        result = links(self.root, package, aliases={'789': 'demo'})
        self.assertEqual(result, links(self.root, package, aliases={'789': 'demo'}))
        self.assertEqual(len(result), 5)
        for item in result:
            _, source, _, _, ident = item['node_key'].split(':')
            account = '123' if source == SOURCES[0] else '456'
            expected = (account, 'same') if ident == '1' else ('789', 'demo')
            self.assertEqual(item['actor'], dict(provider='qq', account=expected[0], alias=expected[1]))
        self.assertEqual(len(links(self.root, package, '789', 'demo')), 2)

    def test_ambiguous_claims_and_invalid_metadata(self):
        self.add(0, 1, '123')
        self.add(0, 2, '123')
        del self.scopes['0' * 64]['entities']['2']  # ambiguity outside export
        self.add(1, 1, '123', 'valid in other source')
        self.add(0, 3, '456', is_bot=True)
        self.add(0, 4, '457', is_bot=0)
        self.add(0, 5, '458', platform='qq_official')
        self.add(0, 6, '459', identity_key='aiocqhttp:460')
        self.add(0, 7, '460')
        self.add(0, 8, '１２３')
        self.add(0, 9, '461', '   ')
        self.add(0, 10, '462', 'bad\nname')
        self.add(0, 11, '463', 'a' * 65)
        self.add(0, 12, '464', sender_id=464)
        self.assertEqual([i['actor']['alias'] for i in links(self.root, self.package())],
                         ['valid in other source'])
        with self.assertRaisesRegex(ValueError, 'no unique'):
            links(self.root, self.package(), '123', 'known')

    def test_wrong_snapshot_or_tampered_package(self):
        self.add(0, 1, '123')
        package = self.package()
        self.scopes['0' * 64]['entities']['1'][1] = 'changed'
        with self.assertRaisesRegex(ValueError, 'checksum'):
            links(self.root, package)
        with self.assertRaisesRegex(ValueError, 'differs'):
            links(self.root, self.package())


if __name__ == '__main__':
    unittest.main()
