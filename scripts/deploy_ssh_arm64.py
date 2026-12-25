"""Deploy native Linux ARM64 Engram and its BGE-M3 embedding service over SSH."""
import argparse
from contextlib import closing
import getpass
import hashlib
import http.cookiejar
import io
import json
import os
from pathlib import Path
import shlex
import sqlite3
import tempfile
import time
import urllib.request

import paramiko

ROOT = Path(__file__).resolve().parents[1]
HOST = os.getenv('REMOTE_HOST')
USER = os.getenv('REMOTE_USER')


def adapter_token(http):
    return http.get('astrbot_token') or http['adapter_tokens'][0]['token']


def verify(config):
    base = f'http://{HOST}:8765'
    browser = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))
    def call(path, body=None, token=None):
        headers = {'Content-Type': 'application/json', 'Accept': 'application/json, text/event-stream'}
        if token:
            headers['Authorization'] = 'Bearer ' + token
        elif body is not None:
            headers['Origin'] = base
        request = urllib.request.Request(base + path, None if body is None else json.dumps(body).encode(), headers)
        with browser.open(request, timeout=150) as response:
            return response.read()
    http_config = config['http']
    call('/login', {key: http_config['admin_login'][key] for key in ('username', 'password')})
    try:
        call('/api/config')
    finally:
        call('/logout', {})
    result = json.loads(call('/api/v1/memories/search', {'query':'聊天记录','limit':3}, http_config['mcp_token']))
    assert result['vector_used'] and result['hits'] and not result.get('degraded')
    scope = dict(adapter='maibot', conversation='deployment-check', persona='deployment-check', sender='deployment-check')
    assert 'summaries' in json.loads(call('/astrbot/search', {'scope':scope,'query':'deployment-check','limit':1}, adapter_token(http_config)))
    init = dict(protocolVersion='2025-06-18', capabilities={}, clientInfo=dict(name='engram-check',version='1'))
    assert b'protocolVersion' in call('/mcp', dict(jsonrpc='2.0',id=1,method='initialize',params=init), http_config['mcp_token'])
    print('Admin, vector search, adapter and MCP verified')


def deploy(client, phase, password):
    def run(command, timeout=120, service_user=False):
        if service_user:
            command = 'sudo -S -p "" -u engram -- sh -c ' + shlex.quote(command)
        stdin, out, _ = client.exec_command('exec 2>&1; ' + command, timeout=timeout)
        if service_user:
            stdin.write(password + '\n')
            stdin.flush()
            stdin.channel.shutdown_write()
        result = out.read().decode('utf-8', 'replace').strip()
        if out.channel.recv_exit_status():
            raise RuntimeError(result[-1500:])
        return result

    run('test "$(uname -sm)" = "Linux aarch64" && command -v ss && command -v curl')
    if phase != 'verify' and run("ss -H -ltn 'sport = :8765 or sport = :11434'"):
        raise RuntimeError('An existing service is listening on a deployment port.')
    config = json.loads((ROOT/'data-device/engram-device.json').read_text(encoding='utf-8-sig'))
    db = Path(config['db']).resolve(strict=True)
    http = config['http']
    assert http['admin_login']['username'] == USER and http['mcp_token'] and adapter_token(http)
    http.update(bind=f'{HOST}:8765', allowed_hosts=[HOST])
    vector = config['settings']['vector']
    assert vector['enabled'] and vector['model'] == 'bge-m3'
    vector['base_url'] = 'http://127.0.0.1:11434/v1'
    with client.open_sftp() as sftp:
        base = sftp.normalize('.') + '/engram'
        q = shlex.quote(base)
        config['db'] = base + '/data/engram.sqlite3'

        def upload(path, source=None, data=None, mode=0o600):
            target = base + '/' + path
            pending = target + '.upload'
            run('umask 077; mkdir -p ' + shlex.quote(target.rsplit('/', 1)[0]))
            if source is not None:
                with source.open('rb') as stream:
                    digest = hashlib.file_digest(stream, 'sha256').hexdigest()
                for candidate in (target, pending):
                    found = run(f'if test -f {shlex.quote(candidate)}; then sha256sum {shlex.quote(candidate)}; fi')
                    if found and found.split()[0] == digest:
                        if candidate == pending:
                            sftp.chmod(pending, mode)
                            sftp.posix_rename(pending, target)
                        return
                total = source.stat().st_size
                try:
                    offset = sftp.stat(pending).st_size
                except FileNotFoundError:
                    offset = 0
                if offset >= total:
                    offset = 0
                if offset:
                    print(f'Resuming {path} at {offset}/{total} bytes', flush=True)
                with source.open('rb') as local, sftp.open(pending, 'r+b' if offset else 'wb') as remote:
                    sftp.chmod(pending, 0o600)
                    local.seek(offset)
                    remote.seek(offset)
                    remote.set_pipelined(True)
                    for chunk in iter(lambda: local.read(256 * 1024), b''):
                        remote.write(chunk)
                if run('sha256sum ' + shlex.quote(pending)).split()[0] != digest:
                    raise RuntimeError(f'Checksum mismatch for {path}')
            else:
                sftp.putfo(io.BytesIO(data.encode()), pending)
            sftp.chmod(pending, mode)
            sftp.posix_rename(pending, target)

        if phase in ('data', 'install'):
            run(f'umask 077; mkdir -p {q}; test -O {q} && chmod 700 {q}')
        if phase == 'data':
            run(f'test ! -e {q}/data/engram.sqlite3')
            models = Path.home()/'.ollama/models'
            manifest = Path('manifests/registry.ollama.ai/library/bge-m3/latest')
            meta = json.loads((models/manifest).read_bytes())
            for item in [meta['config'], *meta['layers']]:
                digest = item['digest'].removeprefix('sha256:')
                assert len(digest) == 64 and all(char in '0123456789abcdef' for char in digest)
                path = Path('blobs')/('sha256-' + digest)
                print(f'Transferring model blob {digest[:12]}', flush=True)
                upload('models/' + path.as_posix(), models/path)
            upload('models/' + manifest.as_posix(), models/manifest)
            with tempfile.TemporaryDirectory() as temp:
                snapshot = Path(temp)/'engram.sqlite3'
                with closing(sqlite3.connect(db.as_uri()+'?mode=ro', uri=True)) as src, closing(sqlite3.connect(snapshot)) as dst:
                    src.backup(dst)
                    assert dst.execute('pragma integrity_check').fetchall() == [('ok',)]
                    print('Snapshot records:', dst.execute('select count(*) from memories').fetchone()[0], flush=True)
                    dst.execute('pragma wal_checkpoint(truncate)')
                upload('data/engram.json', data=json.dumps(config, ensure_ascii=False, indent=2))
                upload('data/engram.sqlite3', snapshot)
        elif phase == 'install':
            stage = ROOT/'target/deploy-arm64'
            upload('bin/engram', stage/'cargo/aarch64-unknown-linux-gnu/release/engram', mode=0o700)
            upload('llama.tar.gz', stage/'llama-linux-arm64.tar.gz')
            upload('opencl-loader.deb', stage/'opencl-loader.deb')
            run(f'mkdir -p {q}/llama {q}/runtime && tar -xzf {q}/llama.tar.gz -C {q}/llama && dpkg-deb -x {q}/opencl-loader.deb {q}/runtime && {q}/bin/engram --version', 300)
            upload('start.sh', data=f'''#!/bin/sh
set -eu
cd "$(dirname "$0")"
umask 077
test -f data/engram.json && test -f data/engram.sqlite3
server=$(find "$PWD/llama" -type f -name llama-server -print -quit)
model=$(python3 - <<'PY'
import json
from pathlib import Path
models = Path('models')
manifest = json.loads((models/'manifests/registry.ollama.ai/library/bge-m3/latest').read_bytes())
layer = next(item for item in manifest['layers'] if item['mediaType'] == 'application/vnd.ollama.image.model')
print(models/'blobs'/layer['digest'].replace(':', '-'))
PY
)
test -x "$server" && test -f "$model"
libdir=$(dirname "$server")
nohup env LD_LIBRARY_PATH="$libdir:$libdir/../lib:$PWD/runtime/usr/lib/aarch64-linux-gnu" "$server" --host 127.0.0.1 --port 11434 \\
  --model "$model" --alias bge-m3 --embedding --ctx-size 4096 --batch-size 4096 --ubatch-size 4096 \\
  --parallel 1 --threads 4 --n-gpu-layers 0 >>embedding.log 2>&1 </dev/null &
embedding_pid=$!
echo "$embedding_pid" > embedding.pid
for attempt in $(seq 1 30); do
  if curl -fsS --max-time 2 http://127.0.0.1:11434/health >/dev/null 2>&1; then
    nohup ./bin/engram --config "$PWD/data/engram.json" >>engram.log 2>&1 </dev/null &
    echo $! > engram.pid
    exit 0
  fi
  kill -0 "$embedding_pid" 2>/dev/null || break
  sleep 1
done
kill "$embedding_pid" 2>/dev/null || true
tail -20 embedding.log >&2
exit 1
''', mode=0o700)
        elif phase == 'start':
            run('/opt/engram/start.sh', service_user=True)
            for _ in range(30):
                if run(f"curl --noproxy '*' -fsS --max-time 3 http://{HOST}:8765/health 2>/dev/null || true", service_user=True) == 'ok':
                    break
                time.sleep(1)
            else:
                raise RuntimeError('Engram did not become healthy')
        if phase in ('start', 'verify'):
            verify_embeddings = '''import json, math, sqlite3, struct, urllib.request
db = sqlite3.connect('file:data/engram.sqlite3?mode=ro', uri=True)
sample = db.execute("""SELECT content, vector FROM memories JOIN memory_vectors
    ON memories.id=memory_vectors.memory_id WHERE model='bge-m3' AND dimensions=1024
    AND length(content) BETWEEN 25 AND 180 ORDER BY memories.id LIMIT 5""").fetchall()
assert len(sample) == 5
scores = []
for text, stored in sample:
    data = json.dumps(dict(model='bge-m3',input=[text])).encode()
    req = urllib.request.Request('http://127.0.0.1:11434/v1/embeddings', data, {'Content-Type':'application/json'})
    with urllib.request.urlopen(req, timeout=90) as response:
        vec = json.load(response)['data'][0]['embedding']
    ref = struct.unpack('<1024f', stored)
    assert len(vec) == 1024
    score = sum(a*b for a,b in zip(ref,vec)) / math.sqrt(sum(a*a for a in ref)*sum(b*b for b in vec))
    scores.append(score)
assert min(scores) >= 0.98, scores
print('Embedding cosine similarity vs original index:', [round(score,5) for score in scores])
print('Database counts:', db.execute('SELECT (SELECT count(*) FROM memories),(SELECT count(*) FROM memory_vectors)').fetchone())
'''
            print(run(f'cd /opt/engram && python3 -c {shlex.quote(verify_embeddings)}', 500, service_user=True), flush=True)
    if phase in ('start', 'verify'):
        verify(config)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('phase', choices=('data', 'install', 'start', 'verify'))
    args = parser.parse_args()
    settings = ROOT / 'data-device/deploy.local.json'
    if settings.exists():
        local = json.loads(settings.read_text(encoding='utf-8-sig'))
        HOST = HOST or local.get('host')
        USER = USER or local.get('user')
    if not HOST or not USER:
        parser.error('set REMOTE_HOST and REMOTE_USER or provide host and user in data-device/deploy.local.json')
    password = os.getenv('REMOTE_PASS') or getpass.getpass('SSH password: ')
    with paramiko.SSHClient() as client:
        client.load_system_host_keys()
        client.set_missing_host_key_policy(paramiko.WarningPolicy())
        client.connect(HOST, username=USER, password=password, timeout=15, allow_agent=False, look_for_keys=False)
        client.get_transport().set_keepalive(20)
        deploy(client, args.phase, password)
