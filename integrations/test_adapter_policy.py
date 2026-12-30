"""Run from the repository root with python -m unittest integrations.test_adapter_policy."""

from contextlib import closing
import json
from pathlib import Path
import secrets
import sqlite3
import subprocess
import sys
import tempfile
import unittest

if __package__:
    from .adapter_policy import AdapterPolicy, _target, mcp_profile
else:
    from adapter_policy import AdapterPolicy, _target, mcp_profile


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / 'scripts' / 'migrate-adapters.py'
SCOPE = dict(adapter='phone', conversation='private:7', persona='p', sender='7')
ACTOR = dict(provider='demo', account='7')


def legacy():
    return dict(namespace='demo', db='live.db', http=dict(adapter_tokens=[
        dict(name='a', token=secrets.token_urlsafe(), history_sources=['Archive'], linked_history_only=True,
             history_semantic=True, recognition_providers=['demo', 'qq'], group_recognition_adapters=['tyxo:qq:123456'],
             identity_inference=True),
        dict(name='b', token=secrets.token_urlsafe()),
    ]), settings=dict(
        profiles=dict(auto_create=True, auto_clients=['b'], auto_mcp=False, min_messages=6, scene_rules=[
            dict(adapter='phone', conversation='group:42', learn=False),
            dict(conversation='group:42', learn=True, inject=True),
        ]),
        accounts=dict(groups=[dict(name='team', members=['demo:1', 'demo:2'], share_across_chats=True)]),
        social=dict(enabled=True, bindings=[
            dict(SCOPE, id='phone', label='Phone', person='same', client='a', owner=True),
            dict(SCOPE, id='pc', adapter='pc', label='Computer', person='same', client='b',
                 memory_refs=[dict(id=8, revision=3)]),
        ], grants=[{'from': 'pc', 'to': 'phone', 'memories': True, 'mood': True},
                   {'from': 'phone', 'to': 'pc', 'mood': True}]),
    ))


class MigrationTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()
        self.original = self.root / 'v21.json'
        self.server = self.root / 'new' / 'v23.json'
        self.server.parent.mkdir()
        self.split = self.root / 'rules.json'
        self.snapshot = self.root / 'backup #1.sqlite3'
        self.old = legacy()
        self.target = _target('a', ['demo', 'demo', '7'])
        self.binding = _target('b', ['demo', 'phone', 'a', list(SCOPE.values()), 'same'])
        with closing(sqlite3.connect(self.snapshot)) as db, db:
            db.executescript('PRAGMA user_version=21; CREATE TABLE person_profiles('
                             'base,target_id,clients,mcp,automatic,personality)')
            db.executemany('INSERT INTO person_profiles VALUES(?,?,?,?,?,?)', [
                ('demo', self.target, '["a"]', 1, 0, 'private draft'),
                ('demo', self.binding, '["a"]', 0, 0, 'private draft'),
                ('demo', _target('a', ['demo', 'demo', '8']), '[]', 0, 1, ''),
                ('elsewhere', self.target, '["b"]', 0, 0, 'elsewhere draft'),
            ])

    def migrate(self, with_db=True, success=True):
        self.original.write_text(json.dumps(self.old), encoding='utf-8')
        original, db = self.original.read_bytes(), self.snapshot.read_bytes()
        command = [sys.executable, '-B', SCRIPT, self.original, self.server, self.split]
        if with_db:
            command += ['--db', self.snapshot]
        run = subprocess.run(command, capture_output=True, timeout=15)
        self.assertEqual(run.returncode == 0, success, run.stderr)
        self.assertEqual(original, self.original.read_bytes())
        self.assertEqual(db, self.snapshot.read_bytes())
        for item in self.old['http'].get('adapter_tokens', []):
            self.assertNotIn(item['token'].encode(), run.stdout + run.stderr)
        if success:
            raw = self.split.read_text(encoding='utf-8')
            self.assertNotIn('draft', raw)
            for item in self.old['http'].get('adapter_tokens', []):
                self.assertNotIn(item['token'], raw)
            self.server_cfg = json.loads(self.server.read_text(encoding='utf-8'))
            return json.loads(raw)
        return run.stderr

    def test_split_without_overwriting_or_leaking(self):
        rules = self.migrate()
        self.assertEqual(len(rules['targets']), 3)
        new = self.server_cfg
        self.assertEqual(Path(new['db']), self.root / 'live.db')
        self.assertEqual(new['settings']['profiles'], dict(auto_create=True, min_messages=6))
        self.assertNotIn('accounts', new['settings'])
        self.assertEqual(list(new['settings']['social']), ['bindings'])
        for binding in new['settings']['social']['bindings']:
            self.assertFalse(binding.keys() & {'owner', 'memory_refs'})
        for entry in new['http']['adapter_tokens']:
            self.assertEqual(set(entry), {'name', 'token'})
        saved = self.server.read_bytes(), self.split.read_bytes()
        self.migrate(success=False)
        self.assertEqual(saved, (self.server.read_bytes(), self.split.read_bytes()))

    def test_legacy_limits_are_renamed_only_in_server_settings(self):
        limits = dict(recall_limit=3, evidence_page_size=2, batch_messages=17)
        self.old['settings'].update(astrbot=limits, body=dict(astrbot_bytes=4096, mcp_bytes=512))
        rules = self.migrate()
        settings = self.server_cfg['settings']
        self.assertNotIn('astrbot', settings)
        self.assertEqual(settings['conversation'], limits)
        self.assertEqual(settings['body'], dict(conversation_bytes=4096, mcp_bytes=512))
        self.assertFalse(rules.keys() & {'astrbot', 'conversation', 'body'})

    def test_canonical_limits_survive_migration(self):
        limits = dict(conversation=dict(recall_limit=5), body=dict(conversation_bytes=8192))
        self.old['settings'].update(limits)
        self.migrate(with_db=False)
        self.assertEqual({key: self.server_cfg['settings'][key] for key in limits}, limits)

    def test_duplicate_limit_names_are_rejected_before_writing(self):
        for fields in (dict(astrbot={}, conversation={}),
                       dict(body=dict(conversation_bytes=4096, astrbot_bytes=2048))):
            with self.subTest(fields=fields):
                self.old = legacy()
                self.old['settings'].update(fields)
                error = self.migrate(success=False)
                for name in fields.get('body', fields):
                    self.assertIn(name.encode(), error)
                self.assertFalse(self.server.exists() or self.split.exists())

    def test_named_accounts_history_and_recognition(self):
        rules = self.migrate()
        a, b = AdapterPolicy(rules, 'a'), AdapterPolicy(rules, 'b')
        self.assertEqual(a.history(), dict(sources=['Archive'], all=False, linked_only=True, semantic=True))
        self.assertEqual(b.history(), dict(sources=[], all=False, linked_only=False, semantic=False))
        a.adapter['all_history_sources'] = True
        self.assertEqual(a.history()['sources'], [])
        self.assertTrue(a.history()['all'])
        self.assertEqual(a.identity_providers('demo'), ['demo', 'qq'])
        self.assertEqual(a.identity_providers('unknown'), [])
        self.assertTrue(a.encounters('tyxo:qq:123456'))
        self.assertFalse(a.encounters('pc'))
        self.assertFalse(b.recognition('qq'))
        grouped = a.scope(dict(SCOPE, bot='demo:1'))
        self.assertEqual(grouped, dict(SCOPE, bot='g:team', shared=True))
        self.assertEqual(a.profile(grouped, ACTOR), (False, False))
        rules['accounts']['enabled'] = False
        self.assertEqual(a.scope(dict(SCOPE, bot='demo:2')), dict(SCOPE, bot='demo:2'))

    def test_independent_scenes_accounts_and_mcp(self):
        rules = self.migrate()
        a, b = AdapterPolicy(rules, 'a'), AdapterPolicy(rules, 'b')
        self.assertEqual(a.profile(SCOPE), (True, True))
        self.assertEqual(b.profile(SCOPE), (False, False))
        self.assertEqual(a.profile(SCOPE, ACTOR), (True, True))
        self.assertEqual(b.profile(SCOPE, ACTOR), (True, False))
        group = dict(SCOPE, conversation='group:42')
        self.assertEqual(a.profile(group, ACTOR, group='42'), (False, True))
        self.assertEqual(a.profile(group, ACTOR, group='43'), (False, False))
        self.assertEqual(a.profile(dict(group, adapter='other'), ACTOR, group='42'), (True, True))
        self.assertEqual(a.profile(dict(group, sender='8'), ACTOR), (False, False))
        self.assertEqual(mcp_profile(rules, self.target), self.target)
        self.assertIsNone(mcp_profile(rules, self.binding))
        rules['profiles']['inject_mcp'] = False
        self.assertIsNone(mcp_profile(rules, self.target))
        auto = dict(SCOPE, sender='8'), dict(ACTOR, account='8')
        self.assertEqual(a.profile(*auto), (True, False))
        self.assertEqual(b.profile(*auto), (True, True))
        rules['profiles']['auto_create'] = False
        self.assertEqual(b.profile(*auto), (True, False))

    def test_opaque_groups_do_not_inherit_private_defaults(self):
        opaque = dict(SCOPE, conversation='room_42')
        self.old['settings']['social']['bindings'][0].update(opaque, conversation_kind='group')
        rules = self.migrate()
        target = _target('b', ['demo', 'phone', 'a', list(opaque.values()), 'same', 'group'])
        rules['targets'][target] = rules['targets'].pop(self.binding)
        a = AdapterPolicy(rules, 'a')
        self.assertEqual(a.profile(opaque), (False, False))
        self.assertEqual(a.profile(opaque, ACTOR), (False, False))
        rules['profiles']['scene_rules'].append(dict(conversation='room_42', learn=True, inject=True))
        self.assertEqual(a.profile(opaque, ACTOR), (True, True))
        # An unlabelled group batch cannot stand in for a particular author.
        self.assertEqual(a.profile(opaque), (False, True))
        self.assertEqual(a.profile(opaque, ACTOR, group='42'), (False, True))

    def test_group_actor_cannot_bypass_account_aliases(self):
        rules = self.migrate()
        client = AdapterPolicy(rules, 'a')
        rules['accounts']['groups'][0]['members'].append('demo:7')
        scope = dict(SCOPE, conversation='group:42', adapter='other')
        self.assertEqual(client.profile(scope, ACTOR, group='42'), (False, False))
        rules['accounts']['enabled'] = False
        self.assertEqual(client.profile(scope, ACTOR, group='42'), (True, True))

    def test_social_read_and_write_are_directional(self):
        rules = self.migrate()
        a, b = AdapterPolicy(rules, 'a'), AdapterPolicy(rules, 'b')
        self.assertIsNone(b.social(SCOPE, 'q', facts=True))
        self.assertIsNone(a.social(SCOPE, 'q', chat='report'))
        self.assertIsNone(a.social(SCOPE, 'q', action=dict(type='share', content='tea')))
        self.assertIsNone(a.social(SCOPE, 'q'))
        reply = a.social(SCOPE, 'q', facts=True, mood_score=17, chat='gossip')
        self.assertEqual(reply['sources'], [dict(binding='pc', facts=True, memory_refs=[dict(id=8, revision=3)])])
        self.assertEqual(reply['base_memory_refs'], reply['sources'][0]['memory_refs'])
        self.assertEqual(reply['mood'], 17)
        rules['social']['enabled'] = False
        self.assertIsNone(a.social(SCOPE, 'q', facts=True))

    def test_missing_snapshot_never_enables_reads(self):
        rules = self.migrate(with_db=False)
        self.assertIsNone(mcp_profile(rules, self.target))
        self.assertEqual(AdapterPolicy(rules, 'a').profile(SCOPE, ACTOR), (True, False))

    def test_duplicate_client_and_upgraded_db_are_rejected(self):
        self.old['http']['adapter_tokens'][1]['name'] = 'a'
        self.migrate(success=False)
        self.old = legacy()
        with closing(sqlite3.connect(self.snapshot)) as db:
            db.execute('PRAGMA user_version=22')
        self.migrate(success=False)
        self.assertFalse(self.server.exists() or self.split.exists())

    def test_legacy_tokens(self):
        self.old = dict(http=dict(astrbot_token=secrets.token_urlsafe(), tyxo_token=secrets.token_urlsafe(),
                                  tyxo_history=dict(napcat_legacy=True)))
        rules = self.migrate(with_db=False)
        self.assertEqual(list(self.server_cfg['http']), ['adapter_tokens'])
        self.assertEqual(AdapterPolicy(rules, '历史记忆接入').history()['sources'], ['NapCat-legacy'])
        self.assertEqual(AdapterPolicy(rules, '机器人接入').history()['sources'], [])
