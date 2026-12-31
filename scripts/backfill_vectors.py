"""Offline, insert-only Engram vector backfill. Stop the service before applying.

    python scripts/backfill_vectors.py --config engram.json --scope main
    python scripts/backfill_vectors.py --config engram.json --scope main --limit 10 --apply --service-stopped --allow-send --backup before.sqlite3

Preview does not read memory text or make network calls. Applying sends each
selected memory's full content to the configured OpenAI-compatible endpoint.
Protect the full database backup as sensitive data. Resume with a NEW backup
path. Completed inserts are skipped. This does not regenerate graph edges.
Only use a trusted configuration and database. HTTP endpoints send plaintext.
The endpoint must echo the configured model name and one indexed embedding.
"""

import argparse
from contextlib import closing
import http.client
import json
import os
from pathlib import Path
import sqlite3
import struct
import sys
from urllib.parse import urlsplit

from vector_coverage import ACTIVE, usable_values


class Stop(Exception):
    """Only fixed, non-sensitive messages are safe for the console."""


def require(condition, message):
    if not condition:
        raise Stop(message)


# src/store.rs uses a NUL-prefixed JSON tuple for derived namespaces. Avoid
# SQLite TEXT prefix matching, which terminates at the first NUL.
TUPLE = 'CAST(substr(CAST(m.namespace AS BLOB),9) AS TEXT)'
SCOPES = {
    'main': "m.namespace=:base AND coalesce(m.logical_key,'') NOT GLOB 'livingmemory/*'",
    'history': """m.namespace=:base AND m.logical_key GLOB 'livingmemory/*/?*'
                  AND instr(substr(m.logical_key,length('livingmemory/')+1),'/')>1""",
    'bot': f"""substr(CAST(m.namespace AS BLOB),1,8)=CAST(char(0)||'engram:' AS BLOB)
               AND CASE WHEN json_valid({TUPLE}) THEN json_array_length({TUPLE})=5
                    AND json_extract({TUPLE},'$[0]')=:base END""",
}


def parameters(config):
    settings = config['settings']
    vector = settings['vector']
    base = config.get('namespace', 'default')
    life = settings.get('lifecycle', {})
    grace = life.get('planned_expiry_grace_days', 3)
    enabled = life.get('enabled', True)
    require(isinstance(base, str) and base.strip() and '\0' not in base, 'Invalid namespace')
    require(type(enabled) is bool and type(grace) is int and 0 <= grace <= 3650, 'Invalid lifecycle')
    model = vector['model']
    require(isinstance(model, str) and model.strip(), 'Missing model')
    width = vector.get('dimensions')
    require(width is None or (type(width) is int and 1 <= width <= 8192), 'Invalid dimensions')
    return dict(base=base, model=model, lifecycle=enabled, grace=f'+{grace} days')


def embed(vector, text, width):
    """One request, no proxies, redirects, retries or response-body diagnostics."""
    url = urlsplit(vector['base_url'].rstrip('/') + '/embeddings')
    require(url.scheme in ('http', 'https') and url.hostname and url.username is None
            and not url.query and not url.fragment, 'Invalid endpoint')
    timeout = vector.get('timeout_seconds', 30)
    require(type(timeout) is int and 1 <= timeout <= 600, 'Invalid timeout')
    headers = {'Content-Type': 'application/json'}
    if vector.get('api_key'):
        headers['Authorization'] = 'Bearer ' + vector['api_key']
    body = dict(model=vector['model'], input=[text])
    if vector.get('dimensions') is not None:
        body['dimensions'] = vector['dimensions']
    client = http.client.HTTPSConnection if url.scheme == 'https' else http.client.HTTPConnection
    with closing(client(url.hostname, url.port, timeout=timeout)) as connection:
        connection.request('POST', url.path, json.dumps(body).encode(), headers)
        response = connection.getresponse()
        require(response.status == 200, f'Embedding HTTP {response.status}')
        raw = response.read(1048577)
    require(len(raw) <= 1048576, 'Oversized embedding response')
    result = json.loads(raw)
    require(result.get('model') == vector['model'], 'Missing or different response model')
    data = result['data']
    require(isinstance(data, list) and len(data) == 1 and type(data[0]['index']) is int
            and data[0]['index'] == 0, 'Invalid embedding index or count')
    values = data[0]['embedding']
    require(isinstance(values, list) and 1 <= len(values) <= 8192
            and (width is None or len(values) == width), 'Embedding dimension mismatch')
    require(all(type(x) in (int, float) for x in values), 'Invalid embedding')
    blob = struct.pack(f'<{len(values)}f', *values)
    require(usable_values(blob), 'Nonfinite or zero embedding')
    return blob


def backup(db, path):
    require(path.suffix in ('.db', '.sqlite3', '.sqlite'), 'Use a new SQLite backup path')
    require(not any(Path(str(path) + s).exists() for s in ('-wal', '-shm', '-journal')),
            'Backup sidecar already exists')
    os.close(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
    with closing(sqlite3.connect(path)) as dest:
        db.backup(dest)
        require(dest.execute('PRAGMA quick_check').fetchall() == [('ok',)], 'Backup check failed')


def run(args):
    original = args.config.read_bytes()
    config = json.loads(original)
    params = parameters(config)
    vector = config['settings']['vector']
    if args.apply:
        require(args.allow_send and args.service_stopped and args.backup,
                'Apply requires --allow-send --service-stopped --backup NEW.sqlite3')
        require(vector.get('enabled') is True and vector.get('api_format', 'openai') == 'openai',
                'An enabled OpenAI-compatible vector provider is required')
        if vector['base_url'].lower().startswith('http://'):
            print('WARNING: The configured HTTP endpoint receives plaintext, including any API key.',
                  file=sys.stderr, flush=True)
    path = (args.config.parent / config.get('db', 'engram.sqlite3')).resolve()
    mode = 'rw' if args.apply else 'ro'
    where = f"""FROM memories m WHERE ({SCOPES[args.scope]}) AND ({ACTIVE})
        AND NOT EXISTS (SELECT 1 FROM memory_vectors v WHERE v.memory_id=m.id AND v.model=:model)"""

    def current():
        require(args.config.read_bytes() == original, 'Configuration changed')
        params['day'], = db.execute("SELECT date('now')").fetchone()

    with closing(sqlite3.connect(path.as_uri() + '?mode=' + mode, uri=True, timeout=0)) as db:
        db.execute('PRAGMA trusted_schema=OFF')
        if args.apply:
            # Retain the lock across single-row commits, including in WAL mode.
            db.execute('PRAGMA locking_mode=EXCLUSIVE')
            db.execute('BEGIN EXCLUSIVE')
            db.commit()
        else:
            db.execute('PRAGMA query_only=ON')
            db.execute('BEGIN')
        current()
        width = vector.get('dimensions')
        for (stored,) in db.execute('SELECT DISTINCT dimensions FROM memory_vectors WHERE model=:model', params):
            require(type(stored) is int and 1 <= stored <= 8192 and (width is None or stored == width),
                    'Stored dimensions conflict for the target model')
            width = stored
        require(db.execute("SELECT 1 FROM sqlite_master WHERE type='trigger' AND name='vector_insert'").fetchone(),
                'Missing vector index trigger')
        params['limit'] = args.limit if args.limit is not None else -1
        jobs = db.execute('SELECT m.id,m.revision ' + where + ' ORDER BY m.id LIMIT :limit', params).fetchall()
        print(json.dumps(dict(scope=args.scope, apply=args.apply, selected=len(jobs), dimensions=width)), flush=True)
        if not args.apply or not jobs:
            return
        backup(db, args.backup)
        current()
        width = len(embed(vector, 'Synthetic embedding dimension check.', width)) // 4
        lookup = 'SELECT m.content ' + where + ' AND m.id=:id AND m.revision=:revision'
        for memory_id, revision in jobs:
            params.update(id=memory_id, revision=revision)
            current()
            row = db.execute(lookup, params).fetchone()
            require(row and isinstance(row[0], str) and row[0].strip(), 'Stale or empty memory')
            blob = embed(vector, row[0], width)
            with db:
                db.execute('BEGIN EXCLUSIVE')
                current()
                require(db.execute(lookup, params).fetchone() == row, 'Memory changed or expired')
                generation, = db.execute('SELECT max(generation) FROM vector_changes').fetchone()
                db.execute('INSERT INTO memory_vectors(memory_id,model,dimensions,vector,updated_at) '
                           'VALUES(?,?,?,?,unixepoch())', (memory_id, vector['model'], width, blob))
                changed = db.execute('''SELECT 1 FROM vector_keys k JOIN vector_changes c
                           ON k.stamp=c.generation AND k.memory_id=c.memory_id
                           WHERE k.memory_id=? AND k.model=? AND k.dimensions=? AND k.stamp>?''',
                           (memory_id, vector['model'], width, generation)).fetchone()
                require(changed, 'Index update failed, current insert rolled back')
        print(json.dumps(dict(inserted=len(jobs), dimensions=width)))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
                                     allow_abbrev=False)
    parser.add_argument('--config', type=Path, required=True)
    parser.add_argument('--scope', choices=SCOPES, required=True,
                        help='main excludes imports, bot selects derived conversations, history selects LivingMemory imports')
    parser.add_argument('--limit', type=int)
    parser.add_argument('--apply', action='store_true')
    parser.add_argument('--allow-send', action='store_true')
    parser.add_argument('--service-stopped', action='store_true')
    parser.add_argument('--backup', type=Path)
    args = parser.parse_args(argv)
    if args.limit is not None and args.limit < 1:
        parser.error('Limit must be positive')
    print('WARNING: --apply sends full selected memory text to the configured vector endpoint.', file=sys.stderr)
    try:
        run(args)
    except Stop as error:
        parser.error(str(error))
    except (OSError, sqlite3.Error, ValueError, TypeError, KeyError, AttributeError, OverflowError,
            struct.error, http.client.HTTPException, RecursionError) as error:
        parser.error(f'Backfill stopped ({type(error).__name__}). Check configuration, database, backup and provider.')


if __name__ == '__main__':
    main()
