import json
import sqlite3
import tempfile
import unittest
from pathlib import Path

from import_graph import FORMAT, digest, encode
from resolve_official import SOURCE, links


class OfficialPeopleTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / SOURCE).mkdir()
        self.db = sqlite3.connect(self.root / SOURCE / 'livingmemory.db')
        self.addCleanup(self.db.close)
        self.db.execute('CREATE TABLE graph_nodes(id INTEGER PRIMARY KEY,node_type,node_value,metadata)')
        self.entities = {}
        self.scopes = {'b' * 64: dict(source=SOURCE, entities=self.entities)}

    def add(self, ident, account, name='小蓝', **fields):
        metadata = dict(platform='qq_official', identity_key='qq_official:' + account.lower(),
                        sender_id=account, is_bot=False)
        metadata.update(fields)
        self.db.execute("INSERT INTO graph_nodes VALUES(?,'person',?,?)", (ident, name, json.dumps(metadata)))
        self.db.commit()
        self.entities[str(ident)] = ['person', name]

    def package(self):
        package = dict(format=FORMAT, namespace='default', scopes=self.scopes)
        package['checksum'] = digest(encode(package))
        return package

    def test_scopes_and_platforms(self):
        self.add(1, 'A' * 32)
        self.add(2, '123', platform='aiocqhttp', identity_key='aiocqhttp:123')
        self.scopes['a' * 64] = dict(source=SOURCE, entities=self.entities)
        self.scopes['c' * 64] = dict(source='NapCat-legacy', entities=self.entities)
        self.assertEqual(links(self.root, self.package()), [
            dict(node_key=f'livingmemory:{SOURCE}:{digit * 64}:person:1',
                 actor=dict(provider='qq-official:archive', account='A' * 32, alias='小蓝'))
            for digit in 'ab'])

    def test_ambiguous_even_when_other_claim_not_exported(self):
        self.add(1, 'A' * 32)
        self.add(2, 'B' * 32)
        self.add(3, 'a' * 32, identity_key='qq_official:' + 'b' * 32, is_bot=True)
        del self.entities['3']
        self.assertEqual(links(self.root, self.package()), [])

    def test_strict_metadata_and_alias(self):
        self.add(1, 'A' * 31)
        self.add(2, 'B' * 33)
        self.add(3, 'G' * 32)
        self.add(4, 'C' * 32, is_bot=0)
        self.add(5, 'D' * 32, is_bot=True)
        self.add(6, 'E' * 32, platform='aiocqhttp')
        self.add(7, 'F' * 32, identity_key=None)
        self.add(8, '1' * 32, sender_id=123)
        self.add(9, '2' * 32, 'bad\nname')
        self.add(10, '3' * 32, identity_key='qq_official:' + '4' * 32)
        self.assertEqual(links(self.root, self.package()), [])

    def test_snapshot_and_checksum(self):
        self.add(1, 'A' * 32)
        package = self.package()
        self.entities['1'][1] = 'changed'
        with self.assertRaisesRegex(ValueError, 'checksum'):
            links(self.root, package)
        with self.assertRaisesRegex(ValueError, 'differs'):
            links(self.root, self.package())


if __name__ == '__main__':
    unittest.main()
