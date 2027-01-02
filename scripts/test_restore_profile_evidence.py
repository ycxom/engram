"""End-to-end recovery against temporary SQLite files built from Engram migrations."""

from contextlib import closing
from hashlib import sha256
import json
from pathlib import Path
import runpy
import sqlite3
import subprocess
import sys
import tempfile
import unittest


SCRIPTS = Path(__file__).resolve().parent
SQL = SCRIPTS.parent / 'src' / 'database'
SCRIPT = SCRIPTS / 'restore-profile-evidence.py'
SEPARATE = runpy.run_path(str(SCRIPTS / 'migrate-adapters.py'))['separate']
BASE, CLIENT, ADAPTER = '星', 'worker', 'tyxo:qq:12345'
SCOPE = dict(adapter=ADAPTER, conversation='private:789', persona='p', sender='789')


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(',', ':'))


def digest(text):
    return sha256(text.encode()).hexdigest()


A = 'a_' + digest(compact([BASE, 'qq', '789']))[:32]
B = 'b_' + digest(compact([BASE, 'phone', CLIENT, list(SCOPE.values()), 'person']))[:32]


def migrate(db, start, end):
    for version in range(start, end + 1):
        db.executescript((SQL / 'migrations' / f'v{version}.sql').read_text(encoding='utf-8'))


class RestoreTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.path = root / 'fixture #1.sqlite3'
        self.backup = root / 'before.sqlite3'
        self.rules = root / 'adapter.json'
        self.db = sqlite3.connect(self.path)
        self.addCleanup(self.db.close)
        self.db.execute('PRAGMA foreign_keys=OFF')
        self.db.executescript((SQL / 'schema.sql').read_text(encoding='utf-8'))
        migrate(self.db, 15, 21)
        self.ns = '\0astrbot:' + compact([BASE, *SCOPE.values()])
        self.db.execute("INSERT INTO memories(id,namespace,kind,content,normalized,terms,importance) "
                        "VALUES(42,?,'summary','private-summary','x','',0.5)", (self.ns,))
        self.db.execute("INSERT INTO graph_nodes(id,namespace,kind,node_key,label) "
                        "VALUES(11,?,'person','actor:11','name')", (self.ns,))
        self.db.execute("INSERT INTO actors VALUES(11,?,'qq','789')", (self.ns,))
        self.db.execute("INSERT INTO graph_edges(source_id,target_id,relation,origin,memory_id,revision,weight,confidence) "
                        "SELECT 11,id,'mentioned_in','auto',42,1,1,1 FROM graph_nodes WHERE memory_id=42")
        self.db.execute("INSERT INTO astrbot_batches(namespace,batch_id,memory_id) VALUES(?,'b',42)", (self.ns,))
        self.refs = []
        for seq in range(1, 5):
            quote = 'private-quote-' + str(seq) + '好' * 320
            self.db.execute("INSERT INTO astrbot_sources(seq,namespace,batch_id,message_id,role,content) "
                            "VALUES(?,?,'b',?,'user',?)", (seq, self.ns, str(seq), quote))
            if seq <= 3:
                self.refs.insert(0, [seq, 42, 1, digest(quote[:320])])
        for key, auto, provider, account in [(A, 1, 'qq', '789'), (B, 0, None, None)]:
            self.db.execute("INSERT INTO person_profiles(base,target_id,label,personality,tone,clients,mcp,automatic) "
                            "VALUES(?,?,'name','','',?,0,?)", (BASE, key, compact([] if auto else [CLIENT]), auto))
            self.db.execute("INSERT INTO person_profile_learning(base,target_id,provider,account,learned_at,personality,evidence) "
                            "VALUES(?,?,?,?,100,'private-result',?)", (BASE, key, provider, account, compact(self.refs)))
        self.db.commit()
        old = dict(namespace=BASE, http=dict(adapter_tokens=[dict(name=CLIENT, token='private-key')]),
                   settings=dict(profiles=dict(auto_create=True, auto_clients=[CLIENT], learn_private=True),
                                 social=dict(bindings=[dict(SCOPE, id='phone', client=CLIENT, person='person')])))
        self.policy = SEPARATE(old, self.path)
        migrate(self.db, 22, 24)
        self.ns = self.ns.replace('astrbot:', 'engram:')
        self.db.execute('PRAGMA foreign_keys=ON')
        self.assertIsNone(self.db.execute('PRAGMA foreign_key_check').fetchone())
        self.legacy = ['--legacy-adapter', ADAPTER]
        self.write = ['--apply', '--backup', self.backup]

    def invoke(self, *options, success=True, policy=None):
        self.db.commit()
        self.rules.write_text(compact(self.policy if policy is None else policy), encoding='utf-8')
        command = [sys.executable, '-B', SCRIPT, '--db', self.path, '--rules', self.rules, '--client', CLIENT, *options]
        run = subprocess.run(command, timeout=15, capture_output=True)
        for secret in ['private-quote', 'private-result', 'private-key', 'private-summary', ADAPTER, A, B]:
            self.assertNotIn(secret.encode(), run.stdout + run.stderr)
        self.assertEqual(run.returncode == 0, success, run.stderr)
        if success:
            return json.loads(run.stdout)
        self.assertNotIn(b'Traceback', run.stderr)

    def rows(self, table):
        return self.db.execute('SELECT * FROM ' + table).fetchall()

    def authenticated(self):
        owner = [CLIENT, self.ns, *SCOPE.values(), None, None, 'qq', '789']
        self.db.execute('UPDATE memory_batches SET origin=?,profile_adapter=?', (compact(owner), ADAPTER))
        self.db.execute('UPDATE memory_sources SET actor_node_id=11')
        return owner

    def test_preview_and_exact_recovery_backup_and_idempotence(self):
        tables = ('memory_sources', 'memory_batches', 'person_profiles', 'person_profile_learning', 'actors')
        before = [self.rows(table) for table in tables]
        original = self.path.read_bytes()
        self.assertEqual(self.invoke()['skipped'], {'legacy_unconfirmed': 2})
        self.assertEqual(self.invoke('--legacy-adapter', 'other')['references'], 0)
        preview = self.invoke(*self.legacy)
        self.assertEqual((preview['mode'], preview['references'], preview['written']), ('dry-run', 6, 0))
        self.assertEqual(original, self.path.read_bytes())
        self.assertFalse(self.backup.exists())
        args = [*self.legacy, '--target', A, *self.write]
        self.assertEqual(self.invoke(*args)['written'], 3)
        with closing(sqlite3.connect(self.backup)) as old:
            self.assertEqual(old.execute('SELECT count(*) FROM profile_restored_evidence').fetchone()[0], 0)
            self.assertEqual(old.execute('SELECT * FROM person_profile_learning').fetchall(), before[3])
        self.assertCountEqual(self.rows('profile_restored_evidence'), [(BASE, A, *r) for r in self.refs])
        self.assertEqual(self.invoke(*args)['already_confirmed'], 1)
        self.assertEqual(before, [self.rows(table) for table in tables])
        self.assertEqual(self.invoke(*self.legacy, '--target', B)['references'], 3)

    def test_v25_recovers_only_legacy_sized_results(self):
        for seq in range(5, 14):
            self.db.execute("INSERT INTO memory_sources(seq,namespace,batch_id,message_id,role,content) "
                            "VALUES(?,?,'b',?,'user',?)", (seq, self.ns, str(seq), f'private-quote-{seq}'))
        refs = [[seq, 42, 1, digest(content[:320])] for seq, content in self.db.execute(
            'SELECT seq,content FROM memory_sources ORDER BY seq DESC')]
        self.db.execute('UPDATE person_profile_learning SET evidence=?', (compact(refs[1:]),))
        self.db.commit()
        self.db.execute('PRAGMA foreign_keys=OFF')
        migrate(self.db, 25, 25)
        self.db.execute('PRAGMA foreign_keys=ON')
        self.db.execute('UPDATE person_profile_learning SET evidence=? WHERE target_id=?', (compact(refs), B))
        result = self.invoke(*self.legacy, '--all-authorized', *self.write)
        self.assertEqual(result['skipped'], {'invalid_references': 1})
        self.assertEqual(result['written'], 12)
        self.assertCountEqual(self.rows('profile_restored_evidence'), [(BASE, A, *r) for r in refs[1:]])
        self.assertIsNone(self.db.execute('PRAGMA foreign_key_check').fetchone())
        with closing(sqlite3.connect(self.backup)) as old:
            self.assertEqual(old.execute('PRAGMA user_version').fetchone(), (25,))
            self.assertEqual(old.execute('PRAGMA integrity_check').fetchone(), ('ok',))
            self.assertEqual(old.execute('SELECT count(*) FROM profile_restored_evidence').fetchone(), (0,))

    def test_v26_backup_preserves_graph_evidence_and_queue(self):
        self.db.execute('PRAGMA foreign_keys=OFF')
        migrate(self.db, 25, 26)
        self.db.execute('PRAGMA foreign_keys=ON')
        self.db.execute("UPDATE graph_edges SET method='actor'")
        self.db.execute('INSERT INTO graph_entity_queue(memory_id,revision) VALUES(42,1)')
        tables = ('graph_edges', 'person_tokens', 'graph_entity_queue')
        before = [self.rows(table) for table in tables]
        self.assertEqual(self.invoke(*self.legacy, '--target', A, *self.write)['written'], 3)
        self.assertEqual([self.rows(table) for table in tables], before)
        with closing(sqlite3.connect(self.backup)) as old:
            self.assertEqual(old.execute('PRAGMA user_version').fetchone(), (26,))
            self.assertEqual(old.execute('PRAGMA integrity_check').fetchone(), ('ok',))
            self.assertIsNone(old.execute('PRAGMA foreign_key_check').fetchone())
            self.assertEqual([old.execute('SELECT * FROM ' + table).fetchall() for table in tables], before)
            self.assertEqual(old.execute('SELECT count(*) FROM profile_restored_evidence').fetchone(), (0,))

    def test_v28_migration_and_backup_preserve_v27_collections_and_long_profiles(self):
        self.db.execute('PRAGMA foreign_keys=OFF')
        migrate(self.db, 25, 27)
        self.db.execute("INSERT INTO history_collections VALUES('groups',42,1,NULL)")
        self.assertEqual(self.invoke(*self.legacy)['references'], 6)
        tables = ('person_profiles', 'person_profile_learning', 'history_collections')
        original = [self.rows(table) for table in tables]
        migrate(self.db, 28, 28)
        self.db.execute('PRAGMA foreign_keys=ON')
        self.assertEqual([self.rows(table) for table in tables], original)
        for table in tables[:2]:
            update = f'UPDATE {table} SET personality=?, tone=? WHERE target_id=?'
            self.db.execute(update, ('星' * 2000, '🌟' * 2000, B))
            for fields in [('星' * 2001, ''), ('', '🌟' * 2001)]:
                with self.assertRaises(sqlite3.IntegrityError):
                    self.db.execute(update, (*fields, B))
        before = [self.rows(table) for table in tables]
        self.assertEqual(self.invoke(*self.legacy, '--target', A, *self.write)['written'], 3)
        self.assertEqual([self.rows(table) for table in tables], before)
        with closing(sqlite3.connect(self.backup)) as old:
            self.assertEqual(old.execute('PRAGMA user_version').fetchone(), (28,))
            self.assertEqual(old.execute('PRAGMA integrity_check').fetchone(), ('ok',))
            self.assertIsNone(old.execute('PRAGMA foreign_key_check').fetchone())
            self.assertEqual([old.execute('SELECT * FROM ' + table).fetchall() for table in tables], before)
            self.assertEqual(old.execute('SELECT count(*) FROM profile_restored_evidence').fetchone(), (0,))

    def test_v29_backup_preserves_cognition_and_source_withdrawal(self):
        self.db.execute('PRAGMA foreign_keys=OFF')
        migrate(self.db, 25, 29)
        self.db.execute('PRAGMA foreign_keys=ON')
        self.assertEqual(self.rows('cognition_events'), [])
        self.db.execute("INSERT INTO cognition_events(id,owner,last_at) VALUES(1,?,100)", (self.ns,))
        self.db.execute('INSERT INTO cognition_traces(event_id,memory_id,memory_revision,source_seq,signal,occurred_at,dependent) '
                        "VALUES(1,42,1,1,'sample',100,0)")
        tables = ('cognition_events', 'cognition_traces')
        before = [self.rows(table) for table in tables]
        self.assertEqual(self.invoke(*self.legacy, '--target', A, *self.write)['written'], 3)
        self.assertEqual([self.rows(table) for table in tables], before)
        with closing(sqlite3.connect(self.backup)) as old:
            self.assertEqual(old.execute('PRAGMA user_version').fetchone(), (29,))
            self.assertEqual(old.execute('PRAGMA integrity_check').fetchone(), ('ok',))
            self.assertIsNone(old.execute('PRAGMA foreign_key_check').fetchone())
            self.assertEqual([old.execute('SELECT * FROM ' + table).fetchall() for table in tables], before)
            self.assertEqual(old.execute('SELECT count(*) FROM profile_restored_evidence').fetchone(), (0,))
            old.execute('PRAGMA foreign_keys=ON')
            old.execute("UPDATE memory_sources SET content='changed' WHERE seq=1")
            self.assertIsNone(old.execute('SELECT 1 FROM cognition_events').fetchone())
            self.assertIsNone(old.execute('SELECT 1 FROM cognition_traces').fetchone())

    def test_v30_backup_preserves_reply_activity(self):
        self.db.execute('PRAGMA foreign_keys=OFF')
        migrate(self.db, 25, 30)
        self.db.execute('PRAGMA foreign_keys=ON')
        self.assertEqual(self.rows('reply_activity'), [])
        self.db.execute('INSERT INTO reply_activity(base,client,adapter,conversation,event_hash,occurred_at,label) '
                        'VALUES(?,?,?,?,?,?,?)', (BASE, CLIENT, ADAPTER, 'group:7', sha256(b'reply').digest(), 100, '群聊'))
        before = self.rows('reply_activity')
        self.assertEqual(self.invoke(*self.legacy, '--target', A, *self.write)['written'], 3)
        self.assertEqual(self.rows('reply_activity'), before)
        with closing(sqlite3.connect(self.backup)) as old:
            self.assertEqual(old.execute('PRAGMA user_version').fetchone(), (30,))
            self.assertEqual(old.execute('PRAGMA integrity_check').fetchone(), ('ok',))
            self.assertEqual(old.execute('SELECT * FROM reply_activity').fetchall(), before)

    def test_backup_and_selection_mandatory_with_rollback_on_write_failure(self):
        self.invoke('--apply', '--target', A, success=False)
        self.invoke(*self.legacy, *self.write, success=False)
        self.invoke('--target', 'a_*', success=False)
        self.invoke('--legacy-adapter', '*', success=False)
        self.backup.write_bytes(b'private-key')
        self.invoke(*self.legacy, '--all-authorized', *self.write, success=False)
        self.assertEqual(self.backup.read_bytes(), b'private-key')
        self.db.execute("CREATE TRIGGER fail BEFORE INSERT ON profile_restored_evidence "
                        "WHEN new.seq=2 BEGIN SELECT RAISE(ABORT,'private-key'); END")
        self.invoke(*self.legacy, '--all-authorized', '--apply', '--backup', self.backup.with_suffix('.new'), success=False)
        self.assertEqual(self.rows('profile_restored_evidence'), [])

    def test_wal_backup_and_conflicting_or_partial_previous_confirmation(self):
        self.assertEqual(self.db.execute('PRAGMA journal_mode=WAL').fetchone()[0], 'wal')
        self.db.execute('PRAGMA wal_autocheckpoint=0')
        self.db.execute('INSERT INTO profile_restored_evidence VALUES(?,?,?,?,?,?)', (BASE, A, *self.refs[0]))
        self.db.execute('INSERT INTO profile_restored_evidence VALUES(?,?,?,?,?,?)', (BASE, B, 1, 42, 1, '0' * 64))
        before = self.rows('profile_restored_evidence')
        result = self.invoke(*self.legacy, '--target', A, '--target', B, *self.write)
        self.assertEqual(result['written'], 2)
        self.assertEqual(result['skipped'], {'conflicting_confirmation': 1})
        with closing(sqlite3.connect(self.backup)) as old:
            self.assertCountEqual(old.execute('SELECT * FROM profile_restored_evidence'), before)
        self.assertCountEqual(self.rows('profile_restored_evidence'), before + [(BASE, A, *r) for r in self.refs[1:]])

    def test_schema_and_malformed_settings_fail_closed(self):
        self.invoke(policy={'engram_policy': {'token': 'private-key'}}, success=False)
        self.invoke(policy=dict(self.policy, targets=None), success=False)
        self.invoke(policy=dict(self.policy, adapters={}), success=False)
        for version in (23, 31):
            self.db.execute(f'PRAGMA user_version={version}')
            self.invoke(*self.legacy, success=False)
            self.invoke(*self.legacy, '--all-authorized', *self.write, success=False)
            self.assertFalse(self.backup.exists())

    def test_policy_intersection_and_identity(self):
        profile = self.policy['profiles']
        profile['auto_clients'] = ['other']
        self.assertEqual(self.invoke(*self.legacy, '--target', A)['skipped'], {'not_authorized': 1})
        self.assertEqual(self.invoke(*self.legacy)['selected'], 1)
        self.policy['social']['bindings']['phone']['person'] = 'changed'
        self.assertEqual(self.invoke(*self.legacy)['skipped'], {'binding_mismatch': 1})
        self.policy['targets'][B]['clients'] = ['other']
        self.assertEqual(self.invoke(*self.legacy)['selected'], 0)
        profile['auto_clients'] = [CLIENT]
        profile['auto_create'] = False
        self.assertEqual(self.invoke(*self.legacy)['selected'], 0)
        profile.update(auto_create=True, inject_clients=False)
        self.assertEqual(self.invoke(*self.legacy)['selected'], 0)

    def test_authenticated_origin_and_no_legacy_override(self):
        owner = self.authenticated()
        self.assertEqual(self.invoke()['references'], 6)
        for index, value in enumerate(['other', 'ns', 'adapter', 'group:789', 'p2', 'account', 'bot', 'g:test', 'p', 'x']):
            with self.subTest(index=index):
                changed = owner.copy()
                changed[index] = value
                self.db.execute('UPDATE memory_batches SET origin=?', (compact(changed),))
                self.assertEqual(self.invoke(*self.legacy)['references'], 0)
        self.db.execute('UPDATE memory_batches SET origin=?', (compact(owner),))
        self.db.execute('UPDATE memory_sources SET actor_node_id=NULL WHERE seq=1')
        self.assertEqual(self.invoke(*self.legacy)['references'], 0)

    def test_explicit_scenes_and_account_groups(self):
        self.authenticated()
        cfg = self.policy['profiles']
        del cfg['learn_private']
        self.assertEqual(self.invoke()['references'], 0)
        cfg['scene_rules'] = [dict(conversation='private:789', adapter=ADAPTER, learn=False),
                              dict(conversation='private:789', learn=True)]
        self.assertEqual(self.invoke()['references'], 0)
        cfg['scene_rules'][0]['learn'] = True
        self.assertEqual(self.invoke()['references'], 6)
        self.policy['accounts'] = dict(groups=[dict(members=['qq:789'])])
        self.assertEqual(self.invoke()['references'], 0)

    def test_group_binding_needs_individual_owner_and_explicit_room_rule(self):
        scope = dict(SCOPE, conversation='group:77')
        key = 'b_' + digest(compact([BASE, 'phone', CLIENT, list(scope.values()), 'person']))[:32]
        self.replace_scope('\0engram:' + compact([BASE, *scope.values()]))
        self.db.execute('PRAGMA foreign_keys=OFF')
        for table in ('person_profiles', 'person_profile_learning'):
            self.db.execute('UPDATE ' + table + ' SET target_id=? WHERE target_id=?', (key, B))
        self.db.commit()
        self.db.execute('PRAGMA foreign_keys=ON')
        self.policy['targets'][key] = self.policy['targets'].pop(B)
        self.policy['social']['bindings']['phone'].update(scope)
        cfg = self.policy['profiles']
        cfg['learn_group'] = True
        selection = ['--target', key]
        self.assertEqual(self.invoke(*selection, *self.legacy)['references'], 0)
        cfg['scene_rules'] = [dict(adapter='', conversation='group:77', learn=True)]
        self.assertEqual(self.invoke(*selection)['references'], 0)
        self.assertEqual(self.invoke(*selection, '--legacy-adapter', 'other')['references'], 0)
        self.assertEqual(self.invoke(*selection, *self.legacy)['references'], 3)
        cfg['scene_rules'].append(dict(adapter=ADAPTER, conversation='group:77', learn=False))
        self.assertEqual(self.invoke(*selection, *self.legacy)['references'], 0)
        cfg['scene_rules'][-1]['learn'] = True
        self.assertEqual(self.invoke(*selection, *self.legacy)['references'], 3)
        self.db.execute('DELETE FROM graph_edges')
        self.assertEqual(self.invoke(*selection, *self.legacy)['references'], 0)

    def test_tyxo_requires_verified_client_provider_readers_and_adapter(self):
        policy = dict(profiles=dict(learn_private=True, readers=dict(namespace=BASE, targets=[A])),
                      social=dict(client=CLIENT))
        self.policy = dict(engram_policy=policy, token='private-key')
        self.assertEqual(self.invoke(*self.legacy)['references'], 3)
        policy['social']['client'] = 'other'
        self.invoke(*self.legacy, success=False)
        policy['social']['client'] = CLIENT
        policy['profiles']['readers']['targets'] = []
        self.assertEqual(self.invoke(*self.legacy)['selected'], 0)
        policy['profiles']['readers']['targets'] = [B]
        self.invoke(*self.legacy, success=False)
        policy['profiles']['readers']['targets'] = [A]
        policy['accounts'] = dict(enabled=True, groups=[dict(members=['qq:12345'])])
        self.assertEqual(self.invoke(*self.legacy)['references'], 0)
        policy['accounts']['enabled'] = False
        for replacement in ('foreign:qq:12345', 'tyxo:qq:789', 'tyxo:qq-official:12345'):
            ns = self.ns.replace(ADAPTER, replacement)
            self.replace_scope(ns)
            self.assertEqual(self.invoke('--legacy-adapter', replacement)['references'], 0)

    def replace_scope(self, ns):
        self.db.execute('PRAGMA foreign_keys=OFF')
        for table in ('memories', 'memory_sources', 'memory_batches', 'actors', 'graph_nodes'):
            self.db.execute('UPDATE ' + table + ' SET namespace=?', (ns,))
        self.db.commit()
        self.db.execute('PRAGMA foreign_keys=ON')

    def test_cross_base_shared_or_different_sender_never_recovers(self):
        for values in [('other', ADAPTER, 'private:789', 'p', '789'), (BASE, ADAPTER, None, 'p', None),
                       (BASE, ADAPTER, 'private:789', 'p', '999'), (BASE, ADAPTER, 'private:789', 'p', 'g:team')]:
            self.replace_scope('\0engram:' + compact(values))
            self.assertEqual(self.invoke(*self.legacy)['references'], 0)

    def test_complete_current_authorized_historical_set_required(self):
        changes = ["UPDATE person_profile_learning SET enabled=0",
                   "UPDATE person_profile_learning SET lease='busy', next_at=unixepoch()+120",
                   "INSERT INTO person_profile_exclusions SELECT base,target_id FROM person_profiles",
                   "UPDATE person_profile_learning SET learned_at=NULL",
                   "UPDATE person_profile_learning SET personality=''",
                   "UPDATE person_profile_learning SET provider='x'",
                   "UPDATE memory_batches SET profile_sample=1",
                   "UPDATE memory_batches SET profile_adapter='foreign'",
                   "UPDATE memory_sources SET content='changed' WHERE seq=2",
                   "UPDATE memory_sources SET role='assistant' WHERE seq=3",
                   "DELETE FROM memory_sources WHERE seq=1",
                   "UPDATE actors SET account='other'",
                   "UPDATE memories SET revision=2",
                   "UPDATE memories SET valid_from='2999-01-01'",
                   "UPDATE memories SET valid_until=date('now')",
                   "UPDATE memories SET superseded_at=date('now')",
                   "UPDATE graph_edges SET expires_at=unixepoch()",
                   "UPDATE graph_edges SET revision=2",
                   "UPDATE graph_edges SET origin='livingmemory'",
                   "DELETE FROM graph_edges"]
        for sql in changes:
            with self.subTest(sql=sql):
                # Rebuild from the same clean in-memory snapshot for each mutation.
                with closing(sqlite3.connect(':memory:')) as snapshot:
                    self.db.backup(snapshot)
                    self.db.execute(sql)
                    self.assertEqual(self.invoke(*self.legacy)['references'], 0)
                    snapshot.backup(self.db)

    def test_malformed_duplicate_and_new_references_skip_the_entire_result(self):
        for invalid in ([True, 42, 1], [3, 42, 1], [1, 41, 1], [1, 42, 2], [-1, 0, 1], [0, 42, 1]):
            refs = self.refs[:2] + [[*invalid, self.refs[2][3]]]
            self.db.execute('UPDATE person_profile_learning SET evidence=?', (compact(refs),))
            self.assertEqual(self.invoke(*self.legacy)['references'], 0)
        self.db.execute('UPDATE person_profile_learning SET evidence=?', (compact(self.refs[:2]),))
        self.assertEqual(self.invoke(*self.legacy)['references'], 0)

    def test_channel_needs_exact_owner_and_message_author(self):
        self.replace_scope('\0engram:' + compact([BASE, ADAPTER, 'group:77', 'p', None]))
        owner = ['room', CLIENT, BASE, ADAPTER, None, 'group:77', 'p']
        self.db.execute('UPDATE memory_batches SET multi_author=1,origin=?,profile_adapter=?', (compact(owner), ADAPTER))
        self.db.execute("INSERT INTO profile_authors SELECT seq,?,'qq','789','group:77',1 FROM memory_sources WHERE seq<=3", (BASE,))
        cfg = self.policy['profiles']
        self.assertEqual(self.invoke()['references'], 0)
        cfg['scene_rules'] = [dict(conversation='group:77', adapter=ADAPTER, learn=True, inject=False)]
        self.assertEqual(self.invoke()['references'], 3)
        self.db.execute("UPDATE profile_authors SET account='other' WHERE seq=3")
        self.assertEqual(self.invoke()['references'], 0)
        self.db.execute("UPDATE profile_authors SET account='789',revision=2 WHERE seq=3")
        self.assertEqual(self.invoke()['references'], 0)
        self.db.execute('UPDATE profile_authors SET revision=1')
        self.db.execute('UPDATE memory_batches SET origin=NULL')
        self.assertEqual(self.invoke(*self.legacy)['references'], 0)


if __name__ == '__main__':
    unittest.main()
