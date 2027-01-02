"""Exercise staged archive links over the TYXO-compatible HTTP recall contract."""

import argparse
import json
from collections import Counter
from contextlib import closing, redirect_stdout
import io
from pathlib import Path
import secrets
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.request

from link_history import apply, connection, encode, preview, rollback


class HistorySchemaTests(unittest.TestCase):
    def test_schema_bounds_for_preview_apply_and_rollback(self):
        with tempfile.TemporaryDirectory() as folder, redirect_stdout(io.StringIO()):
            root = Path(folder)
            args = argparse.Namespace(db=root / 'history.db', namespace='default', bindings=None,
                                      plan=root / 'plan.json', backup_root=root)
            with closing(sqlite3.connect(args.db)) as db:
                db.execute('CREATE TABLE memories(id INTEGER PRIMARY KEY, logical_key, content, revision, kind, namespace)')
                db.execute('PRAGMA user_version=8')
                preview(args)
                args.migration_id = json.loads(args.plan.read_text(encoding='utf-8'))['migration_id']
                with self.assertRaisesRegex(ValueError, 'v9'):
                    apply(args)
                migration = Path(__file__).resolve().parents[1] / 'src/database/migrations/legacy/v09.sql'
                db.executescript(migration.read_text(encoding='utf-8'))
                for version in (9, 27, 28, 29, 30):
                    db.execute(f'PRAGMA user_version={version}')
                    apply(args)
                    rollback(args)
                db.execute('PRAGMA user_version=31')
                for command in (preview, apply, rollback):
                    with self.assertRaisesRegex(ValueError, 'v30'):
                        command(args)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ('snapshot', 'backup-root', 'binary'):
        parser.add_argument('--' + field, type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir=Path(__file__).resolve().parents[1] / 'target') as folder:
        verify(args, Path(folder).resolve())


def verify(args, folder):
    db = folder / 'test.sqlite3'
    with closing(connection(args.snapshot, 'ro')) as original, closing(sqlite3.connect(db)) as isolated:
        original.backup(isolated)
    bindings = folder / 'bindings.json'
    test_persona = 'verification-only'
    bindings.write_text(encode([
        dict(source=source, adapter='default', persona=persona, tyxo_bot='900001',
             tyxo_persona=test_persona, evidence='Isolated test identity; never use in production')
        for source in ('AstrBot-current', 'NapCat-legacy') for persona in ('tyxo', 'neko-tyxo')
    ]), encoding='utf-8')
    migration = Path(__file__).with_name('link_history.py')
    plan = folder / 'plan.json'

    def cli(command, *options, success=True):
        run = subprocess.run([sys.executable, str(migration), command, '--db', str(db), *map(str, options)],
                             capture_output=True, encoding='utf-8', timeout=30)
        if success and run.returncode:
            raise RuntimeError(run.stderr)
        return json.loads(run.stdout) if success else run

    summary = cli('preview', '--backup-root', args.backup_root, '--bindings', bindings, '--plan', plan)
    records = json.loads(plan.read_text(encoding='utf-8'))['records']
    assert {r['key'].split('/')[1] for r in records} == {'AstrBot-current', 'NapCat-legacy'}
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        bind = f'127.0.0.1:{s.getsockname()[1]}'
    token = secrets.token_urlsafe(24)
    config = folder / 'engram.json'
    config.write_text(encode(dict(db=db.name, transport='http', http=dict(bind=bind, adapter_tokens=[
        dict(name='Test archived scope', token=token)
    ]))), encoding='utf-8')
    client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    base = 'http://' + bind

    def recall(query, scope):
        payload = json.dumps(dict(scope=scope, query=query, channel=False, limit=20, max_chars=100000,
                                  history=dict(all=True, linked_only=True))).encode()
        request = urllib.request.Request(base + '/engram/recall', payload, headers={
            'Content-Type': 'application/json', 'Authorization': 'Bearer ' + token})
        with client.open(request, timeout=5) as reply:
            return {hit['memory']['id'] for hit in json.load(reply)['hits']}

    with (folder / 'engram.log').open('w', encoding='utf-8') as log:
        proc = subprocess.Popen([str(args.binary.resolve()), '--config', str(config)], stdout=log, stderr=log)
        try:
            for _ in range(80):
                if proc.poll() is not None:
                    raise RuntimeError((folder / 'engram.log').read_text(encoding='utf-8'))
                try:
                    if client.open(base + '/health', timeout=1).read() == b'ok':
                        break
                except OSError:
                    time.sleep(.1)
            else:
                raise RuntimeError('Engram startup timed out')
            with closing(connection(db, 'ro')) as query_db:
                assert query_db.execute('SELECT count(*) FROM history_scope_links').fetchone() == (0,)
                before = query_db.execute('SELECT count(*) FROM memories').fetchone()
                cli('apply', '--plan', plan)
                cli('apply', '--plan', plan)
                assert query_db.execute('SELECT count(*) FROM history_scope_links').fetchone() == (summary['scope_links'],)
                verified = {}
                for record in records:
                    source, kind = record['key'].split('/')[1:3]
                    if kind != 'summary' or source in verified:
                        continue
                    for key in record['scope_keys']:
                        _, adapter, conversation, persona, sender = json.loads(key)
                        if not conversation.startswith('group:'):
                            continue
                        scope = dict(adapter=adapter, conversation=conversation, persona=persona, sender=sender)
                        row = query_db.execute('SELECT terms, length(content) FROM memories WHERE id=?', (record['id'],)).fetchone()
                        if row[1] > 1300:
                            continue
                        query = ' '.join(word for word in row[0].split() if word.isalpha())[:64].rsplit(' ', 1)[0]
                        if not query or record['id'] not in recall(query, scope):
                            continue
                        # Same user across routes: unrelated group, private, persona, sender and bot.
                        wrong_scopes = [dict(scope, **change) for change in (
                            dict(conversation='group:987654321000'),
                            dict(conversation='private:' + conversation.split(':', 1)[1]),
                            dict(conversation='private:' + sender),
                            dict(persona='unrelated-persona'), dict(sender='987654321001'),
                            dict(adapter='tyxo:qq:900002'), dict(adapter='tyxo:qq-official:900001'),
                        )]
                        assert all(not recall(query, wrong) for wrong in wrong_scopes)
                        verified[source] = (record['id'], query, scope)
                        break
                assert set(verified) == {'AstrBot-current', 'NapCat-legacy'}
                # Revision-bound scope links must cease serving even if words still match.
                changed = verified['AstrBot-current'][0]
                with closing(connection(db, 'rw')) as writer, writer:
                    writer.execute('UPDATE memories SET revision=revision+1 WHERE id=?', (changed,))
                row_id, query, scope = verified['AstrBot-current']
                assert row_id not in recall(query, scope)
                assert cli('apply', '--plan', plan, success=False).returncode != 0
                rolled = cli('rollback', '--migration-id', summary['migration_id'])
                assert rolled['removed_links'] == summary['scope_links']
                assert cli('rollback', '--migration-id', summary['migration_id'])['removed_links'] == 0
                assert all(not recall(query, scope) for _, query, scope in verified.values())
                assert query_db.execute('SELECT count(*) FROM memories').fetchone() == before
                linked = Counter(r['key'].split('/')[1] for r in records)
                print(json.dumps({'records': dict(linked), 'scope_links': summary['scope_links'],
                                  'verified': sorted(verified), 'cross_scope_checks_per_source': 7,
                                  'revision_invalidated': True, 'rollback_verified': True}, ensure_ascii=False))
        finally:
            proc.terminate()
            proc.wait(timeout=10)


if __name__ == '__main__':
    main()
