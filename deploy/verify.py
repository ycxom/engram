"""Read-only deployment check. Run on the Linux host as the data directory owner or root."""
from http.cookiejar import CookieJar
import json
import sqlite3
import sys
import urllib.request
from contextlib import closing
from pathlib import Path

root = Path(sys.argv[1] if len(sys.argv) > 1 else '/opt/engram/data').resolve()
config = json.loads((root / 'engram.json').read_text())
http = config['http']
base = 'http://' + http['bind']
client = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor(CookieJar()))


def call(path, body=None, token=None, browser=False):
    headers = {'Content-Type': 'application/json'}
    if token:
        headers['Authorization'] = 'Bearer ' + token
    if browser:
        headers['Origin'] = base
    req = urllib.request.Request(base + path, None if body is None else json.dumps(body).encode(), headers=headers)
    with client.open(req, timeout=60) as response:
        raw = response.read()
        return json.loads(raw) if raw else None


with closing(sqlite3.connect((root / 'engram.sqlite3').as_uri() + '?mode=ro', uri=True)) as db:
    assert db.execute('pragma quick_check').fetchone() == ('ok',)
    count = db.execute('select count(*) from memories').fetchone()[0]
    vectors = db.execute('select count(*) from memory_vectors where model=? and dimensions=1024', ('bge-m3',)).fetchone()[0]
    query = db.execute("select content from memories where kind='fact' and valid_until is null and length(content) between 15 and 80 limit 1").fetchone()[0]
    print('SQLite OK:', count, 'memories,', vectors, 'BGE-M3 vectors')
assert client.open(base + '/health', timeout=5).read() == b'ok'
call('/login', {k: http['admin_login'][k] for k in ('username', 'password')}, browser=True)
try:
    assert b'config-tabs' in client.open(base + '/', timeout=5).read()
    assert call('/api/stats')['memories'] > 0
finally:
    call('/logout', {}, browser=True)
result = call('/api/v1/memories/search', {'query': query, 'kind': 'fact', 'limit': 2}, http['mcp_token'])
assert result['hits'] and result['vector_used'] and not result.get('degraded')
scope = dict(adapter='maibot', conversation='deployment-check', persona='deployment-check', sender='deployment-check')
adapter_token = http.get('astrbot_token') or http['adapter_tokens'][0]['token']
assert 'summaries' in call('/astrbot/search', {'scope':scope,'query':'deployment-check','limit':1},adapter_token)
print('Admin, vector search and adapter OK')
